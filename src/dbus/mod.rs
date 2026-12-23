//! A minimal D-Bus client (docs/architecture/daemon/notifications.md): the
//! session bus's address from the environment, SASL `EXTERNAL` with no fd
//! passing, `Hello`, method calls answered within a timeout, and the
//! signals and calls that come in handed to a callback on the connection's
//! reader thread. Any peer on the bus can send us a signal, so one is passed
//! on only from the bus itself or the one sender [`Conn::accept_from`] names.

pub mod wire;

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use wire::{Kind, Message, Value};

pub const BUS: &str = "org.freedesktop.DBus";

pub const BUS_PATH: &str = "/org/freedesktop/DBus";

const MAX_AUTH_LINE: usize = 512;

pub const MAX_FRAME: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Path(PathBuf),
    Abstract(Vec<u8>),
}

impl Address {
    pub fn connect(&self) -> io::Result<UnixStream> {
        match self {
            Address::Path(p) => UnixStream::connect(p),
            Address::Abstract(name) => UnixStream::connect_addr(&SocketAddr::from_abstract_name(name)?),
        }
    }
}

pub fn address(env: impl Fn(&str) -> Option<String>) -> Option<Address> {
    let listed = env("DBUS_SESSION_BUS_ADDRESS").unwrap_or_default();
    for params in listed.split(';').filter_map(|entry| entry.strip_prefix("unix:")) {
        for kv in params.split(',') {
            match kv.split_once('=') {
                Some(("path", v)) => return Some(Address::Path(PathBuf::from(OsString::from_vec(unescape(v))))),
                Some(("abstract", v)) => return Some(Address::Abstract(unescape(v))),
                _ => {}
            }
        }
    }
    env("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()).map(|d| Address::Path(Path::new(&d).join("bus")))
}

fn unescape(v: &str) -> Vec<u8> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = b.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok());
        match (b[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (c, _) => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Reply(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Reply(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Error {
        Error::Io(e)
    }
}

#[derive(Debug)]
pub enum Event {
    Signal(Message),
    Call(Message),
    Closed,
}

type Waiting = Arc<Mutex<Option<HashMap<u32, mpsc::Sender<Message>>>>>;

pub struct Conn {
    stream: UnixStream,
    serial: u32,
    waiting: Waiting,
    accepted: Arc<Mutex<Option<String>>>,
}

impl Conn {
    pub fn open(mut stream: UnixStream, uid: u32, timeout: Duration, on_event: impl Fn(Event) + Send + 'static) -> Result<Conn, Error> {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        authenticate(&mut stream, uid)?;
        stream.set_read_timeout(None)?;
        let reader = stream.try_clone()?;
        let waiting: Waiting = Arc::new(Mutex::new(Some(HashMap::new())));
        let accepted = Arc::new(Mutex::new(None));
        let (w, a) = (Arc::clone(&waiting), Arc::clone(&accepted));
        std::thread::spawn(move || read_loop(reader, w, a, on_event));
        let mut conn = Conn { stream, serial: 0, waiting, accepted };
        let hello = conn.call(Message::call(BUS, BUS_PATH, BUS, "Hello", Vec::new()), timeout)?;
        if hello.first().and_then(Value::str).is_none() {
            return Err(Error::Reply("Hello answered no name".into()));
        }
        Ok(conn)
    }

    pub fn accept_from(&self, sender: Option<&str>) {
        *self.accepted.lock().unwrap_or_else(|e| e.into_inner()) = sender.map(str::to_string);
    }

    pub fn send(&mut self, mut msg: Message) -> io::Result<u32> {
        self.serial = self.serial.wrapping_add(1).max(1);
        msg.serial = self.serial;
        self.stream.write_all(&msg.encode())?;
        Ok(msg.serial)
    }

    pub fn call(&mut self, msg: Message, timeout: Duration) -> Result<Vec<Value>, Error> {
        let member = msg.member.clone().unwrap_or_default();
        let (tx, rx) = mpsc::channel();
        let serial = self.serial.wrapping_add(1).max(1);
        match self.waiting.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            Some(waiting) => waiting.insert(serial, tx),
            None => return Err(closed().into()),
        };
        let sent = self.send(msg);
        let reply = sent.map(|_| rx.recv_timeout(timeout));
        if let Some(waiting) = self.waiting.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            waiting.remove(&serial);
        }
        match reply? {
            Ok(m) if m.kind == Kind::Error => {
                let text = m.body.first().and_then(Value::str).unwrap_or_default();
                Err(Error::Reply(format!("{member}: {}: {text}", m.error_name.unwrap_or_default())))
            }
            Ok(m) => Ok(m.body),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, format!("no reply to {member} within {}s", timeout.as_secs_f32())).into())
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(closed().into()),
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the bus connection closed")
}

fn authenticate(stream: &mut UnixStream, uid: u32) -> io::Result<()> {
    stream.write_all(format!("\0AUTH EXTERNAL {}\r\n", hex::encode(uid.to_string())).as_bytes())?;
    let mut line = Vec::new();
    let mut byte = [0u8];
    while !line.ends_with(b"\r\n") {
        if line.len() > MAX_AUTH_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the bus's answer to AUTH has no end"));
        }
        stream.read_exact(&mut byte)?;
        line.push(byte[0]);
    }
    if !line.starts_with(b"OK ") {
        let line = String::from_utf8_lossy(&line);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, format!("the bus refused EXTERNAL: {}", line.trim_end())));
    }
    stream.write_all(b"BEGIN\r\n")
}

pub fn read_message(r: &mut impl Read) -> io::Result<Option<Message>> {
    let mut head = [0u8; wire::FIXED];
    r.read_exact(&mut head)?;
    let len = wire::frame_len(&head).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if len > MAX_FRAME {
        let rest = (len - wire::FIXED) as u64;
        if io::copy(&mut r.by_ref().take(rest), &mut io::sink())? < rest {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        return Ok(None);
    }
    let mut buf = vec![0u8; len];
    buf[..wire::FIXED].copy_from_slice(&head);
    r.read_exact(&mut buf[wire::FIXED..])?;
    Ok(wire::decode(&buf).ok())
}

struct Hangup<F: Fn(Event)> {
    waiting: Waiting,
    on_event: F,
}

impl<F: Fn(Event)> Drop for Hangup<F> {
    fn drop(&mut self) {
        *self.waiting.lock().unwrap_or_else(|e| e.into_inner()) = None;
        (self.on_event)(Event::Closed);
    }
}

fn read_loop(mut stream: UnixStream, waiting: Waiting, accepted: Arc<Mutex<Option<String>>>, on_event: impl Fn(Event)) {
    let hangup = Hangup { waiting, on_event };
    while let Ok(next) = read_message(&mut stream) {
        let Some(msg) = next else { continue };
        match msg.kind {
            Kind::Return | Kind::Error => {
                let mut waiting = hangup.waiting.lock().unwrap_or_else(|e| e.into_inner());
                let tx = msg.reply_serial.and_then(|s| waiting.as_mut()?.remove(&s));
                if let Some(tx) = tx {
                    let _ = tx.send(msg);
                }
            }
            Kind::Signal => {
                let from = msg.sender.as_deref();
                let ok = from == Some(BUS) || from.is_some() && from == accepted.lock().unwrap_or_else(|e| e.into_inner()).as_deref();
                if ok {
                    (hangup.on_event)(Event::Signal(msg));
                }
            }
            Kind::Call => (hangup.on_event)(Event::Call(msg)),
        }
    }
}

#[cfg(test)]
pub mod fake;

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn the_address_is_the_first_unix_path_or_abstract_entry_else_the_runtime_dirs_bus() {
        let path = |p: &str| Some(Address::Path(PathBuf::from(p)));
        let listed = "tcp:host=x,port=1;unix:guid=g,path=/run/user/1000/a%20b%2c;unix:abstract=/tmp/c";
        assert_eq!(address(env(&[("DBUS_SESSION_BUS_ADDRESS", listed)])), path("/run/user/1000/a b,"));
        let abs = "unix:abstract=/tmp/dbus-X%00y,guid=g";
        assert_eq!(address(env(&[("DBUS_SESSION_BUS_ADDRESS", abs)])), Some(Address::Abstract(b"/tmp/dbus-X\0y".to_vec())));
        let fallback = [("DBUS_SESSION_BUS_ADDRESS", "tcp:host=x"), ("XDG_RUNTIME_DIR", "/run/user/7")];
        assert_eq!(address(env(&fallback)), path("/run/user/7/bus"));
        assert_eq!(address(env(&[("XDG_RUNTIME_DIR", "/run/user/7")])), path("/run/user/7/bus"));
        assert_eq!(address(env(&[("XDG_RUNTIME_DIR", "")])), None);
        assert_eq!(unescape("%zz%4"), b"%zz%4");
    }

    #[test]
    fn a_conn_authenticates_says_hello_and_passes_on_only_accepted_signals() {
        let (client, bus) = fake::Bus::start(":1.2", &[]);
        let (tx, rx) = mpsc::channel();
        let mut conn = Conn::open(client, 1000, Duration::from_secs(5), move |e| tx.send(e).unwrap()).unwrap();
        assert_eq!(bus.auth(), "\0AUTH EXTERNAL 31303030\r\n");
        assert_eq!(bus.next("Hello").destination.as_deref(), Some(BUS));
        conn.accept_from(Some(":1.2"));
        bus.signal(":1.66", "org.freedesktop.Notifications", "ActionInvoked", vec![Value::U32(1), Value::Str("forged".into())]);
        bus.junk();
        let huge = Message { serial: 5, sender: Some(":1.2".into()), ..Message::signal("/p", "i.f", "M", vec![Value::Str("x".repeat(MAX_FRAME))]) };
        bus.raw(&huge.encode());
        bus.signal(":1.2", "org.freedesktop.Notifications", "ActionInvoked", vec![Value::U32(1), Value::Str("real".into())]);
        let Ok(Event::Signal(m)) = rx.recv_timeout(Duration::from_secs(5)) else { panic!("a signal") };
        assert_eq!(m.body[1], Value::Str("real".into()));
        let failed = conn.call(Message::call("x", "/x", "x", "Unknown", vec![]), Duration::from_secs(5)).unwrap_err();
        assert!(matches!(&failed, Error::Reply(why) if why.contains("org.freedesktop.DBus.Error.UnknownMethod")), "{failed}");
        bus.hang_up();
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Closed)));
        assert!(matches!(conn.call(Message::call("x", "/x", "x", "Hello", vec![]), Duration::from_secs(5)), Err(Error::Io(_))));
    }

    #[test]
    fn a_frame_over_the_cap_is_skipped_without_losing_the_stream() {
        let big = Message { serial: 1, ..Message::signal("/p", "i.f", "Big", vec![Value::Str("x".repeat(MAX_FRAME))]) };
        let small = Message { serial: 2, ..Message::signal("/p", "i.f", "Small", vec![Value::U32(7)]) };
        let mut bytes = big.encode();
        assert!(bytes.len() > MAX_FRAME);
        bytes.extend(small.encode());
        let mut r = io::Cursor::new(bytes);
        assert_eq!(read_message(&mut r).unwrap(), None);
        assert_eq!(read_message(&mut r).unwrap(), Some(small));
        let mut cut = io::Cursor::new(big.encode()[..MAX_FRAME].to_vec());
        assert_eq!(read_message(&mut cut).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn a_reader_that_panics_still_closes_the_conn() {
        let (client, bus) = fake::Bus::start(":1.2", &[]);
        let (tx, rx) = mpsc::channel();
        let on_event = move |e: Event| match e {
            Event::Signal(_) => panic!("a callback that panics"),
            e => tx.send(e).unwrap(),
        };
        let mut conn = Conn::open(client, 1000, Duration::from_secs(5), on_event).unwrap();
        bus.signal(BUS, BUS, "NameAcquired", vec![Value::Str(":1.1".into())]);
        assert!(matches!(rx.recv_timeout(Duration::from_secs(5)), Ok(Event::Closed)));
        let failed = conn.call(Message::call("x", "/x", "x", "Hello", vec![]), Duration::from_secs(30)).unwrap_err();
        assert!(matches!(&failed, Error::Io(e) if e.kind() == io::ErrorKind::ConnectionAborted), "{failed}");
    }

    #[test]
    fn a_refused_auth_fails_the_open() {
        let (client, mut server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let _ = server.read(&mut buf);
            let _ = server.write_all(b"REJECTED EXTERNAL\r\n");
        });
        let e = Conn::open(client, 0, Duration::from_secs(5), |_| {}).err().unwrap();
        assert!(e.to_string().contains("the bus refused EXTERNAL: REJECTED EXTERNAL"), "{e}");
    }
}
