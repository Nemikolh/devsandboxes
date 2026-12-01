//! Host forwarder engine (docs/architecture/daemon/forwards.md, *The engine: `Forward`*): binds a host TCP
//! listener and tunnels each accepted connection into an instance through a
//! `devsbd bridge`, whose daemon dials the target inside the container. Owns
//! one bridge per forward, respawned on death; the forward's opener runs on
//! every (re)spawn (re-resolving the route, for `local_opener`) so a container
//! restart or a service rebuild heals without restarting the forward.
//! Unix-only, like `bridge.rs`.
//!
//! Everything but the initial bind runs on background threads (a supervisor
//! that keeps the bridge alive, an accept loop, and a per-connection relay via
//! the mux): `start` never blocks the caller on docker. Nothing is written to
//! stderr — the owner (the daemon, `devsandbox port`) reports — so errors
//! surface through `status` and `drain_notes`.

use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::bridge::{self, Bridge};
use super::hash;
use crate::devsbd::{format_procs, Arch};

pub struct Route {
    pub container: String,
    pub arch: Option<Arch>,
    pub host: String,
    pub port: u16,
    pub label: String,
    pub process_container: String,
    pub agent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPort {
    Fixed(u16),
    Prefer(u16),
}

pub const PREFER_SPAN: u16 = 100;

pub struct Opened {
    pub label: String,
    pub host: String,
    pub port: u16,
    pub lookup: ProcessLookup,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessLookup {
    Helper { container: String },
    Probe { container: String },
    None,
}

pub type Opener = Box<dyn Fn(&AtomicBool) -> Result<(Opened, Bridge), String> + Send + Sync>;

pub fn local_opener(resolve: Box<dyn Fn() -> Result<Route, String> + Send + Sync>) -> Opener {
    Box::new(move |_stop| {
        let route = resolve()?;
        let hash = route.arch.and_then(hash).unwrap_or_default();
        let bridge = bridge::spawn_for(&route.container, hash, route.agent)
            .ok_or_else(|| format!("could not exec into {}", route.container))?;
        let lookup = lookup_for(&route);
        Ok((Opened { label: route.label, host: route.host, port: route.port, lookup }, bridge))
    })
}

fn lookup_for(route: &Route) -> ProcessLookup {
    let container = route.process_container.clone();
    if route.process_container == route.container {
        ProcessLookup::Helper { container }
    } else {
        ProcessLookup::Probe { container }
    }
}

pub struct ForwardSpec {
    pub bind: IpAddr,
    pub host_port: HostPort,
    pub open: Opener,
    pub probe: Box<dyn Fn(&str, u16) -> Option<String> + Send + Sync>,
}

const RETRY: Duration = Duration::from_secs(2);
const MISMATCH_RETRY: Duration = Duration::from_secs(30);

const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);

const ACCEPT_POLL: Duration = Duration::from_millis(50);

const PROBE_REFRESH: Duration = Duration::from_secs(10);

const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardState {
    Connecting,
    Active,
    Error(String),
}

#[derive(Debug, Clone)]
pub struct ForwardStatus {
    pub local_addr: SocketAddr,
    pub route_label: String,
    pub state: ForwardState,
    pub open_conns: usize,
    pub idle_since: Option<Instant>,
    pub process: Option<String>,
}

pub struct Forward {
    local_addr: SocketAddr,
    shared: Arc<Shared>,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
    supervisor: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    inner: Mutex<Inner>,
    conns: Conns,
    notes: Mutex<Notes>,
    route_label: Mutex<String>,
    dial: Mutex<(String, u16)>,
    probe: Box<dyn Fn(&str, u16) -> Option<String> + Send + Sync>,
    probe_target: Mutex<(ProcessLookup, u16)>,
    process: Mutex<Option<String>>,
    handlers: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

struct Conns {
    open: AtomicUsize,
    last_idle: Mutex<Instant>,
}

impl Conns {
    fn new(start: Instant) -> Self {
        Self { open: AtomicUsize::new(0), last_idle: Mutex::new(start) }
    }

    fn open(&self) -> usize {
        self.open.load(Ordering::Relaxed)
    }

    fn touch(&self, now: Instant) {
        *self.last_idle.lock().unwrap() = now;
    }

    fn opened(&self) {
        self.open.fetch_add(1, Ordering::Relaxed);
    }

    fn closed(&self, now: Instant) {
        let mut last = self.last_idle.lock().unwrap();
        if self.open.fetch_sub(1, Ordering::Relaxed) == 1 {
            *last = now;
        }
    }

    fn idle_since(&self) -> Option<Instant> {
        let last = self.last_idle.lock().unwrap();
        (self.open.load(Ordering::Relaxed) == 0).then_some(*last)
    }
}

struct Inner {
    bridge: Option<Arc<Mutex<Bridge>>>,
    state: ForwardState,
}

#[derive(Default)]
struct Notes {
    pending: Vec<String>,
    last: Option<String>,
}

impl Notes {
    fn push(&mut self, note: String) {
        if note.is_empty() || note == "bridge closed" {
            return;
        }
        if self.last.as_deref() == Some(note.as_str()) {
            return;
        }
        self.last = Some(note.clone());
        self.pending.push(note);
    }
}

impl Forward {
    pub fn start(spec: ForwardSpec) -> io::Result<Forward> {
        let ForwardSpec { bind, host_port, open, probe } = spec;
        let listener = bind_listener(bind, host_port)?;
        listener.set_nonblocking(true)?;
        let local_addr = listener.local_addr()?;

        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner { bridge: None, state: ForwardState::Connecting }),
            conns: Conns::new(Instant::now()),
            notes: Mutex::new(Notes::default()),
            route_label: Mutex::new(String::new()),
            dial: Mutex::new((String::new(), 0)),
            probe,
            probe_target: Mutex::new((ProcessLookup::None, 0)),
            process: Mutex::new(None),
            handlers: Mutex::new(Vec::new()),
        });
        let stop = Arc::new(AtomicBool::new(false));

        let supervisor = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || supervise(open, shared, stop))
        };
        let accept = {
            let shared = Arc::clone(&shared);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || accept_loop(listener, shared, stop))
        };

        Ok(Forward { local_addr, shared, stop, accept: Some(accept), supervisor: Some(supervisor) })
    }

    pub fn status(&self) -> ForwardStatus {
        let inner = self.shared.inner.lock().unwrap();
        ForwardStatus {
            local_addr: self.local_addr,
            route_label: self.shared.route_label.lock().unwrap().clone(),
            state: inner.state.clone(),
            open_conns: self.shared.conns.open(),
            idle_since: self.shared.conns.idle_since(),
            process: self.shared.process.lock().unwrap().clone(),
        }
    }

    pub fn drain_notes(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.notes.lock().unwrap().pending)
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.shared.inner.lock().unwrap().bridge = None;
        for handle in [self.accept.take(), self.supervisor.take()].into_iter().flatten() {
            let _ = handle.join();
        }
        for handle in std::mem::take(&mut *self.shared.handlers.lock().unwrap()) {
            let _ = handle.join();
        }
    }
}

fn bind_listener(bind: IpAddr, host_port: HostPort) -> io::Result<TcpListener> {
    let port = match host_port {
        HostPort::Fixed(port) => return TcpListener::bind(SocketAddr::new(bind, port)),
        HostPort::Prefer(port) => port,
    };
    if port != 0 {
        for p in port..=port.saturating_add(PREFER_SPAN - 1) {
            match TcpListener::bind(SocketAddr::new(bind, p)) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
                other => return other,
            }
        }
    }
    TcpListener::bind(SocketAddr::new(bind, 0))
}

fn accept_loop(listener: TcpListener, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((sock, _)) => {
                shared.conns.touch(Instant::now());
                if sock.set_nonblocking(false).is_err() {
                    continue;
                }
                let handle = {
                    let (shared, stop) = (Arc::clone(&shared), Arc::clone(&stop));
                    std::thread::spawn(move || handle_conn(sock, &shared, &stop))
                };
                let mut handlers = shared.handlers.lock().unwrap();
                handlers.retain(|h| !h.is_finished());
                handlers.push(handle);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(ACCEPT_POLL),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

fn handle_conn(sock: TcpStream, shared: &Arc<Shared>, stop: &Arc<AtomicBool>) {
    let _ = sock.set_nodelay(true);
    let deadline = Instant::now() + HANDSHAKE_WAIT;
    let bridge = loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let (bridge, state) = {
            let inner = shared.inner.lock().unwrap();
            (inner.bridge.clone(), inner.state.clone())
        };
        match (bridge, state) {
            (Some(bridge), _) => break bridge,
            (None, ForwardState::Error(reason)) => {
                shared.notes.lock().unwrap().push(format!("connection dropped: {reason}"));
                return;
            }
            (None, _) => {
                if Instant::now() >= deadline {
                    shared.notes.lock().unwrap().push("connection dropped: bridge not ready".into());
                    return;
                }
                std::thread::sleep(ACCEPT_POLL);
            }
        }
    };

    shared.conns.opened();
    let (host, port) = { shared.dial.lock().unwrap().clone() };
    let on_close = {
        let shared = Arc::clone(shared);
        move |reason: String| {
            shared.conns.closed(Instant::now());
            shared.notes.lock().unwrap().push(reason);
        }
    };
    let result = bridge.lock().unwrap().connect(sock, &host, port, on_close);
    if let Err(e) = result {
        shared.conns.closed(Instant::now());
        shared.notes.lock().unwrap().push(format!("connect failed: {e}"));
    }
}

fn supervise(open: Opener, shared: Arc<Shared>, stop: Arc<AtomicBool>) {
    while !stop.load(Ordering::Relaxed) {
        let gap = match try_spawn(&open, &shared, &stop) {
            SpawnOutcome::Serving(bridge) => {
                refresh_process(&shared, &bridge);
                wait_until_dead(&bridge, &shared, &stop);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let mismatch = bridge.lock().unwrap().is_mismatch();
                {
                    let mut inner = shared.inner.lock().unwrap();
                    inner.bridge = None;
                    inner.state = ForwardState::Connecting;
                }
                *shared.process.lock().unwrap() = None;
                drop(bridge);
                retry_gap(mismatch)
            }
            SpawnOutcome::Failed { mismatch } => retry_gap(mismatch),
        };
        sleep_interruptible(gap, &stop);
    }
}

enum SpawnOutcome {
    Serving(Arc<Mutex<Bridge>>),
    Failed { mismatch: bool },
}

fn retry_gap(mismatch: bool) -> Duration {
    if mismatch { MISMATCH_RETRY } else { RETRY }
}

fn try_spawn(open: &Opener, shared: &Arc<Shared>, stop: &Arc<AtomicBool>) -> SpawnOutcome {
    let (opened, bridge) = match open(stop) {
        Ok(opened) => opened,
        Err(_) if stop.load(Ordering::Relaxed) => return SpawnOutcome::Failed { mismatch: false },
        Err(reason) => {
            set_error(shared, reason);
            return SpawnOutcome::Failed { mismatch: false };
        }
    };
    *shared.route_label.lock().unwrap() = opened.label;
    *shared.dial.lock().unwrap() = (opened.host, opened.port);
    *shared.probe_target.lock().unwrap() = (opened.lookup, opened.port);
    match wait_handshake(&bridge, stop) {
        Handshake::Ok => {
            let bridge = Arc::new(Mutex::new(bridge));
            {
                let mut inner = shared.inner.lock().unwrap();
                inner.bridge = Some(Arc::clone(&bridge));
                inner.state = ForwardState::Active;
            }
            SpawnOutcome::Serving(bridge)
        }
        Handshake::Err(reason) => {
            let mismatch = bridge.is_mismatch();
            set_error(shared, reason);
            SpawnOutcome::Failed { mismatch }
        }
        Handshake::TimedOut => {
            let mismatch = bridge.is_mismatch();
            set_error(shared, "helper handshake timed out".into());
            SpawnOutcome::Failed { mismatch }
        }
        Handshake::Stopped => SpawnOutcome::Failed { mismatch: false },
    }
}

const HANDSHAKE_SLICE: Duration = Duration::from_millis(100);

enum Handshake {
    Ok,
    Err(String),
    TimedOut,
    Stopped,
}

fn wait_handshake(bridge: &Bridge, stop: &Arc<AtomicBool>) -> Handshake {
    let deadline = Instant::now() + HANDSHAKE_WAIT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Handshake::Stopped;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Handshake::TimedOut;
        }
        match bridge.outcome(HANDSHAKE_SLICE.min(remaining)) {
            Some(Ok(())) => return Handshake::Ok,
            Some(Err(reason)) => return Handshake::Err(reason),
            None => {}
        }
    }
}

fn set_error(shared: &Arc<Shared>, reason: String) {
    let mut inner = shared.inner.lock().unwrap();
    inner.state = ForwardState::Error(reason.clone());
    inner.bridge = None;
    drop(inner);
    *shared.process.lock().unwrap() = None;
    shared.notes.lock().unwrap().push(reason);
}

fn refresh_process(shared: &Arc<Shared>, bridge: &Arc<Mutex<Bridge>>) {
    let (lookup, port) = shared.probe_target.lock().unwrap().clone();
    let found = match lookup {
        ProcessLookup::Helper { container } => {
            helper_answer(|| bridge.lock().unwrap().listening(port, LOOKUP_TIMEOUT))
                .unwrap_or_else(|| (shared.probe)(&container, port))
        }
        ProcessLookup::Probe { container } => (shared.probe)(&container, port),
        ProcessLookup::None => None,
    };
    *shared.process.lock().unwrap() = found;
}

fn helper_answer(ask: impl FnOnce() -> io::Result<Vec<(u32, String)>>) -> Option<Option<String>> {
    match ask() {
        Ok(procs) => Some(format_procs(&procs)),
        Err(e) if e.kind() == io::ErrorKind::Unsupported => None,
        Err(_) => Some(None),
    }
}

fn wait_until_dead(bridge: &Arc<Mutex<Bridge>>, shared: &Arc<Shared>, stop: &Arc<AtomicBool>) {
    let mut next_probe = Instant::now() + PROBE_REFRESH;
    while !stop.load(Ordering::Relaxed) && !bridge.lock().unwrap().is_done() {
        if Instant::now() >= next_probe {
            refresh_process(shared, bridge);
            next_probe = Instant::now() + PROBE_REFRESH;
        }
        std::thread::sleep(ACCEPT_POLL);
    }
}

fn sleep_interruptible(dur: Duration, stop: &Arc<AtomicBool>) {
    let deadline = Instant::now() + dur;
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(ACCEPT_POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::Ipv4Addr;

    const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

    #[test]
    fn retry_gap_is_short_unless_a_mismatch() {
        assert_eq!(retry_gap(false), RETRY);
        assert_eq!(retry_gap(true), MISMATCH_RETRY);
        assert!(MISMATCH_RETRY > RETRY);
    }

    #[test]
    fn helper_answer_table() {
        let err = |kind| move || Err(io::Error::new(kind, "x"));
        assert_eq!(helper_answer(|| Ok(vec![(412, "node".into())])), Some(Some("node (pid 412)".into())));
        assert_eq!(helper_answer(|| Ok(Vec::new())), Some(None));
        assert_eq!(helper_answer(err(io::ErrorKind::Unsupported)), None);
        assert_eq!(helper_answer(err(io::ErrorKind::TimedOut)), Some(None));
        assert_eq!(helper_answer(err(io::ErrorKind::BrokenPipe)), Some(None));
    }

    #[test]
    fn local_opener_lookup_follows_the_process_container() {
        let route = |process_container: &str| Route {
            container: "c".into(),
            arch: None,
            host: "127.0.0.1".into(),
            port: 80,
            label: "x:80".into(),
            process_container: process_container.into(),
            agent: true,
        };
        assert_eq!(lookup_for(&route("c")), ProcessLookup::Helper { container: "c".into() });
        assert_eq!(lookup_for(&route("svc")), ProcessLookup::Probe { container: "svc".into() });
        let open = local_opener(Box::new(|| Err("no running container".into())));
        assert_eq!(open(&AtomicBool::new(false)).err().as_deref(), Some("no running container"));
    }

    #[test]
    fn idle_since_is_none_while_open_and_resets_on_accept_and_last_close() {
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        let c = Conns::new(t0);
        assert_eq!((c.open(), c.idle_since()), (0, Some(t0)), "never had one: the start");
        c.touch(at(1));
        c.opened();
        c.opened();
        assert_eq!((c.open(), c.idle_since()), (2, None));
        c.closed(at(2));
        assert_eq!(c.idle_since(), None, "one still open");
        c.closed(at(3));
        assert_eq!(c.idle_since(), Some(at(3)), "the last close");
        c.touch(at(4));
        assert_eq!(c.idle_since(), Some(at(4)));
    }

    #[test]
    fn notes_drop_empty_bridge_closed_and_consecutive_dupes() {
        let mut n = Notes::default();
        n.push(String::new());
        n.push("bridge closed".into());
        n.push("connection refused (127.0.0.1:3000)".into());
        n.push("connection refused (127.0.0.1:3000)".into());
        n.push("no such host db".into());
        n.push("connection refused (127.0.0.1:3000)".into());
        assert_eq!(
            n.pending,
            vec![
                "connection refused (127.0.0.1:3000)".to_string(),
                "no such host db".into(),
                "connection refused (127.0.0.1:3000)".into(),
            ]
        );
    }

    #[test]
    fn prefer_walks_up_when_taken() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        if port > u16::MAX - PREFER_SPAN {
            return;
        }
        let listener = bind_listener(LOOPBACK, HostPort::Prefer(port)).unwrap();
        let got = listener.local_addr().unwrap().port();
        assert!(got > port && got < port + PREFER_SPAN, "{port} taken, bound {got}");
    }

    #[test]
    fn prefer_uses_the_requested_port_when_free() {
        for _ in 0..20 {
            let port = {
                let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                l.local_addr().unwrap().port()
            };
            let listener = bind_listener(LOOPBACK, HostPort::Prefer(port)).unwrap();
            if listener.local_addr().unwrap().port() == port {
                return;
            }
        }
        panic!("Prefer never bound the requested port in 20 attempts");
    }

    #[test]
    fn fixed_errors_when_the_port_is_taken() {
        let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        let err = bind_listener(LOOPBACK, HostPort::Fixed(port)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn failing_resolve_surfaces_error_and_drops_cleanly() {
        let forward = Forward::start(ForwardSpec {
            bind: LOOPBACK,
            host_port: HostPort::Prefer(0),
            open: local_opener(Box::new(|| Err("no running container for service redis".into()))),
            probe: no_probe(),
        })
        .unwrap();
        let addr = forward.status().local_addr;
        assert_eq!(addr.ip(), LOOPBACK);
        let started = forward.status().idle_since.expect("idle from the start");

        let mut errored = false;
        for _ in 0..200 {
            if let ForwardState::Error(reason) = forward.status().state {
                assert!(reason.contains("redis"), "{reason}");
                errored = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(errored, "state never reached Error");

        let mut c = TcpStream::connect(addr).unwrap();
        let mut buf = [0u8; 1];
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(c.read(&mut buf).unwrap(), 0, "connection closed during outage");
        let mut noted = false;
        for _ in 0..200 {
            if forward.drain_notes().iter().any(|n| n.contains("redis")) {
                noted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(noted, "no note for the dropped connection");
        assert!(forward.status().idle_since.unwrap() > started);
        drop(forward);
    }

    #[test]
    fn failing_opener_surfaces_error_and_drops_promptly() {
        let calls = Arc::new(AtomicUsize::new(0));
        let open: Opener = {
            let calls = Arc::clone(&calls);
            Box::new(move |_| {
                calls.fetch_add(1, Ordering::Relaxed);
                Err("ssh: connect to host box: Connection refused".into())
            })
        };
        let forward =
            Forward::start(ForwardSpec { bind: LOOPBACK, host_port: HostPort::Prefer(0), open, probe: no_probe() }).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !matches!(forward.status().state, ForwardState::Error(_)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(forward.status().state, ForwardState::Error("ssh: connect to host box: Connection refused".into()));
        assert_eq!(forward.drain_notes(), ["ssh: connect to host box: Connection refused"]);
        assert_eq!(forward.status().process, None);
        let started = Instant::now();
        drop(forward);
        assert!(started.elapsed() < Duration::from_secs(1), "drop took {:?}", started.elapsed());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn drop_stops_a_blocking_opener() {
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let (stopped_tx, stopped) = std::sync::mpsc::channel();
        let open: Opener = {
            let (entered_tx, stopped_tx) = (Mutex::new(entered_tx), Mutex::new(stopped_tx));
            Box::new(move |stop| {
                let _ = entered_tx.lock().unwrap().send(());
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                let _ = stopped_tx.lock().unwrap().send(());
                Err("stopped".into())
            })
        };
        let forward =
            Forward::start(ForwardSpec { bind: LOOPBACK, host_port: HostPort::Prefer(0), open, probe: no_probe() }).unwrap();
        entered.recv_timeout(Duration::from_secs(5)).expect("opener called");
        assert_eq!(forward.status().state, ForwardState::Connecting);
        let shared = Arc::clone(&forward.shared);
        let started = Instant::now();
        drop(forward);
        assert!(started.elapsed() < Duration::from_secs(1), "drop took {:?}", started.elapsed());
        stopped.try_recv().expect("the opener saw stop before drop returned");
        assert!(shared.notes.lock().unwrap().pending.is_empty(), "no note for a stopped open");
        assert_eq!(shared.inner.lock().unwrap().state, ForwardState::Connecting);
    }

    use crate::devsbd::{install, Arch};
    use std::process::Command;

    fn ok(cmd: &mut Command) -> bool {
        matches!(cmd.output(), Ok(o) if o.status.success())
    }

    fn loopback_route(container: String, arch: Arch, port: u16) -> Opener {
        local_opener(Box::new(move || {
            Ok(Route {
                container: container.clone(),
                arch: Some(arch),
                host: "127.0.0.1".into(),
                port,
                label: format!("test:{port}"),
                process_container: container.clone(),
                agent: true,
            })
        }))
    }

    fn no_probe() -> Box<dyn Fn(&str, u16) -> Option<String> + Send + Sync> {
        Box::new(|_, _| None)
    }

    fn wait_active(forward: &Forward) -> bool {
        for _ in 0..300 {
            if forward.status().state == ForwardState::Active {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    #[test_utils::docker_test(helper)]
    fn forwards_to_a_loopback_echo_server_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-fwd-echo-{stamp}");
        let serve = "busybox nc -lk -s 127.0.0.1 -p 8080 -e cat";
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sh", "-c", serve])));
            let arch = install(&name, None).unwrap();

            let forward = Forward::start(ForwardSpec {
                bind: LOOPBACK,
                host_port: HostPort::Prefer(0),
                open: loopback_route(name.clone(), arch, 8080),
                probe: no_probe(),
            })
            .unwrap();
            assert!(wait_active(&forward), "forward never became Active: {:?}", forward.status().state);
            let addr = forward.status().local_addr;

            let small = || -> io::Result<bool> {
                let mut c = TcpStream::connect(addr)?;
                c.set_read_timeout(Some(Duration::from_secs(5)))?;
                c.write_all(b"ping\n")?;
                let mut buf = [0u8; 5];
                c.read_exact(&mut buf)?;
                Ok(&buf == b"ping\n")
            };
            let mut round_tripped = false;
            for _ in 0..40 {
                if matches!(small(), Ok(true)) {
                    round_tripped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            assert!(round_tripped, "small echo did not round-trip");

            const N: usize = 20 << 20;
            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            let mut w = c.try_clone().unwrap();
            let writer = std::thread::spawn(move || {
                let mut off = 0;
                let mut buf = vec![0u8; 64 * 1024];
                while off < N {
                    let len = buf.len().min(N - off);
                    for (j, b) in buf[..len].iter_mut().enumerate() {
                        *b = (off + j) as u8;
                    }
                    w.write_all(&buf[..len]).unwrap();
                    off += len;
                }
                w.shutdown(std::net::Shutdown::Write).unwrap();
            });
            let mut got = 0;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = c.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                for (j, &b) in buf[..n].iter().enumerate() {
                    assert_eq!(b, (got + j) as u8, "byte {} differs", got + j);
                }
                got += n;
            }
            writer.join().unwrap();
            assert_eq!(got, N, "20 MiB echoed intact");

            let handles: Vec<_> = (0..8)
                .map(|i| {
                    std::thread::spawn(move || {
                        let msg = format!("hello-{i}\n");
                        let mut c = TcpStream::connect(addr).unwrap();
                        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                        c.write_all(msg.as_bytes()).unwrap();
                        let mut buf = vec![0u8; msg.len()];
                        c.read_exact(&mut buf).unwrap();
                        assert_eq!(buf, msg.as_bytes());
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            drop(forward);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn listening_process_comes_from_the_helper_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-fwd-procs-{stamp}");
        let serve = "busybox nc -lk -s 127.0.0.1 -p 8080 -e cat";
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sh", "-c", serve])));
            let arch = install(&name, None).unwrap();
            let fallback = || -> Box<dyn Fn(&str, u16) -> Option<String> + Send + Sync> {
                Box::new(|container, _| Some(format!("fallback in {container}")))
            };
            let process_of = |forward: &Forward| {
                let deadline = Instant::now() + PROBE_REFRESH + Duration::from_secs(5);
                loop {
                    if let Some(p) = forward.status().process {
                        return Some(p);
                    }
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            };

            let direct = Forward::start(ForwardSpec {
                bind: LOOPBACK,
                host_port: HostPort::Prefer(0),
                open: loopback_route(name.clone(), arch, 8080),
                probe: fallback(),
            })
            .unwrap();
            assert!(wait_active(&direct), "forward never became Active: {:?}", direct.status().state);
            let found = process_of(&direct).ok_or("listening process never found")?;
            assert!(found.contains(" (pid ") && !found.contains("fallback"), "{found}");
            assert_eq!(crate::commands::port::listening_procs(&name, 8080), None, "lsof path can't tell");
            drop(direct);

            let elsewhere = {
                let name = name.clone();
                Box::new(move || {
                    Ok(Route {
                        container: name.clone(),
                        arch: Some(arch),
                        host: "127.0.0.1".into(),
                        port: 8080,
                        label: "test:8080 (via)".into(),
                        process_container: "svc-container".into(),
                        agent: true,
                    })
                })
            };
            let via = Forward::start(ForwardSpec {
                bind: LOOPBACK,
                host_port: HostPort::Prefer(0),
                open: local_opener(elsewhere),
                probe: fallback(),
            })
            .unwrap();
            assert!(wait_active(&via), "forward never became Active: {:?}", via.status().state);
            assert_eq!(process_of(&via).as_deref(), Some("fallback in svc-container"));
            drop(via);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn forward_to_a_closed_port_notes_refused_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-fwd-closed-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            let forward = Forward::start(ForwardSpec {
                bind: LOOPBACK,
                host_port: HostPort::Prefer(0),
                open: loopback_route(name.clone(), arch, 9),
                probe: no_probe(),
            })
            .unwrap();
            assert!(wait_active(&forward), "forward never became Active: {:?}", forward.status().state);
            let addr = forward.status().local_addr;

            let mut c = TcpStream::connect(addr).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut buf = [0u8; 1];
            assert_eq!(c.read(&mut buf).unwrap(), 0, "refused dial closes the client");

            let mut refused = false;
            for _ in 0..200 {
                if forward.drain_notes().iter().any(|n| n.contains("refused")) {
                    refused = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(refused, "no note mentioning refused");
            drop(forward);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn forward_heals_after_a_container_restart_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-fwd-heal-{stamp}");
        let serve = "busybox nc -lk -s 127.0.0.1 -p 8080 -e cat";
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        let echo_ok = |addr: SocketAddr| -> bool {
            for _ in 0..40 {
                if let Ok(mut c) = TcpStream::connect(addr) {
                    let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                    if c.write_all(b"ping\n").is_ok() {
                        let mut buf = [0u8; 5];
                        if matches!(c.read_exact(&mut buf), Ok(())) && &buf == b"ping\n" {
                            return true;
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            false
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sh", "-c", serve])));
            let arch = install(&name, None).unwrap();
            let forward = Forward::start(ForwardSpec {
                bind: LOOPBACK,
                host_port: HostPort::Prefer(0),
                open: loopback_route(name.clone(), arch, 8080),
                probe: no_probe(),
            })
            .unwrap();
            assert!(wait_active(&forward), "forward never became Active: {:?}", forward.status().state);
            let addr = forward.status().local_addr;
            assert!(echo_ok(addr), "echo before restart");

            assert!(ok(crate::test_support::runtime_cmd().args(["restart", "-t", "1", &name])));
            assert!(echo_ok(addr), "echo after restart (healed)");
            assert_eq!(forward.status().state, ForwardState::Active, "back to Active");
            drop(forward);
            Ok(())
        })
    }
}
