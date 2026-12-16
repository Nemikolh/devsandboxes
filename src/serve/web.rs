//! The web dashboard's server as the daemon's child
//! (docs/architecture/web/server.md, *Supervision*): `serve-web` from this
//! binary, run while wanted ([`Web::start`], `[web] enabled` at start),
//! started again after it dies ([`Backoff`]), stopped by [`Web::stop`]
//! (stdin closed, `SIGTERM`, `SIGKILL` after [`Timing::grace`], reaped).
//! Its stdin is a pipe this process holds and never writes, so its end
//! (this process gone, `SIGKILL` included) ends the child too
//! (`--exit-with-stdin`).
//! Its first stdout line (the address line) marks it running; its output
//! goes to the daemon's log, `web: `-prefixed, the last stderr line naming
//! why a run ended. A start's first run takes the saved port; later runs
//! take the first free one from it ([`Free`]), which the status and the
//! `tailscale serve` rule follow while the saved port stays wanted.
//!
//! A start where it is already wanted (running, starting or waiting out
//! its backoff) keeps that run; [`Web::shutdown`] (the daemon's exit)
//! stops the child but leaves it wanted, as the config does.
//!
//! With reach `tailscale`, each run asks [`Tailscale::readiness`] for the
//! tailnet name (not ready: the run fails with why and is tried again),
//! and once the child is running sets the `tailscale serve` rule on its
//! port; [`Web::stop`] and a start elsewhere remove a rule this wanted
//! period set, after the child is halted, and [`Web::shutdown`] leaves it
//! for the next daemon. Statuses use the last readiness: only
//! [`Web::refresh`] and a run's own check ask the CLI, never under a lock.
//!
//! One thread per wanted period owns the [`Child`]: only it signals and
//! reaps it, so no signal reaches a recycled pid. [`Spawn`] builds the
//! command, so tests run `sh` stand-ins.

use std::io::{BufRead, BufReader, Read};
use std::net::Ipv4Addr;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::api::{WebReachChoice, WebStatus};
use super::tailscale::{Readiness, Tailscale};
use crate::daemon_config::WebReach;

pub type Spawn = Arc<dyn Fn(u16, WebReach, Option<&str>) -> std::io::Result<Command> + Send + Sync>;
pub type Lan = Arc<dyn Fn() -> Option<Ipv4Addr> + Send + Sync>;
pub type Free = Arc<dyn Fn(WebReach, u16) -> u16 + Send + Sync>;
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

pub fn serve_web() -> Spawn {
    Arc::new(|port, reach, tailnet| {
        let mut cmd = Command::new(crate::exe::devsandbox()?);
        cmd.args(["--in-process", "serve-web", "--port", &port.to_string(), "--reach", reach.as_str(), "--exit-with-stdin"]);
        if let Some(name) = tailnet {
            cmd.args(["--tailnet-name", name]);
        }
        Ok(cmd)
    })
}

pub fn lan() -> Lan {
    Arc::new(|| crate::web_server::network::lan_address(&crate::web_server::network::interfaces()))
}

pub fn free() -> Free {
    Arc::new(crate::web_server::serve::free_port)
}

#[derive(Clone)]
pub struct Reaches {
    pub lan: Lan,
    pub tailscale: Tailscale,
    pub free: Free,
}

pub fn default_reach(tailscale: &Readiness) -> WebReach {
    match tailscale {
        Readiness::Ready { .. } => WebReach::Tailscale,
        _ => WebReach::Network,
    }
}

pub fn choices(port: u16, lan: Option<Ipv4Addr>, tailscale: &Readiness) -> Vec<WebReachChoice> {
    let choice = |reach: WebReach, address| WebReachChoice { reach: reach.to_string(), available: true, why: None, address };
    let mut choices = vec![
        choice(WebReach::Machine, Some(crate::web_server::serve::here(port))),
        choice(WebReach::Network, crate::web_server::serve::on_network(lan, port)),
    ];
    if *tailscale != Readiness::Absent {
        let ready = tailscale.ready();
        choices.push(WebReachChoice {
            available: ready.is_ok(),
            why: ready.as_ref().err().cloned(),
            ..choice(WebReach::Tailscale, crate::web_server::serve::on_tailnet(ready.ok(), port))
        });
    }
    choices
}

pub fn idle_status(port: u16, reach: WebReach, lan: Option<Ipv4Addr>, tailscale: &Readiness) -> WebStatus {
    WebStatus {
        enabled: false,
        running: false,
        pid: None,
        port,
        reach: reach.to_string(),
        choices: choices(port, lan, tailscale),
        urls: crate::web_server::serve::urls(reach, port, tailscale.name(), || lan),
        error: None,
        restarts: 0,
    }
}

struct State {
    wanted: bool,
    port: u16,
    reach: Option<WebReach>,
    bound: Option<u16>,
    served: Option<u16>,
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
    readiness: Mutex<Readiness>,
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
    pub fn new(port: u16, reach: Option<WebReach>, spawn: Spawn, reaches: Reaches, timing: Timing, on_change: OnChange, log: fn(&str)) -> Web {
        let state = State { wanted: false, port, reach, bound: None, served: None, running: false, pid: None, error: None, restarts: 0, stop: false };
        let readiness = Mutex::new(Readiness::Absent);
        let inner = Inner { state: Mutex::new(state), wake: Condvar::new(), spawn, reaches, readiness, timing, on_change, log };
        Web { inner: Arc::new(inner), run: Mutex::new(None), shut: AtomicBool::new(false) }
    }

    pub fn wanted(&self) -> bool {
        self.inner.lock().wanted
    }

    pub fn status(&self) -> WebStatus {
        self.inner.status()
    }

    pub fn readiness(&self) -> Readiness {
        self.inner.cached()
    }

    pub fn refresh(&self) -> Readiness {
        self.inner.refresh()
    }

    pub fn runs(&self, port: u16, reach: WebReach) -> bool {
        let s = self.inner.lock();
        s.wanted && s.port == port && s.reach == Some(reach)
    }

    pub fn start(&self, port: u16, reach: WebReach) -> WebStatus {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        if self.shut.load(Ordering::SeqCst) {
            return self.inner.status();
        }
        let alive = run.as_ref().is_some_and(|h| !h.is_finished());
        let (was, served) = {
            let s = self.inner.lock();
            (s.wanted.then_some((s.port, s.reach)), s.served)
        };
        if alive && was == Some((port, Some(reach))) {
            return self.inner.status();
        }
        self.halt(&mut run);
        let kept = served.filter(|&old| (old, reach) == (port, WebReach::Tailscale));
        if let Some(old) = served
            && kept.is_none()
        {
            self.inner.serve_off(old);
        }
        {
            let mut s = self.inner.lock();
            *s = State { wanted: true, port, reach: Some(reach), bound: None, served: kept, running: false, pid: None, error: None, restarts: 0, stop: false };
        }
        self.inner.changed();
        let inner = Arc::clone(&self.inner);
        match std::thread::Builder::new().name("serve-web-run".into()).spawn(move || inner.supervise(port, reach)) {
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

    pub fn stop(&self) -> WebStatus {
        let mut run = self.run.lock().unwrap_or_else(|e| e.into_inner());
        self.halt(&mut run);
        let (was, served) = {
            let mut s = self.inner.lock();
            (std::mem::replace(&mut s.wanted, false), s.served.take())
        };
        if let Some(port) = served
            && !self.shut.load(Ordering::SeqCst)
        {
            self.inner.serve_off(port);
        }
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
        let (reach, served) = (s.reach, s.served);
        let (enabled, running, pid, error, restarts) = (s.wanted, s.running, s.pid, s.error.clone(), s.restarts);
        let port = if enabled { s.bound.unwrap_or(s.port) } else { s.port };
        drop(s);
        let tailscale = self.cached();
        let reach = reach.unwrap_or_else(|| default_reach(&tailscale));
        let lan = (self.reaches.lan)();
        let unserved = enabled && reach == WebReach::Tailscale && served.is_none();
        let tailnet = if unserved { None } else { tailscale.name() };
        let urls = crate::web_server::serve::urls(reach, port, tailnet, || lan);
        WebStatus { enabled, running, pid, urls, error, restarts, ..idle_status(port, reach, lan, &tailscale) }
    }

    fn cached(&self) -> Readiness {
        self.readiness.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn refresh(&self) -> Readiness {
        let fresh = self.reaches.tailscale.readiness();
        *self.readiness.lock().unwrap_or_else(|e| e.into_inner()) = fresh.clone();
        fresh
    }

    fn serve_off(&self, port: u16) {
        match self.reaches.tailscale.serve_off(port) {
            Ok(()) => (self.log)(&format!("web: tailscale serve: removed the rule on port {port}")),
            Err(why) => (self.log)(&format!("web: tailscale serve: cannot remove the rule on port {port}: {why}")),
        }
    }

    fn changed(&self) {
        (self.on_change)(self.status());
    }

    fn stopping(&self) -> bool {
        self.lock().stop
    }

    fn supervise(&self, port: u16, reach: WebReach) {
        let mut backoff = Backoff::new(&self.timing);
        loop {
            if self.stopping() {
                return;
            }
            let started = Instant::now();
            let why = match self.run_once(port, reach) {
                Ended::Stopped => return,
                Ended::Died(why) => why,
            };
            let delay = backoff.after(started.elapsed(), &self.timing);
            (self.log)(&format!("web: {why}; starting it again in {}", crate::render::humanize_secs(delay.as_secs().max(1))));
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

    fn run_once(&self, wanted: u16, reach: WebReach) -> Ended {
        let first = self.lock().restarts == 0;
        let port = if first { wanted } else { (self.reaches.free)(reach, wanted) };
        if port != wanted {
            (self.log)(&format!("web: port {wanted} is in use: using {port}"));
        }
        self.lock().bound = Some(port);
        let tailnet = match reach {
            WebReach::Tailscale => match self.refresh().ready() {
                Ok(name) => Some(name.to_string()),
                Err(why) => return Ended::Died(why),
            },
            WebReach::Machine | WebReach::Network => None,
        };
        let spawned = (self.spawn)(port, reach, tailnet.as_deref()).and_then(|mut cmd| {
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
                    let served = (reach == WebReach::Tailscale).then(|| self.reaches.tailscale.serve_on(port));
                    match &served {
                        Some(Ok(())) => (self.log)(&format!("web: tailscale serve: https on port {port} to 127.0.0.1:{port}")),
                        Some(Err(why)) => (self.log)(&format!("web: tailscale serve: {why}")),
                        None => {}
                    }
                    let mut s = self.lock();
                    s.running = true;
                    let stale = match served {
                        Some(Ok(())) => s.served.replace(port).filter(|&old| old != port),
                        Some(Err(why)) => {
                            s.error = Some(format!("tailscale serve: {why}"));
                            None
                        }
                        None => None,
                    };
                    drop(s);
                    if let Some(old) = stale {
                        self.serve_off(old);
                    }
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
