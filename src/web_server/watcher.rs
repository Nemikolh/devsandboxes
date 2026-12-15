//! One daemon connection that keeps every config root watched, the Node
//! server's `Watcher` (`web/server/daemon.ts`) ported: `subscribe`
//! (`instances`, `roots`, `web`), `roots.list` (again on `roots.changed`,
//! unwatching roots that left), an `instances.watch` per root without an
//! `error`, the latest `instances.snapshot` per root kept. The same
//! connection hands every `webDevices.changed` to [`Devices::changed`],
//! and calls it on every (re)connect too, since changes made while it was
//! away were missed.
//!
//! The daemon exits on idle, handoff or shutdown: the connection then
//! closes, the snapshots are dropped, `connected` turns false with why,
//! and it reconnects after [`RETRY`] and watches again. Rows stay the
//! daemon's JSON; [`merge`] gives one per instance name across the
//! snapshots, sorted by name, a row without `root` taking its watched
//! root's.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::daemon::{Daemon, DaemonError, Link};
use super::devices::Devices;
use super::events::Hub;

pub const RETRY: [Duration; 4] =
    [Duration::from_millis(500), Duration::from_millis(1000), Duration::from_millis(2000), Duration::from_millis(5000)];
const TICK: Duration = Duration::from_millis(250);
pub const CLOSED: &str = "the daemon closed the connection";

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    pub roots: Vec<Value>,
    pub instances: Vec<Value>,
}

#[derive(Default)]
struct Inner {
    connected: bool,
    error: Option<String>,
    roots: Vec<Value>,
    watched: HashSet<String>,
    watch_errors: HashMap<String, String>,
    snapshots: Vec<(String, Value)>,
}

pub struct Watcher {
    daemon: Arc<dyn Daemon>,
    devices: Devices,
    hub: Arc<Hub>,
    inner: Mutex<Inner>,
    stop: AtomicBool,
}

impl Watcher {
    pub fn new(daemon: Arc<dyn Daemon>, devices: Devices, hub: Arc<Hub>) -> Watcher {
        Watcher { daemon, devices, hub, inner: Mutex::new(Inner::default()), stop: AtomicBool::new(false) }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn daemon(&self) -> Value {
        let inner = self.lock();
        json!({ "connected": inner.connected, "error": inner.error })
    }

    pub fn view(&self) -> View {
        let inner = self.lock();
        merge(&inner.roots, &inner.snapshots, &inner.watch_errors)
    }

    #[cfg(test)]
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn start(self: &Arc<Self>) {
        let watcher = self.clone();
        thread::spawn(move || watcher.run());
    }

    fn run(&self) {
        let mut attempt = 0;
        while !self.stop.load(Ordering::SeqCst) {
            let why = match self.daemon.link() {
                Err(e) => e.to_string(),
                Ok(mut link) => match self.open(link.as_mut()) {
                    Err(e) => e.to_string(),
                    Ok(()) => {
                        attempt = 0;
                        match self.follow(link.as_mut()) {
                            None => return,
                            Some(why) => why,
                        }
                    }
                },
            };
            self.lost(why);
            let pause = Instant::now() + RETRY[attempt.min(RETRY.len() - 1)];
            attempt += 1;
            while Instant::now() < pause && !self.stop.load(Ordering::SeqCst) {
                thread::sleep(TICK.min(pause.saturating_duration_since(Instant::now())));
            }
        }
    }

    fn open(&self, link: &mut dyn Link) -> Result<(), DaemonError> {
        link.call("subscribe", json!({ "topics": ["instances", "roots", "web"] }))?;
        self.lock().watched.clear();
        self.refresh(link)?;
        {
            let mut inner = self.lock();
            inner.connected = true;
            inner.error = None;
        }
        self.hub.changed();
        self.devices.changed();
        Ok(())
    }

    fn follow(&self, link: &mut dyn Link) -> Option<String> {
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return None;
            }
            match link.next(TICK) {
                Ok(None) => {}
                Ok(Some((method, params))) => match method.as_str() {
                    "instances.snapshot" => {
                        if let Some(dir) = params["dir"].as_str() {
                            let mut inner = self.lock();
                            if !inner.watched.contains(dir) {
                                continue;
                            }
                            match inner.snapshots.iter_mut().find(|(d, _)| d == dir) {
                                Some((_, kept)) => *kept = params,
                                None => inner.snapshots.push((dir.to_string(), params)),
                            }
                        }
                        self.hub.changed();
                    }
                    "roots.changed" => {
                        let _ = self.refresh(link);
                    }
                    "webDevices.changed" => self.devices.changed(),
                    _ => {}
                },
                Err(_) => return Some(CLOSED.into()),
            }
        }
    }

    fn refresh(&self, link: &mut dyn Link) -> Result<(), DaemonError> {
        let roots = match link.call("roots.list", json!({}))? {
            Value::Array(roots) => roots,
            _ => Vec::new(),
        };
        let listed: HashSet<&str> = roots.iter().filter_map(|r| r["root"].as_str()).collect();
        let gone: Vec<String> = self.lock().watched.iter().filter(|dir| !listed.contains(dir.as_str())).cloned().collect();
        for dir in gone {
            {
                let mut inner = self.lock();
                inner.watched.remove(&dir);
                inner.snapshots.retain(|(d, _)| *d != dir);
            }
            let _ = link.call("instances.unwatch", json!({ "dir": dir }));
        }
        for root in &roots {
            let Some(dir) = root["root"].as_str() else { continue };
            if !root["error"].is_null() || self.lock().watched.contains(dir) {
                continue;
            }
            match link.call("instances.watch", json!({ "dir": dir })) {
                Ok(_) => {
                    let mut inner = self.lock();
                    inner.watched.insert(dir.to_string());
                    inner.watch_errors.remove(dir);
                }
                Err(e) => {
                    self.lock().watch_errors.insert(dir.to_string(), e.to_string());
                }
            }
        }
        self.lock().roots = roots;
        self.hub.changed();
        Ok(())
    }

    fn lost(&self, why: String) {
        {
            let mut inner = self.lock();
            inner.connected = false;
            inner.error = Some(why);
            inner.snapshots.clear();
        }
        self.hub.changed();
    }
}

pub fn merge(roots: &[Value], snapshots: &[(String, Value)], watch_errors: &HashMap<String, String>) -> View {
    let mut by_name: Vec<Value> = Vec::new();
    let mut seen = HashSet::new();
    for (dir, snapshot) in snapshots {
        for row in snapshot["instances"].as_array().into_iter().flatten() {
            let Some(name) = row["name"].as_str() else { continue };
            if !seen.insert(name.to_string()) {
                continue;
            }
            let mut row = row.clone();
            if row["root"].is_null() {
                row["root"] = dir.as_str().into();
            }
            by_name.push(row);
        }
    }
    by_name.sort_by(|a, b| {
        let (a, b) = (a["name"].as_str().unwrap_or(""), b["name"].as_str().unwrap_or(""));
        a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b))
    });
    let roots = roots
        .iter()
        .map(|r| {
            let root = r["root"].as_str().unwrap_or("");
            let sandboxes: Vec<Value> = r["sandboxes"].as_array().into_iter().flatten().map(|s| s["name"].clone()).collect();
            let error = r["error"].as_str().map(str::to_string).or_else(|| watch_errors.get(root).cloned());
            let snapshot_error = snapshots.iter().find(|(d, _)| d == root).map_or(Value::Null, |(_, s)| s["error"].clone());
            json!({ "root": root, "sandboxes": sandboxes, "error": error, "snapshotError": snapshot_error })
        })
        .collect();
    View { roots, instances: by_name }
}

#[cfg(test)]
mod tests;
