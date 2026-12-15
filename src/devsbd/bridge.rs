//! Host half of the ssh-agent relay (docs/architecture/helper/bridges.md): runs
//! `exec -i <c> devsbd bridge` and serves the streams it carries, connecting
//! each `Open` to the host agent. Owners: `devsandbox serve` (one per running
//! instance, docs/architecture/daemon/host-poll.md; CLI commands ask it through `bridges.ensure`) and
//! the forwarder engine (`spawn_for`, or `attach` to a child it spawned).
//! The daemon's bridges also take the container's `devsbd notify` records and
//! serve its control requests (`devsbd ensure|ls|stop|rm|…`: children, their
//! runs, branches, events, threads; `control::Op::ALL`) (docs/architecture/automations/dispatchers.md).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::mux::{self, Conn, Mux};
use super::control::{self, Request, Response, Status};
use super::proto::caps;
use super::agent_filter::{self, Gate};
use super::{notify, proto, relay_mode, BIN};
use crate::runtime::backend;
use crate::state::{Instance, State};

pub enum Transport {
    Child(Child),
    Stream(UnixStream),
}

impl From<Child> for Transport {
    fn from(child: Child) -> Self {
        Transport::Child(child)
    }
}

impl From<UnixStream> for Transport {
    fn from(stream: UnixStream) -> Self {
        Transport::Stream(stream)
    }
}

impl Transport {
    fn kill(&mut self) {
        match self {
            Transport::Child(child) => {
                let _ = child.kill();
            }
            Transport::Stream(stream) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    fn exit_code(&mut self) -> Option<i32> {
        match self {
            Transport::Child(child) => child.wait().ok().and_then(|s| s.code()),
            Transport::Stream(_) => None,
        }
    }
}

pub struct Bridge {
    child: Arc<Mutex<Transport>>,
    done: Arc<AtomicBool>,
    mismatch: Arc<AtomicBool>,
    handshake: mpsc::Receiver<Result<(), String>>,
    forward: Arc<OnceLock<Forward>>,
    label: String,
    brokered: Option<Arc<AtomicUsize>>,
    writing: Option<Arc<AtomicUsize>>,
    wrote: Option<Arc<AtomicBool>>,
    held: Arc<AtomicUsize>,
    quiet: Arc<Mutex<bool>>,
}

struct Forward {
    mux: Arc<Mux>,
    peer_caps: u32,
}

impl Bridge {
    pub fn outcome(&self, timeout: Duration) -> Option<Result<(), String>> {
        self.handshake.recv_timeout(timeout).ok()
    }

    pub fn is_done(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    pub fn is_mismatch(&self) -> bool {
        self.mismatch.load(Ordering::Relaxed)
    }

    #[allow(dead_code, reason = "tests only: the forwarder learns caps through `connect`'s `Unsupported`")]
    pub fn peer_caps(&self) -> Option<u32> {
        self.forward.get().map(|f| f.peer_caps)
    }

    pub fn connect(
        &self,
        conn: impl Into<Conn>,
        host: &str,
        port: u16,
        on_close: impl FnOnce(String) + Send + 'static,
    ) -> std::io::Result<u32> {
        let Some(forward) = self.forward.get() else {
            let kind = if self.is_done() {
                std::io::ErrorKind::BrokenPipe
            } else {
                std::io::ErrorKind::NotConnected
            };
            let msg = if self.is_done() { "bridge is not running" } else { "bridge handshake not done" };
            return Err(std::io::Error::new(kind, msg));
        };
        if self.is_done() {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "bridge is not running"));
        }
        if forward.peer_caps & caps::TCP_FORWARD == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("helper in {} is outdated (no port forwarding): restart the instance", self.label),
            ));
        }
        forward.mux.connect(conn, host, port, on_close)
    }

    pub fn listening(&self, port: u16, timeout: Duration) -> std::io::Result<Vec<(u32, String)>> {
        let Some(forward) = self.forward.get().filter(|_| !self.is_done()) else {
            return Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "bridge is not running"));
        };
        if forward.peer_caps & caps::PORT_INFO == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "helper has no port lookup"));
        }
        forward.mux.port_query(port, timeout)
    }

    pub fn quiesce(&self) {
        let mut quiet = self.quiet.lock().unwrap_or_else(|e| e.into_inner());
        *quiet = true;
        if let Some(forward) = self.forward.get() {
            let _ = forward.mux.send(&proto::Frame::Caps(0));
        }
    }

    pub fn open_streams(&self) -> usize {
        if self.is_done() {
            return 0;
        }
        self.brokered.as_ref().map_or(0, |b| b.load(Ordering::Acquire)) + self.held.load(Ordering::Acquire)
    }

    pub fn writing(&self) -> usize {
        self.writing.as_ref().map_or(0, |w| w.load(Ordering::Acquire))
    }

    pub fn flush_writes(&self, timeout: Duration) {
        if self.wrote.as_ref().is_some_and(|w| w.swap(false, Ordering::AcqRel)) {
            let _ = self.listening(0, timeout);
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        child.kill();
        let _ = child.exit_code();
    }
}

const MAX_AGENTS: usize = 8;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AgentCandidates {
    recent: Vec<PathBuf>,
}

impl AgentCandidates {
    pub fn report(&mut self, path: PathBuf) {
        self.recent.retain(|p| *p != path);
        self.recent.insert(0, path);
        self.recent.truncate(MAX_AGENTS);
    }

    pub fn pick(
        &self,
        relays: Vec<PathBuf>,
        fallback: Option<PathBuf>,
        live: impl Fn(&Path) -> bool,
    ) -> Option<PathBuf> {
        self.recent.iter().cloned().chain(relays).chain(fallback).find(|p| live(p))
    }
}

static AGENTS: Mutex<AgentCandidates> = Mutex::new(AgentCandidates { recent: Vec::new() });

pub fn report_agent(path: PathBuf) {
    AGENTS.lock().unwrap_or_else(|e| e.into_inner()).report(path);
}

#[cfg(test)]
pub fn reported_agents() -> Vec<PathBuf> {
    AGENTS.lock().unwrap_or_else(|e| e.into_inner()).recent.clone()
}

pub fn own_agent() -> Option<PathBuf> {
    std::env::var_os("SSH_AUTH_SOCK").filter(|s| !s.is_empty()).map(PathBuf::from)
}

fn agent_live(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

pub fn host_agent() -> Option<PathBuf> {
    let candidates = AGENTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let relays = crate::serve::endpoint::socket_dir()
        .map(|dir| crate::serve::endpoint::agent_sockets(&dir))
        .unwrap_or_default();
    candidates.pick(relays, own_agent(), agent_live)
}

pub fn has_host_agent() -> bool {
    host_agent().is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notification {
    pub instance: String,
    pub instance_id: String,
    pub message: notify::Message,
}

pub type Sink = Arc<dyn Fn(Notification) -> Result<(), String> + Send + Sync>;

pub type ControlHandler = Arc<dyn Fn(&str, &Request) -> Response + Send + Sync>;

pub type FollowHandler = Arc<dyn Fn(&str, &Request, &mut dyn Write) + Send + Sync>;

pub type AccessHandler = Arc<dyn Fn(&str, &Request, &mut dyn Write) + Send + Sync>;

pub type PlacedWait = Arc<dyn Fn(&Instance, &Request, &mut dyn Write) + Send + Sync>;

type Asks = Arc<crate::broker::asks::Registry>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub instance: String,
    pub instance_id: String,
}

pub trait Broker: Send + Sync {
    fn serve(&self, caller: &Caller, header: proto::ProxyHeader, stream: UnixStream);

    fn drain(&self) {}
}

#[derive(Clone)]
struct Services {
    instance: String,
    instance_id: String,
    sink: Sink,
    control: ControlHandler,
    follow: FollowHandler,
    access: AccessHandler,
    handlers: Arc<AtomicUsize>,
    broker: Option<Arc<dyn Broker>>,
    brokered: Arc<AtomicUsize>,
    writing: Arc<AtomicUsize>,
    wrote: Arc<AtomicBool>,
}

impl Services {
    fn new(instance: String, instance_id: String, sink: Sink, control: ControlHandler) -> Services {
        let follow: FollowHandler = Arc::new(dispatch_follow);
        Services {
            instance,
            instance_id,
            sink,
            control,
            follow,
            access: access_wait(None),
            handlers: Arc::default(),
            broker: None,
            brokered: Arc::default(),
            writing: Arc::default(),
            wrote: Arc::default(),
        }
    }
}

const MAX_HANDLERS: usize = 8;

const MAX_BROKER_HANDLERS: usize = 128;

struct HandlerSlot(Arc<AtomicUsize>);

impl HandlerSlot {
    fn acquire(count: &Arc<AtomicUsize>, max: usize) -> Option<HandlerSlot> {
        count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < max).then_some(n + 1))
            .ok()
            .map(|_| HandlerSlot(Arc::clone(count)))
    }
}

impl Drop for HandlerSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn own_caps(has_agent: bool, has_sink: bool, has_broker: bool) -> u32 {
    let agent = if has_agent { caps::SSH_AGENT } else { 0 };
    let sink = if has_sink { caps::NOTIFY | caps::CONTROL } else { 0 };
    let broker = if has_sink && has_broker { caps::HTTP_PROXY } else { 0 };
    agent | sink | broker
}

const CONTROL_READ_TIMEOUT: Duration = Duration::from_secs(30);

const FOLLOW_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

fn dispatch_control(key: &str, req: &Request) -> Response {
    use crate::commands::dispatch;
    static LOCK: Mutex<()> = Mutex::new(());
    let _in_flight = InFlight::enter();
    if !writes_state(req.op) || !dispatch::declares_dispatcher(key) {
        return dispatch::handle(key, req);
    }
    let _serial = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    dispatch::handle(key, req)
}

fn dispatch_follow(key: &str, req: &Request, out: &mut dyn Write) {
    let _in_flight = InFlight::enter();
    crate::commands::dispatch::follow(key, req, out)
}

fn access_wait(asks: Option<Asks>) -> AccessHandler {
    Arc::new(move |instance_id: &str, req: &Request, out: &mut dyn Write| {
        let _in_flight = InFlight::enter();
        crate::broker::asks::serve_wait(asks.as_deref(), instance_id, req, out, control::FOLLOW_PING)
    })
}

fn access_on_placer(wait: PlacedWait, info: Instance) -> AccessHandler {
    Arc::new(move |_: &str, req: &Request, out: &mut dyn Write| {
        let _in_flight = InFlight::enter();
        wait(&info, req, out)
    })
}

fn access_handler(info: &Instance, asks: Option<&Asks>, on_placer: Option<&PlacedWait>) -> AccessHandler {
    match (&info.placement, on_placer) {
        (Some(_), Some(wait)) => access_on_placer(Arc::clone(wait), info.clone()),
        _ => access_wait(asks.cloned()),
    }
}

static CONTROL_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

pub fn control_in_flight() -> usize {
    CONTROL_IN_FLIGHT.load(Ordering::Acquire)
}

struct InFlight;

impl InFlight {
    fn enter() -> InFlight {
        CONTROL_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        InFlight
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        CONTROL_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

fn writes_state(op: crate::devsbd::control::Op) -> bool {
    use crate::devsbd::control::Op;
    matches!(op, Op::Ensure | Op::Stop | Op::Rm | Op::Done)
}

const NOTIFY_SLACK: usize = 1024;

const NOTIFY_READ_TIMEOUT: Duration = Duration::from_secs(30);

const NOTIFY_REPLY_BAD: &[u8] = b"bad record";

fn open_stream(
    channel: u8,
    agent: Option<&impl Fn() -> Option<PathBuf>>,
    gate: Option<&Arc<Gate>>,
    services: Option<&Services>,
    held: &Arc<AtomicUsize>,
) -> Result<Conn, &'static str> {
    if channel == proto::channel::SSH_AGENT {
        return open_agent(agent, gate, held).ok_or("");
    }
    let Some(to) = services else { return Err("") };
    let (slots, max) = match channel {
        proto::channel::NOTIFY | proto::channel::CONTROL => (&to.handlers, MAX_HANDLERS),
        proto::channel::HTTP_PROXY if to.broker.is_some() => (&to.brokered, MAX_BROKER_HANDLERS),
        _ => return Err(""),
    };
    let slot = HandlerSlot::acquire(slots, max).ok_or(proto::REFUSED_BUSY)?;
    let (ours, theirs) = UnixStream::pair().map_err(|_| "")?;
    let held = ours.try_clone().map_err(|_| "")?;
    let writing = (channel == proto::channel::CONTROL).then(|| Held::enter(&to.writing));
    let to = to.clone();
    std::thread::spawn(move || {
        match (channel, writing) {
            (_, Some(writing)) => handle_control(ours, &to, writing),
            (proto::channel::NOTIFY, None) => handle_notify(ours, &to),
            _ => handle_proxy(ours, &to),
        }
        drop(slot);
        drop(held);
    });
    Ok(theirs.into())
}

fn open_agent(agent: Option<&impl Fn() -> Option<PathBuf>>, gate: Option<&Arc<Gate>>, held: &Arc<AtomicUsize>) -> Option<Conn> {
    let host = UnixStream::connect(agent?()?).ok()?;
    let (ours, theirs) = UnixStream::pair().ok()?;
    let (gate, held) = (gate.cloned(), Held::enter(held));
    std::thread::spawn(move || {
        match gate {
            Some(gate) => gate.serve(ours, host),
            None => crate::serve::fleet::route::splice(ours, host),
        }
        drop(held);
    });
    Some(theirs.into())
}

fn handle_control(mut conn: UnixStream, to: &Services, writing: Held) {
    let _ = conn.set_read_timeout(Some(CONTROL_READ_TIMEOUT));
    let mut buf = Vec::new();
    if (&conn).take(control::MAX_REQUEST as u64 + 1).read_to_end(&mut buf).is_err() {
        return;
    }
    let decoded = match buf.len() > control::MAX_REQUEST {
        true => Err(format!("request longer than {} bytes", control::MAX_REQUEST)),
        false => std::str::from_utf8(&buf).map_err(|e| e.to_string()).and_then(control::decode_request).map_err(|e| format!("bad request: {e}")),
    };
    let req = match decoded {
        Ok(req) if writes_state(req.op) => {
            let resp = (to.control)(&to.instance, &req);
            if conn.write_all(control::encode_response(&resp).as_bytes()).is_ok() && conn.shutdown(std::net::Shutdown::Write).is_ok() {
                let _ = (&conn).read_to_end(&mut Vec::new());
            }
            to.wrote.store(true, Ordering::Release);
            return drop(writing);
        }
        other => {
            drop(writing);
            other
        }
    };
    let resp = match req {
        Ok(req) if req.op == control::Op::Subscribe => {
            let _ = conn.set_write_timeout(Some(FOLLOW_WRITE_TIMEOUT));
            return (to.follow)(&to.instance, &req, &mut conn);
        }
        Ok(req) if req.op == control::Op::AccessWait => {
            let _ = conn.set_write_timeout(Some(FOLLOW_WRITE_TIMEOUT));
            return (to.access)(&to.instance_id, &req, &mut conn);
        }
        Ok(req) => (to.control)(&to.instance, &req),
        Err(why) => Response::new(Status::Usage, why),
    };
    let _ = conn.write_all(control::encode_response(&resp).as_bytes());
}

const PROXY_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

fn handle_proxy(conn: UnixStream, to: &Services) {
    let Some(broker) = &to.broker else { return };
    let _ = conn.set_read_timeout(Some(PROXY_HEADER_TIMEOUT));
    let Ok(header) = proto::ProxyHeader::read(&mut &conn) else { return };
    let _ = conn.set_read_timeout(None);
    let caller = Caller { instance: to.instance.clone(), instance_id: to.instance_id.clone() };
    broker.serve(&caller, header, conn);
}

fn handle_notify(mut conn: UnixStream, to: &Services) {
    let _ = conn.set_read_timeout(Some(NOTIFY_READ_TIMEOUT));
    let limit = notify::MAX_RECORD + NOTIFY_SLACK;
    let mut buf = Vec::new();
    if (&conn).take(limit as u64 + 1).read_to_end(&mut buf).is_err() || buf.len() > limit {
        return;
    }
    let decoded = std::str::from_utf8(&buf).map_err(|e| e.to_string()).and_then(notify::decode);
    let Ok(message) = decoded else {
        let _ = conn.write_all(NOTIFY_REPLY_BAD);
        return;
    };
    let n = Notification {
        instance: to.instance.clone(),
        instance_id: to.instance_id.clone(),
        message,
    };
    if (to.sink)(n).is_ok() {
        let _ = conn.write_all(notify::REPLY_OK);
    }
}

#[allow(clippy::too_many_arguments, reason = "a managed bridge takes each optional host service the daemon wires in")]
fn spawn_managed(
    key: &str,
    info: &Instance,
    with_agent: bool,
    sink: Option<&Sink>,
    broker: Option<&Arc<dyn Broker>>,
    asks: Option<&Asks>,
    on_placer: Option<&PlacedWait>,
    log: Option<fn(&str)>,
    observe: Observer,
) -> Option<Bridge> {
    let hash = info.devsbd_arch.and_then(super::hash).unwrap_or_default();
    let notify = sink.map(|s| Services {
        broker: broker.cloned(),
        access: access_handler(info, asks, on_placer),
        ..Services::new(key.to_string(), info.instance_id.clone(), Arc::clone(s), Arc::new(dispatch_control))
    });
    if with_agent {
        let gate = Gate::for_instance(info, refusal_report(key, &info.instance_id, sink, log)).map(Arc::new);
        spawn_observed(&info.container, hash, Some(host_agent), gate, notify, Some(observe))
    } else {
        let none: Option<fn() -> Option<PathBuf>> = None;
        spawn_observed(&info.container, hash, none, None, notify, Some(observe))
    }
}

fn refusal_report(key: &str, instance_id: &str, sink: Option<&Sink>, log: Option<fn(&str)>) -> agent_filter::Report {
    let (key, instance_id, sink) = (key.to_string(), instance_id.to_string(), sink.cloned());
    Arc::new(move |msg: String| {
        if let Some(log) = log {
            log(&format!("{key}: {msg}"));
        }
        if let Some(sink) = &sink {
            let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
            let record = notify::Record { level: notify::Level::Warn, key: Some("ssh-agent".into()), link: None, msg, at };
            let _ = sink(Notification {
                instance: key.clone(),
                instance_id: instance_id.clone(),
                message: notify::Message::Notify(record),
            });
        }
    })
}

#[cfg(test)]
pub(crate) fn spawn_brokered(key: &str, info: &Instance, broker: Arc<dyn Broker>) -> Option<Bridge> {
    let hash = info.devsbd_arch.and_then(super::hash).unwrap_or_default();
    let sink: Sink = Arc::new(|_| Ok(()));
    let control: ControlHandler = Arc::new(|_: &str, _: &Request| Response::new(Status::Usage, "not served"));
    let services =
        Services { broker: Some(broker), ..Services::new(key.to_string(), info.instance_id.clone(), sink, control) };
    let none: Option<fn() -> Option<PathBuf>> = None;
    spawn_with(&info.container, hash, none, Some(services))
}


pub fn spawn_for(container: &str, hash: &str, with_agent: bool) -> Option<Bridge> {
    if with_agent {
        spawn_with(container, hash, Some(host_agent), None)
    } else {
        let none: Option<fn() -> Option<PathBuf>> = None;
        spawn_with(container, hash, none, None)
    }
}

fn spawn_with(
    container: &str,
    hash: &str,
    agent: Option<impl Fn() -> Option<PathBuf> + Send + 'static>,
    notify: Option<Services>,
) -> Option<Bridge> {
    spawn_observed(container, hash, agent, None, notify, None)
}

type OnLink = Box<dyn Fn(&Arc<Mux>, u32, &Arc<AtomicUsize>) + Send>;

struct Observer {
    on_status: Box<dyn Fn(BridgeStatus) + Send>,
    on_link: OnLink,
}

impl Observer {
    fn status(&self, status: BridgeStatus) {
        (self.on_status)(status)
    }

    fn link(&self, mux: &Arc<Mux>, caps: u32, held: &Arc<AtomicUsize>) {
        (self.on_link)(mux, caps, held)
    }
}

#[derive(Clone)]
pub struct Link {
    pub mux: Arc<Mux>,
    pub caps: u32,
    pub attach: u64,
    pub held: Arc<AtomicUsize>,
}

pub struct Held(Arc<AtomicUsize>);

impl Held {
    fn enter(count: &Arc<AtomicUsize>) -> Held {
        count.fetch_add(1, Ordering::AcqRel);
        Held(Arc::clone(count))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Link {
    pub fn hold(&self) -> Held {
        Held::enter(&self.held)
    }

    pub fn open_rpc(&self, on_close: impl FnOnce(String) + Send + 'static) -> std::io::Result<(u32, Conn)> {
        if self.caps & caps::RPC == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "helper has no RPC: restart the instance"));
        }
        self.mux.open_host(proto::channel::RPC, on_close)
    }
}

fn spawn_observed(
    container: &str,
    hash: &str,
    agent: Option<impl Fn() -> Option<PathBuf> + Send + 'static>,
    gate: Option<Arc<Gate>>,
    notify: Option<Services>,
    observe: Option<Observer>,
) -> Option<Bridge> {
    let mut child = bridge_command(container)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    Some(attach_with(child.into(), stdin, stdout, stderr, hash, container, None, agent, gate, notify, observe))
}

pub fn bridge_command(container: &str) -> Command {
    let mut cmd = Command::new(backend().bin());
    cmd.args(["exec", "-i", "-u", "root", container, BIN, "bridge"]);
    cmd
}

pub fn attach(
    child: impl Into<Transport>,
    stdin: impl Write + Send + 'static,
    stdout: impl Read + Send + 'static,
    stderr: impl Read + Send + 'static,
    hash: &str,
    label: &str,
    machine: Option<&str>,
) -> Bridge {
    let none: Option<fn() -> Option<PathBuf>> = None;
    attach_with(child.into(), stdin, stdout, stderr, hash, label, machine, none, None, None, None)
}

#[allow(clippy::too_many_arguments, reason = "the child's three streams, its labels and each optional host service, injectable for tests")]
fn attach_with(
    child: Transport,
    mut stdin: impl Write + Send + 'static,
    mut stdout: impl Read + Send + 'static,
    mut stderr: impl Read + Send + 'static,
    hash: &str,
    label: &str,
    machine: Option<&str>,
    agent: Option<impl Fn() -> Option<PathBuf> + Send + 'static>,
    gate: Option<Arc<Gate>>,
    notify: Option<Services>,
    observe: Option<Observer>,
) -> Bridge {
    let observe = observe.unwrap_or_else(|| Observer { on_status: Box::new(|_| {}), on_link: Box::new(|_, _, _| {}) });
    let brokered = notify.as_ref().map(|s| Arc::clone(&s.brokered));
    let writing = notify.as_ref().map(|s| Arc::clone(&s.writing));
    let wrote = notify.as_ref().map(|s| Arc::clone(&s.wrote));
    let held: Arc<AtomicUsize> = Arc::default();
    let quiet: Arc<Mutex<bool>> = Arc::default();
    let (hs_held, hs_quiet) = (Arc::clone(&held), Arc::clone(&quiet));
    let child = Arc::new(Mutex::new(child));
    let done = Arc::new(AtomicBool::new(false));
    let mismatch = Arc::new(AtomicBool::new(false));
    let (tx, handshake) = mpsc::channel();
    let hash = hash.to_string();
    let label = label.to_string();
    let machine = machine.map(str::to_string);
    let finished = Arc::clone(&done);
    let hs_mismatch = Arc::clone(&mismatch);
    let forward = Arc::new(OnceLock::new());
    let hs_forward = Arc::clone(&forward);
    let bridge_label = label.clone();
    let timed_out = Arc::new(AtomicBool::new(false));
    let bridged = Arc::new(AtomicBool::new(false));
    {
        let child = Arc::clone(&child);
        let timed_out = Arc::clone(&timed_out);
        let bridged = Arc::clone(&bridged);
        std::thread::spawn(move || {
            std::thread::sleep(HANDSHAKE_TIMEOUT);
            if !bridged.load(Ordering::Relaxed) {
                timed_out.store(true, Ordering::Relaxed);
                child.lock().unwrap().kill();
            }
        });
    }
    let hs_child = Arc::clone(&child);
    std::thread::spawn(move || {
        let mut daemon_caps = 0;
        let result = proto::handshake(&mut stdout, &mut stdin, &hash, 0).map(|peer| daemon_caps = peer.caps).map_err(|e| {
            if timed_out.load(Ordering::Relaxed) {
                return "helper handshake timed out".to_string();
            }
            if let Some(vm) = proto::version_mismatch(&e) {
                hs_mismatch.store(true, Ordering::Relaxed);
                return mismatch_message(&label, machine.as_deref(), vm);
            }
            let mut msg = String::new();
            if matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe) {
                let _ = std::io::Read::read_to_string(&mut stderr, &mut msg);
                if hs_child.lock().unwrap().exit_code() == Some(proto::MISMATCH_EXIT) {
                    hs_mismatch.store(true, Ordering::Relaxed);
                }
            }
            match msg.trim() {
                "" => e.to_string(),
                m => m.trim_start_matches("devsbd: ").to_string(),
            }
        });
        let ok = result.is_ok();
        bridged.store(ok, Ordering::Relaxed);
        if let Err(e) = &result {
            let why = e.clone();
            finished.store(true, Ordering::Relaxed);
            let _ = tx.send(result);
            observe.status(BridgeStatus::Failed(why));
            return;
        }
        {
            let mux = Mux::new(stdin);
            let has_agent = agent.as_ref().and_then(|a| a()).is_some();
            let has_broker = notify.as_ref().is_some_and(|s| s.broker.is_some());
            {
                let quiet = hs_quiet.lock().unwrap_or_else(|e| e.into_inner());
                let ours = if *quiet { 0 } else { own_caps(has_agent, notify.is_some(), has_broker) };
                let _ = mux.send(&proto::Frame::Caps(ours));
                let _ = hs_forward.set(Forward { mux: Arc::clone(&mux), peer_caps: daemon_caps });
            }
            observe.link(&mux, daemon_caps, &hs_held);
            observe.status(BridgeStatus::Ready);
            let _ = tx.send(result);
            let dead_child = Arc::clone(&hs_child);
            mux.keepalive(mux::KEEPALIVE_INTERVAL, mux::KEEPALIVE_TIMEOUT, move || {
                dead_child.lock().unwrap().kill();
            });
            mux.serve(stdout, move |_, channel| {
                let quiet = hs_quiet.lock().unwrap_or_else(|e| e.into_inner());
                if *quiet {
                    return Err(proto::REFUSED_BUSY);
                }
                open_stream(channel, agent.as_ref(), gate.as_ref(), notify.as_ref(), &hs_held)
            });
        }
        finished.store(true, Ordering::Relaxed);
        observe.status(BridgeStatus::Failed("the bridge ended (container stopped or helper gone)".into()));
    });
    Bridge { child, done, mismatch, handshake, forward, label: bridge_label, brokered, writing, wrote, held, quiet }
}

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

fn mismatch_message(label: &str, machine: Option<&str>, vm: &proto::VersionMismatch) -> String {
    if vm.peer < vm.ours {
        let fix = match machine {
            Some(m) => format!("update devsandbox on {m} (and restart the instance there)"),
            None => "restart the instance".to_string(),
        };
        format!("helper in {label} is outdated (protocol {}, need {}): {fix}", vm.peer, vm.ours)
    } else {
        format!(
            "this devsandbox is older than the helper in {label} (protocol {}, need {})",
            vm.peer, vm.ours
        )
    }
}

const RETRY: Duration = Duration::from_secs(10);

const MISMATCH_RETRY: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Spawn,
    Keep,
    Respawn,
}

fn retry_decision(entry: Option<(bool, bool, Duration)>, urgent: bool) -> Retry {
    match entry {
        None => Retry::Spawn,
        Some((true, ..)) if urgent => Retry::Respawn,
        Some((true, mismatch, since)) => {
            let gap = if mismatch { MISMATCH_RETRY } else { RETRY };
            if since >= gap { Retry::Respawn } else { Retry::Keep }
        }
        Some((false, ..)) => Retry::Keep,
    }
}

fn wanted(helper: bool, relay: bool, host_agent: bool, has_sink: bool) -> Option<bool> {
    let with_agent = host_agent && relay;
    (with_agent || (has_sink && helper)).then_some(with_agent)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeStatus {
    Pending,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub ready: bool,
    pub error: Option<String>,
}

impl Readiness {
    fn ready() -> Readiness {
        Readiness { ready: true, error: None }
    }

    fn not(why: impl Into<String>) -> Readiness {
        Readiness { ready: false, error: Some(why.into()) }
    }
}

#[derive(Default)]
struct Board {
    handled: u64,
    next_id: u64,
    bridges: HashMap<String, (u64, BridgeStatus)>,
    links: HashMap<String, Link>,
}

#[derive(Clone, Default)]
pub struct BridgeBoard {
    inner: Arc<(Mutex<Board>, Condvar)>,
    tickets: Arc<std::sync::atomic::AtomicU64>,
    on_failed: Arc<std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>>,
}

impl BridgeBoard {
    pub fn ticket(&self) -> u64 {
        self.tickets.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn on_failed(&self, hook: Box<dyn Fn() + Send + Sync>) {
        let _ = self.on_failed.set(hook);
    }

    fn update(&self, f: impl FnOnce(&mut Board)) {
        let (lock, cvar) = &*self.inner;
        f(&mut lock.lock().unwrap_or_else(|e| e.into_inner()));
        cvar.notify_all();
    }

    fn notify(&self, status_failed: bool) {
        if status_failed && let Some(hook) = self.on_failed.get() {
            hook();
        }
    }

    fn spawning(&self, container: &str) -> Observer {
        let mut id = 0;
        self.update(|b| {
            b.next_id += 1;
            id = b.next_id;
            b.bridges.insert(container.to_string(), (id, BridgeStatus::Pending));
            b.links.remove(container);
        });
        let (board, name) = (self.clone(), container.to_string());
        let on_status = Box::new(move |status: BridgeStatus| {
            let failed = matches!(status, BridgeStatus::Failed(_));
            let mut applied = false;
            board.update(|b| {
                if let Some(entry) = b.bridges.get_mut(&name).filter(|(at, _)| *at == id) {
                    entry.1 = status;
                    applied = true;
                    if failed {
                        b.links.remove(&name);
                    }
                }
            });
            board.notify(failed && applied);
        });
        let (board, name) = (self.clone(), container.to_string());
        let on_link = Box::new(move |mux: &Arc<Mux>, caps: u32, held: &Arc<AtomicUsize>| {
            board.update(|b| {
                if b.bridges.get(&name).is_some_and(|(at, _)| *at == id) {
                    b.links.insert(name.clone(), Link { mux: Arc::clone(mux), caps, attach: id, held: Arc::clone(held) });
                }
            });
        });
        Observer { on_status, on_link }
    }

    pub fn link(&self, container: &str) -> Option<Link> {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner()).links.get(container).cloned()
    }

    fn set(&self, container: &str, status: BridgeStatus) {
        self.update(|b| {
            b.next_id += 1;
            let id = b.next_id;
            b.bridges.insert(container.to_string(), (id, status));
            b.links.remove(container);
        });
    }

    fn retain(&self, keep: &[String]) {
        self.update(|b| {
            b.bridges.retain(|c, _| keep.contains(c));
            b.links.retain(|c, _| keep.contains(c));
        });
    }

    fn handled(&self, ticket: u64) {
        self.update(|b| b.handled = b.handled.max(ticket));
    }

    pub fn settled(&self) -> bool {
        let b = self.inner.0.lock().unwrap_or_else(|e| e.into_inner());
        b.bridges.values().all(|(_, s)| *s == BridgeStatus::Ready)
    }

    pub fn wait(&self, container: &str, ticket: u64, timeout: Duration) -> Readiness {
        let (lock, cvar) = &*self.inner;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = cvar
            .wait_timeout_while(guard, timeout, |b| verdict(b, container, ticket).is_none())
            .unwrap_or_else(|e| e.into_inner());
        verdict(&guard, container, ticket).unwrap_or_else(|| timed_out(&guard, ticket, timeout))
    }
}

fn verdict(b: &Board, container: &str, ticket: u64) -> Option<Readiness> {
    if b.handled < ticket {
        return None;
    }
    match b.bridges.get(container).map(|(_, s)| s) {
        None => Some(Readiness::not("the host daemon keeps no bridge for it (not running, or no helper)")),
        Some(BridgeStatus::Pending) => None,
        Some(BridgeStatus::Ready) => Some(Readiness::ready()),
        Some(BridgeStatus::Failed(why)) => Some(Readiness::not(why.clone())),
    }
}

fn timed_out(b: &Board, ticket: u64, waited: Duration) -> Readiness {
    let secs = waited.as_secs_f64();
    if b.handled < ticket {
        Readiness::not(format!("the host daemon didn't get to it within {secs}s (container runtime slow?)"))
    } else {
        Readiness::not(format!("the helper handshake didn't finish within {secs}s"))
    }
}

#[derive(Default)]
struct Dedupe(Mutex<HashMap<String, String>>);

impl Dedupe {
    fn fresh(&self, key: &str, why: &str) -> bool {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if last.get(key).is_some_and(|w| w == why) {
            return false;
        }
        last.insert(key.to_string(), why.to_string());
        true
    }

    fn clear(&self, key: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(key).is_some()
    }

    fn retain(&self, keep: &[String]) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| keep.contains(k));
    }
}

fn status_line(logged: &Dedupe, container: &str, status: &BridgeStatus) -> Option<String> {
    match status {
        BridgeStatus::Pending => None,
        BridgeStatus::Ready => logged.clear(container).then(|| format!("bridge {container}: ready")),
        BridgeStatus::Failed(why) => logged.fresh(container, why).then(|| format!("bridge {container}: {why}")),
    }
}

#[derive(Default)]
pub struct Bridges {
    live: HashMap<String, (Bridge, Instant, bool)>,
    sink: Option<Sink>,
    broker: Option<Arc<dyn Broker>>,
    asks: Option<Asks>,
    wait_on_placer: Option<PlacedWait>,
    board: BridgeBoard,
    log: Option<fn(&str)>,
    logged: Arc<Dedupe>,
    state_error: Option<String>,
    healing: std::collections::HashSet<String>,
}

fn heal_now(tried: &mut std::collections::HashSet<String>, info: &Instance, in_flight: bool) -> bool {
    info.devsbd_arch.is_none() && !in_flight && tried.insert(info.container.clone())
}

fn in_flight(info: &Instance) -> bool {
    let view = info.progress.as_ref().map(crate::state::Progress::current_view);
    matches!(view, Some(crate::state::PhaseView::InFlight(_)))
}

impl Bridges {
    pub fn reconcile(&mut self, running: &[&str], urgent: &[String]) {
        self.live.retain(|c, _| running.contains(&c.as_str()));
        self.healing.retain(|c| running.contains(&c.as_str()));
        let host_agent = has_host_agent();
        if !host_agent && self.sink.is_none() {
            self.live.clear();
            self.board.retain(&[]);
            return;
        }
        let state = match State::load() {
            Ok(state) => {
                self.state_error = None;
                state
            }
            Err(e) => {
                let why = format!("{e:#}");
                if let Some(log) = self.log.filter(|_| self.state_error.as_ref() != Some(&why)) {
                    log(&format!("bridges: cannot read state.toml, no bridge changes: {why}"));
                }
                self.state_error = Some(why);
                return;
            }
        };
        let mut keep = Vec::new();
        for (key, info) in &state.instances {
            if !running.contains(&info.container.as_str()) {
                continue;
            }
            let installed;
            let just_healed = self.sink.is_some() && heal_now(&mut self.healing, info, in_flight(info));
            let info = match just_healed.then(|| crate::devsbd::ensure_recorded_or_reason(key, info, true)) {
                Some(Ok(arch)) => {
                    if let Some(log) = self.log {
                        log(&format!("helper {}: installed (its record had none)", info.container));
                    }
                    installed = Instance { devsbd_arch: Some(arch), devsbd_error: None, ..info.clone() };
                    &installed
                }
                Some(Err(why)) => {
                    if let Some(log) = self.log {
                        log(&format!("helper {}: unavailable: {why}", info.container));
                    }
                    info
                }
                None => info,
            };
            let helper = info.devsbd_arch.is_some();
            let Some(with_agent) = wanted(helper, relay_mode(info), host_agent, self.sink.is_some()) else {
                continue;
            };
            keep.push(info.container.clone());
            let entry = self
                .live
                .get(&info.container)
                .filter(|(.., agent)| *agent == with_agent)
                .map(|(b, at, _)| (b.is_done(), b.is_mismatch(), at.elapsed()));
            if retry_decision(entry, urgent.contains(&info.container)) != Retry::Keep {
                self.live.remove(&info.container);
                let healed;
                let recheck = helper && !just_healed;
                let info = match recheck.then(|| crate::devsbd::ensure_recorded(key, info, true)).flatten() {
                    Some(arch) if Some(arch) != info.devsbd_arch => {
                        healed = Instance { devsbd_arch: Some(arch), ..info.clone() };
                        &healed
                    }
                    _ => info,
                };
                let observe = self.observe(&info.container);
                let (sink, broker, asks) = (self.sink.as_ref(), self.broker.as_ref(), self.asks.as_ref());
                let on_placer = self.wait_on_placer.as_ref();
                match spawn_managed(key, info, with_agent, sink, broker, asks, on_placer, self.log, observe) {
                    Some(b) => {
                        self.live.insert(info.container.clone(), (b, Instant::now(), with_agent));
                    }
                    None => {
                        let failed =
                            BridgeStatus::Failed(format!("cannot run `{} exec` for the bridge", backend().bin()));
                        self.log_status(&info.container, &failed);
                        self.board.set(&info.container, failed);
                    }
                }
            }
        }
        self.live.retain(|c, _| keep.contains(c));
        self.board.retain(&keep);
        self.logged.retain(&keep);
    }

    fn observe(&self, container: &str) -> Observer {
        let Observer { on_status, on_link } = self.board.spawning(container);
        let Some(log) = self.log else { return Observer { on_status, on_link } };
        let (logged, name) = (Arc::clone(&self.logged), container.to_string());
        let on_status = Box::new(move |status: BridgeStatus| {
            if let Some(line) = status_line(&logged, &name, &status) {
                log(&line);
            }
            on_status(status);
        });
        Observer { on_status, on_link }
    }

    fn log_status(&self, container: &str, status: &BridgeStatus) {
        if let (Some(log), Some(line)) = (self.log, status_line(&self.logged, container, status)) {
            log(&line);
        }
    }

    pub fn quiesce(&self) {
        for (bridge, ..) in self.live.values() {
            bridge.quiesce();
        }
        if let Some(broker) = &self.broker {
            broker.drain();
        }
    }

    pub fn shed(&mut self) -> usize {
        self.live.retain(|_, (bridge, ..)| bridge.open_streams() > 0);
        self.live.len()
    }

    pub fn open_streams(&self) -> usize {
        self.live.values().map(|(bridge, ..)| bridge.open_streams()).sum()
    }

    pub fn writing(&self) -> usize {
        self.live.values().map(|(bridge, ..)| bridge.writing()).sum()
    }

    pub fn settle_writes(&self, deadline: Instant) -> bool {
        while self.writing() > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for (bridge, ..) in self.live.values() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            bridge.flush_writes(left);
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn holding(bridges: Vec<(String, Bridge)>, broker: Option<Arc<dyn Broker>>) -> Bridges {
        let live = bridges.into_iter().map(|(name, b)| (name, (b, Instant::now(), false))).collect();
        Bridges { live, broker, ..Bridges::default() }
    }

    pub fn spawn_worker(
        sink: Option<SinkHooks>,
        broker: Option<Arc<dyn Broker>>,
        asks: Option<Asks>,
        board: BridgeBoard,
    ) -> BridgeWorker {
        let log = sink.as_ref().map(|hooks| hooks.log);
        let wait_on_placer = sink.as_ref().and_then(|hooks| hooks.wait_on_placer.clone());
        let sink = sink.map(|hooks| self::sink(apply_message, hooks));
        let (tx, rx) = mpsc::channel::<(Vec<String>, Vec<(String, u64)>)>();
        let handle = std::thread::spawn(move || {
            let mut bridges = Bridges { sink, broker, asks, wait_on_placer, board, log, ..Bridges::default() };
            while let Ok((mut running, mut urgent)) = rx.recv() {
                while let Ok((next, more)) = rx.try_recv() {
                    running = next;
                    urgent.extend(more);
                }
                let refs: Vec<&str> = running.iter().map(String::as_str).collect();
                let containers: Vec<String> = urgent.iter().map(|(c, _)| c.clone()).collect();
                bridges.reconcile(&refs, &containers);
                if let Some(ticket) = urgent.iter().map(|(_, t)| *t).max() {
                    bridges.board.handled(ticket);
                }
            }
            bridges
        });
        BridgeWorker { tx: Some(tx), handle: Some(handle) }
    }
}

pub type OnShown = Box<dyn Fn(&str, String) + Send + Sync>;

pub type Opener = Arc<dyn Fn(&str, &str, &str) + Send + Sync>;

pub struct SinkHooks {
    pub on_shown: Option<OnShown>,
    pub opener: Opener,
    pub on_open_done: Option<crate::open::OnDone>,
    pub log: fn(&str),
    pub wait_on_placer: Option<PlacedWait>,
}

type Apply = fn(Notification) -> Result<Option<(String, crate::inbox::Shown)>, String>;

fn sink(apply: Apply, hooks: SinkHooks) -> Sink {
    use super::desktop::RateLimit;
    let SinkHooks { on_shown, opener, on_open_done, log, wait_on_placer: _ } = hooks;
    let popups = Mutex::new(RateLimit::default());
    let unstored = Dedupe::default();
    let opens = Mutex::new(RateLimit::new(crate::open::OPEN_RATE_BURST, crate::open::OPEN_RATE_REFILL));
    Arc::new(move |n: Notification| {
        if let notify::Message::Open { at, url } = &n.message {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let limit =
                || opens.lock().unwrap_or_else(|e| e.into_inner()).allow(&n.instance, None, Instant::now());
            let verdict = crate::open::decide(url, *at, now, limit);
            let (Some(line), Some(why)) = (verdict.log_line(&n.instance, url), verdict.refusal()) else {
                opener(&n.instance, &n.instance_id, url);
                return Ok(());
            };
            log(&line);
            if let Some(done) = &on_open_done {
                let outcome = crate::open::Outcome::Refused(why);
                done(crate::open::OpenDone { instance: n.instance.clone(), url: url.clone(), profile: None, outcome });
            }
            return Ok(());
        }
        let instance = n.instance.clone();
        let shown = match apply(n) {
            Ok(shown) => {
                unstored.clear(&instance);
                shown
            }
            Err(e) => {
                if unstored.fresh(&instance, &e) {
                    let why = crate::open::printable(&e);
                    log(&format!("{instance}: notification not stored (the helper keeps it and resends): {why}"));
                }
                return Err(e);
            }
        };
        let Some((instance, shown)) = shown else { return Ok(()) };
        if let Some(popup) = shown.popup {
            let allowed = popups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .allow(&instance, popup.key.as_deref(), Instant::now());
            if allowed {
                super::desktop::notify_desktop(&instance, &popup);
            }
        }
        if let Some(on_shown) = &on_shown {
            on_shown(&instance, shown.line);
        }
        Ok(())
    })
}

fn apply_message(n: Notification) -> Result<Option<(String, crate::inbox::Shown)>, String> {
    use crate::commands::dispatch;
    if matches!(n.message, notify::Message::Open { .. }) {
        return Err("an `open` record is the opener's, not the Inbox's".into());
    }
    let threaded = !matches!(n.message, notify::Message::Notify(_));
    let declares = threaded && dispatch::declares_inbox(&n.instance);
    let action = crate::inbox::decide(&n.instance, declares, n.message);
    let shown = crate::inbox::store::path()
        .and_then(|path| crate::inbox::ops::sink(&path, &n.instance_id, &n.instance, action))
        .map_err(|e| format!("{e:#}"))?;
    Ok(shown.map(|shown| (n.instance, shown)))
}

pub struct BridgeWorker {
    tx: Option<mpsc::Sender<(Vec<String>, Vec<(String, u64)>)>>,
    handle: Option<std::thread::JoinHandle<Bridges>>,
}

impl BridgeWorker {
    pub fn send(&self, running: Vec<String>, urgent: Vec<(String, u64)>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send((running, urgent));
        }
    }

    pub fn stop(mut self) -> Option<Bridges> {
        self.tx.take();
        self.handle.take()?.join().ok()
    }

    #[cfg(test)]
    pub(crate) fn holding(bridges: Bridges) -> BridgeWorker {
        let (tx, rx) = mpsc::channel::<(Vec<String>, Vec<(String, u64)>)>();
        let handle = std::thread::spawn(move || {
            while rx.recv().is_ok() {}
            bridges
        });
        BridgeWorker { tx: Some(tx), handle: Some(handle) }
    }
}

impl Drop for BridgeWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::devsbd::{hash, install, start_daemon};
    use std::process::Command;

    fn ok(cmd: &mut Command) -> bool {
        matches!(cmd.output(), Ok(o) if o.status.success())
    }

    #[test]
    fn attach_reports_a_child_that_dies_before_the_handshake() {
        let attached = |code: i32| {
            let mut child = Command::new("sh")
                .args(["-c", &format!("head -c 1 >/dev/null; echo 'devsbd: no daemon here' >&2; exit {code}")])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let (stdin, stdout, stderr) =
                (child.stdin.take().unwrap(), child.stdout.take().unwrap(), child.stderr.take().unwrap());
            attach(child, stdin, stdout, stderr, "", "box/web", Some("box"))
        };
        let bridge = attached(1);
        assert_eq!(bridge.outcome(Duration::from_secs(5)), Some(Err("no daemon here".into())));
        assert!(bridge.is_done());
        assert!(!bridge.is_mismatch());
        let bridge = attached(proto::MISMATCH_EXIT);
        assert!(bridge.outcome(Duration::from_secs(5)).unwrap().is_err());
        assert!(bridge.is_mismatch());
    }

    #[test]
    fn mismatch_messages_name_the_fix() {
        let older = proto::VersionMismatch { peer: 1, ours: 2 };
        assert_eq!(
            mismatch_message("devsandbox-web", None, &older),
            "helper in devsandbox-web is outdated (protocol 1, need 2): restart the instance"
        );
        assert_eq!(
            mismatch_message("box/web", Some("box"), &older),
            "helper in box/web is outdated (protocol 1, need 2): update devsandbox on box (and restart the instance there)"
        );
        let newer = proto::VersionMismatch { peer: 3, ours: 2 };
        assert_eq!(
            mismatch_message("box/web", Some("box"), &newer),
            "this devsandbox is older than the helper in box/web (protocol 3, need 2)"
        );
    }

    #[test]
    fn only_state_writing_ops_take_the_control_lock() {
        use crate::devsbd::control::Op;
        let locked: Vec<Op> = Op::ALL.into_iter().filter(|op| writes_state(*op)).collect();
        assert_eq!(locked, [Op::Ensure, Op::Stop, Op::Rm, Op::Done]);
    }

    #[test]
    fn retry_policy() {
        assert_eq!(retry_decision(None, false), Retry::Spawn);
        let (zero, day) = (Duration::ZERO, Duration::from_secs(86_400));
        assert_eq!(retry_decision(Some((false, false, zero)), false), Retry::Keep);
        assert_eq!(retry_decision(Some((false, false, day)), false), Retry::Keep);
        assert_eq!(retry_decision(Some((true, false, zero)), false), Retry::Keep);
        assert_eq!(retry_decision(Some((true, false, RETRY)), false), Retry::Respawn);
        assert_eq!(retry_decision(Some((true, true, RETRY)), false), Retry::Keep);
        assert_eq!(retry_decision(Some((true, true, MISMATCH_RETRY)), false), Retry::Respawn);
        assert_eq!(retry_decision(None, true), Retry::Spawn);
        assert_eq!(retry_decision(Some((true, false, zero)), true), Retry::Respawn);
        assert_eq!(retry_decision(Some((true, true, zero)), true), Retry::Respawn);
        assert_eq!(retry_decision(Some((false, false, zero)), true), Retry::Keep);
    }

    #[test]
    fn board_verdict_waits_for_the_ticket_then_the_handshake() {
        let board = BridgeBoard::default();
        let t = board.ticket();
        let at = |b: &BridgeBoard| verdict(&b.inner.0.lock().unwrap(), "c", t);
        board.set("c", BridgeStatus::Ready);
        assert_eq!(at(&board), None);
        let observe = board.spawning("c");
        board.handled(t);
        assert_eq!(at(&board), None, "pending");
        observe.status(BridgeStatus::Failed("helper in c is outdated".into()));
        assert_eq!(at(&board), Some(Readiness::not("helper in c is outdated")));
        let fresh = board.spawning("c");
        observe.status(BridgeStatus::Ready);
        assert_eq!(at(&board), None, "stale observer ignored");
        fresh.status(BridgeStatus::Ready);
        assert_eq!(at(&board), Some(Readiness::ready()));
        board.retain(&[]);
        assert!(!at(&board).unwrap().ready);
        let t2 = board.ticket();
        assert!(t2 > t);
        board.handled(t2);
        board.handled(t);
        assert_eq!(board.inner.0.lock().unwrap().handled, t2);
    }

    #[test]
    fn board_is_settled_with_every_bridge_ready() {
        let board = BridgeBoard::default();
        assert!(board.settled(), "no bridges");
        let a = board.spawning("a");
        assert!(!board.settled(), "pending");
        a.status(BridgeStatus::Ready);
        assert!(board.settled());
        let b = board.spawning("b");
        b.status(BridgeStatus::Failed("the bridge ended".into()));
        assert!(!board.settled(), "failed");
        board.retain(&["a".into()]);
        assert!(board.settled(), "the failed one dropped");
    }

    #[test]
    fn board_on_failed_fires_on_failed_only() {
        let board = BridgeBoard::default();
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&fired);
        board.on_failed(Box::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
        }));
        let n = || fired.load(Ordering::SeqCst);
        let a = board.spawning("a");
        assert_eq!(n(), 0, "pending");
        a.status(BridgeStatus::Ready);
        assert_eq!(n(), 0, "ready");
        a.status(BridgeStatus::Failed("the bridge ended".into()));
        assert_eq!(n(), 1, "failed via the observer");
        board.set("b", BridgeStatus::Failed("cannot run exec".into()));
        assert_eq!(n(), 1, "no wake via set");
        let _fresh = board.spawning("a");
        a.status(BridgeStatus::Failed("late".into()));
        assert_eq!(n(), 1);
        let other = BridgeBoard::default();
        let seen = Arc::new(Mutex::new(None));
        let out = Arc::clone(&seen);
        let inner = other.clone();
        other.on_failed(Box::new(move || *out.lock().unwrap() = Some(inner.settled())));
        other.spawning("c").status(BridgeStatus::Failed("x".into()));
        assert_eq!(*seen.lock().unwrap(), Some(false));
    }

    #[test]
    fn board_publishes_a_link_from_handshake_to_end() {
        let board = BridgeBoard::default();
        let mux = Mux::new(std::io::sink());
        let held = Arc::default();
        let a = board.spawning("c");
        assert!(board.link("c").is_none(), "pending");
        a.link(&mux, caps::RPC, &held);
        a.status(BridgeStatus::Ready);
        let link = board.link("c").unwrap();
        assert!(Arc::ptr_eq(&link.mux, &mux));
        assert_eq!(link.caps, caps::RPC);
        a.status(BridgeStatus::Failed("the bridge ended".into()));
        assert!(board.link("c").is_none(), "ended");

        let b = board.spawning("c");
        b.link(&mux, caps::RPC, &held);
        let first = board.link("c").unwrap().attach;
        let fresh = board.spawning("c");
        assert!(board.link("c").is_none(), "the replaced bridge's link went with it");
        b.link(&mux, caps::RPC, &held);
        assert!(board.link("c").is_none(), "a late link from the replaced bridge");
        fresh.link(&mux, caps::RPC, &held);
        assert_ne!(board.link("c").unwrap().attach, first, "a new attach");
        b.status(BridgeStatus::Failed("late".into()));
        assert!(board.link("c").is_some(), "a late failure from the replaced bridge");

        let other = board.spawning("d");
        other.link(&mux, 0, &held);
        board.set("d", BridgeStatus::Failed("cannot run exec".into()));
        assert!(board.link("d").is_none());
        board.retain(&[]);
        assert!(board.link("c").is_none(), "dropped by a reconcile");
    }

    #[test]
    fn a_link_without_the_rpc_cap_is_unsupported() {
        let link = Link { mux: Mux::new(std::io::sink()), caps: caps::TCP_FORWARD, attach: 1, held: Arc::default() };
        let err = link.open_rpc(|_| {}).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn board_wait_wakes_on_news_and_times_out_with_a_reason() {
        let board = BridgeBoard::default();
        let t = board.ticket();
        let short = Duration::from_millis(30);
        assert!(board.wait("c", t, short).error.unwrap().contains("didn't get to it"));
        let observe = board.spawning("c");
        board.handled(t);
        assert!(board.wait("c", t, short).error.unwrap().contains("handshake didn't finish"));
        let started = Instant::now();
        let waiter = {
            let board = board.clone();
            std::thread::spawn(move || board.wait("c", t, Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(50));
        observe.status(BridgeStatus::Ready);
        assert_eq!(waiter.join().unwrap(), Readiness::ready());
        assert!(started.elapsed() < Duration::from_secs(5), "woken, not timed out");
    }

    #[test]
    fn agent_candidates_are_newest_first_deduped_and_bounded() {
        let mut c = AgentCandidates::default();
        c.report("/a".into());
        c.report("/b".into());
        c.report("/a".into());
        assert_eq!(c.recent, [PathBuf::from("/a"), PathBuf::from("/b")], "a repeat moves to the front");
        for i in 0..20 {
            c.report(format!("/n{i}").into());
        }
        assert_eq!(c.recent.len(), MAX_AGENTS);
        assert_eq!(c.recent[0], PathBuf::from("/n19"));
        assert!(!c.recent.contains(&PathBuf::from("/a")), "the oldest is forgotten");
    }

    #[test]
    fn agent_pick_takes_the_first_live_one_then_the_fallback() {
        let live = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == Path::new(n));
        let mut c = AgentCandidates::default();
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&["/env"])), Some("/env".into()));
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&[])), None);
        assert_eq!(c.pick(vec![], None, live(&["/env"])), None);
        c.report("/old".into());
        c.report("/new".into());
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&["/old", "/new", "/env"])), Some("/new".into()));
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&["/old", "/env"])), Some("/old".into()));
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&["/env"])), Some("/env".into()));
        assert_eq!(c.pick(vec![], Some("/env".into()), live(&[])), None);
    }

    #[test]
    fn agent_pick_puts_relays_between_reports_and_the_fallback() {
        let live = |names: &'static [&'static str]| move |p: &Path| names.iter().any(|n| p == Path::new(n));
        let relays = || vec![PathBuf::from("/r-new"), PathBuf::from("/r-old")];
        let mut c = AgentCandidates::default();
        assert_eq!(c.pick(relays(), Some("/env".into()), live(&["/r-new", "/r-old", "/env"])), Some("/r-new".into()));
        assert_eq!(c.pick(relays(), Some("/env".into()), live(&["/r-old", "/env"])), Some("/r-old".into()));
        assert_eq!(c.pick(relays(), Some("/env".into()), live(&["/env"])), Some("/env".into()));
        c.report("/rep".into());
        assert_eq!(c.pick(relays(), Some("/env".into()), live(&["/rep", "/r-new", "/env"])), Some("/rep".into()));
        assert_eq!(c.pick(relays(), Some("/env".into()), live(&["/r-new", "/env"])), Some("/r-new".into()));
    }

    #[test]
    fn agent_live_needs_a_listening_socket() {
        let dir = std::env::temp_dir().join(format!("devsbd-agentlive-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("agent.sock");
        assert!(!agent_live(&sock), "missing");
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(agent_live(&sock), "listening");
        drop(listener);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while agent_live(&sock) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!agent_live(&sock), "a leftover socket file is dead");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn caps_advertise_notify_and_control_only_with_a_sink() {
        const SERVED: u32 = caps::NOTIFY | caps::CONTROL;
        assert_eq!(own_caps(false, false, false), 0);
        assert_eq!(own_caps(true, false, false), caps::SSH_AGENT);
        assert_eq!(own_caps(false, true, false), SERVED);
        assert_eq!(own_caps(true, true, false), caps::SSH_AGENT | SERVED);
        assert_eq!(own_caps(false, true, true), SERVED | caps::HTTP_PROXY);
        assert_eq!(own_caps(true, false, true), caps::SSH_AGENT, "a broker serves only daemon bridges");
        for (agent, sink) in [(false, false), (true, false), (false, true), (true, true)] {
            assert_eq!(own_caps(agent, sink, true) & caps::RPC, 0);
        }
    }

    struct EchoBroker(Mutex<mpsc::Sender<(Caller, proto::ProxyHeader)>>);

    impl Broker for EchoBroker {
        fn serve(&self, caller: &Caller, header: proto::ProxyHeader, mut stream: UnixStream) {
            let _ = self.0.lock().unwrap().send((caller.clone(), header));
            let mut body = Vec::new();
            if stream.read_to_end(&mut body).is_ok() {
                let _ = stream.write_all(&body.to_ascii_uppercase());
            }
        }
    }

    fn echo_broker() -> (Arc<dyn Broker>, mpsc::Receiver<(Caller, proto::ProxyHeader)>) {
        let (tx, rx) = mpsc::channel();
        (Arc::new(EchoBroker(Mutex::new(tx))), rx)
    }

    fn send_proxied(daemon: &Arc<Mux>, stream: u32, header: &proto::ProxyHeader, bytes: &[u8]) -> Vec<u8> {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        daemon.open_flow(stream, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10)).unwrap();
        ours.write_all(bytes).unwrap();
        ours.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        ours.read_to_end(&mut reply).unwrap();
        reply
    }

    #[test]
    fn proxy_stream_reaches_the_broker_as_its_bridges_instance() {
        let (broker, calls) = echo_broker();
        let (to, _rx) = services("web-1", no_control());
        let daemon = pair_with(Services { broker: Some(broker), ..to });
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        let body: Vec<u8> = (0..proto::INITIAL_WINDOW as usize * 2).map(|i| b'a' + (i % 26) as u8).collect();
        let reply = send_proxied(&daemon, 1, &header, &body);
        assert_eq!(reply, body.to_ascii_uppercase());
        let (caller, got) = calls.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(caller, Caller { instance: "web-1".into(), instance_id: "web-1-id".into() });
        assert_eq!(got, header);
    }

    #[test]
    fn proxy_stream_is_refused_without_a_broker_and_a_bad_header_is_dropped() {
        let (to, _rx) = services("web-1", no_control());
        let daemon = pair_with(to);
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        let (_ours, theirs) = UnixStream::pair().unwrap();
        let opened = daemon.open_flow(1, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10));
        assert_eq!(opened.unwrap_err().reason, "", "refused, not busy");

        let (broker, calls) = echo_broker();
        let (to, _rx) = services("web-1", no_control());
        let daemon = pair_with(Services { broker: Some(broker), ..to });
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        daemon.open_flow(1, theirs, proto::channel::HTTP_PROXY, b"socks5 sentry.io 1\n", b"", Duration::from_secs(10)).unwrap();
        let _ = ours.shutdown(std::net::Shutdown::Write);
        let mut reply = Vec::new();
        ours.read_to_end(&mut reply).unwrap();
        assert!(reply.is_empty());
        assert!(calls.try_recv().is_err(), "the broker never sees a bad header");
    }

    #[test]
    fn a_proxy_open_past_the_broker_slots_is_refused_busy() {
        let (broker, _calls) = echo_broker();
        let (to, _rx) = services("web-1", no_control());
        let to = Services { broker: Some(broker), ..to };
        let held: Vec<_> = (0..MAX_BROKER_HANDLERS)
            .map(|_| HandlerSlot::acquire(&to.brokered, MAX_BROKER_HANDLERS).unwrap())
            .collect();
        let daemon = pair_with(to);
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        let (_ours, theirs) = UnixStream::pair().unwrap();
        let opened = daemon.open_flow(1, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10));
        assert_eq!(opened.unwrap_err().reason, proto::REFUSED_BUSY);
        drop(held);
    }

    #[test]
    fn broker_slots_bound_proxy_opens_apart_from_notify() {
        let (broker, _calls) = echo_broker();
        let (to, _rx) = services("web-1", no_control());
        let to = Services { broker: Some(broker), ..to };
        let none: Option<fn() -> Option<PathBuf>> = None;
        let held: Vec<_> = (0..MAX_BROKER_HANDLERS)
            .map(|_| HandlerSlot::acquire(&to.brokered, MAX_BROKER_HANDLERS).unwrap())
            .collect();
        assert_eq!(open_stream(proto::channel::HTTP_PROXY, none.as_ref(), None, Some(&to), &Arc::default()).err(), Some(proto::REFUSED_BUSY));
        assert!(open_stream(proto::channel::NOTIFY, none.as_ref(), None, Some(&to), &Arc::default()).is_ok());
        drop(held);
        assert!(open_stream(proto::channel::HTTP_PROXY, none.as_ref(), None, Some(&to), &Arc::default()).is_ok());
    }

    #[test]
    fn broker_slot_is_free_before_its_stream_closes() {
        struct Served;
        impl Broker for Served {
            fn serve(&self, _: &Caller, _: proto::ProxyHeader, _: UnixStream) {}
        }
        let (to, _rx) = services("web-1", no_control());
        let to = Services { broker: Some(Arc::new(Served)), ..to };
        let none: Option<fn() -> Option<PathBuf>> = None;
        let Ok(Conn::Unix(mut far)) = open_stream(proto::channel::HTTP_PROXY, none.as_ref(), None, Some(&to), &Arc::default()) else {
            panic!("proxy stream refused");
        };
        far.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        far.write_all(&header.encode()).unwrap();
        let mut rest = Vec::new();
        far.read_to_end(&mut rest).unwrap();
        assert_eq!(to.brokered.load(Ordering::Acquire), 0);
    }

    #[derive(Default)]
    struct DrainedBroker(AtomicBool);

    impl Broker for DrainedBroker {
        fn serve(&self, _: &Caller, _: proto::ProxyHeader, mut stream: UnixStream) {
            let mut body = Vec::new();
            if stream.read_to_end(&mut body).is_ok() {
                let _ = stream.write_all(&body.to_ascii_uppercase());
            }
        }

        fn drain(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    pub(crate) struct HelperEnd {
        pub(crate) mux: Arc<Mux>,
        pub(crate) caps: mpsc::Receiver<u32>,
        pub(crate) ended: mpsc::Receiver<()>,
        pub(crate) queries: mpsc::Receiver<u16>,
    }

    pub(crate) fn proxied_bridge() -> (Bridge, HelperEnd) {
        let broker: Arc<dyn Broker> = Arc::new(DrainedBroker::default());
        helper_end(Services { broker: Some(broker), ..services("web-1", no_control()).0 }, None)
    }

    pub(crate) fn controlled_bridge(control: ControlHandler) -> (Bridge, HelperEnd) {
        helper_end(services("web-1", control).0, None)
    }

    pub(crate) fn open_proxied(end: &HelperEnd, stream: u32) -> UnixStream {
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        end.mux.open_flow(stream, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10)).unwrap();
        ours
    }

    pub(crate) fn send_control(end: &HelperEnd, stream: u32, req: &Request) -> UnixStream {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        end.mux.attach(stream, theirs, Some(proto::channel::CONTROL)).unwrap();
        end.mux.send(&proto::Frame::Data { stream, bytes: control::encode_request(req).into_bytes() }).unwrap();
        end.mux.send(&proto::Frame::Eof { stream, reason: String::new() }).unwrap();
        ours
    }

    fn helper_end(services: Services, agent: Option<PathBuf>) -> (Bridge, HelperEnd) {
        let (host, daemon) = UnixStream::pair().unwrap();
        let (stdin, stdout) = (host.try_clone().unwrap(), host.try_clone().unwrap());
        let agent = Some(move || agent.clone());
        let bridge = attach_with(host.into(), stdin, stdout, std::io::empty(), "", "c", None, agent, None, Some(services), None);
        let (mut r, mut w) = (daemon.try_clone().unwrap(), daemon);
        proto::handshake(&mut r, &mut w, "", caps::TCP_FORWARD | caps::PORT_INFO).unwrap();
        let mux = Mux::new(w);
        let (asked, queries) = mpsc::channel();
        let asked = Mutex::new(asked);
        mux.on_port_query(Arc::new(move |port| {
            let _ = asked.lock().unwrap().send(port);
            Vec::new()
        }));
        let (tx, caps) = mpsc::channel();
        mux.on_caps(move |c| {
            let _ = tx.send(c);
        });
        let (done, ended) = mpsc::channel();
        let m = Arc::clone(&mux);
        std::thread::spawn(move || {
            m.serve(r, |_, _| Err(""));
            let _ = done.send(());
        });
        assert_eq!(bridge.outcome(Duration::from_secs(5)), Some(Ok(())));
        (bridge, HelperEnd { mux, caps, ended, queries })
    }

    fn wait_for(what: &str, cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !cond() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_quiesced_bridge_serves_nothing_new_keeps_its_open_stream_and_the_idle_one_is_shed() {
        let broker = Arc::new(DrainedBroker::default());
        let brokered = |instance: &str| Services { broker: Some(broker.clone() as Arc<dyn Broker>), ..services(instance, no_control()).0 };
        let (busy, busy_end) = helper_end(brokered("busy"), None);
        let (idle, idle_end) = helper_end(brokered("idle"), None);
        let served = caps::NOTIFY | caps::CONTROL | caps::HTTP_PROXY;
        for end in [&busy_end, &idle_end] {
            assert_eq!(end.caps.recv_timeout(Duration::from_secs(5)), Ok(served));
        }
        let header = proto::ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        busy_end.mux.open_flow(1, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10)).unwrap();
        ours.write_all(b"first ").unwrap();
        wait_for("the proxied stream never counted", || busy.open_streams() == 1);
        assert_eq!(idle.open_streams(), 0);

        let mut bridges = Bridges { broker: Some(broker.clone() as Arc<dyn Broker>), ..Bridges::default() };
        bridges.live.insert("busy".into(), (busy, Instant::now(), false));
        bridges.live.insert("idle".into(), (idle, Instant::now(), false));
        bridges.quiesce();
        for end in [&busy_end, &idle_end] {
            assert_eq!(end.caps.recv_timeout(Duration::from_secs(5)), Ok(0), "nothing served to new streams");
        }
        assert!(broker.0.load(Ordering::SeqCst), "the broker drains");
        let (_late, theirs) = UnixStream::pair().unwrap();
        let late = busy_end.mux.open_flow(3, theirs, proto::channel::HTTP_PROXY, &header.encode(), b"", Duration::from_secs(10));
        assert_eq!(late.unwrap_err().reason, proto::REFUSED_BUSY, "an open that arrives anyway is refused busy, so the helper routes it again");

        assert_eq!(bridges.shed(), 1);
        idle_end.ended.recv_timeout(Duration::from_secs(5)).expect("the idle bridge is dropped");
        assert_eq!(bridges.open_streams(), 1);
        ours.write_all(b"still").unwrap();
        ours.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        ours.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"FIRST STILL");
        wait_for("the ended stream still counts", || bridges.open_streams() == 0);
        drop(bridges);
        busy_end.ended.recv_timeout(Duration::from_secs(5)).expect("dropped once its stream ended");
    }

    #[test]
    fn an_agent_stream_is_kept_and_a_subscribe_is_not() {
        let dir = std::env::temp_dir().join(format!("dsv-bridge-kept-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut &conn, &mut &conn);
                });
            }
        });
        let (mut to, _rx) = services("web-1", no_control());
        to.follow = Arc::new(|_: &str, _: &Request, out: &mut dyn Write| {
            let _ = out.write_all(b"event\n");
            let _ = out.flush();
            std::thread::sleep(Duration::from_millis(500));
        });
        let (bridge, end) = helper_end(to, Some(path));
        let (mut agent, theirs) = UnixStream::pair().unwrap();
        agent.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        end.mux.attach(1, theirs, Some(proto::channel::SSH_AGENT)).unwrap();
        agent.write_all(b"sign").unwrap();
        let mut back = [0u8; 4];
        agent.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"sign");
        assert_eq!(bridge.open_streams(), 1, "a signing in flight");

        let mut follow = send_control(&end, 3, &Request::new(control::Op::Subscribe));
        let mut event = [0u8; 6];
        follow.read_exact(&mut event).unwrap();
        assert_eq!(&event, b"event\n");
        assert_eq!(bridge.open_streams(), 1, "a subscribe isn't kept");
        assert_eq!(bridge.writing(), 0, "nor waited for once parsed");
        drop(agent);
        wait_for("the closed agent stream still counts", || bridge.open_streams() == 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_state_writing_control_op_is_waited_for_until_its_reply_is_out() {
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        let control: ControlHandler = Arc::new(move |_: &str, req: &Request| {
            if req.op == control::Op::Ensure {
                let _ = released.lock().unwrap().recv_timeout(Duration::from_secs(10));
            }
            Response::new(Status::Ok, "done")
        });
        let (bridge, end) = controlled_bridge(control);
        let (mut ls, theirs) = UnixStream::pair().unwrap();
        ls.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        end.mux.attach(1, theirs, Some(proto::channel::CONTROL)).unwrap();
        wait_for("a control stream counts from its accept, before its request is read", || bridge.writing() == 1);
        end.mux.send(&proto::Frame::Data { stream: 1, bytes: control::encode_request(&Request::new(control::Op::Ls)).into_bytes() }).unwrap();
        end.mux.send(&proto::Frame::Eof { stream: 1, reason: String::new() }).unwrap();
        ls.read_to_end(&mut Vec::new()).unwrap();
        wait_for("a read-only op isn't waited for once parsed", || bridge.writing() == 0);
        let mut ensure = send_control(&end, 3, &Request { key: Some("pr-1".into()), ..Request::new(control::Op::Ensure) });
        let bridges = Bridges::holding(vec![("c".into(), bridge)], None);
        wait_for("the ensure never counted", || bridges.writing() == 1);
        assert!(!bridges.settle_writes(Instant::now() + Duration::from_millis(100)), "still writing at the bound");
        assert!(end.queries.try_recv().is_err());
        release.send(()).unwrap();
        assert!(bridges.settle_writes(Instant::now() + Duration::from_secs(5)));
        assert_eq!(end.queries.try_recv(), Ok(0), "settled once a round trip behind the reply came back");
        let mut reply = Vec::new();
        ensure.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"status ok\nbody done\n");
    }

    fn services_with(
        instance: &str,
        control: ControlHandler,
        accept: bool,
    ) -> (Services, mpsc::Receiver<Notification>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |n| {
            if !accept {
                return Err("store is unhappy".into());
            }
            let _ = tx.lock().unwrap().send(n);
            Ok(())
        });
        (Services::new(instance.into(), format!("{instance}-id"), sink, control), rx)
    }

    fn services(instance: &str, control: ControlHandler) -> (Services, mpsc::Receiver<Notification>) {
        services_with(instance, control, true)
    }

    fn no_control() -> ControlHandler {
        Arc::new(|_: &str, _: &Request| panic!("control handler called"))
    }

    #[test]
    fn wanted_bridges() {
        for helper in [false, true] {
            assert_eq!(wanted(helper, false, true, false), None);
            assert_eq!(wanted(helper, false, false, false), None);
        }
        assert_eq!(wanted(true, true, true, false), Some(true));
        assert_eq!(wanted(true, true, false, false), None);
        assert_eq!(wanted(true, false, false, true), Some(false));
        assert_eq!(wanted(true, true, false, true), Some(false));
        assert_eq!(wanted(true, false, true, true), Some(false));
        assert_eq!(wanted(true, true, true, true), Some(true));
        assert_eq!(wanted(false, false, true, true), None);
    }

    fn notify_pair() -> (Arc<Mux>, mpsc::Receiver<Notification>) {
        service_pair_with(no_control(), true)
    }

    fn service_pair(control: ControlHandler) -> (Arc<Mux>, mpsc::Receiver<Notification>) {
        service_pair_with(control, true)
    }

    fn service_pair_with(
        control: ControlHandler,
        accept: bool,
    ) -> (Arc<Mux>, mpsc::Receiver<Notification>) {
        let (to, rx) = services_with("web-1", control, accept);
        (pair_with(to), rx)
    }

    fn pair_with(to: Services) -> Arc<Mux> {
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host = Mux::new(h_w);
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || d.serve(d_r, |_, _| Err("")));
        std::thread::spawn(move || {
            let none: Option<fn() -> Option<PathBuf>> = None;
            host.serve(h_r, move |_, ch| open_stream(ch, none.as_ref(), None, Some(&to), &Arc::default()))
        });
        daemon
    }

    fn send_notify(daemon: &Arc<Mux>, stream: u32, bytes: &[u8]) -> Vec<u8> {
        send_on(daemon, stream, proto::channel::NOTIFY, bytes)
    }

    fn send_on(daemon: &Arc<Mux>, stream: u32, channel: u8, bytes: &[u8]) -> Vec<u8> {
        let (mut ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        daemon.attach(stream, theirs, Some(channel)).unwrap();
        daemon.send(&proto::Frame::Data { stream, bytes: bytes.to_vec() }).unwrap();
        daemon.send(&proto::Frame::Eof { stream, reason: String::new() }).unwrap();
        let mut reply = Vec::new();
        ours.read_to_end(&mut reply).unwrap();
        reply
    }

    #[test]
    fn notify_stream_replies_ok_and_delivers() {
        let (daemon, rx) = notify_pair();
        let message = notify::Message::Notify(notify::Record {
            level: notify::Level::Warn,
            key: Some("pr-1".into()),
            link: None,
            msg: "PR 1\nneeds you".into(),
            at: 7,
        });
        let reply = send_notify(&daemon, 1, notify::encode(&message).as_bytes());
        assert!(reply.starts_with(notify::REPLY_OK), "reply: {reply:?}");
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            got,
            Notification { instance: "web-1".into(), instance_id: "web-1-id".into(), message }
        );
    }

    #[test]
    fn thread_stream_replies_ok_and_delivers() {
        let (daemon, rx) = notify_pair();
        let message = notify::Message::ThreadPut {
            at: 7,
            key: "pr-1".into(),
            body: r#"{"key":"pr-1"}"#.into(),
        };
        let reply = send_notify(&daemon, 1, notify::encode(&message).as_bytes());
        assert!(reply.starts_with(notify::REPLY_OK), "reply: {reply:?}");
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got.message, message);
    }

    #[test]
    fn bad_or_oversized_notify_gets_no_ok_and_is_not_delivered() {
        let (daemon, rx) = notify_pair();
        let reply = send_notify(&daemon, 1, b"garbage");
        assert!(!reply.starts_with(notify::REPLY_OK), "reply: {reply:?}");
        let big = vec![b'x'; notify::MAX_RECORD + NOTIFY_SLACK + 1];
        let reply = send_notify(&daemon, 3, &big);
        assert!(reply.is_empty(), "oversized: closed without a reply");
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "nothing delivered");
    }

    #[test]
    fn open_records_reach_the_opener_never_the_inbox() {
        static APPLIED: Mutex<Vec<notify::Message>> = Mutex::new(Vec::new());
        static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn apply(n: Notification) -> Result<Option<(String, crate::inbox::Shown)>, String> {
            APPLIED.lock().unwrap().push(n.message);
            Ok(None)
        }
        let (tx, opened) = mpsc::channel();
        let tx = Mutex::new(tx);
        let dones: Arc<Mutex<Vec<crate::open::OpenDone>>> = Arc::default();
        let d = Arc::clone(&dones);
        let hooks = SinkHooks {
            on_shown: None,
            opener: Arc::new(move |instance: &str, instance_id: &str, url: &str| {
                let _ = tx.lock().unwrap().send((instance.to_string(), instance_id.to_string(), url.to_string()));
            }),
            on_open_done: Some(Arc::new(move |done| d.lock().unwrap().push(done))),
            log: |line| LOGGED.lock().unwrap().push(line.to_string()),
            wait_on_placer: None,
        };
        let to = Services::new("web-1".into(), "web-1-id".into(), sink(apply, hooks), no_control());
        let daemon = pair_with(to);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let send = |stream: u32, m: notify::Message| {
            let reply = send_notify(&daemon, stream, notify::encode(&m).as_bytes());
            assert!(reply.starts_with(notify::REPLY_OK), "reply: {reply:?}");
        };
        send(1, notify::Message::Open { at: now, url: "https://example.test/a".into() });
        assert_eq!(
            opened.recv_timeout(Duration::from_secs(5)).unwrap(),
            ("web-1".to_string(), "web-1-id".to_string(), "https://example.test/a".to_string())
        );
        send(3, notify::Message::Open { at: now, url: "ssh://example.test".into() });
        send(5, notify::Message::Open { at: now - 3600, url: "https://example.test/old".into() });
        assert!(opened.recv_timeout(Duration::from_millis(200)).is_err(), "refused ones aren't opened");
        let logged = LOGGED.lock().unwrap().clone();
        assert_eq!(logged.len(), 2, "{logged:?}");
        assert!(logged[0].starts_with("web-1: open refused, scheme `ssh`") && logged[0].ends_with("ssh://example.test"));
        assert!(logged[1].starts_with("web-1: open dropped") && logged[1].ends_with("https://example.test/old"));
        let dones = dones.lock().unwrap().clone();
        assert_eq!(dones.len(), 2, "{dones:?}");
        assert_eq!((dones[0].url.as_str(), dones[0].kind()), ("ssh://example.test", "refused"));
        assert_eq!(dones[0].line(), "web-1: open refused: scheme `ssh` (http and https only)");
        assert_eq!((dones[1].url.as_str(), dones[1].kind(), dones[1].profile.as_deref()), ("https://example.test/old", "refused", None));
        assert!(dones[1].line().starts_with("web-1: open refused: queued 360"), "{}", dones[1].line());
        assert!(APPLIED.lock().unwrap().is_empty(), "no open reached the Inbox");
        let note = notify::Message::Notify(notify::Record {
            level: notify::Level::Info,
            key: None,
            link: None,
            msg: "m".into(),
            at: now,
        });
        send(7, note.clone());
        assert_eq!(*APPLIED.lock().unwrap(), vec![note]);
    }

    #[test]
    fn a_failing_store_is_logged_once_per_reason() {
        static FAIL: Mutex<Option<String>> = Mutex::new(None);
        static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());
        fn apply(_: Notification) -> Result<Option<(String, crate::inbox::Shown)>, String> {
            FAIL.lock().unwrap().clone().map_or(Ok(None), Err)
        }
        let hooks = SinkHooks {
            on_shown: None,
            opener: Arc::new(|_: &str, _: &str, _: &str| {}),
            on_open_done: None,
            log: |line| LOGGED.lock().unwrap().push(line.to_string()),
            wait_on_placer: None,
        };
        let sink = sink(apply, hooks);
        let note = || Notification {
            instance: "web-1".into(),
            instance_id: "web-1-id".into(),
            message: notify::Message::Notify(notify::Record {
                level: notify::Level::Info,
                key: None,
                link: None,
                msg: "m".into(),
                at: 1,
            }),
        };
        *FAIL.lock().unwrap() = Some("disk full".into());
        assert!(sink(note()).is_err());
        assert!(sink(note()).is_err());
        *FAIL.lock().unwrap() = Some("locked\nout".into());
        assert!(sink(note()).is_err());
        *FAIL.lock().unwrap() = None;
        assert!(sink(note()).is_ok());
        *FAIL.lock().unwrap() = Some("disk full".into());
        assert!(sink(note()).is_err());
        let logged = LOGGED.lock().unwrap().clone();
        let why = "web-1: notification not stored (the helper keeps it and resends): ";
        assert_eq!(
            logged,
            vec![format!("{why}disk full"), format!("{why}{}", crate::open::printable("locked\nout")), format!("{why}disk full")]
        );
    }

    #[test]
    fn bridge_status_lines_skip_repeats() {
        let logged = Dedupe::default();
        let failed = |why: &str| BridgeStatus::Failed(why.into());
        let line = |s: &BridgeStatus| status_line(&logged, "c", s);
        assert_eq!(line(&BridgeStatus::Ready), None, "no failure logged yet");
        assert_eq!(line(&BridgeStatus::Pending), None);
        assert_eq!(line(&failed("no daemon")).as_deref(), Some("bridge c: no daemon"));
        assert_eq!(line(&BridgeStatus::Pending), None);
        assert_eq!(line(&failed("no daemon")), None);
        assert_eq!(line(&failed("timed out")).as_deref(), Some("bridge c: timed out"));
        assert_eq!(line(&BridgeStatus::Ready).as_deref(), Some("bridge c: ready"));
        assert_eq!(line(&BridgeStatus::Ready), None);
        assert_eq!(line(&failed("timed out")).as_deref(), Some("bridge c: timed out"), "a new failure");
        logged.retain(&[]);
        assert_eq!(line(&BridgeStatus::Ready), None, "a gone container's failure is forgotten");
    }

    #[test]
    fn a_missing_helper_is_retried_once_per_appearance() {
        let state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let mut info = state.instances["a"].clone();
        let mut tried = std::collections::HashSet::new();
        assert!(heal_now(&mut tried, &info, false));
        assert!(!heal_now(&mut tried, &info, false), "not again while it stays up");
        tried.clear();
        assert!(!heal_now(&mut tried, &info, true), "`run` has it in flight");
        info.devsbd_arch = Some(crate::devsbd::Arch::X86_64);
        assert!(!heal_now(&mut tried, &info, false), "recorded with the helper");
        info.devsbd_arch = None;
        assert!(heal_now(&mut tried, &info, false), "back after a stop, and once `run` is done");
    }

    #[test]
    fn apply_message_refuses_an_open() {
        let n = Notification {
            instance: "web-1".into(),
            instance_id: "web-1-id".into(),
            message: notify::Message::Open { at: 1, url: "https://x".into() },
        };
        assert!(apply_message(n).unwrap_err().contains("opener"));
    }

    #[test]
    fn a_failing_sink_gets_no_ok() {
        let (daemon, _rx) = service_pair_with(no_control(), false);
        let message = notify::Message::Notify(notify::Record {
            level: notify::Level::Info,
            key: None,
            link: None,
            msg: "m".into(),
            at: 1,
        });
        let reply = send_notify(&daemon, 1, notify::encode(&message).as_bytes());
        assert!(reply.is_empty(), "reply: {reply:?}");
    }

    #[test]
    fn sink_less_refuses_notify_and_control() {
        let none: Option<fn() -> Option<PathBuf>> = None;
        assert_eq!(open_stream(proto::channel::NOTIFY, none.as_ref(), None, None, &Arc::default()).err(), Some(""));
        assert_eq!(open_stream(proto::channel::CONTROL, none.as_ref(), None, None, &Arc::default()).err(), Some(""));
        assert_eq!(open_stream(proto::channel::SSH_AGENT, none.as_ref(), None, None, &Arc::default()).err(), Some(""));
        assert_eq!(open_stream(proto::channel::HTTP_PROXY, none.as_ref(), None, None, &Arc::default()).err(), Some(""));
    }

    #[test]
    fn handler_slots_bound_notify_and_control_opens() {
        let (to, _rx) = services("web-1", no_control());
        let held: Vec<_> = (0..MAX_HANDLERS).map(|_| HandlerSlot::acquire(&to.handlers, MAX_HANDLERS).unwrap()).collect();
        let none: Option<fn() -> Option<PathBuf>> = None;
        assert_eq!(open_stream(proto::channel::NOTIFY, none.as_ref(), None, Some(&to), &Arc::default()).err(), Some(proto::REFUSED_BUSY));
        assert_eq!(open_stream(proto::channel::CONTROL, none.as_ref(), None, Some(&to), &Arc::default()).err(), Some(proto::REFUSED_BUSY));
        assert_eq!(to.handlers.load(Ordering::Acquire), MAX_HANDLERS);
        drop(held);
        assert_eq!(to.handlers.load(Ordering::Acquire), 0);
        let conn = open_stream(proto::channel::NOTIFY, none.as_ref(), None, Some(&to), &Arc::default());
        assert!(conn.is_ok());
        drop(conn);
        let mut freed = false;
        for _ in 0..100 {
            if to.handlers.load(Ordering::Acquire) == 0 {
                freed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(freed, "handler thread released its slot");
    }

    #[test]
    fn control_stream_runs_the_handler_and_replies() {
        let (tx, calls) = mpsc::channel();
        let tx = Mutex::new(tx);
        let control: ControlHandler = Arc::new(move |key: &str, req: &Request| {
            let _ = tx.lock().unwrap().send((key.to_string(), req.clone()));
            Response::new(Status::Ok, "web-pr-1")
        });
        let (daemon, _notes) = service_pair(control);
        let req = Request {
            sandbox: Some("web".into()),
            key: Some("pr-1".into()),
            ..Request::new(control::Op::Ensure)
        };
        let reply = send_on(&daemon, 1, proto::channel::CONTROL, control::encode_request(&req).as_bytes());
        assert_eq!(reply, b"status ok\nbody web-pr-1\n");
        assert_eq!(calls.recv_timeout(Duration::from_secs(5)).unwrap(), ("web-1".to_string(), req));

        let reply = send_on(&daemon, 3, proto::channel::CONTROL, b"op boot\n");
        let resp = control::decode_response(std::str::from_utf8(&reply).unwrap()).unwrap();
        assert_eq!(resp.status, Status::Usage);
        assert!(resp.body.contains("bad op"), "{}", resp.body);
        let big = vec![b'x'; control::MAX_REQUEST + 1];
        let reply = send_on(&daemon, 5, proto::channel::CONTROL, &big);
        assert!(std::str::from_utf8(&reply).unwrap().starts_with("status usage\n"));
        assert!(calls.recv_timeout(Duration::from_millis(200)).is_err(), "handler not called");
    }

    #[test]
    fn worker_coalesces_and_joins() {
        let worker = Bridges::spawn_worker(None, None, None, BridgeBoard::default());
        for i in 0..100 {
            worker.send(vec![format!("devsandbox-c{i}")], vec![(format!("devsandbox-c{i}"), i)]);
        }
        drop(worker);
    }

    #[test_utils::docker_test(helper)]
    fn relays_host_agent_into_container_with_docker() -> Result<(), &'static str> {
        if !ok(Command::new("ssh-agent").arg("-h")) && !ok(Command::new("which").arg("ssh-agent")) {
            return Err("no host ssh-agent");
        }
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("devsbd-relay-{stamp}"));
        std::fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("agent.sock");
        let key = tmp.join("id");
        let name = format!("devsandbox-relay-test-{stamp}");

        let mut agent = Command::new("ssh-agent").arg("-D").arg("-a").arg(&sock).stdout(Stdio::null()).spawn().unwrap();
        let cleanup = || {
            let _ = agent.kill();
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&tmp);
        };
        crate::test_support::with_cleanup(cleanup, || {
            for _ in 0..100 {
                if sock.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(ok(Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "devsbd-relay-test", "-f"])
                .arg(&key)));
            assert!(ok(Command::new("ssh-add").arg(&key).env("SSH_AUTH_SOCK", &sock)));

            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            if !ok(crate::test_support::runtime_cmd().args(["exec", &name, "apk", "add", "--no-cache", "-q", "openssh-client-default"])) {
                return Err("apk add failed (no network?)");
            }
            let arch = install(&name, None).unwrap();
            let bridge = || {
                let agent_path = sock.clone();
                spawn_with(&name, hash(arch).unwrap(), Some(move || Some(agent_path.clone())), None).unwrap()
            };
            let ssh_add = || {
                crate::test_support::runtime_cmd()
                    .args(["exec", "-e", "SSH_AUTH_SOCK=/run/devsandbox/ssh-agent.sock", &name, "ssh-add", "-l"])
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            };
            let list = || String::from_utf8_lossy(&ssh_add().wait_with_output().unwrap().stdout).into_owned();
            let pidfile = || {
                let out = crate::test_support::runtime_cmd().args(["exec", &name, "cat", "/run/devsandbox/devsbd.pid"]).output().unwrap();
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };

            let boot = bridge();
            assert_eq!(boot.outcome(Duration::from_secs(10)), Some(Ok(())), "self-started daemon");
            assert!(list().contains("devsbd-relay-test"), "via self-started daemon");
            drop(boot);

            start_daemon(&name);
            let early = ssh_add();
            std::thread::sleep(Duration::from_millis(300));
            let long = bridge();
            let out = String::from_utf8_lossy(&early.wait_with_output().unwrap().stdout).into_owned();
            assert!(out.contains("devsbd-relay-test"), "held client: {out}");
            assert_eq!(long.outcome(Duration::from_secs(5)), Some(Ok(())));

            let short = bridge();
            assert_eq!(short.outcome(Duration::from_secs(5)), Some(Ok(())));
            assert!(list().contains("devsbd-relay-test"), "via newest bridge");
            drop(short);
            let mut fell_back = false;
            for _ in 0..50 {
                if list().contains("devsbd-relay-test") {
                    fell_back = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(fell_back, "daemon fell back to the older bridge");
            assert!(!long.is_done());

            let old = pidfile();
            let old_pid = old.split_whitespace().next().unwrap().to_string();
            let fake = format!("printf '{old_pid} outdated\\n' > /run/devsandbox/devsbd.pid");
            assert!(ok(crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", &fake])));
            start_daemon(&name);
            let mut replaced = false;
            for _ in 0..50 {
                let now = pidfile();
                if !now.is_empty() && !now.starts_with(&format!("{old_pid} ")) {
                    assert_eq!(now.split_whitespace().nth(1), hash(arch), "{now}");
                    replaced = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(replaced, "new daemon took over");
            for _ in 0..50 {
                if long.is_done() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(long.is_done(), "old daemon's bridge ended");
            let fresh = bridge();
            assert_eq!(fresh.outcome(Duration::from_secs(5)), Some(Ok(())));
            assert!(list().contains("devsbd-relay-test"), "via new daemon");
            let before = pidfile();
            start_daemon(&name);
            std::thread::sleep(Duration::from_millis(300));
            assert_eq!(pidfile(), before);

            drop(fresh);
            let killed = "kill $(cut -d' ' -f1 /run/devsandbox/devsbd.pid)";
            assert!(ok(crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", killed])));
            let revived = bridge();
            assert_eq!(revived.outcome(Duration::from_secs(10)), Some(Ok(())), "revived daemon");
            assert!(list().contains("devsbd-relay-test"), "via revived daemon");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn agent_less_bridge_does_not_steal_agent_routing_with_docker() -> Result<(), &'static str> {
        if !ok(Command::new("ssh-agent").arg("-h")) && !ok(Command::new("which").arg("ssh-agent")) {
            return Err("no host ssh-agent");
        }
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let tmp = std::env::temp_dir().join(format!("devsbd-agentroute-{stamp}"));
        std::fs::create_dir_all(&tmp).unwrap();
        let sock = tmp.join("agent.sock");
        let key = tmp.join("id");
        let name = format!("devsandbox-agentroute-test-{stamp}");
        let mut agent = Command::new("ssh-agent").arg("-D").arg("-a").arg(&sock).stdout(Stdio::null()).spawn().unwrap();
        let cleanup = || {
            let _ = agent.kill();
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&tmp);
        };
        crate::test_support::with_cleanup(cleanup, || {
            for _ in 0..100 {
                if sock.exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(ok(Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-C", "devsbd-agentroute", "-f"])
                .arg(&key)));
            assert!(ok(Command::new("ssh-add").arg(&key).env("SSH_AUTH_SOCK", &sock)));
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            if !ok(crate::test_support::runtime_cmd().args(["exec", &name, "apk", "add", "--no-cache", "-q", "openssh-client-default"])) {
                return Err("apk add failed (no network?)");
            }
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let list = || {
                let out = crate::test_support::runtime_cmd()
                    .args(["exec", "-e", "SSH_AUTH_SOCK=/run/devsandbox/ssh-agent.sock", &name, "ssh-add", "-l"])
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };

            let agent_path = sock.clone();
            let agent_bridge = spawn_with(&name, hash(arch).unwrap(), Some(move || Some(agent_path.clone())), None).unwrap();
            assert_eq!(agent_bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "agent bridge");
            assert!(list().contains("devsbd-agentroute"), "via agent bridge");

            let mut port_bridges = Vec::new();
            for round in 0..6 {
                let outputs = std::thread::scope(|s| {
                    let clients: Vec<_> = (0..12)
                        .map(|i| {
                            let list = &list;
                            s.spawn(move || {
                                std::thread::sleep(Duration::from_millis(15 * i));
                                list()
                            })
                        })
                        .collect();
                    let none: Option<fn() -> Option<PathBuf>> = None;
                    let port_bridge = spawn_with(&name, hash(arch).unwrap(), none, None).unwrap();
                    assert_eq!(port_bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "agent-less bridge");
                    port_bridges.push(port_bridge);
                    clients.into_iter().map(|c| c.join().unwrap()).collect::<Vec<_>>()
                });
                for (i, out) in outputs.iter().enumerate() {
                    assert!(out.contains("devsbd-agentroute"), "round {round} client {i}: agent-less bridge stole routing: {out:?}");
                }
            }
            assert!(list().contains("devsbd-agentroute"), "agent-less bridge stole routing");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn delivers_container_notify_to_the_sink_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-notify-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let (to, rx) = services("notify-test", no_control());
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            assert!(ok(crate::test_support::runtime_cmd().args(["exec", &name, BIN, "notify", "--key", "k", "hello"])));
            let got = rx.recv_timeout(Duration::from_secs(15)).expect("notification delivered");
            assert_eq!(got.instance, "notify-test");
            assert_eq!(
                got.message,
                notify::Message::Notify(notify::Record {
                    level: notify::Level::Info,
                    key: Some("k".into()),
                    link: None,
                    msg: "hello".into(),
                    at: got.message.at(),
                })
            );
            let list = format!("ls -A {}", notify::OUTBOX);
            let mut empty = false;
            for _ in 0..50 {
                let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", &list]).output().unwrap();
                if out.status.success() && out.stdout.is_empty() {
                    empty = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(empty, "outbox drained");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn container_opens_reach_the_opener_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-open-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            fn apply(n: Notification) -> Result<Option<(String, crate::inbox::Shown)>, String> {
                panic!("an open reached the Inbox: {:?}", n.message)
            }
            let (tx, opened) = mpsc::channel();
            let tx = Mutex::new(tx);
            let hooks = SinkHooks {
                on_shown: None,
                opener: Arc::new(move |instance: &str, _: &str, url: &str| {
                    let _ = tx.lock().unwrap().send((instance.to_string(), url.to_string()));
                }),
                on_open_done: None,
                log: |line| panic!("open refused or dropped: {line}"),
                wait_on_placer: None,
            };
            let to = Services::new("open-test".into(), "open-test-id".into(), sink(apply, hooks), no_control());
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let exec = |env: &[&str], script: &str| {
                let mut cmd = crate::test_support::runtime_cmd();
                cmd.arg("exec");
                for e in env {
                    cmd.args(["-e", e]);
                }
                cmd.args([name.as_str(), "sh", "-c", script]).output().unwrap()
            };

            let link = exec(&[], "readlink /usr/local/bin/xdg-open");
            assert_eq!(String::from_utf8_lossy(&link.stdout).trim(), BIN, "linked where nothing was");
            assert!(exec(&[], "xdg-open https://example.test/a").status.success());
            assert_eq!(
                opened.recv_timeout(Duration::from_secs(15)).expect("xdg-open delivered"),
                ("open-test".to_string(), "https://example.test/a".to_string())
            );
            let browser = format!("BROWSER={}", crate::devsbd::OPENER);
            assert!(exec(&[&browser], "$BROWSER 'https://example.test/b?x=1'").status.success());
            assert_eq!(
                opened.recv_timeout(Duration::from_secs(15)).expect("$BROWSER delivered"),
                ("open-test".to_string(), "https://example.test/b?x=1".to_string())
            );
            let file = exec(&[], "xdg-open report.pdf");
            assert_eq!(file.status.code(), Some(3));
            assert_eq!(
                String::from_utf8_lossy(&file.stderr).trim(),
                "devsbd: opening files isn't supported; open URLs only"
            );
            assert_eq!(exec(&[], "xdg-open").status.code(), Some(1), "usage");
            assert!(opened.recv_timeout(Duration::from_millis(300)).is_err(), "nothing else opened");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn install_keeps_an_images_own_xdg_open_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let names = [format!("devsandbox-own-open-test-{stamp}"), format!("devsandbox-own-open-link-test-{stamp}")];
        let cleanup = || {
            for name in &names {
                let _ = crate::test_support::runtime_cmd().args(["rm", "-f", name]).output();
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            let sh = |name: &str, script: &str| {
                let out = crate::test_support::runtime_cmd().args(["exec", name, "sh", "-c", script]).output().unwrap();
                assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            let mine = "printf '#!/bin/sh\\necho mine\\n' > /usr/local/bin/xdg-open && chmod 755 /usr/local/bin/xdg-open";
            let dangling = "ln -s /opt/nowhere/xdg-open /usr/local/bin/xdg-open";
            for (name, setup) in names.iter().zip([mine, dangling]) {
                assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", name, "alpine:3.20", "sleep", "300"])));
                sh(name, setup);
                install(name, None).unwrap();
                let opener = format!("readlink {}", crate::devsbd::OPENER);
                assert_eq!(sh(name, &opener), "devsbd", "the BIN_DIR names are linked");
            }
            assert_eq!(sh(&names[0], "xdg-open https://example.test"), "mine", "the image's file kept");
            assert_eq!(sh(&names[1], "readlink /usr/local/bin/xdg-open"), "/opt/nowhere/xdg-open", "the image's link kept");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn coalesces_queued_thread_puts_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-thread-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);

            let put = |title: &str| {
                let json = format!(r#"{{"key":"pr-1","title":"{title}","state":"active"}}"#);
                ok(crate::test_support::runtime_cmd().args(["exec", &name, BIN, "thread", "put", "--json", &json]))
            };
            assert!(put("first"));
            assert!(put("second"));
            assert!(ok(crate::test_support::runtime_cmd().args(["exec", &name, BIN, "notify", "--key", "pr-1", "hello"])));
            let count = format!("ls -A {} | wc -l", notify::OUTBOX);
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", &count]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "2", "the first put was replaced");

            let (to, rx) = services("thread-test", no_control());
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let first = rx.recv_timeout(Duration::from_secs(15)).expect("put delivered");
            match first.message {
                notify::Message::ThreadPut { key, body, .. } => {
                    assert_eq!(key, "pr-1");
                    assert!(body.contains("second"), "the newest put won: {body}");
                }
                other => panic!("expected a thread put, got {other:?}"),
            }
            let second = rx.recv_timeout(Duration::from_secs(15)).expect("notify delivered");
            assert!(matches!(second.message, notify::Message::Notify(_)), "{:?}", second.message);
            assert!(rx.recv_timeout(Duration::from_secs(2)).is_err(), "exactly one put arrived");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn coalesces_queued_thread_sends_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-send-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let devsbd = |args: &[&str]| crate::test_support::runtime_cmd().args(["exec", &name, BIN]).args(args).output().unwrap();

            let features = devsbd(&["features"]);
            assert!(String::from_utf8_lossy(&features.stdout).lines().any(|l| l == "thread-send"), "{features:?}");

            let put = r#"{"key":"pr-1","title":"PR 1","state":"active"}"#;
            assert!(devsbd(&["thread", "put", "--json", put]).status.success());
            let send = |id: &str, text: &str| {
                let json = format!(r#"{{"thread":"pr-1","id":"{id}","blocks":[{{"type":"markdown","text":"{text}"}}]}}"#);
                devsbd(&["thread", "send", "--json", &json])
            };
            assert!(send("a", "a1").status.success());
            assert!(send("b", "b1").status.success());
            assert!(send("a", "a2").status.success());
            assert!(devsbd(&["thread", "withdraw", "pr-1", "b"]).status.success());
            let bad = send("Bad", "x");
            assert_eq!(bad.status.code(), Some(2), "{bad:?}");
            assert!(String::from_utf8_lossy(&bad.stderr).contains("bad id `Bad`"), "{bad:?}");
            let count = format!("ls -A {} | wc -l", notify::OUTBOX);
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", &count]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "3", "put, send a, withdraw b");

            let (to, rx) = services("send-test", no_control());
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let mut got = Vec::new();
            for _ in 0..3 {
                got.push(rx.recv_timeout(Duration::from_secs(15)).expect("record delivered").message);
            }
            assert!(matches!(&got[0], notify::Message::ThreadPut { key, .. } if key == "pr-1"), "{got:?}");
            assert!(
                matches!(&got[1], notify::Message::ThreadSend { key, id, body, .. } if key == "pr-1" && id == "a" && body.contains("a2")),
                "a's newest body, ahead of b: {got:?}"
            );
            assert!(matches!(&got[2], notify::Message::ThreadWithdraw { id, .. } if id == "b"), "{got:?}");
            assert!(rx.recv_timeout(Duration::from_secs(2)).is_err(), "nothing else arrived");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn serves_container_control_requests_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-control-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let ensure = || crate::test_support::runtime_cmd().args(["exec", &name, BIN, "ensure", "web", "--key", "pr-1"]).output().unwrap();

            let out = ensure();
            assert_eq!(out.status.code(), Some(control::EXIT_NO_HOST), "{out:?}");
            assert!(String::from_utf8_lossy(&out.stderr).contains("no host connected"), "{out:?}");

            let (tx, calls) = mpsc::channel();
            let tx = Mutex::new(tx);
            let control: ControlHandler = Arc::new(move |key: &str, req: &Request| {
                let _ = tx.lock().unwrap().send((key.to_string(), req.clone()));
                Response::new(Status::Ok, "web-pr-1")
            });
            let (to, _notes) = services("control-test", control);
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let mut out = ensure();
            for _ in 0..50 {
                if out.status.code() != Some(control::EXIT_NO_HOST) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
                out = ensure();
            }
            assert_eq!(out.status.code(), Some(0), "{out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), "web-pr-1\n");
            let (key, req) = calls.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(key, "control-test");
            assert_eq!((req.op, req.sandbox.as_deref(), req.key.as_deref()), (control::Op::Ensure, Some("web"), Some("pr-1")));

            let out = crate::test_support::runtime_cmd().args(["exec", &name, BIN, "ensure", "web"]).output().unwrap();
            assert_eq!(out.status.code(), Some(control::EXIT_USAGE), "{out:?}");
            assert!(calls.recv_timeout(Duration::from_millis(200)).is_err());

            drop(bridge);
            let mut code = None;
            for _ in 0..50 {
                code = ensure().status.code();
                if code == Some(control::EXIT_NO_HOST) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(code, Some(control::EXIT_NO_HOST), "after the bridge ended");
            Ok(())
        })
    }

    #[test]
    fn follow_stream_runs_the_follow_handler() {
        let (d_r, h_w) = std::io::pipe().unwrap();
        let (h_r, d_w) = std::io::pipe().unwrap();
        let daemon = Mux::new(d_w);
        let host = Mux::new(h_w);
        let (mut to, _rx) = services("web-1", no_control());
        to.follow = Arc::new(|key: &str, req: &Request, out: &mut dyn Write| {
            let _ = write!(out, "status ok\nbody \n{key} {}\n", req.key.as_deref().unwrap_or("-"));
        });
        let d = Arc::clone(&daemon);
        std::thread::spawn(move || d.serve(d_r, |_, _| Err("")));
        std::thread::spawn(move || {
            let none: Option<fn() -> Option<PathBuf>> = None;
            host.serve(h_r, move |_, ch| open_stream(ch, none.as_ref(), None, Some(&to), &Arc::default()))
        });
        let reply = send_on(&daemon, 1, proto::channel::CONTROL, b"op events-follow\nkey pr-1\n");
        assert_eq!(reply, b"status ok\nbody \nweb-1 pr-1\n");
    }

    #[test]
    fn access_wait_stream_reads_the_bridges_own_requests() {
        use crate::broker::asks::{Answer, Ask, AskKey, Registry};
        let dir = std::env::temp_dir().join(format!("dsv-bridge-access-{}", std::process::id()));
        let asks = Arc::new(Registry::new(dir));
        let ask = |instance_id: &str| Ask {
            key: AskKey { instance_id: instance_id.into(), credential: "gh".into(), scope: "pr.write".into(), repo: None, presence: None },
            instance: "web-1".into(),
            sandbox: "web".into(),
            kind: "github".into(),
            method: "POST".into(),
            route: "/".into(),
            hold: Duration::ZERO,
            login: None,
        };
        let ours = asks.ask(&ask("web-1-id")).unwrap();
        let theirs = asks.ask(&ask("web-2-id")).unwrap();
        let (ours_id, theirs_id) = (ours.id().to_string(), theirs.id().to_string());
        asks.wait(ours);
        asks.wait(theirs);
        asks.answer(&ours_id, Answer::Once).unwrap();
        asks.answer(&theirs_id, Answer::Once).unwrap();
        let (mut to, _rx) = services("web-1", no_control());
        to.follow = Arc::new(|_: &str, _: &Request, _: &mut dyn Write| panic!("follow handler called"));
        to.access = access_wait(Some(asks));
        let daemon = pair_with(to);
        let wait = |stream: u32, id: &str| {
            let req = format!("op access-wait\nid {id}\ntimeout 0\n");
            String::from_utf8(send_on(&daemon, stream, proto::channel::CONTROL, req.as_bytes())).unwrap()
        };
        assert_eq!(wait(1, &ours_id), "status ok\nbody once\n");
        assert_eq!(wait(3, &theirs_id), "status ok\nbody unknown\n", "another instance's request");
    }

    #[test]
    fn a_placed_instances_access_wait_goes_to_its_placer_and_a_local_ones_to_the_asks_here() {
        let on_placer: PlacedWait = Arc::new(|info: &Instance, req: &Request, out: &mut dyn Write| {
            let placement = info.placement.as_deref().unwrap_or_default();
            let _ = write!(out, "{placement} {}", req.id.as_deref().unwrap_or_default());
        });
        let req = control::decode_request("op access-wait\nid R-0123456789AB\ntimeout 0\n").unwrap();
        let waited = |info: &Instance, on_placer: Option<&PlacedWait>| {
            let mut out = Vec::new();
            access_handler(info, None, on_placer)(&info.instance_id, &req, &mut out);
            String::from_utf8(out).unwrap()
        };
        let mut info = crate::broker::policy::tests::instance("web-1", Vec::new());
        assert_eq!(waited(&info, Some(&on_placer)), "status ok\nbody unknown\n", "a local instance: this host's asks");
        info.placement = Some("P-0123456789AB".into());
        assert_eq!(waited(&info, Some(&on_placer)), "P-0123456789AB R-0123456789AB");
        assert_eq!(waited(&info, None), "status ok\nbody unknown\n", "no hook: this host's asks");
    }

    fn host_reply(path: &Path, owner: &str, text: &str) {
        use crate::inbox::{store, Compose, State as TState, ThreadPut};
        store::update_at(path, |i| {
            let find = |i: &crate::inbox::Inbox| i.threads.iter().find(|t| t.owner == owner).map(|t| t.id);
            if find(i).is_none() {
                let put = ThreadPut {
                    key: "pr-1".into(),
                    title: "PR 1".into(),
                    state: TState::NeedsYou,
                    compose: Some(Compose::default()),
                    ..ThreadPut::default()
                };
                i.put(owner, owner, 1, put);
            }
            let id = find(i).unwrap();
            i.apply(&crate::inbox::Op::Reply { thread: id, text: text.into() }, 2, "tui");
        })
        .unwrap();
    }

    fn follower(name: &str) -> (std::process::Child, mpsc::Receiver<String>) {
        use std::io::BufRead;
        let mut child = crate::test_support::runtime_cmd()
            .args(["exec", name, BIN, "events", "--follow"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        (child, rx)
    }

    fn next_event(rx: &mpsc::Receiver<String>) -> Option<String> {
        loop {
            let line = rx.recv_timeout(Duration::from_secs(15)).ok()?;
            if line != control::FOLLOW_PING_LINE {
                return Some(line);
            }
        }
    }

    fn exit_within(child: &mut std::process::Child, secs: u64) -> Option<i32> {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait().unwrap() {
                return status.code();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        None
    }

    #[test_utils::docker_test(helper)]
    fn follows_events_with_docker() -> Result<(), &'static str> {
        use crate::commands::dispatch::{follow_events, Followers};
        const OWNER: &str = "follow-owner";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-follow-test-{stamp}");
        let dir = std::env::temp_dir().join(format!("devsandbox-follow-docker-{stamp}"));
        let path = dir.join("inbox.json");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            host_reply(&path, OWNER, "before");

            let followers = Arc::new(Followers::new());
            let bridge_for = || {
                let control: ControlHandler = Arc::new(|_: &str, _: &Request| Response::new(Status::Ok, "[]"));
                let (mut to, _notes) = services("follow-test", control);
                let (path, followers) = (path.clone(), Arc::clone(&followers));
                to.follow = Arc::new(move |_: &str, req: &Request, out: &mut dyn Write| {
                    let ping = Duration::from_secs(1);
                    if let Err(resp) = follow_events(&path, OWNER, req.key.as_deref(), out, &followers, ping) {
                        let _ = out.write_all(control::encode_response(&resp).as_bytes());
                    }
                });
                let none: Option<fn() -> Option<PathBuf>> = None;
                let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(to)).unwrap();
                assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
                let ls = || crate::test_support::runtime_cmd().args(["exec", &name, BIN, "ls"]).output().unwrap().status.code();
                let mut code = ls();
                for _ in 0..50 {
                    if code == Some(0) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                    code = ls();
                }
                assert_eq!(code, Some(0), "control routable");
                bridge
            };
            let text = |line: &str| -> String {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                v["text"].as_str().unwrap_or_default().to_string()
            };

            let bridge = bridge_for();
            let (mut first, first_rx) = follower(&name);
            assert_eq!(next_event(&first_rx).map(|l| text(&l)).as_deref(), Some("before"), "pending first");
            host_reply(&path, OWNER, "after");
            assert_eq!(next_event(&first_rx).map(|l| text(&l)).as_deref(), Some("after"), "enqueued on the host");
            let ping = first_rx.recv_timeout(Duration::from_secs(5)).expect("a ping");
            assert_eq!(ping, control::FOLLOW_PING_LINE);

            let (mut second, second_rx) = follower(&name);
            assert_eq!(next_event(&first_rx).as_deref(), Some(control::FOLLOW_REPLACED_LINE));
            assert_eq!(exit_within(&mut first, 10), Some(0), "replaced exits 0");
            assert_eq!(next_event(&second_rx).map(|l| text(&l)).as_deref(), Some("before"));
            assert_eq!(next_event(&second_rx).map(|l| text(&l)).as_deref(), Some("after"));

            drop(bridge);
            assert_eq!(exit_within(&mut second, 20), Some(control::EXIT_NO_HOST), "bridge gone");

            let _bridge = bridge_for();
            let (mut third, third_rx) = follower(&name);
            assert_eq!(next_event(&third_rx).map(|l| text(&l)).as_deref(), Some("before"));
            let kill = "kill $(cut -d' ' -f1 /run/devsandbox/devsbd.pid)";
            assert!(ok(crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", kill])));
            assert_eq!(exit_within(&mut third, 20), Some(control::EXIT_NO_HOST), "daemon killed");
            Ok(())
        })
    }

    struct HttpBroker;

    impl Broker for HttpBroker {
        fn serve(&self, caller: &Caller, header: proto::ProxyHeader, mut stream: UnixStream) {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).is_ok_and(|n| n == 1) {
                head.push(byte[0]);
            }
            let body = format!("{} {:?}\n", caller.instance, header);
            let answer = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = stream.write_all(answer.as_bytes());
        }
    }

    #[test_utils::docker_test(helper)]
    fn brokers_a_loopback_listener_and_writes_phantoms_with_docker() -> Result<(), &'static str> {
        use super::super::brokerfile::{BrokerSpec, Listener, Mode, PhantomFile};
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-broker-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        let sh = |script: &str| {
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", script]).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            assert!(sh("adduser -D -u 1234 u && printf real > /home/u/.taken && chown u /home/u/.taken").0);
            let arch = install(&name, None).unwrap();
            let file = |path: &str, phantom: &str| PhantomFile {
                owner: "u".into(),
                path: path.into(),
                phantom: phantom.into(),
                content: format!("token={phantom}\n"),
            };
            let spec = BrokerSpec {
                listeners: vec![Listener { port: 41001, mode: Mode::BaseUrl { upstream: "sentry.io".into() } }],
                proxy_listeners: Vec::new(),
                files: vec![file("/home/u/.config/sentry/rc", "p1"), file("/home/u/.taken", "p2")],
                proxy_env: Vec::new(),
                credentials: Vec::new(),
            };
            super::super::sync_broker(&name, Some(&spec)).unwrap();
            start_daemon(&name);

            let broker: Arc<dyn Broker> = Arc::new(HttpBroker);
            let (to, _notes) = services("broker-test", no_control());
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, Some(Services { broker: Some(broker), ..to })).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let mut got = (false, String::new());
            for _ in 0..50 {
                got = sh("wget -qO- http://127.0.0.1:41001/api/0/");
                if got.0 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(got.1, "broker-test BaseUrl { upstream: \"sentry.io\", listener: 41001 }\n");

            assert_eq!(sh("stat -c '%U %a' /home/u/.config/sentry/rc && cat /home/u/.config/sentry/rc").1, "u 600\ntoken=p1\n");
            assert_eq!(sh("stat -c '%U' /home/u/.config").1, "u\n", "parent dirs made as the owner");
            assert_eq!(sh("cat /home/u/.taken").1, "real", "a file that isn't a phantom is left alone");
            assert_eq!(sh("stat -c '%a' /run/devsandbox/broker").1, "644\n");
            Ok(())
        })
    }

    struct TaggedEchoBroker;

    impl Broker for TaggedEchoBroker {
        fn serve(&self, caller: &Caller, _header: proto::ProxyHeader, mut stream: UnixStream) {
            let mut buf = [0u8; 256];
            while let Ok(n @ 1..) = stream.read(&mut buf) {
                let line = format!("{} {}", caller.instance, String::from_utf8_lossy(&buf[..n]));
                if stream.write_all(line.as_bytes()).is_err() {
                    break;
                }
            }
        }
    }

    #[test_utils::docker_test(helper)]
    fn a_proxied_connection_outlives_a_helper_takeover_with_docker() -> Result<(), &'static str> {
        use super::super::brokerfile::{BrokerSpec, Listener, Mode};
        use std::io::{BufRead, BufReader};
        use std::process::{Child, ChildStdin, ChildStdout};

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-helper-handoff-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        let sh = |script: &str| {
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", script]).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        struct Client(Child, ChildStdin, BufReader<ChildStdout>, String);
        let connect = || {
            let script = "echo \x24\x24; exec nc 127.0.0.1 41002";
            let mut child = crate::test_support::runtime_cmd()
                .args(["exec", "-i", &name, "sh", "-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let (stdin, mut stdout) = (child.stdin.take().unwrap(), BufReader::new(child.stdout.take().unwrap()));
            let mut pid = String::new();
            stdout.read_line(&mut pid).unwrap();
            Client(child, stdin, stdout, pid.trim().to_string())
        };
        let say = |c: &mut Client, line: &str| {
            c.1.write_all(line.as_bytes()).unwrap();
            let mut back = String::new();
            c.2.read_line(&mut back).unwrap();
            back
        };
        let served = |instance: &str, line: &str| {
            for _ in 0..30 {
                let mut c = connect();
                if say(&mut c, line) == format!("{instance} {line}") {
                    return c;
                }
                let _ = sh(&format!("kill {}", c.3));
                let _ = c.0.wait();
                std::thread::sleep(Duration::from_millis(200));
            }
            panic!("never served by {instance}");
        };
        let brokered = |instance: &str| {
            let broker: Arc<dyn Broker> = Arc::new(TaggedEchoBroker);
            Some(Services { broker: Some(broker), ..services(instance, no_control()).0 })
        };
        let pidfile = || sh("cat /run/devsandbox/devsbd.pid").1;
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            let spec = BrokerSpec {
                listeners: vec![Listener { port: 41002, mode: Mode::BaseUrl { upstream: "sentry.io".into() } }],
                proxy_listeners: Vec::new(),
                files: Vec::new(),
                proxy_env: Vec::new(),
                credentials: Vec::new(),
            };
            super::super::sync_broker(&name, Some(&spec)).unwrap();
            start_daemon(&name);
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge_a = spawn_with(&name, hash(arch).unwrap(), none, brokered("a")).unwrap();
            assert_eq!(bridge_a.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge to helper A");
            let mut through_a = served("a", "one\n");

            bridge_a.quiesce();
            let old = pidfile();
            let old_pid = old.split_whitespace().next().unwrap().to_string();
            let outdated = format!("printf '{old_pid} outdated\\n' > /run/devsandbox/devsbd.pid");
            assert!(sh(&outdated).0);
            start_daemon(&name);
            let mut replaced = false;
            for _ in 0..50 {
                let now = pidfile();
                if !now.is_empty() && !now.starts_with(&format!("{old_pid} ")) {
                    replaced = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(replaced, "helper B took over");

            let bridge_b = spawn_with(&name, hash(arch).unwrap(), none, brokered("b")).unwrap();
            assert_eq!(bridge_b.outcome(Duration::from_secs(10)), Some(Ok(())), "a new bridge reaches helper B");
            let mut through_b = served("b", "two\n");
            assert_eq!(say(&mut through_a, "still\n"), "a still\n", "the connection opened through A survived the takeover");
            assert!(!bridge_a.is_done(), "the lame duck keeps the drained host's bridge while it carries a stream");
            let alive = format!("[ -d /proc/{old_pid} ] && ! grep -q '^State:.*Z' /proc/{old_pid}/status");
            assert!(sh(&alive).0, "helper A runs on as a lame duck");

            assert!(sh(&format!("kill {}", through_a.3)).0);
            let _ = through_a.0.wait();
            let mut ended = false;
            for _ in 0..50 {
                if bridge_a.is_done() && !sh(&alive).0 {
                    ended = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(ended, "helper A ended its bridge and exited after its last stream");
            assert_eq!(say(&mut through_b, "three\n"), "b three\n", "helper B serves on");
            let _ = sh(&format!("kill {}", through_b.3));
            let _ = through_b.0.wait();
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn forwards_a_connect_to_a_loopback_server_with_docker() -> Result<(), &'static str> {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::mpsc;

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-forward-test-{stamp}");
        let serve = "busybox nc -lk -s 127.0.0.1 -p 8080 -e cat";
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sh", "-c", serve])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_with(&name, hash(arch).unwrap(), none, None).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            assert_eq!(
                bridge.peer_caps(),
                Some(caps::TCP_FORWARD | caps::PORT_INFO | caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND),
                "daemon advertises TCP_FORWARD, PORT_INFO, RPC, ENDPOINT and ENDPOINT_COMMAND"
            );

            let mut round_tripped = false;
            for _ in 0..30 {
                let (mut ours, theirs) = UnixStream::pair().unwrap();
                ours.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let (tx, closed) = mpsc::channel();
                let Ok(_id) = bridge.connect(theirs, "127.0.0.1", 8080, move |r| {
                    let _ = tx.send(r);
                }) else {
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                };
                ours.write_all(b"ping\n").unwrap();
                let mut buf = [0u8; 5];
                match ours.read_exact(&mut buf) {
                    Ok(()) if &buf == b"ping\n" => {
                        round_tripped = true;
                        break;
                    }
                    _ => {
                        let _ = closed.recv_timeout(Duration::from_secs(1));
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
            assert!(round_tripped, "loopback echo did not round-trip through the forward");

            let procs = bridge.listening(8080, Duration::from_secs(2)).unwrap();
            assert!(!procs.is_empty() && procs.iter().all(|(pid, comm)| *pid > 0 && !comm.is_empty()), "{procs:?}");
            assert_eq!(bridge.listening(9, Duration::from_secs(2)).unwrap(), []);

            let (_ours, theirs) = UnixStream::pair().unwrap();
            let (tx, closed) = mpsc::channel();
            bridge.connect(theirs, "127.0.0.1", 9, move |r| {
                let _ = tx.send(r);
            })
            .unwrap();
            let reason = closed.recv_timeout(Duration::from_secs(10)).unwrap();
            assert!(reason.contains("refused"), "closed port reason: {reason:?}");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn a_managed_bridge_publishes_its_link_with_docker() -> Result<(), &'static str> {
        use super::super::rpc::{self, Call, Record};

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-rpc-link-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let board = BridgeBoard::default();
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let link = board.link(&name).expect("published by the handshake");
            assert_ne!(link.caps & caps::RPC, 0);

            let (tx, closed) = mpsc::channel();
            let (_, mut conn) = link
                .open_rpc(move |r| {
                    let _ = tx.send(r);
                })
                .unwrap();
            let Conn::Unix(s) = &conn else { unreachable!() };
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            rpc::write_record(&mut conn, &Record::Call(Call { method: "rpc.methods".into(), ..Call::default() })).unwrap();
            conn.shutdown(std::net::Shutdown::Write).unwrap();
            let Ok(Some(Record::Result(o))) = rpc::read_record(&mut conn) else { panic!("no result") };
            assert!(o.strs("methods").unwrap().contains(&"rpc.methods@1".to_string()), "{o:?}");
            assert_eq!(rpc::read_record(&mut conn).unwrap(), None);
            assert_eq!(closed.recv_timeout(Duration::from_secs(10)).unwrap(), "", "clean both-Eof end");

            drop(bridge);
            let deadline = Instant::now() + Duration::from_secs(10);
            while board.link(&name).is_some() {
                assert!(Instant::now() < deadline, "the link outlived its bridge");
                std::thread::sleep(Duration::from_millis(20));
            }
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn an_endpoint_stream_reaches_a_unix_socket_in_the_container_with_docker() -> Result<(), &'static str> {
        use crate::serve::helper::{EndpointError, HelperClient};
        use std::io::{Read, Write};

        const ECHO: &str = "import socket\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind('/run/echo.sock')\n\
            s.listen()\n\
            while True:\n    \
                c, _ = s.accept()\n    \
                while (b := c.recv(4096)):\n        \
                    c.sendall(b)\n    \
                c.close()\n";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-test-{stamp}");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            let run = ["run", "-d", "--name", &name, "python:3.13-alpine", "python3", "-c", ECHO];
            assert!(ok(crate::test_support::runtime_cmd().args(run)));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let board = BridgeBoard::default();
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let client = HelperClient::new(board.clone(), |_| {});

            let deadline = Instant::now() + Duration::from_secs(20);
            let mut conn = loop {
                match client.open_endpoint(&name, "e of i", &crate::devsbd::endpoint::Request::Socket("/run/echo.sock".into())) {
                    Ok(conn) => break conn,
                    Err(EndpointError::Refused(_)) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(200)),
                    Err(e) => panic!("open_endpoint: {e}"),
                }
            };
            let Conn::Unix(s) = &conn else { unreachable!() };
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            conn.write_all(b"ping\n").unwrap();
            let mut buf = [0u8; 5];
            conn.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"ping\n");
            conn.shutdown(std::net::Shutdown::Write).unwrap();
            let mut rest = Vec::new();
            conn.read_to_end(&mut rest).unwrap();
            assert!(rest.is_empty(), "the server closed on our Eof: {rest:?}");

            let nope = crate::devsbd::endpoint::Request::Socket("/run/nope.sock".into());
            let Err(EndpointError::Refused(why)) = client.open_endpoint(&name, "e of i", &nope) else {
                panic!("a missing socket was not refused")
            };
            assert_eq!(why, "no such socket (/run/nope.sock)");
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn endpoint_open_on_the_daemon_reaches_the_containers_socket_with_docker() -> Result<(), &'static str> {
        use crate::serve::daemon::tests::{hello_at, opts, scratch, spawn_daemon, v};
        use crate::serve::daemon::{Exit, Options};
        use crate::serve::helper::HelperClient;
        use std::io::{BufRead, BufReader, Read, Write};

        const ECHO: &str = "import socket\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind('/run/echo.sock')\n\
            s.listen()\n\
            while True:\n    \
                c, _ = s.accept()\n    \
                while (b := c.recv(4096)):\n        \
                    c.sendall(b)\n    \
                c.close()\n";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-open-test-{stamp}");
        let dir = scratch("endpoint-open-docker");
        let state_dir = scratch("endpoint-open-docker-state");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            let run = ["run", "-d", "--name", &name, "python:3.13-alpine", "python3", "-c", ECHO];
            assert!(ok(crate::test_support::runtime_cmd().args(run)));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let board = BridgeBoard::default();
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            std::fs::create_dir_all(&state_dir).unwrap();
            let state = state_dir.join("state.toml");
            let record = format!(
                "[instance.web]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n\
                 [[instance.web.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n"
            );
            std::fs::write(&state, record).unwrap();
            let client = HelperClient::new(board.clone(), |_| {});
            let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), ..opts(1, 200) });

            let open = format!("{}\n", serde_json::json!({"id": 1, "method": "endpoint.open", "params": {"instance": "web", "name": "echo"}}));
            let deadline = Instant::now() + Duration::from_secs(20);
            let mut conn = loop {
                let (stream, _) = hello_at(&dir, &v(1));
                stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut conn = BufReader::new(stream);
                conn.get_ref().write_all(open.as_bytes()).unwrap();
                let mut line = String::new();
                conn.read_line(&mut line).unwrap();
                let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
                if answer["result"]["ok"] == true {
                    break conn;
                }
                assert_eq!(answer["error"]["code"], "failed", "{answer}");
                assert!(Instant::now() < deadline, "the echo server never listened: {answer}");
                std::thread::sleep(Duration::from_millis(200));
            };
            conn.get_ref().write_all(b"ping\n").unwrap();
            conn.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
            let mut echoed = String::new();
            conn.read_to_string(&mut echoed).unwrap();
            assert_eq!(echoed, "{\"caller\":\"user\"}\nping\n");
            drop(conn);
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn an_endpoint_stream_outlives_a_daemon_handoff_with_docker() -> Result<(), &'static str> {
        use crate::serve::client::Hello;
        use crate::serve::daemon::tests::{hello_at, opts, scratch, spawn_daemon, v};
        use crate::serve::daemon::{Exit, Options};
        use crate::serve::helper::HelperClient;
        use std::io::{BufRead, BufReader, Read, Write};

        const ECHO: &str = "import socket, threading\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind('/run/echo.sock')\n\
            s.listen()\n\
            def echo(c):\n    \
                while (b := c.recv(4096)):\n        \
                    c.sendall(b)\n    \
                c.close()\n\
            while True:\n    \
                c, _ = s.accept()\n    \
                threading.Thread(target=echo, args=(c,)).start()\n";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-handoff-test-{stamp}");
        let dir = scratch("endpoint-handoff-docker");
        let state_dir = scratch("endpoint-handoff-docker-state");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            let run = ["run", "-d", "--name", &name, "python:3.13-alpine", "python3", "-c", ECHO];
            assert!(ok(crate::test_support::runtime_cmd().args(run)));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let bridge = |board: &BridgeBoard| {
                let none: Option<fn() -> Option<PathBuf>> = None;
                let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
                assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
                bridge
            };
            std::fs::create_dir_all(&state_dir).unwrap();
            let state = state_dir.join("state.toml");
            let record = format!(
                "[instance.web]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n\
                 [[instance.web.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n"
            );
            std::fs::write(&state, record).unwrap();
            let open = |build: u64| {
                let req = format!("{}\n", serde_json::json!({"id": 1, "method": "endpoint.open", "params": {"instance": "web", "name": "echo"}}));
                let deadline = Instant::now() + Duration::from_secs(20);
                let mut conn = loop {
                    let (stream, _) = hello_at(&dir, &v(build));
                    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                    let mut conn = BufReader::new(stream);
                    conn.get_ref().write_all(req.as_bytes()).unwrap();
                    let mut line = String::new();
                    conn.read_line(&mut line).unwrap();
                    let answer: serde_json::Value = serde_json::from_str(&line).unwrap();
                    if answer["result"]["ok"] == true {
                        break conn;
                    }
                    assert_eq!(answer["error"]["code"], "failed", "{answer}");
                    assert!(Instant::now() < deadline, "the echo server never listened: {answer}");
                    std::thread::sleep(Duration::from_millis(200));
                };
                let mut caller = String::new();
                conn.read_line(&mut caller).unwrap();
                conn
            };
            let echo = |conn: &mut BufReader<UnixStream>, line: &str| {
                conn.get_ref().write_all(line.as_bytes()).unwrap();
                let mut back = String::new();
                conn.read_line(&mut back).unwrap();
                back
            };

            let (board_a, board_b) = (BridgeBoard::default(), BridgeBoard::default());
            let bridge_a = bridge(&board_a);
            let held_a = board_a.link(&name).unwrap().held;
            let host_seam = crate::serve::daemon::tests::hosting(vec![(name.clone(), bridge_a)]);
            let client_a = HelperClient::new(board_a.clone(), |_| {});
            let old = spawn_daemon(&dir, Options { helper: Some(client_a), state: Some(state.clone()), host_seam, ..opts(1, 60_000) });
            let mut through_old = open(1);
            assert_eq!(echo(&mut through_old, "one\n"), "one\n");

            let (_newer, newer) = hello_at(&dir, &v(2));
            assert!(matches!(newer, Hello::Handoff), "{newer:?}");
            let _bridge_b = bridge(&board_b);
            let client_b = HelperClient::new(board_b.clone(), |_| {});
            let successor = spawn_daemon(&dir, Options { helper: Some(client_b), state: Some(state), ..opts(2, 300) });
            let mut through_new = open(2);
            assert_eq!(echo(&mut through_new, "two\n"), "two\n");
            assert_eq!(board_b.link(&name).unwrap().held.load(Ordering::SeqCst), 1, "the new stream went through the successor");
            assert_eq!(held_a.load(Ordering::SeqCst), 1, "and not through the lame duck");

            assert_eq!(echo(&mut through_old, "still\n"), "still\n", "the old stream survived the handoff");
            assert!(!old.is_finished(), "the lame duck waits for its stream");
            through_old.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
            through_old.read_to_end(&mut Vec::new()).unwrap();
            drop(through_old);
            assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
            drop(through_new);
            assert_eq!(successor.join().unwrap().unwrap(), Exit::Idle);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn endpoint_open_wakes_a_stopped_instance_with_docker() -> Result<(), &'static str> {
        use crate::serve::daemon::tests::{hello_at, opts, scratch, spawn_daemon, v};
        use crate::serve::daemon::{Exit, Options};
        use crate::serve::helper::HelperClient;
        use crate::serve::verbs::Runner;
        use std::io::{BufRead, BufReader, Read, Write};

        const ECHO: &str = "import socket\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind('/run/echo.sock')\n\
            s.listen()\n\
            while True:\n    \
                c, _ = s.accept()\n    \
                while (b := c.recv(4096)):\n        \
                    c.sendall(b)\n    \
                c.close()\n";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-wake-test-{stamp}");
        let dir = scratch("endpoint-wake-docker");
        let state_dir = scratch("endpoint-wake-docker-state");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            let echo = format!("rm -f /run/echo.sock; exec python3 -c \"{ECHO}\"");
            let run = ["run", "-d", "--name", &name, "python:3.13-alpine", "sh", "-c", &echo];
            assert!(ok(crate::test_support::runtime_cmd().args(run)));
            let arch = install(&name, None).unwrap();
            assert!(ok(crate::test_support::runtime_cmd().args(["stop", "-t", "0", &name])));

            std::fs::create_dir_all(&state_dir).unwrap();
            let state = state_dir.join("state.toml");
            let record = format!(
                "[instance.web]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n\
                 config_dir = \"{}\"\n\
                 [[instance.web.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n",
                state_dir.display()
            );
            std::fs::write(&state, record).unwrap();
            let board = BridgeBoard::default();
            let client = HelperClient::new(board.clone(), |_| {});
            let start = format!("exec {} start {name} >/dev/null", crate::runtime::backend().bin());
            let verbs = Runner {
                program: vec!["sh".into(), "-c".into(), start.into(), "sh".into()],
                spool: state_dir.join("spool"),
                state: state.clone(),
            };
            let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), verbs: Some(verbs), ..opts(1, 200) });
            let ask = |params: serde_json::Value| {
                let (stream, _) = hello_at(&dir, &v(1));
                stream.set_read_timeout(Some(Duration::from_secs(90))).unwrap();
                let mut conn = BufReader::new(stream);
                let open = serde_json::json!({"id": 1, "method": "endpoint.open", "params": params});
                conn.get_ref().write_all(format!("{open}\n").as_bytes()).unwrap();
                let mut line = String::new();
                conn.read_line(&mut line).unwrap();
                (serde_json::from_str::<serde_json::Value>(&line).unwrap(), conn)
            };

            let (quiet, _) = ask(serde_json::json!({"instance": "web", "name": "echo", "start": false}));
            assert_eq!(quiet["error"]["code"], "not-running", "{quiet}");
            assert_eq!(backend_running(&name), Some(false), "`start: false` started it");

            let bridged = {
                let (name, board) = (name.clone(), board.clone());
                std::thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(60);
                    while backend_running(&name) != Some(true) {
                        assert!(Instant::now() < deadline, "never started");
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    start_daemon(&name);
                    let none: Option<fn() -> Option<PathBuf>> = None;
                    let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
                    assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
                    bridge
                })
            };
            let deadline = Instant::now() + Duration::from_secs(20);
            let (mut answer, mut conn) = ask(serde_json::json!({"instance": "web", "name": "echo"}));
            assert_eq!(backend_running(&name), Some(true));
            let _bridge = bridged.join().unwrap();
            while answer["result"]["ok"] != true {
                assert_eq!(answer["error"]["code"], "failed", "{answer}");
                assert!(Instant::now() < deadline, "the echo server never listened: {answer}");
                std::thread::sleep(Duration::from_millis(200));
                (answer, conn) = ask(serde_json::json!({"instance": "web", "name": "echo"}));
            }
            conn.get_ref().write_all(b"ping\n").unwrap();
            conn.get_ref().shutdown(std::net::Shutdown::Write).unwrap();
            let mut echoed = String::new();
            conn.read_to_string(&mut echoed).unwrap();
            assert_eq!(echoed, "{\"caller\":\"user\"}\nping\n");
            drop(conn);
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
            Ok(())
        })
    }

    fn backend_running(container: &str) -> Option<bool> {
        crate::runtime::backend().is_running(container).unwrap()
    }

    #[test_utils::docker_test(helper)]
    fn the_endpoint_verb_pipes_stdio_and_listens_for_the_containers_socket_with_docker() -> Result<(), &'static str> {
        use crate::commands::endpoint::{bind, open, pipe, serve};
        use crate::serve::client::{START_TIMEOUT, connect_with};
        use crate::serve::daemon::tests::{opts, scratch, spawn_daemon, v};
        use crate::serve::daemon::{Exit, Options};
        use crate::serve::endpoint::Stream;
        use crate::serve::helper::HelperClient;
        use std::io::{Read, Write};

        const ECHO: &str = "import socket\n\
            s = socket.socket(socket.AF_UNIX)\n\
            s.bind('/run/echo.sock')\n\
            s.listen()\n\
            while True:\n    \
                c, _ = s.accept()\n    \
                while (b := c.recv(4096)):\n        \
                    c.sendall(b)\n    \
                c.close()\n";
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-verb-test-{stamp}");
        let dir = scratch("endpoint-verb-docker");
        let state_dir = scratch("endpoint-verb-docker-state");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            let run = ["run", "-d", "--name", &name, "python:3.13-alpine", "python3", "-c", ECHO];
            assert!(ok(crate::test_support::runtime_cmd().args(run)));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let board = BridgeBoard::default();
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            std::fs::create_dir_all(&state_dir).unwrap();
            let state = state_dir.join("state.toml");
            let record = format!(
                "[instance.web]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n\
                 [[instance.web.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n"
            );
            std::fs::write(&state, record).unwrap();
            let client = HelperClient::new(board.clone(), |_| {});
            let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), ..opts(1, 200) });
            let conn = || connect_with(&dir, "cli", &v(1), START_TIMEOUT, &|_, _| Ok(())).unwrap();

            let refused = open(conn(), None, "web", "nope", true).unwrap_err().to_string();
            assert!(refused.contains("has no endpoint `nope`"), "{refused}");

            let deadline = Instant::now() + Duration::from_secs(20);
            let (stream, early) = loop {
                match open(conn(), None, "web", "echo", true) {
                    Ok(opened) => break opened,
                    Err(e) => assert!(Instant::now() < deadline, "the echo server never listened: {e:#}"),
                }
                std::thread::sleep(Duration::from_millis(200));
            };
            let (stdin, stdin_far) = Stream::pair().unwrap();
            let (stdout, stdout_far) = Stream::pair().unwrap();
            stdout_far.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let piped = std::thread::spawn(move || pipe(stdin, stdout, stream, &early));
            (&stdin_far).write_all(b"ping\n").unwrap();
            stdin_far.shutdown(std::net::Shutdown::Write).unwrap();
            let mut echoed = String::new();
            (&stdout_far).read_to_string(&mut echoed).unwrap();
            assert_eq!(echoed, "{\"caller\":\"user\"}\nping\n");
            piped.join().unwrap().unwrap();

            let listen = dir.join("echo.sock");
            let socket = bind(&listen).unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (stopped, daemon_dir) = (stop.clone(), dir.clone());
            let opener = move || {
                let conn = connect_with(&daemon_dir, "cli", &v(1), START_TIMEOUT, &|_, _| Ok(()))?;
                open(conn, None, "web", "echo", true)
            };
            let served = std::thread::spawn(move || {
                serve(&socket, "web/echo", 2, opener, || stopped.load(std::sync::atomic::Ordering::SeqCst))
            });
            let a = Stream::connect(&listen).unwrap();
            let b = Stream::connect(&listen).unwrap();
            for (c, word) in [(&a, "a"), (&b, "b")] {
                c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                (&*c).write_all(format!("from {word}\n").as_bytes()).unwrap();
                c.shutdown(std::net::Shutdown::Write).unwrap();
            }
            for (c, word) in [(&a, "a"), (&b, "b")] {
                let mut echoed = String::new();
                (&*c).read_to_string(&mut echoed).unwrap();
                assert_eq!(echoed, format!("{{\"caller\":\"user\"}}\nfrom {word}\n"));
            }
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            served.join().unwrap().unwrap();
            assert!(!listen.exists());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
            Ok(())
        })
    }

    #[test_utils::docker_test(helper)]
    fn the_endpoint_verb_pipes_stdio_to_a_command_endpoint_with_docker() -> Result<(), &'static str> {
        use crate::commands::endpoint::{open, pipe};
        use crate::serve::client::{START_TIMEOUT, connect_with};
        use crate::serve::daemon::tests::{opts, scratch, spawn_daemon, v};
        use crate::serve::daemon::{Exit, Options};
        use crate::serve::endpoint::Stream;
        use crate::serve::helper::HelperClient;
        use std::io::{Read, Write};

        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let name = format!("devsandbox-endpoint-command-test-{stamp}");
        let dir = scratch("endpoint-command-docker");
        let state_dir = scratch("endpoint-command-docker-state");
        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
            let _ = std::fs::remove_dir_all(&dir);
            let _ = std::fs::remove_dir_all(&state_dir);
        };
        crate::test_support::with_cleanup(cleanup, || {
            assert!(ok(crate::test_support::runtime_cmd().args(["run", "-d", "--name", &name, "alpine:3.20", "sleep", "300"])));
            let arch = install(&name, None).unwrap();
            start_daemon(&name);
            let board = BridgeBoard::default();
            let none: Option<fn() -> Option<PathBuf>> = None;
            let bridge = spawn_observed(&name, hash(arch).unwrap(), none, None, None, Some(board.spawning(&name))).unwrap();
            assert_eq!(bridge.outcome(Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            std::fs::create_dir_all(&state_dir).unwrap();
            let state = state_dir.join("state.toml");
            let record = format!(
                "[instance.web]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/tmp\"\ncreated_unix = 1\n\
                 remote_user = \"nobody\"\nhome = \"/home/agent\"\n\
                 [instance.web.remote_env]\nAGENT_MODE = \"stdio\"\nDEVSANDBOX_CALLER = \"spoof\"\n\
                 [[instance.web.endpoints]]\nname = \"agent\"\n\
                 command = ['/bin/sh', '-c', 'echo \"$DEVSANDBOX_CALLER $USER $(id -u) $(pwd) $HOME $AGENT_MODE\"; exec cat']\n\
                 [[instance.web.endpoints]]\nname = \"missing\"\ncommand = ['/usr/local/bin/no-such-agent']\n\
                 [instance.locked]\nsandbox = \"web\"\ncontainer = \"{name}\"\nfolder = \"/w\"\nworkspace = \"/root\"\ncreated_unix = 1\n\
                 remote_user = \"nobody\"\n\
                 [[instance.locked.endpoints]]\nname = \"agent\"\ncommand = ['/bin/true']\n"
            );
            std::fs::write(&state, record).unwrap();
            let client = HelperClient::new(board.clone(), |_| {});
            let daemon = spawn_daemon(&dir, Options { helper: Some(client), state: Some(state), ..opts(1, 200) });
            let conn = || connect_with(&dir, "cli", &v(1), START_TIMEOUT, &|_, _| Ok(())).unwrap();

            let refused = open(conn(), None, "web", "missing", true).unwrap_err().to_string();
            assert!(refused.contains("cannot run `/usr/local/bin/no-such-agent`: no such file or directory"), "{refused}");

            let refused = open(conn(), None, "locked", "agent", true).unwrap_err().to_string();
            assert!(refused.contains("cannot run `/bin/true`: permission denied entering /root"), "{refused}");

            let (stream, early) = open(conn(), None, "web", "agent", true).unwrap();
            let (stdin, stdin_far) = Stream::pair().unwrap();
            let (stdout, stdout_far) = Stream::pair().unwrap();
            stdout_far.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let piped = std::thread::spawn(move || pipe(stdin, stdout, stream, &early));
            (&stdin_far).write_all(b"ping\n").unwrap();
            stdin_far.shutdown(std::net::Shutdown::Write).unwrap();
            let mut echoed = String::new();
            (&stdout_far).read_to_string(&mut echoed).unwrap();
            assert_eq!(echoed, "user nobody 65534 /tmp /home/agent stdio\nping\n", "as the remote user, in the workspace, with exec's env, no caller line");
            piped.join().unwrap().unwrap();

            let stats = || {
                let script = "for f in /proc/[0-9]*/stat; do read -r l < $f && echo \"$l\"; done 2>/dev/null";
                let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", script]).output().unwrap();
                String::from_utf8_lossy(&out.stdout).into_owned()
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while stats().contains(" (cat) ") {
                assert!(Instant::now() < deadline, "the command was neither ended nor reaped: {}", stats());
                std::thread::sleep(Duration::from_millis(200));
            }
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
            Ok(())
        })
    }
}
