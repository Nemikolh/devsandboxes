//! A fake session bus over a socket pair, for the D-Bus client's and the
//! notifier's tests: it answers the bus's and the notification server's
//! calls as they do, and lets a test inject signals, junk and a hang-up.
//! A call a test sees ([`Bus::next`], [`Bus::sent`]) has its reply on the
//! socket already, so a hang-up after it loses no reply; under
//! [`Bus::hold`] the reply waits, so a hang-up then does lose it.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::Duration;

use super::wire::{self, Kind, Message, Value};
use super::{BUS, BUS_PATH, read_message};

pub const UNIQUE: &str = ":1.1";

const WAIT: Duration = Duration::from_secs(5);

type Held = Arc<(Mutex<bool>, Condvar)>;

pub struct Bus {
    out: Arc<Mutex<UnixStream>>,
    owner: Arc<Mutex<String>>,
    held: Held,
    calls: mpsc::Receiver<Message>,
    auth: mpsc::Receiver<String>,
}

impl Bus {
    pub fn start(owner: &str, caps: &[&str]) -> (UnixStream, Bus) {
        let (client, server) = UnixStream::pair().unwrap();
        let out = Arc::new(Mutex::new(server.try_clone().unwrap()));
        let owner = Arc::new(Mutex::new(owner.to_string()));
        let (calls_tx, calls) = mpsc::channel();
        let (auth_tx, auth) = mpsc::channel();
        let caps: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
        let held = Held::default();
        let (o, w, h) = (Arc::clone(&owner), Arc::clone(&out), Arc::clone(&held));
        std::thread::spawn(move || serve(server, w, o, h, caps, calls_tx, auth_tx));
        (client, Bus { out, owner, held, calls, auth })
    }

    pub fn auth(&self) -> String {
        self.auth.recv_timeout(WAIT).expect("an AUTH line")
    }

    pub fn hold(&self, on: bool) {
        *self.held.0.lock().unwrap() = on;
        self.held.1.notify_all();
    }

    pub fn set_owner(&self, owner: &str) {
        *self.owner.lock().unwrap() = owner.to_string();
    }

    pub fn next(&self, member: &str) -> Message {
        loop {
            let m = self.calls.recv_timeout(WAIT).unwrap_or_else(|e| panic!("no {member} call: {e}"));
            if m.member.as_deref() == Some(member) {
                return m;
            }
        }
    }

    pub fn sent(&self) -> Vec<Message> {
        let _replying = self.out.lock().unwrap();
        self.calls.try_iter().collect()
    }

    pub fn idle(&self) -> Vec<String> {
        std::thread::sleep(Duration::from_millis(200));
        self.sent().into_iter().filter_map(|m| m.member).collect()
    }

    pub fn signal(&self, sender: &str, interface: &str, member: &str, body: Vec<Value>) {
        let path = if interface == BUS { BUS_PATH } else { "/org/freedesktop/Notifications" };
        let m = Message { serial: 1000, sender: Some(sender.into()), destination: Some(UNIQUE.into()), ..Message::signal(path, interface, member, body) };
        self.out.lock().unwrap().write_all(&m.encode()).unwrap();
    }

    pub fn raw(&self, bytes: &[u8]) {
        self.out.lock().unwrap().write_all(bytes).unwrap();
    }

    pub fn junk(&self) {
        let mut unknown = Message { serial: 1001, sender: Some(BUS.into()), ..Message::signal("/x", "x.y", "Z", vec![]) }.encode();
        unknown[1] = 9;
        let mut wide = Message { serial: 1002, sender: Some(BUS.into()), ..Message::signal("/x", "x.y", "Z", vec![Value::U32(1)]) }.encode();
        let at = wide.windows(3).position(|w| w == b"\x01u\x00").unwrap();
        wide[at + 1] = b't';
        let mut out = self.out.lock().unwrap();
        out.write_all(&unknown).unwrap();
        out.write_all(&wide).unwrap();
    }

    pub fn hang_up(&self) {
        let _ = self.out.lock().unwrap().shutdown(Shutdown::Both);
    }
}

fn serve(
    mut s: UnixStream,
    out: Arc<Mutex<UnixStream>>,
    owner: Arc<Mutex<String>>,
    held: Held,
    caps: Vec<String>,
    calls: mpsc::Sender<Message>,
    auth: mpsc::Sender<String>,
) {
    let mut line = Vec::new();
    let mut byte = [0u8];
    while !line.ends_with(b"\r\n") {
        if s.read_exact(&mut byte).is_err() {
            return;
        }
        line.push(byte[0]);
    }
    let _ = auth.send(String::from_utf8_lossy(&line).into_owned());
    if s.write_all(b"OK 0123456789abcdef0123456789abcdef\r\n").is_err() {
        return;
    }
    let mut begin = [0u8; 7];
    if s.read_exact(&mut begin).is_err() || &begin != b"BEGIN\r\n" {
        return;
    }
    let mut serial = 0;
    let mut next_id = 0;
    while let Ok(next) = read_message(&mut s) {
        let Some(m) = next else { continue };
        if m.kind != Kind::Call {
            continue;
        }
        let server = owner.lock().unwrap().clone();
        let answer = match m.member.as_deref() {
            Some("Hello") => Ok((BUS.to_string(), vec![Value::Str(UNIQUE.into())])),
            Some("AddMatch") => Ok((BUS.to_string(), vec![])),
            Some("GetNameOwner") if server.is_empty() => Err(("org.freedesktop.DBus.Error.NameHasNoOwner", BUS)),
            Some("GetNameOwner") => Ok((BUS.to_string(), vec![Value::Str(server)])),
            Some(_) if server.is_empty() && m.destination.as_deref() != Some(BUS) => Err(("org.freedesktop.DBus.Error.ServiceUnknown", BUS)),
            Some("GetCapabilities") => Ok((server, vec![wire::strs(&caps)])),
            Some("Notify") => {
                next_id += 1;
                Ok((server, vec![Value::U32(next_id)]))
            }
            Some("CloseNotification") => Ok((server, vec![])),
            _ => Err(("org.freedesktop.DBus.Error.UnknownMethod", BUS)),
        };
        serial += 1;
        let reply = match answer {
            Ok((sender, body)) => Message { serial, sender: Some(sender), ..Message::reply(&m, body) },
            Err((name, sender)) => Message { serial, sender: Some(sender.into()), ..Message::error(&m, name, "fake") },
        };
        let (lock, released) = &*held;
        let hold = *lock.lock().unwrap();
        if hold {
            let _ = calls.send(m.clone());
            drop(released.wait_while(lock.lock().unwrap(), |on| *on).unwrap());
        }
        let mut out = out.lock().unwrap();
        let replied = out.write_all(&reply.encode());
        if !hold {
            let _ = calls.send(m);
        }
        if replied.is_err() {
            return;
        }
    }
}
