//! A daemon handing its listening sockets to its successor
//! (docs/architecture/helper/protocol.md, *Daemon takeover*): the same
//! sockets move, so a connection queued on one is accepted by the successor,
//! never reset. The answer to a `Frame::Handoff` request is one `Handoff`
//! frame whose payload, the manifest, names the fds it carries
//! (`SCM_RIGHTS`) in order, one line each: `ctl`, `api`, `agent` or
//! `tcp <port>`. What a TCP port serves comes from the successor's broker
//! file, not from the manifest. The successor checks each fd is a listening
//! socket bound where its line says, or uses none of them.
//!
//! A refusal is a `Handoff` whose manifest is [`REFUSED`], with no fds:
//! the answer to a requester that is neither root nor the daemon's own uid
//! (`SO_PEERCRED`), or to one asking after another took over; the
//! `Quit` such a requester sends next is ignored.
//!
//! Every listener the daemon accepts on is registered with [`hold`] and
//! accepted through [`incoming`], which sleeps in `poll` on the listener
//! and the registry's stop pipe, so the old daemon turning lame duck ends
//! every accept loop at once and drops its listener. The sockets are
//! nonblocking because both daemons accept on them until then. The
//! registry's lock is held from a request's check through its answer to
//! the stop, so two requesters can't both be answered, and the fd numbers
//! it lists are cleared with the stop, before any loop closes them.

use std::collections::HashMap;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::proto::{self, Frame};

pub const MAX_FDS: usize = 64;

pub const REFUSED: &str = "refused\n";

pub const REFUSED_WHY: &str = "refused by the running daemon";

const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Ctl,
    Api,
    Agent,
    Tcp(u16),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Quit,
    Lame,
    ServeOn,
    Refused,
}

#[derive(Default)]
struct Held {
    list: Vec<(Role, RawFd)>,
    stopped: bool,
}

pub struct Registry {
    held: Mutex<Held>,
    stopped: AtomicBool,
    wake: Option<(PipeReader, PipeWriter)>,
}

pub fn global() -> &'static Registry {
    static GLOBAL: OnceLock<Registry> = OnceLock::new();
    GLOBAL.get_or_init(Registry::new)
}

pub fn hold(role: Role, listener: &impl AsRawFd) {
    global().hold(role, listener);
}

pub fn stopped() -> bool {
    global().stopped()
}

pub fn incoming<L: Accept>(listener: &L) -> impl Iterator<Item = L::Conn> + '_ {
    global().incoming(listener)
}

impl Registry {
    pub fn new() -> Registry {
        let wake = io::pipe().inspect_err(|e| eprintln!("devsbd: handoff stop pipe: {e}; accept loops poll instead")).ok();
        Registry { held: Mutex::new(Held::default()), stopped: AtomicBool::new(false), wake }
    }

    pub fn hold(&self, role: Role, listener: &impl AsRawFd) {
        let mut held = self.held.lock().unwrap();
        if !held.stopped {
            held.list.push((role, listener.as_raw_fd()));
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    fn stop(&self, held: &mut Held) {
        held.stopped = true;
        held.list.clear();
        self.stopped.store(true, Ordering::SeqCst);
        if let Some((_, w)) = &self.wake {
            let _ = (&*w).write_all(&[1]);
        }
    }

    pub fn serve_request(&self, conn: &mut UnixStream, wait: Duration) -> Outcome {
        let mut held = self.held.lock().unwrap();
        let _ = conn.set_read_timeout(Some(wait));
        let why = if held.stopped {
            Some("already handed off")
        } else if !sys::peer_allowed(conn.as_raw_fd()) {
            Some("the requester is neither root nor this daemon's user")
        } else {
            None
        };
        if let Some(why) = why {
            drop(held);
            eprintln!("devsbd: handoff refused: {why}");
            let _ = proto::write_frame(conn, &Frame::Handoff(REFUSED.into()));
            let _ = proto::read_frame(conn);
            return Outcome::Refused;
        }
        let answered = answer(conn, &held.list);
        if let Err(e) = &answered {
            eprintln!("devsbd: handoff: passing the listeners: {e}");
        }
        match proto::read_frame(conn) {
            Ok(Some(Frame::Quit)) => Outcome::Quit,
            Ok(Some(Frame::Handoff(_))) if answered.is_ok() => {
                self.stop(&mut held);
                Outcome::Lame
            }
            other => {
                eprintln!("devsbd: handoff not confirmed ({other:?}); serving on");
                Outcome::ServeOn
            }
        }
    }

    pub fn incoming<'a, L: Accept>(&'a self, listener: &'a L) -> impl Iterator<Item = L::Conn> + 'a {
        let _ = listener.nonblocking();
        let wake = self.wake.as_ref().map(|(r, _)| r.as_raw_fd());
        std::iter::from_fn(move || loop {
            if self.stopped() {
                return None;
            }
            match listener.accept_conn() {
                Ok(conn) => return Some(conn),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => wait_readable(listener.as_raw_fd(), wake),
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted) => {}
                Err(_) => std::thread::sleep(TICK),
            }
        })
    }
}

pub fn encode(roles: &[Role]) -> String {
    roles
        .iter()
        .map(|role| match role {
            Role::Ctl => "ctl\n".to_string(),
            Role::Api => "api\n".to_string(),
            Role::Agent => "agent\n".to_string(),
            Role::Tcp(port) => format!("tcp {port}\n"),
        })
        .collect()
}

pub fn decode(manifest: &str) -> Result<Vec<Role>, String> {
    manifest
        .lines()
        .map(|line| match line.split(' ').collect::<Vec<_>>()[..] {
            ["ctl"] => Ok(Role::Ctl),
            ["api"] => Ok(Role::Api),
            ["agent"] => Ok(Role::Agent),
            ["tcp", port] => match port.parse::<u16>() {
                Ok(p) if p != 0 && port.bytes().all(|b| b.is_ascii_digit()) => Ok(Role::Tcp(p)),
                _ => Err(format!("manifest port `{port}`")),
            },
            _ => Err(format!("manifest line `{line}`")),
        })
        .collect()
}

pub trait Accept: AsRawFd {
    type Conn;
    fn accept_conn(&self) -> io::Result<Self::Conn>;
    fn nonblocking(&self) -> io::Result<()>;
}

impl Accept for TcpListener {
    type Conn = TcpStream;
    fn accept_conn(&self) -> io::Result<TcpStream> {
        let (conn, _) = self.accept()?;
        conn.set_nonblocking(false)?;
        Ok(conn)
    }
    fn nonblocking(&self) -> io::Result<()> {
        self.set_nonblocking(true)
    }
}

impl Accept for UnixListener {
    type Conn = UnixStream;
    fn accept_conn(&self) -> io::Result<UnixStream> {
        let (conn, _) = self.accept()?;
        conn.set_nonblocking(false)?;
        Ok(conn)
    }
    fn nonblocking(&self) -> io::Result<()> {
        self.set_nonblocking(true)
    }
}

fn wait_readable(fd: RawFd, wake: Option<RawFd>) {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    #[cfg(target_os = "linux")]
    type Nfds = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Nfds = std::ffi::c_uint;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
    }
    const POLLIN: i16 = 0x1;
    let mut fds = [PollFd { fd, events: POLLIN, revents: 0 }, PollFd { fd: wake.unwrap_or(-1), events: POLLIN, revents: 0 }];
    let timeout = if wake.is_some() { -1 } else { TICK.as_millis() as i32 };
    unsafe { poll(fds.as_mut_ptr(), 2, timeout) };
}

pub struct Sockets<'a> {
    pub ctl: &'a Path,
    pub api: &'a Path,
    pub agent: &'a Path,
}

#[derive(Default)]
pub struct Adopted {
    pub ctl: Option<UnixListener>,
    pub api: Option<UnixListener>,
    pub agent: Option<UnixListener>,
    pub tcp: HashMap<u16, TcpListener>,
}

pub fn answer(conn: &UnixStream, held: &[(Role, RawFd)]) -> io::Result<()> {
    if held.len() > MAX_FDS {
        return Err(io::Error::other(format!("{} listeners, more than {MAX_FDS}", held.len())));
    }
    let roles: Vec<Role> = held.iter().map(|(role, _)| *role).collect();
    let fds: Vec<RawFd> = held.iter().map(|(_, fd)| *fd).collect();
    let bytes = Frame::Handoff(encode(&roles)).encode();
    let sent = sys::send_fds(conn.as_raw_fd(), &bytes, &fds)?;
    (&*conn).write_all(&bytes[sent..])
}

pub fn refused_after_quit(conn: &mut UnixStream, wait: Duration) -> bool {
    let _ = conn.set_read_timeout(Some(wait));
    loop {
        match proto::read_frame(conn) {
            Ok(Some(Frame::Handoff(manifest))) if manifest == REFUSED => return true,
            Ok(Some(_)) => {}
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => return true,
            Ok(None) | Err(_) => return false,
        }
    }
}

pub fn peer_allowed(conn: &UnixStream) -> bool {
    sys::peer_allowed(conn.as_raw_fd())
}

pub fn request(conn: &mut UnixStream, sockets: &Sockets, wait: Duration) -> Result<Adopted, String> {
    proto::write_frame(conn, &Frame::Handoff(String::new())).map_err(|e| format!("sending the request: {e}"))?;
    conn.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
    let mut first = [0u8; 1];
    let (n, fds) = sys::recv_fds(conn.as_raw_fd(), &mut first, MAX_FDS).map_err(|e| match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => format!("no answer within {wait:?}"),
        _ => format!("receiving the answer: {e}"),
    })?;
    if n == 0 {
        return Err("closed without an answer".into());
    }
    let frame = proto::read_frame(&mut (&first[..n]).chain(&mut *conn)).map_err(|e| format!("reading the answer: {e}"))?;
    match frame {
        Some(Frame::Handoff(manifest)) if manifest == REFUSED => Err(REFUSED_WHY.into()),
        Some(Frame::Handoff(manifest)) => adopt(&manifest, fds, sockets),
        other => Err(format!("answered {other:?}")),
    }
}

fn adopt(manifest: &str, fds: Vec<OwnedFd>, sockets: &Sockets) -> Result<Adopted, String> {
    let roles = decode(manifest)?;
    if roles.len() != fds.len() {
        return Err(format!("{} fds for {} manifest lines", fds.len(), roles.len()));
    }
    let mut adopted = Adopted::default();
    for (role, fd) in roles.into_iter().zip(fds) {
        if !sys::listening(fd.as_raw_fd()) {
            return Err(format!("{role:?}: not a listening socket"));
        }
        let (slot, want) = match role {
            Role::Ctl => (&mut adopted.ctl, sockets.ctl),
            Role::Api => (&mut adopted.api, sockets.api),
            Role::Agent => (&mut adopted.agent, sockets.agent),
            Role::Tcp(port) => {
                let listener = TcpListener::from(fd);
                let at = listener.local_addr().map_err(|e| format!("tcp {port}: {e}"))?;
                if at.port() != port || !at.ip().is_loopback() {
                    return Err(format!("tcp {port}: bound to {at}"));
                }
                if adopted.tcp.insert(port, listener).is_some() {
                    return Err(format!("tcp {port}: listed twice"));
                }
                continue;
            }
        };
        let listener = UnixListener::from(fd);
        let at = listener.local_addr().ok().and_then(|a| a.as_pathname().map(Path::to_path_buf));
        if at.as_deref() != Some(want) {
            return Err(format!("{role:?}: bound to {at:?}, not {}", want.display()));
        }
        if slot.replace(listener).is_some() {
            return Err(format!("{role:?}: listed twice"));
        }
    }
    Ok(adopted)
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::c_void;
    use std::io;
    use std::mem::{size_of, size_of_val};
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::ptr::null_mut;

    #[repr(C)]
    struct IoVec {
        base: *mut c_void,
        len: usize,
    }

    #[repr(C)]
    struct MsgHdr {
        name: *mut c_void,
        namelen: u32,
        iov: *mut IoVec,
        iovlen: usize,
        control: *mut c_void,
        controllen: usize,
        flags: i32,
    }

    #[repr(C)]
    struct CmsgHdr {
        len: usize,
        level: i32,
        kind: i32,
    }

    const SOL_SOCKET: i32 = 1;
    const SCM_RIGHTS: i32 = 1;
    const SO_ACCEPTCONN: i32 = 30;
    const SO_PEERCRED: i32 = 17;
    const MSG_CTRUNC: i32 = 0x8;
    const MSG_NOSIGNAL: i32 = 0x4000;
    const MSG_CMSG_CLOEXEC: i32 = 0x4000_0000;

    unsafe extern "C" {
        fn sendmsg(fd: i32, msg: *const MsgHdr, flags: i32) -> isize;
        fn recvmsg(fd: i32, msg: *mut MsgHdr, flags: i32) -> isize;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
        fn geteuid() -> u32;
    }

    #[repr(C)]
    struct Ucred {
        _pid: i32,
        uid: u32,
        _gid: u32,
    }

    const fn align(n: usize) -> usize {
        (n + size_of::<usize>() - 1) & !(size_of::<usize>() - 1)
    }

    const HEADER: usize = align(size_of::<CmsgHdr>());

    const fn space(data: usize) -> usize {
        HEADER + align(data)
    }

    fn retry(f: impl Fn() -> isize) -> io::Result<usize> {
        loop {
            let n = f();
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }

    pub fn send_fds(sock: RawFd, bytes: &[u8], fds: &[RawFd]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "fds need at least one byte to ride on"));
        }
        let data = size_of_val(fds);
        let mut control = vec![0usize; space(data).div_ceil(size_of::<usize>())];
        let mut iov = IoVec { base: bytes.as_ptr() as *mut c_void, len: bytes.len() };
        let mut msg =
            MsgHdr { name: null_mut(), namelen: 0, iov: &mut iov, iovlen: 1, control: null_mut(), controllen: 0, flags: 0 };
        if !fds.is_empty() {
            let base = control.as_mut_ptr() as *mut u8;
            unsafe {
                let hdr = base as *mut CmsgHdr;
                (*hdr).len = HEADER + data;
                (*hdr).level = SOL_SOCKET;
                (*hdr).kind = SCM_RIGHTS;
                std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, base.add(HEADER), data);
            }
            msg.control = base as *mut c_void;
            msg.controllen = space(data);
        }
        retry(|| unsafe { sendmsg(sock, &msg, MSG_NOSIGNAL) })
    }

    pub fn recv_fds(sock: RawFd, buf: &mut [u8], max: usize) -> io::Result<(usize, Vec<OwnedFd>)> {
        let cap = space(max * size_of::<RawFd>());
        let mut control = vec![0usize; cap.div_ceil(size_of::<usize>())];
        let mut iov = IoVec { base: buf.as_mut_ptr() as *mut c_void, len: buf.len() };
        let mut msg = MsgHdr {
            name: null_mut(),
            namelen: 0,
            iov: &mut iov,
            iovlen: 1,
            control: control.as_mut_ptr() as *mut c_void,
            controllen: cap,
            flags: 0,
        };
        let msg_ptr: *mut MsgHdr = &mut msg;
        let n = retry(|| unsafe { recvmsg(sock, msg_ptr, MSG_CMSG_CLOEXEC) })?;
        let base = control.as_ptr() as *const u8;
        let mut fds = Vec::new();
        let mut off = 0;
        while off + HEADER <= msg.controllen {
            let hdr = unsafe { std::ptr::read_unaligned(base.add(off) as *const CmsgHdr) };
            if hdr.len < HEADER || off + hdr.len > msg.controllen {
                break;
            }
            if hdr.level == SOL_SOCKET && hdr.kind == SCM_RIGHTS {
                for i in 0..(hdr.len - HEADER) / size_of::<RawFd>() {
                    let at = base.wrapping_add(off + HEADER + i * size_of::<RawFd>()) as *const RawFd;
                    fds.push(unsafe { OwnedFd::from_raw_fd(std::ptr::read_unaligned(at)) });
                }
            }
            off += align(hdr.len);
        }
        if msg.flags & MSG_CTRUNC != 0 {
            return Err(io::Error::other(format!("more than {max} fds")));
        }
        Ok((n, fds))
    }

    pub fn listening(fd: RawFd) -> bool {
        let mut on: i32 = 0;
        let mut len = size_of::<i32>() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_ACCEPTCONN, &mut on as *mut i32 as *mut c_void, &mut len) };
        rc == 0 && on != 0
    }

    pub fn peer_allowed(fd: RawFd) -> bool {
        let mut cred = Ucred { _pid: 0, uid: u32::MAX, _gid: u32::MAX };
        let mut len = size_of::<Ucred>() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_PEERCRED, &mut cred as *mut Ucred as *mut c_void, &mut len) };
        rc == 0 && len as usize == size_of::<Ucred>() && (cred.uid == 0 || cred.uid == unsafe { geteuid() })
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::io;
    use std::os::fd::{OwnedFd, RawFd};

    fn unsupported() -> io::Error {
        io::Error::new(io::ErrorKind::Unsupported, "fd passing is linux-only")
    }

    pub fn send_fds(_: RawFd, _: &[u8], _: &[RawFd]) -> io::Result<usize> {
        Err(unsupported())
    }

    pub fn recv_fds(_: RawFd, _: &mut [u8], _: usize) -> io::Result<(usize, Vec<OwnedFd>)> {
        Err(unsupported())
    }

    pub fn listening(_: RawFd) -> bool {
        false
    }

    pub fn peer_allowed(_: RawFd) -> bool {
        false
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::path::PathBuf;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsbd-handoff-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_manifest_roundtrips_and_rejects_what_it_does_not_know() {
        let roles = [Role::Ctl, Role::Api, Role::Agent, Role::Tcp(41001), Role::Tcp(7)];
        assert_eq!(encode(&roles), "ctl\napi\nagent\ntcp 41001\ntcp 7\n");
        assert_eq!(decode(&encode(&roles)).unwrap(), roles);
        assert_eq!(decode("").unwrap(), []);
        for bad in ["tcp 0\n", "tcp +1\n", "tcp 70000\n", "udp 53\n", "ctl extra\n"] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn several_fds_cross_a_socketpair_with_the_bytes_they_ride_on() {
        let (a, b) = UnixStream::pair().unwrap();
        let l1 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let l2 = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (p1, p2) = (l1.local_addr().unwrap().port(), l2.local_addr().unwrap().port());
        let sent = sys::send_fds(a.as_raw_fd(), b"hi", &[l1.as_raw_fd(), l2.as_raw_fd()]).unwrap();
        assert_eq!(sent, 2);
        drop((l1, l2));
        let mut buf = [0u8; 8];
        let (n, fds) = sys::recv_fds(b.as_raw_fd(), &mut buf, MAX_FDS).unwrap();
        assert_eq!(&buf[..n], b"hi");
        let ports: Vec<u16> = fds.into_iter().map(|fd| TcpListener::from(fd).local_addr().unwrap().port()).collect();
        assert_eq!(ports, [p1, p2], "in order, still listening after the sender closed its copies");
    }

    #[test]
    fn more_fds_than_the_receiver_takes_is_an_error_not_a_silent_loss() {
        let (a, b) = UnixStream::pair().unwrap();
        let ls: Vec<TcpListener> = (0..3).map(|_| TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()).collect();
        let fds: Vec<RawFd> = ls.iter().map(AsRawFd::as_raw_fd).collect();
        sys::send_fds(a.as_raw_fd(), b"x", &fds).unwrap();
        assert!(sys::recv_fds(b.as_raw_fd(), &mut [0u8; 1], 1).is_err());
    }

    fn answering(manifest_lies: bool) -> (Result<Adopted, String>, PathBuf, u16) {
        let dir = dir(if manifest_lies { "lies" } else { "answer" });
        let (ctl_path, api_path, agent_path) = (dir.join("ctl"), dir.join("api"), dir.join("agent"));
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let api = UnixListener::bind(&api_path).unwrap();
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let (mut new, old) = UnixStream::pair().unwrap();
        let held = if manifest_lies {
            vec![(Role::Ctl, api.as_raw_fd()), (Role::Tcp(port), tcp.as_raw_fd())]
        } else {
            vec![(Role::Ctl, ctl.as_raw_fd()), (Role::Api, api.as_raw_fd()), (Role::Tcp(port), tcp.as_raw_fd())]
        };
        let old_side = std::thread::spawn(move || {
            let mut old = old;
            assert_eq!(proto::read_frame(&mut old).unwrap(), Some(Frame::Handoff(String::new())));
            answer(&old, &held).unwrap();
            (ctl, api, tcp)
        });
        let sockets = Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path };
        let got = request(&mut new, &sockets, Duration::from_secs(5));
        drop(old_side.join().unwrap());
        (got, dir, port)
    }

    #[test]
    fn a_requester_adopts_every_listener_named_in_the_answer() {
        let (got, dir, port) = answering(false);
        let adopted = got.unwrap();
        assert!(adopted.agent.is_none());
        let ctl = adopted.ctl.expect("ctl adopted");
        let mut c = UnixStream::connect(dir.join("ctl")).unwrap();
        let (mut s, _) = ctl.accept().unwrap();
        c.write_all(b"x").unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).unwrap();
        assert!(adopted.api.is_some());
        assert!(adopted.tcp.contains_key(&port));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_manifest_that_misnames_an_fd_is_refused_whole() {
        let (got, dir, _) = answering(true);
        let why = got.err().expect("refused");
        assert!(why.contains("Ctl: bound to"), "{why}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_connected_socket_is_not_adopted_as_a_listener() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(!sys::listening(a.as_raw_fd()));
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        assert!(sys::listening(l.as_raw_fd()));
    }

    fn sockets_in(dir: &Path) -> [PathBuf; 3] {
        [dir.join("c"), dir.join("a"), dir.join("g")]
    }

    fn requested(reg: &'static Registry, old: UnixStream) -> std::thread::JoinHandle<Outcome> {
        std::thread::spawn(move || {
            let mut old = old;
            assert_eq!(proto::read_frame(&mut old).unwrap(), Some(Frame::Handoff(String::new())));
            reg.serve_request(&mut old, Duration::from_secs(3))
        })
    }

    fn leaked() -> &'static Registry {
        Box::leak(Box::new(Registry::new()))
    }

    #[test]
    fn a_failed_answer_still_exits_on_the_quit_the_requester_sends_on_that_connection() {
        let dir = dir("failed");
        let [c, a, g] = sockets_in(&dir);
        let reg = leaked();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        for _ in 0..=MAX_FDS {
            reg.hold(Role::Tcp(1), &l);
        }
        let (mut new, old) = UnixStream::pair().unwrap();
        let outcome = requested(reg, old);
        let why = request(&mut new, &Sockets { ctl: &c, api: &a, agent: &g }, Duration::from_millis(200)).err().unwrap();
        assert!(why.starts_with("no answer"), "{why}");
        proto::write_frame(&mut new, &Frame::Quit).unwrap();
        assert_eq!(outcome.join().unwrap(), Outcome::Quit);
        assert!(!reg.stopped());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_quit_after_the_answer_exits_and_stops_nothing() {
        let dir = dir("answered-quit");
        let [c, a, g] = sockets_in(&dir);
        let reg = leaked();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        reg.hold(Role::Tcp(l.local_addr().unwrap().port()), &l);
        let (mut new, old) = UnixStream::pair().unwrap();
        let outcome = requested(reg, old);
        assert!(request(&mut new, &Sockets { ctl: &c, api: &a, agent: &g }, Duration::from_secs(3)).is_ok());
        proto::write_frame(&mut new, &Frame::Quit).unwrap();
        assert_eq!(outcome.join().unwrap(), Outcome::Quit);
        assert!(!reg.stopped());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn once_handed_off_a_second_requester_is_refused_and_its_quit_ignored() {
        let dir = dir("second");
        let [c, a, g] = sockets_in(&dir);
        let sockets = Sockets { ctl: &c, api: &a, agent: &g };
        let reg = leaked();
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        reg.hold(Role::Tcp(l.local_addr().unwrap().port()), &l);
        let accepting = std::thread::spawn(move || reg.incoming(&l).count());

        let (mut first, old) = UnixStream::pair().unwrap();
        let outcome = requested(reg, old);
        assert_eq!(request(&mut first, &sockets, Duration::from_secs(3)).unwrap().tcp.len(), 1);
        proto::write_frame(&mut first, &Frame::Handoff(String::new())).unwrap();
        assert_eq!(outcome.join().unwrap(), Outcome::Lame);
        assert!(reg.stopped());
        let t = std::time::Instant::now();
        assert_eq!(accepting.join().unwrap(), 0, "the accept loop ended");
        assert!(t.elapsed() < Duration::from_millis(50), "woken by the stop, not a tick");

        let (mut second, old) = UnixStream::pair().unwrap();
        let outcome = requested(reg, old);
        let why = request(&mut second, &sockets, Duration::from_secs(3)).err().unwrap();
        assert_eq!(why, "refused by the running daemon");
        proto::write_frame(&mut second, &Frame::Quit).unwrap();
        assert_eq!(outcome.join().unwrap(), Outcome::Refused, "the lame duck doesn't exit on it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_requester_is_ours_over_a_socketpair() {
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(sys::peer_allowed(a.as_raw_fd()));
    }

    #[test]
    fn a_silent_peer_is_no_answer_within_the_wait() {
        let dir = dir("silent");
        let (mut new, _old) = UnixStream::pair().unwrap();
        let sockets = Sockets { ctl: &dir.join("c"), api: &dir.join("a"), agent: &dir.join("g") };
        let t = std::time::Instant::now();
        let why = request(&mut new, &sockets, Duration::from_millis(200)).err().unwrap();
        assert!(why.starts_with("no answer"), "{why}");
        assert!(t.elapsed() < Duration::from_secs(2));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
