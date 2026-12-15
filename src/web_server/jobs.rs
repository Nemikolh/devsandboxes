//! Verbs started from the page, the Node server's `web/server/jobs.ts`
//! ported. Each runs on its own daemon connection
//! ([`super::daemon::Daemon::run_verb`]), so every `output` and `progress`
//! on it is that verb's, and runs to its end whoever watches. The daemon
//! runs a verb with the request's `env` as its whole environment: this
//! process's is passed. A rebuild is sent with `force`: without it one
//! with no config drift does nothing, and the button recreates.
//!
//! The last [`KEEP_JOBS`] jobs are kept (running ones always), with up to
//! [`OUTPUT_CAP`] bytes of output each (the newest, cut at a character
//! boundary). One instance runs one job at a time ([`Busy`]). Output is
//! published to the [`Hub`] under the jobs' lock, so a stream that
//! subscribes under it too ([`Jobs::subscribe`]) gets each chunk exactly
//! once: in the snapshot or live.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value, json};

use super::daemon::Daemon;
use super::events::{Hub, Subscription};

pub const KEEP_JOBS: usize = 50;
pub const OUTPUT_CAP: usize = 256 * 1024;
pub const VERBS: [&str; 3] = ["start", "stop", "rebuild"];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Job {
    pub id: u64,
    pub verb: String,
    pub instance: String,
    pub root: String,
    pub state: String,
    pub phase: Option<String>,
    pub exit: Option<i64>,
    pub error: Option<String>,
    pub started: u64,
    pub ended: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Busy(pub String);

#[derive(Default)]
struct Inner {
    next: u64,
    jobs: Vec<Job>,
    outputs: HashMap<u64, String>,
}

pub struct Jobs {
    daemon: Arc<dyn Daemon>,
    env: Map<String, Value>,
    hub: Arc<Hub>,
    inner: Mutex<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Jobs {
    pub fn new(daemon: Arc<dyn Daemon>, env: Map<String, Value>, hub: Arc<Hub>) -> Jobs {
        Jobs { daemon, env, hub, inner: Mutex::new(Inner { next: 1, ..Inner::default() }) }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn list(&self) -> Vec<Job> {
        self.lock().jobs.clone()
    }

    #[cfg(test)]
    pub fn output(&self, id: u64) -> String {
        self.lock().outputs.get(&id).cloned().unwrap_or_default()
    }

    pub fn subscribe<'h>(&self, hub: &'h Hub) -> (Subscription<'h>, Vec<Value>) {
        let inner = self.lock();
        let outputs = inner.jobs.iter().map(|j| json!({ "job": j.id, "data": inner.outputs.get(&j.id).map_or("", String::as_str) })).collect();
        (hub.subscribe(), outputs)
    }

    pub fn start(self: &Arc<Self>, verb: &str, instance: &str, root: &str) -> Result<Job, Busy> {
        let mut inner = self.lock();
        if let Some(running) = inner.jobs.iter().find(|j| j.instance == instance && j.state == "running") {
            return Err(Busy(format!("{instance}: a {} is already running", running.verb)));
        }
        let job = Job {
            id: inner.next,
            verb: verb.into(),
            instance: instance.into(),
            root: root.into(),
            state: "running".into(),
            phase: None,
            exit: None,
            error: None,
            started: now_ms(),
            ended: None,
        };
        inner.next += 1;
        inner.jobs.push(job.clone());
        inner.outputs.insert(job.id, String::new());
        trim(&mut inner);
        drop(inner);
        self.hub.changed();
        let (jobs, id) = (self.clone(), job.id);
        thread::spawn(move || jobs.run(id));
        Ok(job)
    }

    fn run(&self, id: u64) {
        let Some(job) = self.lock().jobs.iter().find(|j| j.id == id).cloned() else { return };
        let mut params = json!({ "root": job.root, "env": self.env, "instance": job.instance });
        if job.verb == "rebuild" {
            params["force"] = true.into();
        }
        let ran = self.daemon.run_verb(&job.verb, params, &mut |method, note| match method {
            "output" => self.append(id, note["data"].as_str().unwrap_or_default()),
            "progress" => {
                self.update(id, |j| j.phase = note["phase"].as_str().map(str::to_string));
                self.hub.changed();
            }
            _ => {}
        });
        self.update(id, |j| {
            match &ran {
                Ok(()) => (j.state, j.exit) = ("done".into(), Some(0)),
                Err(failed) => (j.state, j.error, j.exit) = ("failed".into(), Some(failed.error.clone()), failed.exit),
            }
            j.ended = Some(now_ms());
        });
        self.hub.changed();
    }

    fn update(&self, id: u64, f: impl FnOnce(&mut Job)) {
        if let Some(job) = self.lock().jobs.iter_mut().find(|j| j.id == id) {
            f(job);
        }
    }

    fn append(&self, id: u64, data: &str) {
        let mut inner = self.lock();
        if let Some(all) = inner.outputs.get_mut(&id) {
            all.push_str(data);
            if all.len() > OUTPUT_CAP {
                let mut cut = all.len() - OUTPUT_CAP;
                while !all.is_char_boundary(cut) {
                    cut += 1;
                }
                all.drain(..cut);
            }
        }
        self.hub.output(id, data);
    }
}

fn trim(inner: &mut Inner) {
    while inner.jobs.len() > KEEP_JOBS {
        let Some(at) = inner.jobs.iter().position(|j| j.state != "running") else { return };
        let gone = inner.jobs.remove(at);
        inner.outputs.remove(&gone.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_server::daemon::{DaemonError, Link, OnNote, VerbFailed, Waiter};
    use crate::serve::api::PairingOpened;
    use std::sync::Condvar;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct Verbs {
        calls: Mutex<Vec<(String, Value)>>,
        fail: Mutex<Option<VerbFailed>>,
        hold: Mutex<bool>,
        released: Condvar,
    }

    impl Daemon for Arc<Verbs> {
        fn open(&self, _: &str, _: &str) -> Result<PairingOpened, DaemonError> {
            unreachable!()
        }
        fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
            unreachable!()
        }
        fn verify(&self, _: &str) -> Result<Option<String>, DaemonError> {
            unreachable!()
        }
        fn link(&self) -> Result<Box<dyn Link>, DaemonError> {
            unreachable!()
        }
        fn run_verb(&self, verb: &str, params: Value, on: &mut OnNote) -> Result<(), VerbFailed> {
            self.calls.lock().unwrap().push((verb.to_string(), params));
            on("progress", &json!({"request": 1, "instance": "web-1", "phase": "stopping"}));
            on("output", &json!({"request": 1, "stream": "stderr", "data": "stopping\n"}));
            let mut hold = self.hold.lock().unwrap();
            while *hold {
                hold = self.released.wait(hold).unwrap();
            }
            drop(hold);
            match self.fail.lock().unwrap().clone() {
                Some(failed) => Err(failed),
                None => Ok(()),
            }
        }
    }

    fn jobs(verbs: &Arc<Verbs>, env: Value) -> (Arc<Jobs>, Arc<Hub>) {
        let hub = Arc::new(Hub::default());
        let env = env.as_object().cloned().unwrap_or_default();
        (Arc::new(Jobs::new(Arc::new(verbs.clone()), env, hub.clone())), hub)
    }

    fn ended(jobs: &Jobs) -> Job {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let job = jobs.list()[0].clone();
            if job.state != "running" {
                return job;
            }
            assert!(Instant::now() < deadline, "the job never ended");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_verb_runs_with_the_env_and_its_output_and_phase_are_kept() {
        let verbs = Arc::new(Verbs::default());
        let (jobs, hub) = jobs(&verbs, json!({"PATH": "/bin"}));
        let (sub, _) = jobs.subscribe(&hub);
        let job = jobs.start("stop", "web-1", "/cfg").unwrap();
        let done = ended(&jobs);
        assert_eq!((done.state.as_str(), done.exit, done.phase.as_deref()), ("done", Some(0), Some("stopping")));
        assert!(done.ended.is_some() && done.started > 0);
        assert_eq!(*verbs.calls.lock().unwrap(), [("stop".to_string(), json!({"root": "/cfg", "env": {"PATH": "/bin"}, "instance": "web-1"}))]);
        assert_eq!(jobs.output(job.id), "stopping\n");
        assert!(hub.queued(sub.id).contains(&json!({"job": 1, "data": "stopping\n"})));
    }

    #[test]
    fn rebuild_goes_with_force() {
        let verbs = Arc::new(Verbs::default());
        let (jobs, _) = jobs(&verbs, json!({}));
        jobs.start("rebuild", "web-1", "/cfg").unwrap();
        ended(&jobs);
        let calls = verbs.calls.lock().unwrap();
        assert_eq!((calls[0].1["instance"].clone(), calls[0].1["force"].clone()), (json!("web-1"), json!(true)));
    }

    #[test]
    fn a_failed_verb_keeps_its_exit_and_message() {
        let verbs = Arc::new(Verbs::default());
        *verbs.fail.lock().unwrap() = Some(VerbFailed { error: "devsandbox start: exit 1".into(), exit: Some(1) });
        let (jobs, _) = jobs(&verbs, json!({}));
        jobs.start("start", "web-1", "/cfg").unwrap();
        let failed = ended(&jobs);
        assert_eq!((failed.state.as_str(), failed.exit, failed.error.as_deref()), ("failed", Some(1), Some("devsandbox start: exit 1")));
    }

    #[test]
    fn a_second_verb_on_an_instance_waits_for_the_first_to_end() {
        let verbs = Arc::new(Verbs::default());
        *verbs.hold.lock().unwrap() = true;
        let (jobs, _) = jobs(&verbs, json!({}));
        jobs.start("stop", "web-1", "/cfg").unwrap();
        assert_eq!(jobs.start("start", "web-1", "/cfg"), Err(Busy("web-1: a stop is already running".into())));
        jobs.start("start", "web-2", "/cfg").unwrap();
        *verbs.hold.lock().unwrap() = false;
        verbs.released.notify_all();
        ended(&jobs);
        while jobs.list().iter().any(|j| j.state == "running") {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(jobs.start("start", "web-1", "/cfg").is_ok());
    }

    #[test]
    fn output_keeps_its_newest_bytes_on_a_char_boundary() {
        let verbs = Arc::new(Verbs::default());
        let (jobs, _) = jobs(&verbs, json!({}));
        jobs.lock().outputs.insert(9, String::new());
        jobs.append(9, &"é".repeat(OUTPUT_CAP / 2));
        jobs.append(9, "x");
        let kept = jobs.output(9);
        assert!(kept.len() <= OUTPUT_CAP && kept.ends_with("éx"), "{}", kept.len());
    }

    #[test]
    fn only_the_last_jobs_are_kept_running_ones_always() {
        let mut inner = Inner { next: 1, ..Inner::default() };
        for id in 1..=KEEP_JOBS as u64 + 3 {
            let state = if id == 1 { "running" } else { "done" };
            inner.jobs.push(Job { id, verb: "stop".into(), instance: format!("i{id}"), root: "/r".into(), state: state.into(), phase: None, exit: None, error: None, started: 0, ended: None });
            inner.outputs.insert(id, String::new());
        }
        trim(&mut inner);
        let ids: Vec<u64> = inner.jobs.iter().map(|j| j.id).collect();
        assert_eq!(ids.len(), KEEP_JOBS);
        assert_eq!(&ids[..2], [1, 5]);
        assert_eq!(inner.outputs.len(), KEEP_JOBS);
    }
}
