//! The daemon's proxy for the logins of instances with no container
//! (docs/architecture/credentials/host.md): one loopback port for all of
//! them, recorded in `state.toml` so that a restart or a handoff keeps it
//! and the shells still open keep working.
//!
//! Any user of the host can connect, so the port proves nothing: each
//! connection names its instance by the proxy password `exec` put in its
//! env, looked up in `state.toml` per connection. Proven, a `CONNECT` to a
//! host the instance's claims cover becomes a broker stream, as a bridge's
//! would; anything else is dialed as it would be without us. The one request
//! taken without a password is an LFS transfer's, whose path is a secret the
//! broker handed out.

use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::broker::serve::Service;
use crate::credentials::host_logins::Route;
use crate::credentials::instance::PORTS;
use crate::devsbd::bridge::{Broker, Caller};
use crate::devsbd::httpproxy::{
    ESTABLISHED, HEAD_TIMEOUT, Request, Upstreams, open_forward, open_tunnel, parse_request, read_head, relay,
};
use crate::devsbd::proto::ProxyHeader;
use crate::inbox::store::stamp_at;
use crate::state::State;

const REBIND_WAIT: Duration = Duration::from_secs(2);
const REBIND_POLL: Duration = Duration::from_millis(50);
const STOP_POLL_MS: libc::c_int = 100;
const MAX_UNPROVEN: usize = 64;
const MAX_ASKS: usize = 4;
const REFUSE_LINGER: Duration = Duration::from_secs(1);

pub type Spawn = Box<dyn Fn(Box<dyn FnOnce() + Send>) + Send + Sync>;

type Stamp = Option<(std::time::SystemTime, u64)>;

pub struct HostLogins {
    state: PathBuf,
    broker: Arc<Service>,
    spawn: Spawn,
    log: fn(&str),
    open: Mutex<Open>,
    held: Mutex<Option<(Stamp, usize)>>,
    unproven: AtomicUsize,
}

#[derive(Default)]
struct Open {
    closed: bool,
    listening: Option<Listening>,
}

struct Listening {
    port: u16,
    stop: Arc<AtomicBool>,
    accepting: std::thread::JoinHandle<()>,
}

impl HostLogins {
    pub fn new(state: PathBuf, broker: Arc<Service>, spawn: Spawn, log: fn(&str)) -> Arc<HostLogins> {
        let (open, held, unproven) = (Mutex::default(), Mutex::default(), AtomicUsize::new(0));
        Arc::new(HostLogins { state, broker, spawn, log, open, held, unproven })
    }

    pub fn resume(self: &Arc<Self>) {
        let wanted = State::load_at(&self.state).is_ok_and(|s| s.instances.values().any(|i| i.on_host() && secret(i).is_some()));
        if wanted && let Err(e) = self.listen() {
            (self.log)(&format!("host logins: {e:#}"));
        }
    }

    pub fn listen(self: &Arc<Self>) -> Result<u16> {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if open.closed {
            anyhow::bail!("this daemon is stopping");
        }
        if let Some(l) = &open.listening {
            return Ok(l.port);
        }
        let listener = self.bind()?;
        let port = listener.local_addr().context("the login listener has no address")?.port();
        listener.set_nonblocking(true).context("cannot poll the login listener")?;
        let stop = Arc::new(AtomicBool::new(false));
        let accepting = {
            let (this, stop) = (Arc::clone(self), Arc::clone(&stop));
            let accept = move || this.accept(&listener, port, &stop);
            std::thread::Builder::new().name("host-logins".into()).spawn(accept).context("cannot start a thread")?
        };
        (self.log)(&format!("host logins: listening on 127.0.0.1:{port}"));
        open.listening = Some(Listening { port, stop, accepting });
        Ok(port)
    }

    pub fn close(&self) {
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        open.closed = true;
        let Some(l) = open.listening.take() else { return };
        l.stop.store(true, Ordering::SeqCst);
        let _ = l.accepting.join();
        self.broker.drain();
    }

    pub fn wired(&self) -> usize {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let stamp = stamp_at(&self.state);
        if let Some((at, wired)) = *held
            && at == stamp
        {
            return wired;
        }
        let Ok(state) = State::load_at(&self.state) else { return held.map_or(0, |(_, wired)| wired) };
        let wired = state.instances.values().filter(|i| i.on_host() && !i.claims.is_empty()).count();
        *held = Some((stamp, wired));
        wired
    }

    fn bind(&self) -> Result<TcpListener> {
        if let Some(port) = State::load_at(&self.state)?.login_port {
            let until = Instant::now() + REBIND_WAIT;
            loop {
                match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                    Ok(listener) => return Ok(listener),
                    Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < until => std::thread::sleep(REBIND_POLL),
                    Err(e) => {
                        (self.log)(&format!(
                            "host logins: cannot listen on 127.0.0.1:{port} again ({e}): picking another port, which the shells open now don't know"
                        ));
                        break;
                    }
                }
            }
        }
        let listener = loop {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).context("cannot listen on 127.0.0.1")?;
            if !PORTS.contains(&listener.local_addr()?.port()) {
                break listener;
            }
        };
        let port = listener.local_addr()?.port();
        State::update_at(&self.state, |s| {
            s.login_port = Some(port);
            Ok(())
        })?;
        Ok(listener)
    }

    fn accept(self: &Arc<Self>, listener: &TcpListener, port: u16, stop: &AtomicBool) {
        loop {
            match listener.accept() {
                Ok((conn, _)) => {
                    let this = Arc::clone(self);
                    (self.spawn)(Box::new(move || this.serve(conn, port)));
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    let mut ready = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    unsafe { libc::poll(&mut ready, 1, STOP_POLL_MS) };
                }
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        return;
                    }
                    (self.log)(&format!("host logins: accept failed: {e}"));
                    std::thread::sleep(REBIND_POLL);
                }
            }
        }
    }

    fn serve(&self, conn: TcpStream, port: u16) {
        let _ = conn.set_nonblocking(false);
        let _ = conn.set_nodelay(true);
        let proven = match self.unproven.fetch_add(1, Ordering::SeqCst) < MAX_UNPROVEN {
            true => self.prove(conn, port),
            false => None,
        };
        self.unproven.fetch_sub(1, Ordering::SeqCst);
        match proven {
            Some(Proven::Lfs { conn, caller, head }) => self.broker_stream(conn, caller, ProxyHeader::Lfs { listener: port }, &head),
            Some(Proven::Seat { conn, seat, request }) => self.route(conn, seat, request),
            None => {}
        }
    }

    fn prove(&self, mut conn: TcpStream, port: u16) -> Option<Proven> {
        let _ = conn.set_read_timeout(Some(HEAD_TIMEOUT));
        for _ in 0..MAX_ASKS {
            let head = match read_head(&mut conn) {
                Ok(head) => head,
                Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                    refuse(conn, "400 Bad Request", "", &format!("{e}\n"));
                    return None;
                }
                Err(_) => return None,
            };
            if let Some(handle) = lfs_handle(&head) {
                let Some(caller) = self.broker.lfs_caller(handle) else {
                    refuse(conn, "403 Forbidden", "", "devsandbox: not a proxy request, nor a known LFS transfer\n");
                    return None;
                };
                let _ = conn.set_read_timeout(None);
                return Some(Proven::Lfs { conn, caller, head });
            }
            let request = match parse_request(&head) {
                Ok(request) => request,
                Err(why) => {
                    refuse(conn, "400 Bad Request", "", &format!("{why}\n"));
                    return None;
                }
            };
            let state = State::load_at(&self.state).unwrap_or_else(|e| {
                (self.log)(&format!("host logins: {e:#}"));
                State::default()
            });
            if let Some(seat) = credentials(&head).and_then(|given| seat(&state, given, port)) {
                let _ = conn.set_read_timeout(None);
                return Some(Proven::Seat { conn, seat, request });
            }
            if !matches!(request, Request::Connect { .. }) || !keeps_alive(&head) {
                refuse(conn, ASK_STATUS, ASK_HEADER, "");
                return None;
            }
            let ask = format!("HTTP/1.1 {ASK_STATUS}\r\n{ASK_HEADER}Content-Length: 0\r\n\r\n");
            conn.write_all(ask.as_bytes()).ok()?;
        }
        None
    }

    fn route(&self, mut conn: TcpStream, seat: Seat, request: Request) {
        match request {
            Request::Connect { host, port: 443 } if seat.hosts.contains(&host) => {
                if conn.write_all(ESTABLISHED).is_ok() {
                    self.broker_stream(conn, seat.caller, ProxyHeader::Intercept { host, port: 443 }, &[]);
                }
            }
            Request::Connect { host, port } => match open_tunnel(&seat.upstreams, &host, port) {
                Ok(upstream) => {
                    if conn.write_all(ESTABLISHED).is_ok() {
                        relay(conn, upstream);
                    }
                }
                Err(why) => refuse(conn, "502 Bad Gateway", "", &format!("{why}\n")),
            },
            Request::Forward(fwd) => match open_forward(&seat.upstreams, &fwd) {
                Ok((mut upstream, head)) => {
                    if upstream.write_all(&head).is_ok() {
                        relay(conn, upstream);
                    }
                }
                Err(why) => refuse(conn, "502 Bad Gateway", "", &format!("{why}\n")),
            },
        }
    }

    fn broker_stream(&self, conn: TcpStream, caller: Caller, header: ProxyHeader, first: &[u8]) {
        let Ok((mut ours, theirs)) = UnixStream::pair() else { return };
        let broker = Arc::clone(&self.broker);
        let serve = move || broker.serve(&caller, header, theirs);
        if std::thread::Builder::new().name("host-login-broker".into()).spawn(serve).is_ok() && ours.write_all(first).is_ok() {
            relay(conn, ours);
        }
    }
}

enum Proven {
    Seat { conn: TcpStream, seat: Seat, request: Request },
    Lfs { conn: TcpStream, caller: Caller, head: Vec<u8> },
}

struct Seat {
    caller: Caller,
    hosts: Vec<String>,
    upstreams: Upstreams,
}

fn secret(inst: &crate::state::Instance) -> Option<&str> {
    inst.intercept.as_ref()?.secret.as_deref()
}

fn seat(state: &State, given: &str, port: u16) -> Option<Seat> {
    state.instances.iter().filter(|(_, i)| i.on_host()).find_map(|(key, inst)| {
        let (secret, intercept) = (secret(inst)?, inst.intercept.as_ref().filter(|i| i.port == port)?);
        let proves = |r: &Route| constant_time_eq(given.as_bytes(), r.authorization(&inst.instance_id, secret).as_bytes());
        let hosts = match Route::ALL.into_iter().find(proves)? {
            Route::Tools => intercept.hosts.clone(),
            Route::Git => intercept.git.iter().flat_map(|g| g.hosts.clone()).collect(),
        };
        let caller = Caller { instance: key.clone(), instance_id: inst.instance_id.clone() };
        Some(Seat { caller, hosts, upstreams: Upstreams::from_env("your", &intercept.proxy_env) })
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn credentials(head: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(head).ok()?;
    let mut given = text.split("\r\n").skip(1).filter_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("proxy-authorization").then(|| value.trim())
    });
    let (one, None) = (given.next()?, given.next()) else { return None };
    let (scheme, encoded) = one.split_once(' ')?;
    scheme.eq_ignore_ascii_case("basic").then(|| encoded.trim())
}

fn keeps_alive(head: &[u8]) -> bool {
    head.split(|&b| b == b'\r').next().is_some_and(|line| line.ends_with(b" HTTP/1.1"))
}

fn lfs_handle(head: &[u8]) -> Option<&str> {
    let line = std::str::from_utf8(head.split(|&b| b == b'\r').next()?).ok()?;
    line.split(' ').nth(1)?.strip_prefix('/')
}

const ASK_STATUS: &str = "407 Proxy Authentication Required";
const ASK_HEADER: &str = "Proxy-Authenticate: Basic realm=\"devsandbox\"\r\n";

fn refuse(mut conn: TcpStream, status: &str, header: &str, body: &str) {
    let answer = format!(
        "HTTP/1.1 {status}\r\n{header}Content-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if conn.write_all(answer.as_bytes()).is_err() {
        return;
    }
    let _ = conn.shutdown(std::net::Shutdown::Write);
    let _ = conn.set_read_timeout(Some(REFUSE_LINGER));
    let _ = io::copy(&mut io::Read::take(&conn, 64 * 1024), &mut io::sink());
}
