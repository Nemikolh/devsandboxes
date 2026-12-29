//! A scripted stand-in for the daemon, for tests: the door's calls, links
//! answering each method from `answers` (`{"ok": true}` by default) and
//! reading notifications [`Fake::emit`] sends to every open link, and
//! verbs run by `verb`; [`Script`] spawns a shell script on a real PTY in
//! place of `devsandbox exec`, recording what it was asked to run, after
//! an optional `before` hook (to act between the upgrade and the spawn).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::daemon::{Daemon, DaemonError, Link, OnNote, VerbFailed, Waiter};
use super::devices::Known;
use super::terminal::{Spawn, Spawned, open_pty};
use crate::serve::api::{PairingOpened, PairingWaited};

pub fn token() -> String {
    "d".repeat(64)
}

#[derive(Clone)]
pub enum Waited {
    Answer(&'static str, Option<&'static str>),
    Hold,
}

pub type Answer = Arc<dyn Fn(&Value) -> Result<Value, DaemonError> + Send + Sync>;
pub type Verb = Arc<dyn Fn(&str, &Value, &mut OnNote) -> Result<(), VerbFailed> + Send + Sync>;

pub struct Fake {
    pub known: Mutex<HashMap<String, Known>>,
    pub down: AtomicBool,
    pub calls: Mutex<Vec<(String, Value)>>,
    pub link_calls: Mutex<Vec<(String, Value)>>,
    pub open: Mutex<Result<(), DaemonError>>,
    pub waited: Mutex<Waited>,
    pub changed: Condvar,
    pub hold_verify: Mutex<bool>,
    pub held_verifies: AtomicUsize,
    pub live_waiters: AtomicUsize,
    pub links: AtomicUsize,
    pub answers: Mutex<HashMap<String, Answer>>,
    pub notes: Mutex<Vec<mpsc::Sender<(String, Value)>>>,
    pub verb: Mutex<Option<Verb>>,
}

impl Fake {
    pub fn new() -> Arc<Fake> {
        Arc::new(Fake {
            known: Mutex::new([(token(), Known { id: "D-1".into(), host_terminals: false })].into()),
            down: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            link_calls: Mutex::new(Vec::new()),
            open: Mutex::new(Ok(())),
            waited: Mutex::new(Waited::Answer("pending", None)),
            changed: Condvar::new(),
            hold_verify: Mutex::new(false),
            held_verifies: AtomicUsize::new(0),
            live_waiters: AtomicUsize::new(0),
            links: AtomicUsize::new(0),
            answers: Mutex::new(HashMap::new()),
            notes: Mutex::new(Vec::new()),
            verb: Mutex::new(None),
        })
    }

    pub fn answer(&self, method: &str, answer: impl Fn(&Value) -> Result<Value, DaemonError> + Send + Sync + 'static) {
        self.answers.lock().unwrap().insert(method.to_string(), Arc::new(answer));
    }

    fn reachable(&self) -> Result<(), DaemonError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(DaemonError::Unreachable("cannot connect to devsandbox serve".into()));
        }
        Ok(())
    }

    fn log(&self, method: &str, params: Value) {
        self.calls.lock().unwrap().push((method.to_string(), params));
    }

    pub fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    pub fn link_calls(&self) -> Vec<(String, Value)> {
        self.link_calls.lock().unwrap().clone()
    }

    pub fn subscribed(&self) -> usize {
        self.link_calls().iter().filter(|(m, _)| m == "subscribe").count()
    }

    pub fn set_waited(&self, waited: Waited) {
        *self.waited.lock().unwrap() = waited;
        self.changed.notify_all();
    }

    pub fn release_verifies(&self) {
        *self.hold_verify.lock().unwrap() = false;
        self.changed.notify_all();
    }

    pub fn emit(&self, method: &str, params: Value) {
        self.notes.lock().unwrap().retain(|notes| notes.send((method.to_string(), params.clone())).is_ok());
    }

    pub fn hang_up(&self) {
        self.notes.lock().unwrap().clear();
    }
}

struct FakeWaiter(Arc<Fake>);

impl Drop for FakeWaiter {
    fn drop(&mut self) {
        self.0.live_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Waiter for FakeWaiter {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError> {
        self.0.log("webPairing.wait", json!({ "id": id, "secret": secret }));
        let deadline = Instant::now() + within;
        let mut waited = self.0.waited.lock().unwrap();
        loop {
            if let Waited::Answer(state, token) = &*waited {
                let device = token.map(|_| "D-2".to_string());
                return Ok(PairingWaited { state: state.to_string(), token: token.map(String::from), device });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(PairingWaited { state: "pending".into(), token: None, device: None });
            }
            waited = self.0.changed.wait_timeout(waited, left).unwrap().0;
        }
    }
}

struct FakeLink {
    fake: Arc<Fake>,
    notes: mpsc::Receiver<(String, Value)>,
}

impl Link for FakeLink {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, DaemonError> {
        self.fake.link_calls.lock().unwrap().push((method.to_string(), params.clone()));
        let answer = self.fake.answers.lock().unwrap().get(method).cloned();
        match answer {
            Some(answer) => answer(&params),
            None => Ok(json!({ "ok": true })),
        }
    }

    fn next(&mut self, within: Duration) -> Result<Option<(String, Value)>, DaemonError> {
        match self.notes.recv_timeout(within) {
            Ok(note) => Ok(Some(note)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DaemonError::Unreachable("closed".into())),
        }
    }
}

impl Daemon for Arc<Fake> {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError> {
        self.reachable()?;
        self.log("webPairing.open", json!({ "name": name, "address": address }));
        self.open.lock().unwrap().clone()?;
        Ok(PairingOpened { id: "P-REQ".into(), code: "482913".into(), secret: "req-secret".into() })
    }

    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
        self.reachable()?;
        self.live_waiters.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeWaiter(self.clone())))
    }

    fn verify(&self, token: &str) -> Result<Option<Known>, DaemonError> {
        self.reachable()?;
        self.log("webDevices.verify", json!({ "token": token }));
        let mut hold = self.hold_verify.lock().unwrap();
        if *hold {
            self.held_verifies.fetch_add(1, Ordering::SeqCst);
            while *hold {
                hold = self.changed.wait(hold).unwrap();
            }
        }
        Ok(self.known.lock().unwrap().get(token).cloned())
    }

    fn link(&self) -> Result<Box<dyn Link>, DaemonError> {
        self.reachable()?;
        let (send, notes) = mpsc::channel();
        self.notes.lock().unwrap().push(send);
        self.links.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeLink { fake: self.clone(), notes }))
    }

    fn run_verb(&self, verb: &str, params: Value, on: &mut OnNote) -> Result<(), VerbFailed> {
        self.link_calls.lock().unwrap().push((verb.to_string(), params.clone()));
        let run = self.verb.lock().unwrap().clone();
        match run {
            Some(run) => run(verb, &params, on),
            None => Ok(()),
        }
    }
}

pub type SpawnedCall = (Vec<String>, u16, u16, Option<u32>);

pub type Hook = Box<dyn Fn() + Send>;

pub struct Script {
    script: Result<String, String>,
    pub spawned: Mutex<Vec<SpawnedCall>>,
    pub before: Mutex<Option<Hook>>,
}

impl Script {
    pub fn new(script: &str) -> Arc<Script> {
        Arc::new(Script { script: Ok(script.to_string()), spawned: Mutex::new(Vec::new()), before: Mutex::new(None) })
    }

    pub fn failing(why: &str) -> Arc<Script> {
        Arc::new(Script { script: Err(why.to_string()), spawned: Mutex::new(Vec::new()), before: Mutex::new(None) })
    }

    pub fn spawned(&self) -> Vec<SpawnedCall> {
        self.spawned.lock().unwrap().clone()
    }
}

impl Spawn for Script {
    fn spawn(&self, args: Vec<String>, cols: u16, rows: u16) -> Result<Spawned, String> {
        if let Some(before) = &*self.before.lock().unwrap() {
            before();
        }
        let script = self.script.clone()?;
        let spawned = open_pty(vec!["sh".into(), "-c".into(), script], cols, rows, None)?;
        self.spawned.lock().unwrap().push((args, cols, rows, spawned.child.process_id()));
        Ok(spawned)
    }
}

pub fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}
