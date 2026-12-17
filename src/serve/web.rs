//! The web dashboard's server as the daemon's child
//! (docs/architecture/web/server.md, *Supervision*): `serve-web` from this
//! binary, run while wanted, started again after it dies ([`Backoff`]).
//! Its stdin is a pipe this process holds and never writes, so this
//! process ending, `SIGKILL` included, ends the child too. [`Web::shutdown`]
//! (the daemon's exit) stops the child but leaves it wanted, as the config
//! does.
//!
//! With `tailscale`, the child's tailnet node reports its state on the
//! child's stdout after its banner: the last valid line is the [`Node`]
//! statuses show, back to [`Node::Idle`] when the run ends. One thread per
//! wanted period owns the [`Child`]: only it signals and reaps it, so no
//! signal reaches a recycled pid. [`Spawn`] builds the command, with
//! `tailscale` the start's auth key in its environment (never its argv,
//! which `ps` shows, nor a log or a status), and [`Sidecar`] says whether
//! the node is in this build and has logged in before, so tests run `sh`
//! stand-ins.

use std::io::{BufRead, BufReader, Read};
use std::net::Ipv4Addr;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::api::{WebReachChoice, WebStatus};
use crate::daemon_config::{AuthKey, WebReach, WebReaches};
use crate::web_server::tailnet::{Status, parse_status};

pub const CERTS_OFF: &str = "HTTPS certificates are off in your tailnet: enable them at login.tailscale.com/admin/dns";
pub const CONNECTING: &str = "connecting to the tailnet";
pub const LOG_IN_AT: &str = "log in at ";
pub const NO_SIDECAR: &str = "the Tailscale sidecar isn't in this build";

pub type Spawn = Arc<dyn Fn(u16, &WebReaches, Option<&AuthKey>) -> std::io::Result<Command> + Send + Sync>;
pub type Lan = Arc<dyn Fn() -> Option<Ipv4Addr> + Send + Sync>;
pub type Free = Arc<dyn Fn(&WebReaches, u16) -> u16 + Send + Sync>;
pub type LoggedIn = Arc<dyn Fn() -> bool + Send + Sync>;
pub type OnChange = Box<dyn Fn(WebStatus) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub first: Duration,
    pub cap: Duration,
    pub reset: Duration,
    pub grace: Duration,
    pub tick: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            first: Duration::from_secs(1),
            cap: Duration::from_secs(30),
            reset: Duration::from_secs(60),
            grace: Duration::from_secs(2),
            tick: Duration::from_millis(50),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    next: Duration,
}

impl Backoff {
    pub fn new(timing: &Timing) -> Backoff {
        Backoff { next: timing.first }
    }

    pub fn after(&mut self, ran: Duration, timing: &Timing) -> Duration {
        if ran >= timing.reset {
            self.next = timing.first;
        }
        let delay = self.next;
        self.next = (delay * 2).min(timing.cap);
        delay
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Absent,
    Idle,
    Reported(Status),
}

impl Node {
    pub fn ready_name(&self) -> Option<String> {
        match self {
            Node::Reported(Status::Ready { dns_name, .. }) => Some(dns_name.to_ascii_lowercase()),
            _ => None,
        }
    }

    fn available(&self) -> bool {
        !matches!(self, Node::Absent | Node::Reported(Status::CertsOff))
    }

    fn why(&self) -> Option<String> {
        match self {
            Node::Absent => Some(NO_SIDECAR.into()),
            Node::Idle | Node::Reported(Status::Ready { .. }) => None,
            Node::Reported(Status::NeedsLogin { url }) => Some(format!("{LOG_IN_AT}{url}")),
            Node::Reported(Status::Connecting) => Some(CONNECTING.into()),
            Node::Reported(Status::CertsOff) => Some(CERTS_OFF.into()),
        }
    }
}

#[derive(Clone)]
pub struct Sidecar {
    pub built: bool,
    pub logged_in: LoggedIn,
}

pub fn login_url(why: &str) -> Option<&str> {
    why.strip_prefix(LOG_IN_AT)
}

pub fn sidecar() -> Sidecar {
    Sidecar { built: crate::devsbts::available(), logged_in: Arc::new(crate::devsbts::logged_in_before) }
}

pub fn serve_web() -> Spawn {
    Arc::new(|port, reaches, auth_key| {
        let mut cmd = Command::new(crate::exe::devsandbox()?);
        cmd.args(["--in-process", "serve-web", "--port", &port.to_string()]);
        for reach in reaches {
            cmd.args(["--reach", reach.as_str()]);
        }
        cmd.arg("--exit-with-stdin");
        if reaches.contains(&WebReach::Tailscale)
            && let Some(key) = auth_key.and_then(AuthKey::given)
        {
            cmd.env(crate::daemon_config::AUTH_KEY_ENV[0], key);
        }
        Ok(cmd)
    })
}

pub fn lan() -> Lan {
    Arc::new(|| crate::web_server::network::lan_address(&crate::web_server::network::interfaces()))
}

pub fn free() -> Free {
    Arc::new(|reaches, port| crate::web_server::serve::free_port(&listed(reaches), port))
}

fn listed(reaches: &WebReaches) -> Vec<WebReach> {
    reaches.iter().copied().collect()
}

#[derive(Clone)]
pub struct Reaches {
    pub lan: Lan,
    pub sidecar: Sidecar,
    pub free: Free,
}

pub fn default_reaches(built: bool, logged_in: impl FnOnce() -> bool) -> WebReaches {
    WebReaches::from([if built && logged_in() { WebReach::Tailscale } else { WebReach::Local }])
}

pub fn choices(port: u16, lan: Option<Ipv4Addr>, node: &Node, on: &WebReaches) -> Vec<WebReachChoice> {
    let choice = |reach: WebReach, address| WebReachChoice { reach: reach.to_string(), on: on.contains(&reach), available: true, why: None, address };
    let mut choices = vec![
        choice(WebReach::Local, Some(crate::web_server::serve::here(port))),
        choice(WebReach::Network, crate::web_server::serve::on_network(lan, port)),
    ];
    if *node != Node::Absent {
        let address = crate::web_server::serve::on_tailnet(node.ready_name().as_deref());
        choices.push(WebReachChoice { available: node.available(), why: node.why(), ..choice(WebReach::Tailscale, address) });
    }
    choices
}

pub fn idle_status(port: u16, reaches: &WebReaches, lan: Option<Ipv4Addr>, node: &Node) -> WebStatus {
    WebStatus {
        enabled: false,
        running: false,
        pid: None,
        port,
        reaches: reaches.iter().map(ToString::to_string).collect(),
        choices: choices(port, lan, node, reaches),
        urls: crate::web_server::serve::urls(&listed(reaches), port, node.ready_name().as_deref(), || lan),
        error: None,
        restarts: 0,
    }
}

struct State {
    wanted: bool,
    port: u16,
    reaches: Option<WebReaches>,
    auth_key: Option<AuthKey>,
    bound: Option<u16>,
    running: bool,
    pid: Option<u32>,
    error: Option<String>,
    restarts: u32,
    stop: bool,
}

struct Inner {
    state: Mutex<State>,
    wake: Condvar,
    spawn: Spawn,
    reaches: Reaches,
    node: Mutex<Node>,
    timing: Timing,
    on_change: OnChange,
    log: fn(&str),
}

pub struct Web {
    inner: Arc<Inner>,
    run: Mutex<Option<JoinHandle<()>>>,
    shut: AtomicBool,
}

enum Ended {
    Stopped,
    Died(String),
}

enum Line {
    Out(String),
    Err(String),
}

impl Web {
    pub fn new(port: u16, wanted: Option<WebReaches>, spawn: Spawn, reaches: Reaches, timing: Timing, on_change: OnChange, log: fn(&str)) -> Web {
        let state = State { wanted: false, port, reaches: wanted, auth_key: None, bound: None, running: false, pid: None, error: None, restarts: 0, stop: false };
        let node = Mutex::new(if reaches.sidecar.built { Node::Idle } else { Node::Absent });
        let inner = Inner { state: Mutex::new(state), wake: Condvar::new(), spawn, reaches, node, timing, on_change, log };
        Web { inner: Arc::new(inner), run: Mutex::new(None), shut: AtomicBool::new(false) }
    }

    pub fn wanted(&self) -> bool {
        self.inner.lock().wanted
    }

    pub fn status(&self) -> WebStatus {
        self.inner.status()
    }

    pub fn node(&self) -> Node {
        self.inner.node()
    }

    pub fn default_reaches(&self) -> WebReaches {
        self.inner.default_reaches()
    }

    pub fn start(&self, port: u16, reaches: WebReaches, auth_key: Option<AuthKey>) -> WebStatus {
        let auth_key = auth_key.filter(|_| reaches.contains(&WebReach::Tailscale));
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        if self.shut.load(Ordering::SeqCst) {
            return self.inner.status();
        }
        let alive = run.as_ref().is_some_and(|h| !h.is_finished());
        let was = {
            let s = self.inner.lock();
            s.wanted.then(|| (s.port, s.reaches.clone(), s.auth_key.clone()))
        };
        if alive && was == Some((port, Some(reaches.clone()), auth_key.clone())) {
            return self.inner.status();
        }
        self.halt(&mut run);
        {
            let mut s = self.inner.lock();
            *s = State { wanted: true, port, reaches: Some(reaches.clone()), auth_key, bound: None, running: false, pid: None, error: None, restarts: 0, stop: false };
        }
        self.inner.changed();
        let inner = Arc::clone(&self.inner);
        match std::thread::Builder::new().name("serve-web-run".into()).spawn(move || inner.supervise(port, &reaches)) {
            Ok(handle) => *run = Some(handle),
            Err(e) => {
                let mut s = self.inner.lock();
                s.wanted = false;
                s.error = Some(format!("cannot start the thread running the web server: {e}"));
                drop(s);
                self.inner.changed();
            }
        }
        self.inner.status()
    }

    pub fn not_started(&self, why: &str) {
        self.inner.lock().error = Some(why.to_string());
        self.inner.changed();
    }

    pub fn stop(&self) -> WebStatus {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        self.halt(&mut run);
        let was = std::mem::replace(&mut self.inner.lock().wanted, false);
        if was {
            self.inner.changed();
        }
        self.inner.status()
    }

    pub fn shutdown(&self) {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        self.shut.store(true, Ordering::SeqCst);
        self.halt(&mut run);
    }

    fn halt(&self, run: &mut Option<JoinHandle<()>>) {
        let Some(handle) = run.take() else { return };
        self.inner.lock().stop = true;
        self.inner.wake.notify_all();
        let _ = handle.join();
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.halt(&mut run);
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn status(&self) -> WebStatus {
        let s = self.lock();
        let reaches = s.reaches.clone();
        let (enabled, running, pid, error, restarts) = (s.wanted, s.running, s.pid, s.error.clone(), s.restarts);
        let port = if enabled { s.bound.unwrap_or(s.port) } else { s.port };
        drop(s);
        let node = self.node();
        let reaches = reaches.filter(|r| !r.is_empty()).unwrap_or_else(|| self.default_reaches());
        let lan = (self.reaches.lan)();
        WebStatus { enabled, running, pid, error, restarts, ..idle_status(port, &reaches, lan, &node) }
    }

    fn default_reaches(&self) -> WebReaches {
        let sidecar = &self.reaches.sidecar;
        default_reaches(sidecar.built, || (sidecar.logged_in)())
    }

    fn node(&self) -> Node {
        self.node.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_node(&self, to: Node) -> bool {
        let mut node = self.node.lock().unwrap_or_else(|e| e.into_inner());
        if *node == Node::Absent || *node == to {
            return false;
        }
        *node = to;
        true
    }

    fn changed(&self) {
        (self.on_change)(self.status());
    }

    fn stopping(&self) -> bool {
        self.lock().stop
    }

    fn supervise(&self, port: u16, reaches: &WebReaches) {
        let mut backoff = Backoff::new(&self.timing);
        loop {
            if self.stopping() {
                return;
            }
            let started = Instant::now();
            let why = match self.run_once(port, reaches) {
                Ended::Stopped => return,
                Ended::Died(why) => why,
            };
            let delay = backoff.after(started.elapsed(), &self.timing);
            (self.log)(&format!("web: {why}; starting it again in {}", crate::render::humanize_secs(delay.as_secs().max(1))));
            self.set_node(Node::Idle);
            {
                let mut s = self.lock();
                (s.running, s.pid, s.error) = (false, None, Some(why));
            }
            self.changed();
            let deadline = Instant::now() + delay;
            let mut s = self.lock();
            loop {
                if s.stop {
                    return;
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                s = self.wake.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
            }
            s.restarts += 1;
        }
    }

    fn run_once(&self, wanted: u16, reaches: &WebReaches) -> Ended {
        let first = self.lock().restarts == 0;
        let port = if first { wanted } else { (self.reaches.free)(reaches, wanted) };
        if port != wanted {
            (self.log)(&format!("web: port {wanted} is in use: using {port}"));
        }
        let auth_key = {
            let mut s = self.lock();
            s.bound = Some(port);
            s.auth_key.clone()
        };
        let spawned = (self.spawn)(port, reaches, auth_key.as_ref()).and_then(|mut cmd| {
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()
        });
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => return Ended::Died(format!("cannot start the web server: {e}")),
        };
        let mut stdin = child.stdin.take();
        self.lock().pid = Some(child.id());
        self.changed();
        let (tx, rx) = mpsc::channel();
        if let Some(out) = child.stdout.take() {
            let tx = tx.clone();
            read_lines("serve-web-out", out, move |l| tx.send(Line::Out(l)).is_ok());
        }
        if let Some(err) = child.stderr.take() {
            read_lines("serve-web-err", err, move |l| tx.send(Line::Err(l)).is_ok());
        } else {
            drop(tx);
        }
        let mut last_err = None;
        let mut heard = false;
        let mut take = |line: Line, last_err: &mut Option<String>| match line {
            Line::Out(line) => {
                (self.log)(&format!("web: {line}"));
                if !std::mem::replace(&mut heard, true) {
                    self.lock().running = true;
                    self.changed();
                } else if let Some(status) = parse_status(&line).filter(|_| reaches.contains(&WebReach::Tailscale))
                    && self.set_node(Node::Reported(status))
                {
                    self.changed();
                }
            }
            Line::Err(line) => {
                (self.log)(&format!("web: {line}"));
                if !line.trim().is_empty() {
                    *last_err = Some(line);
                }
            }
        };
        let mut open = true;
        loop {
            if self.stopping() {
                drop(stdin.take());
                terminate(&mut child, &self.timing);
                (self.log)("web: stopped");
                self.set_node(Node::Idle);
                let mut s = self.lock();
                (s.running, s.pid) = (false, None);
                drop(s);
                self.changed();
                return Ended::Stopped;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                        match rx.recv_timeout(left) {
                            Ok(line) => take(line, &mut last_err),
                            Err(_) => break,
                        }
                    }
                    return Ended::Died(ended(status, last_err));
                }
                Ok(None) => {}
                Err(e) => {
                    terminate(&mut child, &self.timing);
                    return Ended::Died(format!("cannot wait for the web server: {e}"));
                }
            }
            if open {
                match rx.recv_timeout(self.timing.tick) {
                    Ok(line) => take(line, &mut last_err),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => open = false,
                }
            } else {
                let s = self.lock();
                if !s.stop {
                    let _ = self.wake.wait_timeout(s, self.timing.tick);
                }
            }
        }
    }
}

fn read_lines(name: &str, from: impl Read + Send + 'static, mut send: impl FnMut(String) -> bool + Send + 'static) {
    let _ = std::thread::Builder::new().name(name.into()).spawn(move || {
        for line in BufReader::new(from).split(b'\n') {
            let Ok(line) = line else { return };
            let line = String::from_utf8_lossy(&line).trim_end_matches('\r').to_string();
            if !send(line) {
                return;
            }
        }
    });
}

fn ended(status: ExitStatus, last_err: Option<String>) -> String {
    use std::os::unix::process::ExitStatusExt;
    let how = match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => status.to_string(),
    };
    match last_err {
        Some(line) => format!("{line} ({how})"),
        None => format!("the web server ended ({how})"),
    }
}

fn terminate(child: &mut Child, timing: &Timing) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
    let deadline = Instant::now() + timing.grace;
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(timing.tick.min(Duration::from_millis(20)));
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests;
