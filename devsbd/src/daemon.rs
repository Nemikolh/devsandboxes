//! `devsbd daemon`: owns the in-container listeners. ssh clients connect to
//! the agent socket; each connection becomes a stream routed to the most
//! recent live bridge (`devsbd bridge`, attached over the control socket),
//! which relays it to the host.
//!
//! It also drains the notification outbox (`outbox.rs`): a flusher thread
//! sends each queued record to the newest bridge whose host serves `NOTIFY`,
//! woken by `devsbd notify`'s poke on the API socket, by bridges attaching or
//! their host caps arriving, and by a periodic retry.
//!
//! And it relays control requests (`devsbd ensure|ls|stop|rm|…`, `ctl.rs`)
//! arriving on the API socket to the newest bridge whose host serves
//! `CONTROL`, each on its own client thread, answering `NoHost` itself when
//! there's none. `events-follow` (`devsbd events --follow`) is relayed as a
//! stream instead of one reply: bytes pass through as they arrive, for as
//! long as the host keeps the stream open (`control_follow`).
//!
//! At start it sets up the broker file's phantom files and loopback
//! listeners (`broker.rs`), whose connections are routed like agent clients
//! to the newest bridge whose host serves `HTTP_PROXY`. An agent or broker
//! client finding no capable bridge while one whose host served its channel
//! no longer does (a draining host's `Caps(0)`) waits up to `GAP_HOLD` for
//! the successor's bridge, not `HOLD`.
//!
//! One active daemon per container, per build and broker file: the pidfile
//! records the owner's build hash and a digest of the broker file it read
//! (under the lock, so a newcomer compares against what the owner set up), and
//! a daemon of a different build (the host rewrote the binary, e.g. `start` on
//! a running container after a CLI upgrade) or of the same build finding the
//! broker file changed since (the boot hook's daemon started before the host's
//! `start` wrote it) takes over: it asks the running one for its listening sockets
//! (`Frame::Handoff`, `handoff.rs`) and adopts them, or, from a daemon that
//! doesn't answer or sockets it can't use, makes it `Quit` and binds afresh
//! (`docs/architecture/helper/decisions.md`, *One helper daemon per
//! container* and *Daemon routes by the host's caps*). The old daemon, once
//! the newcomer confirms, stops accepting, releases the pidfile lock and
//! turns lame duck: it ends every bridge but those of a drained host
//! (`Caps(0)`) still carrying streams, and exits when the last one ends or
//! `LAME_DUCK_MAX` passes. It flushes no outbox meanwhile, since the
//! successor does.
//!
//! The pidfile lock is held for the active daemon's lifetime (the kernel
//! drops it with the process, so a stale pidfile never blocks); a holder with
//! no hash yet is mid-startup and is waited for up to `TAKEOVER` (it may be
//! setting up a broker file older than ours), then judged like any owner; one
//! still silent is left alone. A refused requester never takes the lock a
//! lame duck frees (the newcomer it lost to does): it waits for the pidfile
//! to name the new owner, then steps aside if that one is of its build and
//! read the current broker file, or asks the new owner.
//! The agent socket path is the one the bind-mount design uses, so
//! `SSH_AUTH_SOCK` is identical in both modes; it fails to bind when the
//! host agent is mounted there, and the control socket still serves with no
//! agent streams. The API socket (mode 0666, like
//! the agent socket) takes a first byte selecting `API_POKE` ("the outbox has
//! new records": wakes the flusher, no reply) or `API_CONTROL` (the encoded
//! `control::Request`, then the client shuts its write side, and the daemon
//! answers one `control::Response`). Each API client has a thread so a silent
//! one can't stall the others, and a control request can take its time
//! without holding up pokes or the flusher. A request held open by the host
//! (`events-follow`, `access-wait`) is relayed as a stream with no reply
//! timeout or size cap: the host's pings keep it alive and
//! `control::FOLLOW_SILENCE` without a byte ends it. A request that doesn't
//! decode takes the one-reply path and the host answers its `Usage`. A
//! control request with no capable bridge is `NoHost` at once, with no hold
//! (the script retries); a host that doesn't reply within the timeout, or a
//! bridge that dies (the mux closes every stream, so the reply ends short),
//! is `Failed`. `CONTROL_REPLY_TIMEOUT` is generous because an `ensure` may
//! build an image and create a worktree before it answers.
//!
//! Stream ids the daemon allocates start at 1: 0 is reserved for control
//! frames and the high bit for host-allocated ids, so they wrap within
//! 1..2^31 (see the host's `Open` policy in `mux.rs`), shared by agent,
//! broker and notify streams. The flusher sends queued records oldest first,
//! each on its own `Open(NOTIFY)` stream to the newest notify-capable bridge
//! (chosen per record, as the last one's may be gone), deleting a file only
//! once its host replied `ok`. It stops at the first failure so order is kept
//! for the next trigger or retry; a file with bad content is moved aside so it
//! can't block the queue; a file gone since `pending` listed it is routine
//! (`devsbd thread put` coalesces its key's files), as is one gone before its
//! delete; one delivered but undeletable stops the flush rather than being
//! resent forever. The request goes out with `Mux::send`, not through the
//! socket pair that carries the reply: a legacy stream turns local EOF into
//! `Close`, which would drop the reply, while a peer `Eof` half-closes it
//! (`mux.rs` module doc). The outbox dir is normally made by the installer;
//! the daemon runs as root and repairs a missing one, best-effort.
//!
//! A forwarded dial resolves the name and tries each address, then the other
//! loopback family when all were loopback (dev servers told `localhost` often
//! bind only `::1`, as Node 17+ resolves it IPv6-first, while forwards dial
//! `127.0.0.1`, or the reverse; a service alias gets no fallback). Its error
//! is a short reason naming the requested address, not the fallback. A
//! forwarded dial that hangs shouldn't tie up its thread forever, hence
//! `DIAL_TIMEOUT` per address.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::control::{self, Response, Status};
use crate::handoff::{self, Adopted, Outcome, Role, Sockets};
use crate::mux::{self, Conn, Mux};
use crate::notify;
use crate::outbox;
use crate::proto::{self, caps, channel, Frame};

pub const DIR: &str = "/run/devsandbox";
pub const CTL: &str = "/run/devsandbox/devsbd.ctl";
const PIDFILE: &str = "/run/devsandbox/devsbd.pid";
const AGENT_SOCK: &str = "/run/devsandbox/ssh-agent.sock";
pub const API_SOCK: &str = "/run/devsandbox/api.sock";
pub const API_POKE: u8 = b'n';
pub const API_CONTROL: u8 = b'c';

const NO_HOST: &str = "no host connected; run any devsandbox command (or devsandbox serve install)";

const FOLLOW_QUEUE: usize = 64;

const API_READ_TIMEOUT: Duration = Duration::from_secs(1);

const CONTROL_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

const CONTROL_REPLY_TIMEOUT: Duration = Duration::from_secs(30 * 60);

const FLUSH_RETRY: Duration = Duration::from_secs(30);

const NOTIFY_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

const HOLD: Duration = Duration::from_secs(1);

const GAP_HOLD: Duration = Duration::from_secs(5);

const TAKEOVER: Duration = Duration::from_secs(3);

const HANDOFF_WAIT: Duration = Duration::from_secs(1);

const LAME_DUCK_MAX: Duration = Duration::from_secs(10 * 60);

const LAME_DUCK_TICK: Duration = Duration::from_millis(100);

const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

fn known_host_caps(bridge_caps: u32, host_caps: Option<u32>) -> Option<u32> {
    match host_caps {
        Some(c) => Some(c),
        None if bridge_caps == 0 => Some(caps::SSH_AGENT),
        None => None,
    }
}

fn capable(cap: u32, bridge_caps: u32, host_caps: Option<u32>) -> bool {
    known_host_caps(bridge_caps, host_caps).is_some_and(|c| c & cap != 0)
}

fn route_index(cap: u32, bridges: &[(u32, Option<u32>)]) -> Option<usize> {
    bridges.iter().rposition(|&(b, h)| capable(cap, b, h))
}

fn in_gap(cap: u32, bridges: &[(u32, Option<u32>)], served: &[u32]) -> bool {
    bridges.iter().zip(served).any(|(&(b, h), &s)| s & cap != 0 && !capable(cap, b, h))
}

fn kept_by_lame_duck(host_caps: Option<u32>, open_streams: usize) -> bool {
    host_caps == Some(0) && open_streams > 0
}

#[derive(Default)]
struct Trigger {
    fired: Mutex<bool>,
    cv: Condvar,
}

impl Trigger {
    fn fire(&self) {
        *self.fired.lock().unwrap() = true;
        self.cv.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let fired = self.fired.lock().unwrap();
        let (mut fired, _) = self.cv.wait_timeout_while(fired, timeout, |f| !*f).unwrap();
        std::mem::replace(&mut *fired, false)
    }
}

struct Attached {
    mux: Arc<Mux>,
    hello_caps: u32,
    served: Arc<AtomicU32>,
    conn: Option<UnixStream>,
}

#[derive(Default)]
struct Bridges {
    list: Mutex<Vec<Attached>>,
    arrived: Condvar,
    flush: Trigger,
}

impl Bridges {
    fn route(&self, cap: u32, hold: Duration) -> Option<Arc<Mux>> {
        self.route_held(cap, hold, hold)
    }

    fn route_held(&self, cap: u32, hold: Duration, gap: Duration) -> Option<Arc<Mux>> {
        let start = Instant::now();
        let mut list = self.list.lock().unwrap();
        loop {
            let caps = caps_of(&list);
            if let Some(i) = route_index(cap, &caps) {
                return Some(Arc::clone(&list[i].mux));
            }
            let served: Vec<u32> = list.iter().map(|a| a.served.load(Ordering::Relaxed)).collect();
            let until = if in_gap(cap, &caps, &served) { gap.max(hold) } else { hold };
            let left = until.saturating_sub(start.elapsed());
            if left.is_zero() {
                return None;
            }
            list = self.arrived.wait_timeout(list, left).unwrap().0;
        }
    }

    #[cfg(test)]
    fn attach(this: &Arc<Bridges>, mux: &Arc<Mux>, hello_caps: u32) {
        Bridges::attach_conn(this, mux, hello_caps, None);
    }

    fn attach_conn(this: &Arc<Bridges>, mux: &Arc<Mux>, hello_caps: u32, conn: Option<UnixStream>) {
        let b = Arc::clone(this);
        let served = Arc::new(AtomicU32::new(0));
        let seen = Arc::clone(&served);
        mux.on_caps(move |c| {
            seen.fetch_or(c, Ordering::Relaxed);
            b.wake();
        });
        this.list.lock().unwrap().push(Attached { mux: Arc::clone(mux), hello_caps, served, conn });
        this.arrived.notify_all();
        this.flush.fire();
    }

    fn wake(&self) {
        drop(self.list.lock().unwrap());
        self.arrived.notify_all();
        self.flush.fire();
    }

    fn shed(&self) -> usize {
        let list = self.list.lock().unwrap();
        for a in list.iter().filter(|a| !kept_by_lame_duck(a.mux.peer_caps(), a.mux.open_streams())) {
            if let Some(conn) = &a.conn {
                let _ = conn.shutdown(std::net::Shutdown::Both);
            }
        }
        list.len()
    }
}

fn set_umask(mask: u16) {
    #[cfg(target_os = "linux")]
    type ModeT = u32;
    #[cfg(not(target_os = "linux"))]
    type ModeT = u16;
    unsafe extern "C" {
        fn umask(mask: ModeT) -> ModeT;
    }
    unsafe { umask(mask.into()) };
}

fn caps_of(list: &[Attached]) -> Vec<(u32, Option<u32>)> {
    list.iter().map(|a| (a.hello_caps, a.mux.peer_caps())).collect()
}

struct Paths<'a> {
    pidfile: &'a Path,
    broker: &'a Path,
    sockets: Sockets<'a>,
}

fn paths() -> Paths<'static> {
    Paths {
        pidfile: Path::new(PIDFILE),
        broker: Path::new(crate::brokerfile::PATH),
        sockets: Sockets { ctl: Path::new(CTL), api: Path::new(API_SOCK), agent: Path::new(AGENT_SOCK) },
    }
}

type PidLock = Arc<Mutex<Option<File>>>;

pub fn run(hash: &str) -> io::Result<()> {
    set_umask(0o022);
    fs::create_dir_all(DIR)?;
    let Some((lock, mut adopted, broker)) = take_over(&paths(), hash, HANDOFF_WAIT)? else {
        return Ok(());
    };
    let ctl = adopt_or_listen(adopted.ctl.take(), CTL, 0o600)?;
    handoff::hold(Role::Ctl, &ctl);
    let agent = match adopt_or_listen(adopted.agent.take(), AGENT_SOCK, 0o666) {
        Ok(l) => {
            handoff::hold(Role::Agent, &l);
            Some(l)
        }
        Err(e) => {
            eprintln!("devsbd: agent socket {AGENT_SOCK}: {e}");
            None
        }
    };

    let api = match adopt_or_listen(adopted.api.take(), API_SOCK, 0o666) {
        Ok(l) => {
            handoff::hold(Role::Api, &l);
            Some(l)
        }
        Err(e) => {
            eprintln!("devsbd: api socket {API_SOCK}: {e}");
            None
        }
    };
    let _ = outbox::ensure_dir(Path::new(notify::OUTBOX));

    let bridges = Arc::new(Bridges::default());
    let ids = Arc::new(AtomicU32::new(1));
    let b = Arc::clone(&bridges);
    let hash = hash.to_string();
    let lock: PidLock = Arc::new(Mutex::new(Some(lock)));
    std::thread::spawn(move || accept_bridges(ctl, b, &hash, &lock));
    let (b, i) = (Arc::clone(&bridges), Arc::clone(&ids));
    std::thread::spawn(move || flush_loop(Path::new(notify::OUTBOX), &b, &i));
    let b = Arc::clone(&bridges);
    let route: crate::broker::Route = Arc::new(move || b.route_held(caps::HTTP_PROXY, HOLD, GAP_HOLD));
    crate::broker::start(broker, route, Arc::clone(&ids), &mut adopted.tcp);
    drop(adopted);
    if let Some(api) = api {
        let (b, i) = (Arc::clone(&bridges), Arc::clone(&ids));
        std::thread::spawn(move || accept_api_clients(api, b, i));
    }
    if let Some(agent) = agent {
        std::thread::spawn(move || accept_agent_clients(agent, bridges, ids));
    }
    loop {
        std::thread::park();
    }
}

fn adopt_or_listen(adopted: Option<UnixListener>, path: &str, mode: u32) -> io::Result<UnixListener> {
    match adopted {
        Some(l) => Ok(l),
        None => listen(path, mode),
    }
}

type Broker = Result<Option<String>, String>;

fn read_broker(path: &Path) -> Broker {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn broker_digest(broker: &Broker) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    match broker {
        Ok(Some(text)) => {
            let mut h = DefaultHasher::new();
            text.hash(&mut h);
            format!("{:016x}", h.finish())
        }
        Ok(None) | Err(_) => "-".into(),
    }
}

fn take_over(paths: &Paths, hash: &str, wait: Duration) -> io::Result<Option<(File, Adopted, Broker)>> {
    let mut f = OpenOptions::new().create(true).truncate(false).write(true).open(paths.pidfile)?;
    let mut adopted = Adopted::default();
    let mut refusals = 0;
    while !try_lock(&f)? {
        let owner = fs::read_to_string(paths.pidfile).unwrap_or_default();
        let mut fields = owner.split_whitespace().skip(1);
        match (fields.next(), fields.next()) {
            (None, _) => match wait_for_new_owner(paths.pidfile, &owner, TAKEOVER) {
                Ok(()) => continue,
                Err(_) => return Ok(None),
            },
            (Some(h), Some(digest)) if h == hash && digest == broker_digest(&read_broker(paths.broker)) => {
                return Ok(None);
            }
            _ => {}
        }
        match ask(paths, wait, &owner) {
            Asked::Refused if refusals < MAX_REFUSALS => {
                refusals += 1;
                wait_for_new_owner(paths.pidfile, &owner, TAKEOVER)?;
                continue;
            }
            Asked::Refused => return Err(io::Error::other(format!("daemon ({}) refused the handoff", owner.trim()))),
            Asked::Adopted(got) => adopted = got,
            Asked::Quit => {}
        }
        if !lock_within(&f, TAKEOVER)? {
            return Err(io::Error::other(format!("outdated daemon ({}) did not exit", owner.trim())));
        }
        break;
    }
    let broker = read_broker(paths.broker);
    f.set_len(0)?;
    writeln!(f, "{} {hash} {}", std::process::id(), broker_digest(&broker))?;
    Ok(Some((f, adopted, broker)))
}

const MAX_REFUSALS: usize = 2;

enum Asked {
    Adopted(Adopted),
    Quit,
    Refused,
}

fn ask(paths: &Paths, wait: Duration, owner: &str) -> Asked {
    let Ok(mut ctl) = UnixStream::connect(paths.sockets.ctl) else { return Asked::Quit };
    let confirmed = handoff::request(&mut ctl, &paths.sockets, wait).and_then(|got| {
        proto::write_frame(&mut ctl, &Frame::Handoff(String::new())).map(|()| got).map_err(|e| format!("confirming: {e}"))
    });
    match confirmed {
        Ok(got) => Asked::Adopted(got),
        Err(why) if why == handoff::REFUSED_WHY => Asked::Refused,
        Err(why) => {
            eprintln!("devsbd: handoff from the daemon ({}): {why}; asking it to quit", owner.trim());
            let _ = proto::write_frame(&mut ctl, &Frame::Quit);
            if handoff::refused_after_quit(&mut ctl, TAKEOVER) { Asked::Refused } else { Asked::Quit }
        }
    }
}

fn wait_for_new_owner(pidfile: &Path, old: &str, bound: Duration) -> io::Result<()> {
    let start = Instant::now();
    loop {
        let now = fs::read_to_string(pidfile).unwrap_or_default();
        if now != old && now.split_whitespace().nth(1).is_some() {
            return Ok(());
        }
        if start.elapsed() >= bound {
            return Err(io::Error::other(format!("no new daemon replaced ({}) after its refusal", old.trim())));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn lock_within(f: &File, bound: Duration) -> io::Result<bool> {
    let held = f.try_clone()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(held.lock());
    });
    match rx.recv_timeout(bound) {
        Ok(locked) => locked.map(|()| true),
        Err(_) => Ok(false),
    }
}

fn hand_off(mut conn: UnixStream, bridges: &Bridges, lock: &PidLock) {
    match handoff::global().serve_request(&mut conn, TAKEOVER) {
        Outcome::Quit => std::process::exit(0),
        Outcome::Lame => {}
        Outcome::ServeOn | Outcome::Refused => return,
    }
    drop(lock.lock().unwrap().take());
    let start = Instant::now();
    while start.elapsed() < LAME_DUCK_MAX {
        std::thread::sleep(LAME_DUCK_TICK);
        if bridges.shed() == 0 {
            break;
        }
    }
    std::process::exit(0)
}

fn try_lock(f: &File) -> io::Result<bool> {
    match f.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

fn listen(path: &str, mode: u32) -> io::Result<UnixListener> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let l = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(l)
}

fn accept_bridges(ctl: UnixListener, bridges: Arc<Bridges>, hash: &str, lock: &PidLock) {
    for conn in handoff::incoming(&ctl) {
        let (bridges, lock) = (Arc::clone(&bridges), Arc::clone(lock));
        let hash = hash.to_string();
        std::thread::spawn(move || serve_bridge(conn, bridges, &hash, &lock));
    }
}

pub(crate) const DAEMON_CAPS: u32 =
    caps::TCP_FORWARD | caps::PORT_INFO | caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND;

fn serve_bridge(mut conn: UnixStream, bridges: Arc<Bridges>, hash: &str, lock: &PidLock) {
    let hello_caps = match proto::read_frame(&mut conn) {
        Ok(Some(Frame::Quit)) if handoff::peer_allowed(&conn) => std::process::exit(0),
        Ok(Some(Frame::Handoff(_))) => return hand_off(conn, &bridges, lock),
        Ok(Some(Frame::Hello { version, caps: bridge_caps, .. })) => {
            let ours = Frame::Hello { version: proto::VERSION, hash: hash.to_string(), caps: DAEMON_CAPS };
            if proto::write_frame(&mut conn, &ours).is_err() || version != proto::VERSION {
                return;
            }
            bridge_caps
        }
        _ => return,
    };
    let Ok(out) = conn.try_clone() else { return };
    let mux = Mux::new(out);
    mux.on_port_query(Arc::new(crate::listeners::lookup));
    let weak = Arc::downgrade(&mux);
    mux.on_host_open(Arc::new(move |stream, channel| match channel {
        channel::ENDPOINT => {
            let mux = weak.clone();
            crate::endpoint_server::accept(move |reason| {
                if let Some(mux) = mux.upgrade() {
                    mux.set_eof_reason(stream, reason);
                }
            })
        }
        _ => crate::rpc_server::accept(channel),
    }));
    Bridges::attach_conn(&bridges, &mux, hello_caps, conn.try_clone().ok());
    if let Ok(dead) = conn.try_clone() {
        mux.keepalive(mux::KEEPALIVE_INTERVAL, mux::KEEPALIVE_TIMEOUT, move || {
            let _ = dead.shutdown(std::net::Shutdown::Both);
        });
    }
    mux.serve_with(conn, |_, _| Err(""), |_, host, port, reply| {
        std::thread::spawn(move || reply.finish(dial(&host, port)));
    });
    bridges.list.lock().unwrap().retain(|a| !Arc::ptr_eq(&a.mux, &mux));
}

fn dial(host: &str, port: u16) -> Result<Conn, String> {
    let addrs = match (host, port).to_socket_addrs() {
        Ok(a) => a.collect::<Vec<_>>(),
        Err(_) => return Err(format!("cannot resolve {host}")),
    };
    if addrs.is_empty() {
        return Err(format!("cannot resolve {host}"));
    }
    let fallback = loopback_fallback(&addrs);
    let mut last = String::new();
    for (i, addr) in addrs.iter().chain(&fallback).enumerate() {
        match TcpStream::connect_timeout(addr, DIAL_TIMEOUT) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream.into());
            }
            Err(e) if i < addrs.len() => last = dial_error(&addr.to_string(), &e),
            Err(_) => {}
        }
    }
    Err(last)
}

fn loopback_fallback(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    if addrs.is_empty() || !addrs.iter().all(|a| a.ip().is_loopback()) {
        return Vec::new();
    }
    let port = addrs[0].port();
    let mut out = Vec::new();
    if !addrs.iter().any(SocketAddr::is_ipv4) {
        out.push(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
    }
    if !addrs.iter().any(SocketAddr::is_ipv6) {
        out.push(SocketAddr::from((Ipv6Addr::LOCALHOST, port)));
    }
    out
}

fn dial_error(addr: &str, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::TimedOut => format!("timed out ({addr})"),
        io::ErrorKind::ConnectionRefused => format!("connection refused ({addr})"),
        _ => format!("{e} ({addr})"),
    }
}

fn accept_agent_clients(agent: UnixListener, bridges: Arc<Bridges>, next: Arc<AtomicU32>) {
    for conn in handoff::incoming(&agent) {
        let bridges = Arc::clone(&bridges);
        let next = Arc::clone(&next);
        std::thread::spawn(move || {
            let Some(mux) = bridges.route_held(caps::SSH_AGENT, HOLD, GAP_HOLD) else { return };
            let stream = next_stream_id(&next);
            let _ = mux.attach(stream, conn, Some(channel::SSH_AGENT));
        });
    }
}

fn accept_api_clients(api: UnixListener, bridges: Arc<Bridges>, ids: Arc<AtomicU32>) {
    for mut conn in handoff::incoming(&api) {
        let bridges = Arc::clone(&bridges);
        let ids = Arc::clone(&ids);
        std::thread::spawn(move || {
            let _ = conn.set_read_timeout(Some(API_READ_TIMEOUT));
            let mut verb = [0u8; 1];
            if conn.read_exact(&mut verb).is_err() {
                return;
            }
            match verb[0] {
                API_POKE => bridges.flush.fire(),
                API_CONTROL => serve_control_client(conn, &bridges, &ids),
                _ => {}
            }
        });
    }
}

fn serve_control_client(mut conn: UnixStream, bridges: &Bridges, ids: &AtomicU32) {
    let _ = conn.set_read_timeout(Some(CONTROL_REQUEST_TIMEOUT));
    let mut request = Vec::new();
    let reply = match (&conn).take(control::MAX_REQUEST as u64 + 1).read_to_end(&mut request) {
        Err(e) => encoded(Status::Usage, format!("reading request: {e}")),
        Ok(_) if request.len() > control::MAX_REQUEST => {
            encoded(Status::Usage, format!("request longer than {} bytes", control::MAX_REQUEST))
        }
        Ok(_) if is_held(&request) => return control_follow(bridges, ids, &request, conn),
        Ok(_) => control_exchange(bridges, ids, &request, CONTROL_REPLY_TIMEOUT),
    };
    let _ = conn.write_all(&reply);
}

fn is_held(request: &[u8]) -> bool {
    std::str::from_utf8(request)
        .ok()
        .and_then(|t| control::decode_request(t).ok())
        .is_some_and(|r| matches!(r.op, control::Op::Subscribe | control::Op::AccessWait))
}

fn control_follow(bridges: &Bridges, ids: &AtomicU32, request: &[u8], conn: UnixStream) {
    let Some(mux) = bridges.route(caps::CONTROL, Duration::ZERO) else {
        let _ = (&conn).write_all(&encoded(Status::NoHost, NO_HOST));
        return;
    };
    let stream = next_stream_id(ids);
    let Ok((ours, theirs)) = UnixStream::pair() else { return };
    let sent = mux.attach(stream, theirs, Some(channel::CONTROL)).and_then(|()| {
        mux.send(&Frame::Data { stream, bytes: request.to_vec() })?;
        mux.send(&Frame::Eof { stream, reason: String::new() })
    });
    if sent.is_err() {
        return;
    }
    let _ = ours.set_read_timeout(Some(control::FOLLOW_SILENCE));
    let _ = conn.set_write_timeout(Some(control::FOLLOW_SILENCE));
    relay(ours, conn);
}

fn relay(mut from: UnixStream, mut to: UnixStream) {
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(FOLLOW_QUEUE);
    let wake = from.try_clone().ok();
    let writer = std::thread::spawn(move || {
        for chunk in rx {
            if to.write_all(&chunk).is_err() {
                break;
            }
        }
        if let Some(from) = wake {
            let _ = from.shutdown(std::net::Shutdown::Both);
        }
    });
    let mut buf = [0u8; 4096];
    loop {
        match from.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.try_send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = from.shutdown(std::net::Shutdown::Both);
    drop(tx);
    let _ = writer.join();
}

fn encoded(status: Status, body: impl Into<String>) -> Vec<u8> {
    control::encode_response(&Response::new(status, body)).into_bytes()
}

fn control_exchange(bridges: &Bridges, ids: &AtomicU32, request: &[u8], timeout: Duration) -> Vec<u8> {
    let Some(mux) = bridges.route(caps::CONTROL, Duration::ZERO) else {
        return encoded(Status::NoHost, NO_HOST);
    };
    let disconnected = || encoded(Status::Failed, "host disconnected");
    let stream = next_stream_id(ids);
    let Ok((mut ours, theirs)) = UnixStream::pair() else { return disconnected() };
    let sent = mux.attach(stream, theirs, Some(channel::CONTROL)).and_then(|()| {
        mux.send(&Frame::Data { stream, bytes: request.to_vec() })?;
        mux.send(&Frame::Eof { stream, reason: String::new() })
    });
    if sent.is_err() {
        return disconnected();
    }
    let deadline = Instant::now() + timeout;
    let mut reply = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || ours.set_read_timeout(Some(left)).is_err() {
            return encoded(Status::Failed, "timed out");
        }
        match ours.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => reply.extend_from_slice(&buf[..n]),
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return encoded(Status::Failed, "timed out");
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return disconnected(),
        }
        if reply.len() > control::MAX_RESPONSE {
            return encoded(Status::Failed, "host response too large");
        }
    }
    let complete = std::str::from_utf8(&reply).is_ok_and(|t| control::decode_response(t).is_ok());
    if complete { reply } else { disconnected() }
}

fn flush_loop(dir: &Path, bridges: &Bridges, ids: &AtomicU32) {
    while !handoff::stopped() {
        flush(dir, bridges, ids, NOTIFY_REPLY_TIMEOUT);
        bridges.flush.wait(FLUSH_RETRY);
    }
}

fn flush(dir: &Path, bridges: &Bridges, ids: &AtomicU32, timeout: Duration) -> usize {
    let Ok(queue) = outbox::pending(dir) else { return 0 };
    let mut sent = 0;
    for path in queue {
        if handoff::stopped() {
            break;
        }
        let Some(mux) = bridges.route(caps::NOTIFY, Duration::ZERO) else { break };
        let record = match outbox::load(&path) {
            Ok(Ok(record)) => record,
            Ok(Err(_)) => {
                let _ = outbox::move_aside(&path);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(_) => break,
        };
        if send_record(&mux, next_stream_id(ids), &record, timeout).is_err() {
            break;
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
        sent += 1;
    }
    sent
}

fn send_record(mux: &Arc<Mux>, stream: u32, record: &[u8], timeout: Duration) -> io::Result<()> {
    let (mut ours, theirs) = UnixStream::pair()?;
    mux.attach(stream, theirs, Some(channel::NOTIFY))?;
    mux.send(&Frame::Data { stream, bytes: record.to_vec() })?;
    mux.send(&Frame::Eof { stream, reason: String::new() })?;
    let deadline = Instant::now() + timeout;
    let mut reply = Vec::new();
    let mut buf = [0u8; 16];
    while reply.len() < notify::REPLY_OK.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        ours.set_read_timeout(Some(left))?;
        match ours.read(&mut buf) {
            Ok(0) => return Err(io::Error::other("notify stream closed without a reply")),
            Ok(n) => reply.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if reply.starts_with(notify::REPLY_OK) {
        Ok(())
    } else {
        Err(io::Error::other("unexpected notify reply"))
    }
}

pub(crate) fn next_stream_id(next: &AtomicU32) -> u32 {
    let mut cur = next.load(Ordering::Relaxed);
    loop {
        let step = if cur >= (1 << 31) - 1 { 1 } else { cur + 1 };
        match next.compare_exchange_weak(cur, step, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return cur,
            Err(actual) => cur = actual,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn daemon_advertises_forwarding_port_info_rpc_and_endpoints() {
        assert_eq!(DAEMON_CAPS, caps::TCP_FORWARD | caps::PORT_INFO | caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND);
    }

    #[test]
    fn stream_ids_stay_in_lower_half_and_wrap() {
        let next = AtomicU32::new(1);
        assert_eq!(next_stream_id(&next), 1);
        assert_eq!(next_stream_id(&next), 2);
        let top = AtomicU32::new((1 << 31) - 1);
        assert_eq!(next_stream_id(&top), (1 << 31) - 1);
        assert_eq!(next_stream_id(&top), 1);
        assert_eq!(top.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_pre_forwarding_bridge_without_caps_is_agent_capable_as_its_host_never_sends_any() {
        assert!(capable(caps::SSH_AGENT, 0, None));
    }

    #[test]
    fn a_current_bridge_whose_caps_are_in_flight_is_not_capable_so_a_port_bridge_cannot_steal_agent_streams() {
        assert!(!capable(caps::SSH_AGENT, caps::TCP_FORWARD, None));
    }

    #[test]
    fn once_caps_arrive_a_bridge_is_agent_capable_iff_the_host_has_ssh_agent_whatever_its_hello_said() {
        const TF: u32 = caps::TCP_FORWARD;
        for bridge in [0, TF] {
            assert!(capable(caps::SSH_AGENT, bridge, Some(caps::SSH_AGENT)));
            assert!(capable(caps::SSH_AGENT, bridge, Some(caps::SSH_AGENT | TF)));
            assert!(!capable(caps::SSH_AGENT, bridge, Some(0)));
            assert!(!capable(caps::SSH_AGENT, bridge, Some(TF)));
        }
    }

    fn pending_bridge(bridges: &Arc<Bridges>) -> (Arc<Mux>, std::io::PipeWriter) {
        let (r, w) = std::io::pipe().unwrap();
        let mux = Mux::new(io::sink());
        Bridges::attach(bridges, &mux, caps::TCP_FORWARD);
        let m = Arc::clone(&mux);
        std::thread::spawn(move || m.serve_with(r, |_, _| Err(""), |_, _, _, _reply| {}));
        (mux, w)
    }

    #[test]
    fn an_older_capable_bridge_wins_at_once_over_a_newer_pending_one() {
        let bridges = Arc::new(Bridges::default());
        let old = Mux::new(io::sink());
        Bridges::attach(&bridges, &old, 0);
        let (_pending, _w) = pending_bridge(&bridges);
        let t = std::time::Instant::now();
        assert!(Arc::ptr_eq(&bridges.route(caps::SSH_AGENT, HOLD).unwrap(), &old));
        assert!(t.elapsed() < HOLD / 2, "no hold when a capable bridge exists");
    }

    #[test]
    fn a_held_client_is_woken_by_the_only_pending_bridges_caps() {
        let bridges = Arc::new(Bridges::default());
        let (pending, mut w) = pending_bridge(&bridges);
        let b = Arc::clone(&bridges);
        let held = std::thread::spawn(move || (b.route(caps::SSH_AGENT, HOLD), std::time::Instant::now()));
        std::thread::sleep(Duration::from_millis(100));
        let sent = std::time::Instant::now();
        proto::write_frame(&mut w, &Frame::Caps(caps::SSH_AGENT)).unwrap();
        let (routed, at) = held.join().unwrap();
        assert!(Arc::ptr_eq(&routed.expect("woken by Caps"), &pending));
        assert!(at.duration_since(sent) < HOLD / 2, "woken by Caps, not by the HOLD timeout");
    }

    #[test]
    fn a_pending_bridge_whose_host_has_no_agent_is_never_routed() {
        let bridges = Arc::new(Bridges::default());
        let (_pending, mut w) = pending_bridge(&bridges);
        proto::write_frame(&mut w, &Frame::Caps(0)).unwrap();
        assert!(bridges.route(caps::SSH_AGENT, HOLD).is_none());
    }

    #[test]
    fn loopback_fallback_adds_the_other_family_only_for_loopback() {
        let v4: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        let v6: SocketAddr = "[::1]:3000".parse().unwrap();
        assert_eq!(loopback_fallback(&[v4]), vec![v6]);
        assert_eq!(loopback_fallback(&[v6]), vec![v4]);
    }

    #[test]
    fn loopback_fallback_is_empty_when_both_families_are_already_there_as_with_localhost_in_etc_hosts() {
        let v4: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        let v6: SocketAddr = "[::1]:3000".parse().unwrap();
        assert!(loopback_fallback(&[v6, v4]).is_empty());
    }

    #[test]
    fn loopback_fallback_leaves_a_non_loopback_service_alias_alone() {
        let v4: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        let svc: SocketAddr = "172.18.0.3:5432".parse().unwrap();
        assert!(loopback_fallback(&[svc]).is_empty());
        assert!(loopback_fallback(&[svc, v4]).is_empty());
        assert!(loopback_fallback(&[]).is_empty());
    }

    #[test]
    fn dial_v4_loopback_reaches_a_v6_only_listener() {
        let listener = std::net::TcpListener::bind("[::1]:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(dial("127.0.0.1", port).is_ok());
        drop(listener);
        for _ in 0..20 {
            let port = std::net::TcpListener::bind("[::1]:0").unwrap().local_addr().unwrap().port();
            if let Err(err) = dial("127.0.0.1", port) {
                assert_eq!(err, format!("connection refused (127.0.0.1:{port})"));
                return;
            }
        }
        panic!("every freed port was reused before it could be dialed");
    }

    #[test]
    fn dial_error_names_the_address_with_a_terse_reason() {
        let addr = "127.0.0.1:3000";
        assert_eq!(
            dial_error(addr, &io::Error::from(io::ErrorKind::ConnectionRefused)),
            "connection refused (127.0.0.1:3000)"
        );
        assert_eq!(
            dial_error(addr, &io::Error::from(io::ErrorKind::TimedOut)),
            "timed out (127.0.0.1:3000)"
        );
        let other = dial_error(addr, &io::Error::new(io::ErrorKind::Other, "boom"));
        assert_eq!(other, "boom (127.0.0.1:3000)", "anything else keeps the OS message, still address-tagged");
    }

    #[test]
    fn agent_route_picks_the_newest_capable_bridge() {
        const TF: u32 = caps::TCP_FORWARD;
        const AG: Option<u32> = Some(caps::SSH_AGENT);
        assert_eq!(route_index(caps::SSH_AGENT, &[]), None, "an empty list has no route");
        assert_eq!(
            route_index(caps::SSH_AGENT, &[(TF, Some(TF)), (TF, Some(0)), (TF, None)]),
            None,
            "only non-agent or pending bridges: no route"
        );
        assert_eq!(route_index(caps::SSH_AGENT, &[(0, None), (0, None)]), Some(1), "newest capable wins");
        assert_eq!(route_index(caps::SSH_AGENT, &[(TF, AG), (TF, AG)]), Some(1), "newest capable wins");
        let port_bridge_must_not_steal_ssh_routing = "a newer non-agent bridge is skipped for the older agent one";
        assert_eq!(route_index(caps::SSH_AGENT, &[(0, None), (TF, Some(0))]), Some(0), "{port_bridge_must_not_steal_ssh_routing}");
        assert_eq!(
            route_index(caps::SSH_AGENT, &[(TF, AG), (TF, Some(0)), (TF, Some(TF))]),
            Some(0),
            "{port_bridge_must_not_steal_ssh_routing}"
        );
        assert_eq!(route_index(caps::SSH_AGENT, &[(TF, AG), (TF, None)]), Some(0), "a newer bridge whose `Caps` is in flight is skipped");
        assert_eq!(route_index(caps::SSH_AGENT, &[(0, None), (TF, None)]), Some(0), "a newer bridge whose `Caps` is in flight is skipped");
        assert_eq!(
            route_index(caps::SSH_AGENT, &[(TF, AG), (TF, Some(0)), (0, None), (TF, None)]),
            Some(2),
            "the newest capable among a mix"
        );
    }

    #[test]
    fn notify_route_needs_the_hosts_notify_cap() {
        const TF: u32 = caps::TCP_FORWARD;
        const NO: u32 = caps::NOTIFY;
        assert!(!capable(NO, 0, None), "a pre-forwarding host is agent-only");
        assert!(!capable(NO, TF, None), "pending is not capable");
        assert!(!capable(NO, TF, Some(caps::SSH_AGENT)), "a current host without NOTIFY is not capable");
        assert!(capable(NO, TF, Some(NO)));
        assert!(capable(NO, 0, Some(NO | caps::SSH_AGENT)));
        let list = [(TF, Some(NO)), (TF, Some(caps::SSH_AGENT)), (0, None)];
        assert_eq!(route_index(NO, &list), Some(0), "agent and notify route independently: the newest of each");
        assert_eq!(route_index(caps::SSH_AGENT, &list), Some(2), "agent and notify route independently: the newest of each");
    }

    #[test]
    fn trigger_coalesces_and_is_consumed_by_wait() {
        let t = Trigger::default();
        assert!(!t.wait(Duration::ZERO));
        t.fire();
        t.fire();
        assert!(t.wait(Duration::ZERO));
        assert!(!t.wait(Duration::ZERO), "one wait consumes every firing");
    }

    fn host_bridge(bridges: &Arc<Bridges>, host_caps: u32, reply: bool) -> std::sync::mpsc::Receiver<Vec<u8>> {
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host = Mux::new(h_w);
        Bridges::attach(bridges, &daemon, caps::TCP_FORWARD);
        std::thread::spawn(move || daemon.serve_with(d_r, |_, _| Err(""), |_, _, _, _reply| {}));
        let (tx, rx) = std::sync::mpsc::channel();
        let h = Arc::clone(&host);
        std::thread::spawn(move || {
            h.serve(h_r, move |_, ch| {
                if ch != channel::NOTIFY {
                    return Err("");
                }
                let (ours, mut handler) = UnixStream::pair().unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut record = Vec::new();
                    handler.read_to_end(&mut record).unwrap();
                    let _ = tx.send(record);
                    if reply {
                        let _ = handler.write_all(notify::REPLY_OK);
                    } else {
                        std::thread::sleep(Duration::from_secs(5));
                    }
                });
                Ok(ours.into())
            })
        });
        host.send(&Frame::Caps(host_caps)).unwrap();
        rx
    }

    fn proxy_host_bridge(bridges: &Arc<Bridges>, host_caps: u32) -> std::sync::mpsc::Receiver<proto::ProxyHeader> {
        proxy_host(bridges, host_caps).1
    }

    fn proxy_host(bridges: &Arc<Bridges>, host_caps: u32) -> (Arc<Mux>, std::sync::mpsc::Receiver<proto::ProxyHeader>) {
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host = Mux::new(h_w);
        Bridges::attach(bridges, &daemon, caps::TCP_FORWARD);
        std::thread::spawn(move || daemon.serve_with(d_r, |_, _| Err(""), |_, _, _, _reply| {}));
        let (tx, rx) = std::sync::mpsc::channel();
        let h = Arc::clone(&host);
        std::thread::spawn(move || {
            h.serve(h_r, move |_, ch| {
                if ch != channel::HTTP_PROXY {
                    return Err("");
                }
                let (ours, mut handler) = UnixStream::pair().unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(proto::ProxyHeader::read(&mut handler).unwrap());
                    let mut body = Vec::new();
                    handler.read_to_end(&mut body).unwrap();
                    handler.write_all(&body.to_ascii_uppercase()).unwrap();
                });
                Ok(ours.into())
            })
        });
        host.send(&Frame::Caps(host_caps)).unwrap();
        (host, rx)
    }

    #[test]
    fn the_gap_is_a_bridge_whose_host_stopped_serving_the_channel() {
        const BP: u32 = caps::HTTP_PROXY;
        const TF: u32 = caps::TCP_FORWARD;
        assert!(!in_gap(BP, &[], &[]));
        assert!(!in_gap(BP, &[(TF, None)], &[0]), "pending, never served");
        assert!(!in_gap(BP, &[(TF, Some(caps::NOTIFY))], &[caps::NOTIFY]), "never served it");
        assert!(in_gap(BP, &[(TF, Some(0))], &[BP | caps::NOTIFY]), "drained");
        assert!(in_gap(BP, &[(TF, Some(0)), (TF, None)], &[BP, 0]), "drained, its successor pending");
    }

    #[test]
    fn a_client_routed_in_the_gap_waits_past_hold_for_the_successor() {
        let bridges = Arc::new(Bridges::default());
        let (draining, _old) = proxy_host(&bridges, caps::HTTP_PROXY);
        wait_routable(&bridges, caps::HTTP_PROXY);
        draining.send(&Frame::Caps(0)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridges.route(caps::HTTP_PROXY, Duration::ZERO).is_some() {
            assert!(std::time::Instant::now() < deadline, "the drained host stayed routable");
            std::thread::sleep(Duration::from_millis(10));
        }
        let hold = Duration::from_millis(100);
        let b = Arc::clone(&bridges);
        let routed = std::thread::spawn(move || b.route_held(caps::HTTP_PROXY, hold, Duration::from_secs(5)));
        std::thread::sleep(hold * 3);
        let (successor, _new) = proxy_host(&bridges, caps::HTTP_PROXY);
        let mux = routed.join().unwrap().expect("held through the gap");
        assert!(Arc::ptr_eq(&mux, &bridges.list.lock().unwrap()[1].mux), "the successor's bridge");
        drop(successor);

        let alone = Arc::new(Bridges::default());
        let t = std::time::Instant::now();
        assert!(alone.route_held(caps::HTTP_PROXY, hold, Duration::from_secs(5)).is_none());
        assert!(t.elapsed() < Duration::from_secs(2), "no drained host, no gap: HOLD only");
    }

    #[test]
    fn a_busy_refusal_routes_the_retry_again_so_a_draining_hosts_late_refusal_reaches_another() {
        let bridges = Arc::new(Bridges::default());
        let (_other, served) = proxy_host(&bridges, caps::HTTP_PROXY);
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let (daemon, draining) = (Mux::new(d_w), Mux::new(h_w));
        Bridges::attach(&bridges, &daemon, caps::TCP_FORWARD);
        std::thread::spawn(move || daemon.serve_with(d_r, |_, _| Err(""), |_, _, _, _reply| {}));
        let h = Arc::clone(&draining);
        std::thread::spawn(move || h.serve(h_r, |_, _| Err(proto::REFUSED_BUSY)));
        draining.send(&Frame::Caps(caps::HTTP_PROXY)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !bridges.route(caps::HTTP_PROXY, Duration::ZERO).is_some_and(|m| Arc::ptr_eq(&m, &bridges.list.lock().unwrap()[1].mux)) {
            assert!(std::time::Instant::now() < deadline, "the refusing host never became the route");
            std::thread::sleep(Duration::from_millis(10));
        }
        let port = broker_listener(&bridges, HOLD);
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(b"late").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        draining.send(&Frame::Caps(0)).unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"LATE");
        served.recv_timeout(Duration::from_secs(5)).expect("retried on the other host");
    }

    #[test]
    fn a_drained_hosts_open_stream_runs_on_while_new_ones_route_to_its_successor() {
        let bridges = Arc::new(Bridges::default());
        let (draining, old) = proxy_host(&bridges, caps::HTTP_PROXY);
        wait_routable(&bridges, caps::HTTP_PROXY);
        let port = broker_listener(&bridges, HOLD);
        let mut open = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        open.write_all(b"first ").unwrap();
        old.recv_timeout(Duration::from_secs(5)).expect("the open stream reached the old host");

        draining.send(&Frame::Caps(0)).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while bridges.route(caps::HTTP_PROXY, Duration::ZERO).is_some() {
            assert!(std::time::Instant::now() < deadline, "the drained host stayed routable");
            std::thread::sleep(Duration::from_millis(10));
        }
        let (_successor, new) = proxy_host(&bridges, caps::HTTP_PROXY);
        wait_routable(&bridges, caps::HTTP_PROXY);

        let mut next = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        next.write_all(b"second").unwrap();
        next.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        next.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"SECOND");
        new.recv_timeout(Duration::from_secs(5)).expect("the new stream reached the successor");
        assert!(old.try_recv().is_err(), "no new stream reached the drained host");

        open.write_all(b"still").unwrap();
        open.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        open.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"FIRST STILL");
    }

    fn broker_listener(bridges: &Arc<Bridges>, hold: Duration) -> u16 {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let b = Arc::clone(bridges);
        let route: crate::broker::Route = Arc::new(move || b.route(caps::HTTP_PROXY, hold));
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: port };
        let ids = Arc::new(AtomicU32::new(1));
        std::thread::spawn(move || crate::broker::serve(listener, &header, &route, &ids));
        port
    }

    #[test]
    fn broker_connection_reaches_the_proxy_host_with_its_header() {
        let bridges = Arc::new(Bridges::default());
        let _older_without_broker = proxy_host_bridge(&bridges, caps::NOTIFY);
        let headers = proxy_host_bridge(&bridges, caps::HTTP_PROXY);
        let _newer_without_broker = proxy_host_bridge(&bridges, caps::NOTIFY);
        wait_routable(&bridges, caps::HTTP_PROXY);
        let port = broker_listener(&bridges, HOLD);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(b"get / http/1.1\r\n\r\n").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"GET / HTTP/1.1\r\n\r\n");
        assert_eq!(
            headers.recv_timeout(Duration::from_secs(5)).unwrap(),
            proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: port }
        );
    }

    #[test]
    fn broker_connection_without_a_proxy_host_gets_a_503_after_the_hold() {
        let bridges = Arc::new(Bridges::default());
        let _plain = proxy_host_bridge(&bridges, caps::NOTIFY | caps::SSH_AGENT);
        let hold = Duration::from_millis(200);
        let port = broker_listener(&bridges, hold);
        let t = std::time::Instant::now();
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(t.elapsed() >= hold, "held for a bridge first");
        assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
    }

    #[test]
    fn a_bound_connect_reaches_the_proxy_host_as_intercept() {
        let bridges = Arc::new(Bridges::default());
        let headers = proxy_host_bridge(&bridges, caps::HTTP_PROXY);
        wait_routable(&bridges, caps::HTTP_PROXY);
        let b = Arc::clone(&bridges);
        let route: crate::broker::Route = Arc::new(move || b.route(caps::HTTP_PROXY, HOLD));
        let port = crate::proxy::tests::proxy_port(&["github.com"], &[], route);

        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(b"CONNECT GitHub.COM.:443 HTTP/1.1\r\nHost: github.com:443\r\n\r\n").unwrap();
        let mut established = [0u8; 39];
        client.read_exact(&mut established).unwrap();
        assert_eq!(&established, b"HTTP/1.1 200 Connection Established\r\n\r\n");
        client.write_all(b"client hello").unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        client.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"CLIENT HELLO", "only the bytes after the CONNECT head");
        assert_eq!(
            headers.recv_timeout(Duration::from_secs(5)).unwrap(),
            proto::ProxyHeader::Intercept { host: "github.com".into(), port: 443 }
        );
    }

    fn record(at: u64, msg: &str) -> notify::Message {
        notify::Message::Notify(notify::Record {
            level: notify::Level::Info,
            key: None,
            link: None,
            msg: msg.into(),
            at,
        })
    }

    fn wait_routable(bridges: &Bridges, cap: u32) {
        assert!(bridges.route(cap, Duration::from_secs(5)).is_some(), "bridge never became capable");
    }

    #[test]
    fn flush_sends_oldest_first_and_deletes_on_ok() {
        let dir = outbox::test_dir("flush-ok");
        let b = outbox::enqueue(&dir, &record(20, "second"), 0).unwrap();
        let a = outbox::enqueue(&dir, &record(10, "first"), 0).unwrap();
        let bad = dir.join("0000000015-000000000-1");
        fs::write(&bad, "garbage").unwrap();
        let bridges = Arc::new(Bridges::default());
        let got = host_bridge(&bridges, caps::NOTIFY, true);
        wait_routable(&bridges, caps::NOTIFY);

        let ids = AtomicU32::new(1);
        assert_eq!(flush(&dir, &bridges, &ids, Duration::from_secs(5)), 2);
        let first = got.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = got.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(notify::decode(std::str::from_utf8(&first).unwrap()), Ok(record(10, "first")));
        assert_eq!(notify::decode(std::str::from_utf8(&second).unwrap()), Ok(record(20, "second")));
        assert!(!a.exists() && !b.exists(), "delivered records are deleted");
        assert!(!bad.exists(), "the unparseable record was moved aside, not sent, and didn't block the queue");
        assert!(dir.join(format!("0000000015-000000000-1{}", outbox::BAD_SUFFIX)).is_file());
        assert!(outbox::pending(&dir).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_keeps_the_record_when_the_host_never_replies() {
        let dir = outbox::test_dir("flush-silent");
        let a = outbox::enqueue(&dir, &record(10, "first"), 0).unwrap();
        let b = outbox::enqueue(&dir, &record(20, "second"), 0).unwrap();
        let bridges = Arc::new(Bridges::default());
        let got = host_bridge(&bridges, caps::NOTIFY, false);
        wait_routable(&bridges, caps::NOTIFY);

        let t = Instant::now();
        assert_eq!(flush(&dir, &bridges, &AtomicU32::new(1), Duration::from_millis(300)), 0);
        assert!(t.elapsed() < Duration::from_secs(3), "bounded by the reply timeout");
        assert!(got.recv_timeout(Duration::from_secs(5)).is_ok());
        assert!(got.recv_timeout(Duration::from_millis(200)).is_err(), "no second record sent: order is kept for the retry");
        assert!(a.exists() && b.exists(), "without the host's `ok` nothing is deleted");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flush_sends_nothing_without_a_notify_capable_host() {
        let dir = outbox::test_dir("flush-nocap");
        let a = outbox::enqueue(&dir, &record(10, "first"), 0).unwrap();
        let bridges = Arc::new(Bridges::default());
        let got = host_bridge(&bridges, caps::SSH_AGENT, true);
        wait_routable(&bridges, caps::SSH_AGENT);

        assert_eq!(flush(&dir, &bridges, &AtomicU32::new(1), Duration::from_secs(5)), 0);
        assert!(got.recv_timeout(Duration::from_millis(200)).is_err(), "no stream opened");
        assert!(a.exists());
        assert_eq!(flush(&dir, &Bridges::default(), &AtomicU32::new(1), Duration::from_secs(5)), 0, "no bridge at all: same");
        assert!(a.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(Clone, Copy)]
    enum Host {
        Reply(&'static [u8]),
        Hangup,
        Silent,
        Stream(&'static [&'static [u8]]),
    }

    fn control_host(bridges: &Arc<Bridges>, host_caps: u32, host: Host) -> (std::sync::mpsc::Receiver<Vec<u8>>, Arc<Mux>) {
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host_mux = Mux::new(h_w);
        Bridges::attach(bridges, &daemon, caps::TCP_FORWARD);
        std::thread::spawn(move || daemon.serve_with(d_r, |_, _| Err(""), |_, _, _, _reply| {}));
        let (tx, rx) = std::sync::mpsc::channel();
        let h = Arc::clone(&host_mux);
        std::thread::spawn(move || {
            h.serve(h_r, move |_, ch| {
                if ch != channel::CONTROL {
                    return Err("");
                }
                let (ours, mut handler) = UnixStream::pair().unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let mut request = Vec::new();
                    handler.read_to_end(&mut request).unwrap();
                    let _ = tx.send(request);
                    match host {
                        Host::Reply(bytes) => {
                            let _ = handler.write_all(bytes);
                        }
                        Host::Hangup => {}
                        Host::Silent => std::thread::sleep(Duration::from_secs(5)),
                        Host::Stream(chunks) => {
                            for chunk in chunks {
                                if handler.write_all(chunk).is_err() {
                                    return;
                                }
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            std::thread::sleep(Duration::from_secs(5));
                        }
                    }
                });
                Ok(ours.into())
            })
        });
        host_mux.send(&Frame::Caps(host_caps)).unwrap();
        (rx, host_mux)
    }

    fn decoded(reply: &[u8]) -> Response {
        control::decode_response(std::str::from_utf8(reply).unwrap()).unwrap()
    }

    const REQUEST: &[u8] = b"op ensure\nsandbox web\nkey pr-1\n";

    #[test]
    fn control_without_a_capable_bridge_is_no_host_at_once() {
        let ids = AtomicU32::new(1);
        let t = Instant::now();
        let resp = decoded(&control_exchange(&Bridges::default(), &ids, REQUEST, Duration::from_secs(5)));
        assert_eq!(resp.status, Status::NoHost);
        assert!(resp.body.contains("no host connected"), "{}", resp.body);
        let bridges = Arc::new(Bridges::default());
        let (got, _notify_only_host) = control_host(&bridges, caps::NOTIFY | caps::SSH_AGENT, Host::Reply(b"x"));
        wait_routable(&bridges, caps::NOTIFY);
        let resp = decoded(&control_exchange(&bridges, &ids, REQUEST, Duration::from_secs(5)));
        assert_eq!(resp.status, Status::NoHost);
        assert!(t.elapsed() < Duration::from_secs(3), "no hold");
        assert!(got.recv_timeout(Duration::from_millis(200)).is_err(), "no stream opened");
    }

    #[test]
    fn control_reply_is_relayed_verbatim() {
        let bridges = Arc::new(Bridges::default());
        let reply: &[u8] = b"status ok\nbody web-pr-1\n";
        let (got, _host) = control_host(&bridges, caps::CONTROL, Host::Reply(reply));
        wait_routable(&bridges, caps::CONTROL);
        let out = control_exchange(&bridges, &AtomicU32::new(1), REQUEST, Duration::from_secs(5));
        assert_eq!(out, reply);
        assert_eq!(got.recv_timeout(Duration::from_secs(5)).unwrap(), REQUEST);
    }

    #[test]
    fn control_fails_on_hangup_garbage_timeout_and_bridge_death() {
        let ids = AtomicU32::new(1);
        let check = |host: Host, timeout: Duration, want: &str| {
            let bridges = Arc::new(Bridges::default());
            let (_got, _host) = control_host(&bridges, caps::CONTROL, host);
            wait_routable(&bridges, caps::CONTROL);
            let resp = decoded(&control_exchange(&bridges, &ids, REQUEST, timeout));
            assert_eq!((resp.status, resp.body.as_str()), (Status::Failed, want));
        };
        check(Host::Hangup, Duration::from_secs(5), "host disconnected");
        check(Host::Reply(b"status o"), Duration::from_secs(5), "host disconnected");
        let t = Instant::now();
        check(Host::Silent, Duration::from_millis(300), "timed out");
        assert!(t.elapsed() < Duration::from_secs(3));

        let bridges = Arc::new(Bridges::default());
        let (got, _host) = control_host(&bridges, caps::CONTROL, Host::Silent);
        wait_routable(&bridges, caps::CONTROL);
        let mux = bridges.route(caps::CONTROL, Duration::ZERO).unwrap();
        let b = Arc::clone(&bridges);
        let pending = std::thread::spawn(move || control_exchange(&b, &AtomicU32::new(1), REQUEST, Duration::from_secs(10)));
        got.recv_timeout(Duration::from_secs(5)).unwrap();
        let t = Instant::now();
        mux.close_all();
        let resp = decoded(&pending.join().unwrap());
        assert_eq!((resp.status, resp.body.as_str()), (Status::Failed, "host disconnected"));
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    const FOLLOW: &[u8] = b"op events-follow\n";

    fn follow_client(bridges: &Arc<Bridges>) -> UnixStream {
        let (client, conn) = UnixStream::pair().unwrap();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let b = Arc::clone(bridges);
        std::thread::spawn(move || control_follow(&b, &AtomicU32::new(1), FOLLOW, conn));
        client
    }

    fn read_some(client: &mut UnixStream) -> Vec<u8> {
        let mut buf = [0u8; 256];
        let n = client.read(&mut buf).unwrap();
        buf[..n].to_vec()
    }

    #[test]
    fn only_held_ops_take_the_stream_path() {
        assert!(is_held(FOLLOW));
        assert!(is_held(b"op events-follow\nkey pr-1\n"));
        assert!(is_held(b"op access-wait\nid R-0123456789AB\n"));
        assert!(!is_held(b"op events\n"));
        assert!(!is_held(b"op nope\n"));
        assert!(!is_held(b"\xff"));
    }

    #[test]
    fn follow_streams_through_until_the_bridge_dies() {
        let bridges = Arc::new(Bridges::default());
        let chunks: &[&[u8]] = &[b"status ok\nbody \n", b"{\"id\":\"e-1\"}\n", b"{\"kind\":\"ping\"}\n"];
        let (got, _host) = control_host(&bridges, caps::CONTROL, Host::Stream(chunks));
        wait_routable(&bridges, caps::CONTROL);
        let mut client = follow_client(&bridges);
        let mut seen = Vec::new();
        while seen.len() < chunks.concat().len() {
            seen.extend(read_some(&mut client));
        }
        assert_eq!(seen, chunks.concat(), "streamed while the host still holds the stream");
        assert_eq!(got.recv_timeout(Duration::from_secs(5)).unwrap(), FOLLOW);

        let t = Instant::now();
        bridges.route(caps::CONTROL, Duration::ZERO).unwrap().close_all();
        assert_eq!(read_some(&mut client), b"", "EOF");
        assert!(t.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn follow_client_leaving_closes_the_host_stream() {
        let bridges = Arc::new(Bridges::default());
        let (tx, wrote) = std::sync::mpsc::channel();
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host = Mux::new(h_w);
        Bridges::attach(&bridges, &daemon, caps::TCP_FORWARD);
        std::thread::spawn(move || daemon.serve_with(d_r, |_, _| Err(""), |_, _, _, _reply| {}));
        let h = Arc::clone(&host);
        std::thread::spawn(move || {
            h.serve(h_r, move |_, _| {
                let (ours, mut handler) = UnixStream::pair().unwrap();
                let tx = tx.clone();
                std::thread::spawn(move || {
                    handler.read_to_end(&mut Vec::new()).unwrap();
                    loop {
                        if handler.write_all(b"{\"kind\":\"ping\"}\n").is_err() {
                            let _ = tx.send(());
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                });
                Ok(ours.into())
            })
        });
        host.send(&Frame::Caps(caps::CONTROL)).unwrap();
        wait_routable(&bridges, caps::CONTROL);
        let mut client = follow_client(&bridges);
        assert!(!read_some(&mut client).is_empty());
        drop(client);
        assert!(wrote.recv_timeout(Duration::from_secs(5)).is_ok(), "the host's write failed");
    }

    #[test]
    fn follow_without_a_host_is_no_host() {
        let mut client = follow_client(&Arc::new(Bridges::default()));
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(decoded(&reply).status, Status::NoHost);
    }

    #[test]
    fn flusher_drains_on_bridge_attach() {
        let dir = outbox::test_dir("flush-attach");
        let a = outbox::enqueue(&dir, &record(10, "queued"), 0).unwrap();
        let bridges = Arc::new(Bridges::default());
        let (b, d) = (Arc::clone(&bridges), dir.clone());
        std::thread::spawn(move || flush_loop(&d, &b, &AtomicU32::new(1)));
        std::thread::sleep(Duration::from_millis(100));
        assert!(a.exists(), "no bridge yet");

        let got = host_bridge(&bridges, caps::NOTIFY, true);
        assert!(got.recv_timeout(Duration::from_secs(5)).is_ok());
        let deadline = Instant::now() + Duration::from_secs(5);
        while a.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!a.exists(), "delivered after attach, not at the {FLUSH_RETRY:?} retry");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lame_duck_keeps_only_a_drained_hosts_bridge_with_streams() {
        assert!(kept_by_lame_duck(Some(0), 1));
        assert!(!kept_by_lame_duck(Some(0), 0), "idle: its host attaches to the successor once it ends");
        assert!(!kept_by_lame_duck(Some(caps::HTTP_PROXY), 3), "a serving host only reattaches when its bridge ends");
        assert!(!kept_by_lame_duck(None, 1), "pending");
    }

    fn linked_host(bridges: &Arc<Bridges>, host_caps: u32) -> (Arc<Mux>, Arc<Mux>) {
        let (d, h) = UnixStream::pair().unwrap();
        let daemon = Mux::new(d.try_clone().unwrap());
        Bridges::attach_conn(bridges, &daemon, caps::TCP_FORWARD, Some(d.try_clone().unwrap()));
        let (b, m) = (Arc::clone(bridges), Arc::clone(&daemon));
        std::thread::spawn(move || {
            m.serve_with(d, |_, _| Err(""), |_, _, _, _reply| {});
            b.list.lock().unwrap().retain(|a| !Arc::ptr_eq(&a.mux, &m));
        });
        let host = Mux::new(h.try_clone().unwrap());
        let hm = Arc::clone(&host);
        std::thread::spawn(move || {
            hm.serve(h, |_, _| {
                let (ours, mut handler) = UnixStream::pair().unwrap();
                std::thread::spawn(move || {
                    proto::ProxyHeader::read(&mut handler).unwrap();
                    let mut body = Vec::new();
                    handler.read_to_end(&mut body).unwrap();
                    handler.write_all(&body.to_ascii_uppercase()).unwrap();
                });
                Ok(ours.into())
            })
        });
        host.send(&Frame::Caps(host_caps)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while daemon.peer_caps() != Some(host_caps) {
            assert!(Instant::now() < deadline, "caps never arrived");
            std::thread::sleep(Duration::from_millis(10));
        }
        (daemon, host)
    }

    fn until(what: &str, mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn shedding_ends_every_bridge_but_a_drained_one_with_a_stream_until_that_stream_ends() {
        let bridges = Arc::new(Bridges::default());
        let (_live, _live_host) = linked_host(&bridges, caps::HTTP_PROXY);
        let (busy, busy_host) = linked_host(&bridges, caps::HTTP_PROXY);
        let port = broker_listener(&bridges, HOLD);
        let mut open = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        open.write_all(b"first ").unwrap();
        until("the stream never opened on the newest bridge", || busy.open_streams() == 1);
        busy_host.send(&Frame::Caps(0)).unwrap();
        until("the drain never arrived", || busy.peer_caps() == Some(0));
        let (_idle, idle_host) = linked_host(&bridges, caps::HTTP_PROXY);
        idle_host.send(&Frame::Caps(0)).unwrap();

        until("the live and the idle bridges were not ended", || bridges.shed() == 1);
        assert!(Arc::ptr_eq(&bridges.list.lock().unwrap()[0].mux, &busy));
        open.write_all(b"still").unwrap();
        open.shutdown(std::net::Shutdown::Write).unwrap();
        let mut answer = Vec::new();
        open.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"FIRST STILL", "the kept stream ran on");
        until("the bridge outlived its last stream", || bridges.shed() == 0);
    }

    fn takeover_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("devsbd-takeover-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn held_pidfile(dir: &Path, owner: &str) -> File {
        let pidfile = dir.join("pid");
        let lock = File::create(&pidfile).unwrap();
        assert!(try_lock(&lock).unwrap());
        fs::write(&pidfile, owner).unwrap();
        lock
    }

    fn takeover_paths(dir: &Path) -> (std::path::PathBuf, [std::path::PathBuf; 3]) {
        (dir.join("pid"), [dir.join("ctl"), dir.join("api"), dir.join("agent")])
    }

    #[test]
    fn a_takeover_adopts_the_old_daemons_listeners_and_the_connection_queued_on_one() {
        use std::os::fd::AsRawFd;
        let dir = takeover_dir("adopt");
        let lock = held_pidfile(&dir, "1 old\n");
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let mut queued = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        queued.write_all(b"queued").unwrap();

        let old = std::thread::spawn(move || {
            let (mut conn, _) = ctl.accept().unwrap();
            assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())));
            handoff::answer(&conn, &[(Role::Ctl, ctl.as_raw_fd()), (Role::Tcp(port), tcp.as_raw_fd())]).unwrap();
            assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())), "confirmed");
            drop((ctl, tcp, lock));
        });
        let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
        let (_lock, mut adopted, _) = take_over(&paths, "new", Duration::from_secs(5)).unwrap().expect("took over");
        old.join().unwrap();
        assert_eq!(fs::read_to_string(&pidfile).unwrap(), format!("{} new -\n", std::process::id()));

        let tcp = adopted.tcp.remove(&port).expect("the port was handed over");
        let (mut conn, _) = tcp.accept().unwrap();
        let mut got = [0u8; 6];
        conn.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"queued", "the connection queued before the handoff reached the successor");
        let ctl = adopted.ctl.expect("ctl handed over");
        let _bridge = UnixStream::connect(&ctl_path).expect("the same socket file, never unlinked");
        ctl.accept().unwrap();
        assert!(adopted.api.is_none() && adopted.agent.is_none(), "only what was passed");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_daemon_that_ignores_the_handoff_gets_quit_within_the_bound() {
        let dir = takeover_dir("quit");
        let lock = held_pidfile(&dir, "1 old\n");
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let old = std::thread::spawn(move || {
            let (mut conn, _) = ctl.accept().unwrap();
            let skipped_as_an_unknown_kind = proto::read_frame(&mut conn).unwrap();
            assert_eq!(skipped_as_an_unknown_kind, Some(Frame::Handoff(String::new())));
            assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Quit));
            drop(lock);
        });
        let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
        let wait = Duration::from_millis(300);
        let t = Instant::now();
        let (_lock, adopted, _) = take_over(&paths, "new", wait).unwrap().expect("took over");
        old.join().unwrap();
        assert!(t.elapsed() < wait + TAKEOVER, "{:?}", t.elapsed());
        assert!(adopted.ctl.is_none() && adopted.tcp.is_empty(), "nothing adopted: everything is bound afresh");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_daemon_whose_answer_failed_gets_quit_on_that_connection_and_exits() {
        let dir = takeover_dir("failed");
        let lock = held_pidfile(&dir, "1 old\n");
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let old = std::thread::spawn(move || {
            let reg = handoff::Registry::new();
            for _ in 0..=handoff::MAX_FDS {
                reg.hold(Role::Tcp(1), &tcp);
            }
            let (mut conn, _) = ctl.accept().unwrap();
            assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())));
            let outcome = reg.serve_request(&mut conn, TAKEOVER);
            drop(lock);
            outcome
        });
        let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
        let wait = Duration::from_millis(300);
        let t = Instant::now();
        let (_lock, adopted, _) = take_over(&paths, "new", wait).unwrap().expect("took over");
        assert_eq!(old.join().unwrap(), Outcome::Quit, "the old daemon would exit");
        assert!(t.elapsed() < wait + TAKEOVER, "{:?}", t.elapsed());
        assert!(adopted.ctl.is_none() && adopted.tcp.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_requester_refused_because_another_took_over_of_its_build_steps_aside() {
        let dir = takeover_dir("refused");
        let lock = held_pidfile(&dir, "1 old\n");
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let p = pidfile.clone();
        let old = std::thread::spawn(move || {
            let (mut conn, _) = ctl.accept().unwrap();
            assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())));
            proto::write_frame(&mut conn, &Frame::Handoff(handoff::REFUSED.into())).unwrap();
            assert_eq!(proto::read_frame(&mut conn).unwrap(), None, "a refused requester sends no Quit");
            fs::write(&p, "2 new -\n").unwrap();
            std::thread::sleep(Duration::from_millis(300));
            drop(lock);
        });
        let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
        assert!(take_over(&paths, "new", Duration::from_secs(1)).unwrap().is_none(), "a daemon of its build is active");
        old.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_newcomers_racing_one_old_daemon_end_with_one_owner_holding_the_ports() {
        let dir = takeover_dir("race");
        let lock: PidLock = Arc::new(Mutex::new(Some(held_pidfile(&dir, "1 old\n"))));
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let ctl = UnixListener::bind(&ctl_path).unwrap();
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = tcp.local_addr().unwrap().port();
        let reg: &'static handoff::Registry = Box::leak(Box::new(handoff::Registry::new()));
        reg.hold(Role::Ctl, &ctl);
        reg.hold(Role::Tcp(port), &tcp);

        let take = || {
            let (pidfile, ctl_path, api_path, agent_path) = (pidfile.clone(), ctl_path.clone(), api_path.clone(), agent_path.clone());
            std::thread::spawn(move || {
                let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
                take_over(&paths, "new", Duration::from_secs(1)).unwrap()
            })
        };
        let (a, b) = (take(), take());
        let conns = [ctl.accept().unwrap().0, ctl.accept().unwrap().0];
        let served: Vec<_> = conns
            .into_iter()
            .map(|mut conn| {
                let lock = Arc::clone(&lock);
                std::thread::spawn(move || {
                    assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())));
                    let outcome = reg.serve_request(&mut conn, TAKEOVER);
                    if outcome == Outcome::Lame {
                        drop(lock.lock().unwrap().take());
                    }
                    outcome
                })
            })
            .collect();
        let mut outcomes: Vec<Outcome> = served.into_iter().map(|t| t.join().unwrap()).collect();
        let owners: Vec<_> = [a.join().unwrap(), b.join().unwrap()].into_iter().flatten().collect();
        drop((ctl, tcp));

        outcomes.sort_by_key(|o| format!("{o:?}"));
        assert_eq!(outcomes, [Outcome::Lame, Outcome::Refused], "one answered, the other refused, nobody quit");
        assert_eq!(owners.len(), 1, "exactly one newcomer owns the pidfile");
        let (_lock, adopted, _) = &owners[0];
        assert!(adopted.tcp.contains_key(&port) && adopted.ctl.is_some(), "the owner holds the ports");
        assert_eq!(fs::read_to_string(&pidfile).unwrap(), format!("{} new -\n", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
    }

    fn digest_of(text: &str) -> String {
        broker_digest(&Ok(Some(text.into())))
    }

    #[test]
    fn a_daemon_of_the_same_build_that_read_the_current_broker_file_is_left_alone() {
        for broker in [None, Some("listen 41001 lfs\n")] {
            let dir = takeover_dir("same");
            if let Some(text) = broker {
                fs::write(dir.join("broker"), text).unwrap();
            }
            let owner = format!("1 new {}\n", broker.map_or("-".into(), digest_of));
            let _lock = held_pidfile(&dir, &owner);
            let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
            let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
            assert!(take_over(&paths, "new", Duration::from_millis(100)).unwrap().is_none(), "{owner:?}");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_daemon_of_the_same_build_that_read_another_broker_file_is_taken_over() {
        for owner in ["1 new -\n".to_string(), format!("1 new {}\n", digest_of("listen 41001 lfs\n")), "1 new\n".into()] {
            let dir = takeover_dir("stale");
            let current = "listen 41002 lfs\n";
            fs::write(dir.join("broker"), current).unwrap();
            let lock = held_pidfile(&dir, &owner);
            let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
            let ctl = UnixListener::bind(&ctl_path).unwrap();
            let old = std::thread::spawn(move || {
                let (mut conn, _) = ctl.accept().unwrap();
                assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Handoff(String::new())));
                assert_eq!(proto::read_frame(&mut conn).unwrap(), Some(Frame::Quit));
                drop(lock);
            });
            let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
            let (_lock, _, broker) = take_over(&paths, "new", Duration::from_millis(300)).unwrap().expect("took over");
            old.join().unwrap();
            assert_eq!(broker, Ok(Some(current.to_string())), "the successor sets up the current file");
            assert_eq!(fs::read_to_string(&pidfile).unwrap(), format!("{} new {}\n", std::process::id(), digest_of(current)));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_daemon_mid_startup_is_waited_for_then_judged_by_the_broker_file_it_read() {
        let current = "listen 41002 lfs\n";
        for (line, taken_over) in [(format!("1 new {}\n", digest_of(current)), false), ("1 new -\n".to_string(), true)] {
            let dir = takeover_dir("startup");
            fs::write(dir.join("broker"), current).unwrap();
            let lock = held_pidfile(&dir, "1\n");
            let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
            let ctl = UnixListener::bind(&ctl_path).unwrap();
            let p = pidfile.clone();
            let (new_running, new_done) = mpsc::channel::<()>();
            let old = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                fs::write(&p, line).unwrap();
                ctl.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    let last = matches!(new_done.try_recv(), Err(mpsc::TryRecvError::Disconnected));
                    if let Ok((mut conn, _)) = ctl.accept() {
                        conn.set_nonblocking(false).unwrap();
                        let _ = proto::read_frame(&mut conn);
                        let _ = proto::read_frame(&mut conn);
                        drop(lock);
                        return true;
                    }
                    if last {
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                false
            });
            let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
            let got = take_over(&paths, "new", Duration::from_millis(300)).unwrap();
            drop(new_running);
            assert_eq!(got.is_some(), taken_over);
            assert_eq!(old.join().unwrap(), taken_over, "asked to hand off only when stale");
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_daemon_mid_startup_that_stays_silent_is_left_alone() {
        let dir = takeover_dir("silent");
        let _lock = held_pidfile(&dir, "1\n");
        let (pidfile, [ctl_path, api_path, agent_path]) = takeover_paths(&dir);
        let paths = Paths { pidfile: &pidfile, broker: &pidfile.with_file_name("broker"), sockets: Sockets { ctl: &ctl_path, api: &api_path, agent: &agent_path } };
        assert!(take_over(&paths, "new", Duration::from_millis(100)).unwrap().is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
