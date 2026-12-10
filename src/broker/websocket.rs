//! A brokered WebSocket once its upstream answered `101`
//! (docs/architecture/credentials/broker.md, *WebSockets*): the client's
//! TLS and the upstream's relayed as opaque bytes both ways, on one thread,
//! holding at most one chunk per direction past rustls' bounded buffers.
//! It ends when either side closes or fails (once what that side sent is
//! handed on), when no byte moves either way for [`Bounds::idle`], or at
//! [`Bounds::max`]; each live side then gets a `close_notify` and its
//! write side shut, both within [`CLOSE_GRACE`]. A side without TLS of its
//! own (a placed instance's `CRED` stream) is driven as [`Plain`] bytes.

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use rustls::ConnectionCommon;

const CHUNK: usize = 16 * 1024;

pub const MAX_SESSION: Duration = Duration::from_secs(60 * 60);

pub const CLOSE_GRACE: Duration = Duration::from_secs(5);

const LINGER_BYTES: usize = 256 * 1024;

const PLAIN_BUFFER: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    pub idle: Duration,
    pub max: Duration,
}

pub trait Tls {
    fn receive(&mut self, rd: &mut dyn Read) -> io::Result<usize>;
    fn transmit(&mut self, wr: &mut dyn Write) -> io::Result<usize>;
    fn read_plain(&mut self, buf: &mut [u8]) -> io::Result<usize>;
    fn write_plain(&mut self, buf: &[u8]) -> io::Result<usize>;
    fn wants_receive(&self) -> bool;
    fn wants_transmit(&self) -> bool;
    fn close(&mut self);
}

impl<D> Tls for ConnectionCommon<D> {
    fn receive(&mut self, rd: &mut dyn Read) -> io::Result<usize> {
        let n = self.read_tls(rd)?;
        if n > 0 {
            self.process_new_packets().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        }
        Ok(n)
    }

    fn transmit(&mut self, wr: &mut dyn Write) -> io::Result<usize> {
        self.write_tls(wr)
    }

    fn read_plain(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader().read(buf)
    }

    fn write_plain(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer().write(buf)
    }

    fn wants_receive(&self) -> bool {
        self.wants_read()
    }

    fn wants_transmit(&self) -> bool {
        self.wants_write()
    }

    fn close(&mut self) {
        self.send_close_notify();
    }
}

#[derive(Default)]
pub struct Plain {
    inbox: Vec<u8>,
    outbox: Vec<u8>,
    eof: bool,
}

impl Tls for Plain {
    fn receive(&mut self, rd: &mut dyn Read) -> io::Result<usize> {
        let mut buf = [0u8; CHUNK];
        let n = rd.read(&mut buf)?;
        self.eof |= n == 0;
        self.inbox.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn transmit(&mut self, wr: &mut dyn Write) -> io::Result<usize> {
        let n = wr.write(&self.outbox)?;
        self.outbox.drain(..n);
        Ok(n)
    }

    fn read_plain(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.inbox.is_empty() {
            return if self.eof { Ok(0) } else { Err(io::ErrorKind::WouldBlock.into()) };
        }
        let n = buf.len().min(self.inbox.len());
        buf[..n].copy_from_slice(&self.inbox[..n]);
        self.inbox.drain(..n);
        Ok(n)
    }

    fn write_plain(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = buf.len().min(PLAIN_BUFFER.saturating_sub(self.outbox.len()));
        self.outbox.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn wants_receive(&self) -> bool {
        self.inbox.is_empty()
    }

    fn wants_transmit(&self) -> bool {
        !self.outbox.is_empty()
    }

    fn close(&mut self) {}
}

pub trait Socket: Read + Write + AsRawFd {
    fn nonblocking(&self) -> io::Result<()>;
    fn shut_write(&self);
}

impl Socket for UnixStream {
    fn nonblocking(&self) -> io::Result<()> {
        self.set_nonblocking(true)
    }

    fn shut_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

impl Socket for TcpStream {
    fn nonblocking(&self) -> io::Result<()> {
        self.set_nonblocking(true)
    }

    fn shut_write(&self) {
        let _ = self.shutdown(std::net::Shutdown::Write);
    }
}

pub struct Side<'a> {
    pub tls: &'a mut dyn Tls,
    pub sock: &'a mut dyn Socket,
    pub early: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Client,
    Upstream,
    Idle,
    Aged,
}

struct Half<'a> {
    tls: &'a mut dyn Tls,
    sock: &'a mut dyn Socket,
    carry: Vec<u8>,
    eof: bool,
    closed: bool,
    broken: bool,
}

impl<'a> Half<'a> {
    fn new(side: Side<'a>) -> io::Result<Half<'a>> {
        side.sock.nonblocking()?;
        Ok(Half { tls: side.tls, sock: side.sock, carry: side.early, eof: false, closed: false, broken: false })
    }

    fn interest(&self) -> libc::c_short {
        if self.broken {
            return 0;
        }
        let mut events = 0;
        if !self.eof && self.tls.wants_receive() {
            events |= libc::POLLIN;
        }
        if self.tls.wants_transmit() {
            events |= libc::POLLOUT;
        }
        events
    }

    fn receive(&mut self, moved: &mut Instant) {
        match self.tls.receive(&mut *self.sock) {
            Ok(0) => self.eof = true,
            Ok(_) => *moved = Instant::now(),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(_) => self.broken = true,
        }
    }

    fn transmit(&mut self, moved: &mut Instant) -> bool {
        let mut wrote = false;
        while !self.broken && self.tls.wants_transmit() {
            match self.tls.transmit(&mut *self.sock) {
                Ok(0) => self.broken = true,
                Ok(_) => {
                    *moved = Instant::now();
                    wrote = true;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => self.broken = true,
            }
        }
        wrote
    }
}

fn hand_on(from: &mut Half, to: &mut Half) -> bool {
    let mut moved = false;
    let mut buf = [0u8; CHUNK];
    while !to.broken {
        if from.carry.is_empty() {
            if from.closed || from.broken {
                break;
            }
            match from.tls.read_plain(&mut buf) {
                Ok(0) => from.closed = true,
                Ok(n) => from.carry.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => from.closed = true,
            }
            if from.carry.is_empty() {
                break;
            }
        }
        match to.tls.write_plain(&from.carry) {
            Ok(0) => break,
            Ok(n) => {
                from.carry.drain(..n);
                moved = true;
            }
            Err(_) => to.broken = true,
        }
    }
    moved
}

fn settle(client: &mut Half, upstream: &mut Half, moved: &mut Instant) {
    loop {
        let progress = hand_on(client, upstream) | hand_on(upstream, client);
        let wrote = client.transmit(moved) | upstream.transmit(moved);
        if !progress && !wrote {
            return;
        }
    }
}

fn ended(client: &Half, upstream: &Half) -> Option<End> {
    let done = |h: &Half| h.broken || (h.closed && h.carry.is_empty());
    match (done(client), done(upstream)) {
        (true, _) => Some(End::Client),
        (_, true) => Some(End::Upstream),
        _ => None,
    }
}

fn wait(fds: &mut [libc::pollfd], until: Instant) -> io::Result<bool> {
    loop {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(false);
        }
        let ms = left.as_millis().clamp(1, libc::c_int::MAX as u128) as libc::c_int;
        match unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) } {
            -1 if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => continue,
            -1 => return Err(io::Error::last_os_error()),
            n => return Ok(n > 0),
        }
    }
}

fn pollfd(h: &Half) -> libc::pollfd {
    let events = h.interest();
    let fd = if events == 0 { -1 } else { h.sock.as_raw_fd() };
    libc::pollfd { fd, events, revents: 0 }
}

pub fn pump<'a>(client: Side<'a>, upstream: Side<'a>, bounds: Bounds) -> io::Result<End> {
    let mut client = Half::new(client)?;
    let mut upstream = Half::new(upstream)?;
    let started = Instant::now();
    let mut moved = started;
    let end = loop {
        settle(&mut client, &mut upstream, &mut moved);
        if let Some(end) = ended(&client, &upstream) {
            break end;
        }
        let (idle_at, aged_at) = (moved + bounds.idle, started + bounds.max);
        let now = Instant::now();
        if now >= aged_at {
            break End::Aged;
        }
        if now >= idle_at {
            break End::Idle;
        }
        let mut fds = [pollfd(&client), pollfd(&upstream)];
        wait(&mut fds, idle_at.min(aged_at))?;
        for (h, fd) in [(&mut client, fds[0]), (&mut upstream, fds[1])] {
            if fd.events & libc::POLLIN != 0 && fd.revents != 0 {
                h.receive(&mut moved);
            }
        }
    };
    settle(&mut client, &mut upstream, &mut moved);
    close([&mut client, &mut upstream], Instant::now() + CLOSE_GRACE);
    Ok(end)
}

fn close(mut halves: [&mut Half; 2], until: Instant) {
    let mut moved = Instant::now();
    for h in halves.iter_mut().filter(|h| !h.broken) {
        h.tls.close();
    }
    loop {
        for h in halves.iter_mut() {
            h.transmit(&mut moved);
        }
        let pending = |h: &Half| !h.broken && h.tls.wants_transmit();
        if !halves.iter().any(|h| pending(h)) {
            break;
        }
        let mut fds = halves.each_ref().map(|h| match pending(h) {
            true => libc::pollfd { fd: h.sock.as_raw_fd(), events: libc::POLLOUT, revents: 0 },
            false => libc::pollfd { fd: -1, events: 0, revents: 0 },
        });
        if !matches!(wait(&mut fds, until), Ok(true)) {
            break;
        }
    }
    for h in halves.iter() {
        h.sock.shut_write();
    }
    linger(&mut halves, until);
}

fn linger(halves: &mut [&mut Half; 2], until: Instant) {
    let mut open = [true; 2];
    let mut taken = 0;
    let mut buf = [0u8; CHUNK];
    while open.iter().any(|o| *o) && taken < LINGER_BYTES {
        let mut fds = [0, 1].map(|i| match open[i] {
            true => libc::pollfd { fd: halves[i].sock.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            false => libc::pollfd { fd: -1, events: 0, revents: 0 },
        });
        if !matches!(wait(&mut fds, until), Ok(true)) {
            return;
        }
        for i in [0, 1] {
            if fds[i].revents == 0 {
                continue;
            }
            match halves[i].sock.read(&mut buf) {
                Ok(0) => open[i] = false,
                Ok(n) => taken += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(_) => open[i] = false,
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
