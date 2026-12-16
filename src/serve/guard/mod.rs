//! The git guard's watch in the daemon (docs/architecture/daemon/host-poll.md,
//! *The git guard watch*): a `serve-guard` thread fed the poll's running list
//! holds one watch set per running instance that binds a checkout, armed
//! when the instance starts running, dropped when it stops, and runs a guard
//! pass (`git_guard::watch_pass`) moments after a sandbox writes under it.
//!
//! The set is what the last pass read ([`Interest`]): git dirs whole; a bound
//! root or gitlink path only for the names the checks read there (`.git`, a
//! file the pass read), so an editor saving in the work tree runs nothing;
//! on macOS each file read too, beside its dir (kqueue tells a dir's entries
//! changing, not a file's bytes, and names nothing). Events within
//! [`DEBOUNCE`] of the first coalesce into one pass for that instance, on
//! this thread, never the poll's; a change to an index the pass read makes
//! it deep (check 8 and check 9's enclosing-repo part), and so does a lost
//! event queue. A pass that arms a watch it didn't hold is followed by
//! another, so a write between the pass and the arm isn't missed. A clean
//! pass writes nothing under the watched paths, so the guard's own
//! set-asides end in a pass that finds nothing; a sandbox planting again and
//! again is acted on [`MAX_WATCH_ACTS`] times per [`ACTS_WINDOW`], then left
//! to the commands for the rest of the window, told once. Past the OS
//! layer's cap for an instance, when the system's watches run out, or when a
//! pass panics, the instance is told once and left to the commands until it
//! next starts running. A standing warning is logged when it first appears,
//! not at every pass. Stopping, no pass starts and a running one skips what
//! is left of its reads; the join waits [`JOIN_WAIT`], then leaves it. The OS
//! layer is [`Os`], so the logic is tested with a fake.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::devsbd::desktop::RateLimit;
use crate::git_guard::{self, Acted, Held, Watch};
use crate::state::State;

#[cfg(any(target_os = "linux", target_os = "android"))]
mod inotify;
#[cfg(target_os = "macos")]
mod kqueue;

pub(super) const DEBOUNCE: Duration = Duration::from_millis(200);

#[cfg(any(target_os = "linux", target_os = "android", test))]
pub(super) const MAX_INOTIFY_WATCHES: usize = 1024;

#[cfg(target_os = "macos")]
pub(super) const MAX_KQUEUE_WATCHES: usize = 256;

pub(super) const MAX_WATCH_ACTS: usize = 20;

pub(super) const ACTS_WINDOW: Duration = Duration::from_secs(10 * 60);

const JOIN_WAIT: Duration = Duration::from_secs(3);

const MAX_NOTICE: usize = 300;

pub(super) type Id = i64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Raw {
    Changed(Id, Option<OsString>),
    Gone(Id),
    #[cfg_attr(
        not(any(target_os = "linux", target_os = "android")),
        allow(dead_code, reason = "only inotify reports a lost event queue")
    )]
    Overflow,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Interest {
    All,
    Names { names: BTreeSet<OsString>, writes: bool },
}

impl Interest {
    fn merge(&mut self, other: Interest) {
        match (&mut *self, other) {
            (Interest::All, _) => {}
            (me, Interest::All) => *me = Interest::All,
            (Interest::Names { names, writes }, Interest::Names { names: more, writes: also }) => {
                names.extend(more);
                *writes |= also;
            }
        }
    }

    fn wants(&self, name: Option<&OsStr>) -> bool {
        match (self, name) {
            (Interest::Names { names, .. }, Some(name)) => names.contains(name),
            _ => true,
        }
    }
}

pub(super) type Wake = Arc<dyn Fn() + Send + Sync>;

pub(super) trait Os {
    fn per_file(&self) -> bool;
    fn cap(&self) -> usize;
    fn add(&mut self, path: &Path, interest: &Interest) -> io::Result<Id>;
    fn remove(&mut self, id: Id);
    fn wait(&mut self, timeout: Option<Duration>) -> io::Result<Vec<Raw>>;
    fn waker(&self) -> Wake;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Outcome {
    Armed(Watch),
    Kept,
    Until(Instant),
}

pub(super) trait Passes {
    fn keys(&mut self, running: &[String]) -> Option<BTreeSet<String>>;
    fn pass(&mut self, key: &str, deep: bool) -> Outcome;
    fn forget(&mut self, key: &str);
}

#[derive(Default)]
struct Armed {
    paths: BTreeMap<PathBuf, (Id, Interest)>,
    indexes: BTreeSet<PathBuf>,
    due: Option<Instant>,
    deep: bool,
    resting: bool,
}

pub(super) struct Watcher<O: Os, P: Passes> {
    os: O,
    passes: P,
    armed: BTreeMap<String, Armed>,
    ids: BTreeMap<Id, BTreeSet<(String, PathBuf)>>,
    warnings: Vec<String>,
}

impl<O: Os, P: Passes> Watcher<O, P> {
    pub(super) fn new(os: O, passes: P) -> Self {
        Watcher { os, passes, armed: BTreeMap::new(), ids: BTreeMap::new(), warnings: Vec::new() }
    }

    pub(super) fn running(&mut self, running: &[String], now: Instant) {
        let Some(keys) = self.passes.keys(running) else { return };
        let gone: Vec<String> = self.armed.keys().filter(|k| !keys.contains(*k)).cloned().collect();
        for key in gone {
            self.disarm(&key);
            self.armed.remove(&key);
            self.passes.forget(&key);
        }
        for key in keys {
            if !self.armed.contains_key(&key) {
                self.armed.insert(key.clone(), Armed::default());
                self.schedule(&key, now, false);
            }
        }
    }

    pub(super) fn events(&mut self, raws: Vec<Raw>, now: Instant) {
        let later = now + DEBOUNCE;
        for raw in raws {
            match raw {
                Raw::Changed(id, name) => {
                    let users = self.ids.get(&id).cloned().unwrap_or_default();
                    for (key, path) in users {
                        let Some(armed) = self.armed.get(&key) else { continue };
                        if !armed.paths.get(&path).is_some_and(|(_, i)| i.wants(name.as_deref())) {
                            continue;
                        }
                        let changed = name.as_ref().map(|n| path.join(n));
                        let deep = armed.indexes.contains(&path) || changed.is_some_and(|c| armed.indexes.contains(&c));
                        self.schedule(&key, later, deep);
                    }
                }
                Raw::Gone(id) => {
                    let Some(users) = self.ids.remove(&id) else { continue };
                    self.os.remove(id);
                    for (key, path) in users {
                        let Some(armed) = self.armed.get_mut(&key) else { continue };
                        armed.paths.remove(&path);
                        let deep = armed.indexes.contains(&path);
                        self.schedule(&key, later, deep);
                    }
                }
                Raw::Overflow => {
                    let keys: Vec<String> = self.armed.keys().cloned().collect();
                    for key in keys {
                        self.schedule(&key, later, true);
                    }
                }
            }
        }
    }

    pub(super) fn next_due(&self) -> Option<Instant> {
        self.armed.values().filter_map(|a| a.due).min()
    }

    pub(super) fn run_due(&mut self, now: Instant, stopping: &dyn Fn() -> bool) {
        let due: Vec<(String, bool)> = self
            .armed
            .iter_mut()
            .filter(|(_, a)| a.due.is_some_and(|d| d <= now))
            .map(|(k, a)| {
                a.due = None;
                (k.clone(), std::mem::take(&mut a.deep))
            })
            .collect();
        for (key, deep) in due {
            if stopping() {
                return;
            }
            let passes = &mut self.passes;
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| passes.pass(&key, deep))) {
                Ok(Outcome::Armed(watch)) => self.arm(&key, &watch, now),
                Ok(Outcome::Kept) => {}
                Ok(Outcome::Until(at)) => self.schedule(&key, at, true),
                Err(panic) => self.rest(&key, &format!("its pass panicked ({})", panic_text(&*panic))),
            }
        }
    }

    pub(super) fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    fn schedule(&mut self, key: &str, at: Instant, deep: bool) {
        let Some(armed) = self.armed.get_mut(key).filter(|a| !a.resting) else { return };
        armed.due = Some(armed.due.map_or(at, |d| d.min(at)));
        armed.deep |= deep;
    }

    fn arm(&mut self, key: &str, watch: &Watch, now: Instant) {
        let Some(armed) = self.armed.get(key).filter(|a| !a.resting) else { return };
        let wanted = wanted(watch, self.os.per_file());
        let cap = self.os.cap();
        if wanted.len() > cap {
            return self.rest(key, &format!("it needs {} watches, past the cap of {cap}", wanted.len()));
        }
        let old = armed.paths.clone();
        let mut fresh = false;
        for (path, interest) in &wanted {
            let id = match self.os.add(path, interest) {
                Ok(id) => id,
                Err(e) if matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EMFILE | libc::ENFILE)) => {
                    return self.rest(key, &format!("the system's file watches ran out ({e})"));
                }
                Err(_) => continue,
            };
            match old.get(path) {
                Some((was, _)) if *was == id => {}
                Some((was, _)) => {
                    self.unlink(key, path, *was);
                    fresh = true;
                }
                None => fresh = true,
            }
            self.ids.entry(id).or_default().insert((key.to_string(), path.clone()));
            if let Some(armed) = self.armed.get_mut(key) {
                armed.paths.insert(path.clone(), (id, interest.clone()));
            }
        }
        for (path, (id, _)) in old.into_iter().filter(|(p, _)| !wanted.contains_key(p)) {
            self.unlink(key, &path, id);
            if let Some(armed) = self.armed.get_mut(key) {
                armed.paths.remove(&path);
            }
        }
        if let Some(armed) = self.armed.get_mut(key) {
            armed.indexes = watch.indexes.clone();
        }
        if fresh {
            self.schedule(key, now, false);
        }
    }

    fn rest(&mut self, key: &str, why: &str) {
        self.disarm(key);
        if let Some(armed) = self.armed.get_mut(key) {
            armed.resting = true;
            armed.due = None;
        }
        self.warnings.push(format!(
            "git guard: not watching instance `{key}`: {why}, so it is checked only at `run`, `start`, `stop` and `rm` \
             until it next starts"
        ));
    }

    fn disarm(&mut self, key: &str) {
        let Some(armed) = self.armed.get_mut(key) else { return };
        let paths = std::mem::take(&mut armed.paths);
        for (path, (id, _)) in paths {
            self.unlink(key, &path, id);
        }
    }

    fn unlink(&mut self, key: &str, path: &Path, id: Id) {
        let Some(users) = self.ids.get_mut(&id) else { return };
        users.remove(&(key.to_string(), path.to_path_buf()));
        if users.is_empty() {
            self.ids.remove(&id);
            self.os.remove(id);
        }
    }
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    match (panic.downcast_ref::<&str>(), panic.downcast_ref::<String>()) {
        (Some(text), _) => text.to_string(),
        (_, Some(text)) => text.clone(),
        _ => "no message".into(),
    }
}

fn put(wanted: &mut BTreeMap<PathBuf, Interest>, path: PathBuf, interest: Interest) {
    match wanted.entry(path) {
        std::collections::btree_map::Entry::Vacant(e) => drop(e.insert(interest)),
        std::collections::btree_map::Entry::Occupied(mut e) => e.get_mut().merge(interest),
    }
}

fn wanted(watch: &Watch, per_file: bool) -> BTreeMap<PathBuf, Interest> {
    let mut wanted = BTreeMap::new();
    for dir in &watch.dirs {
        put(&mut wanted, dir.clone(), Interest::All);
    }
    for (dir, names) in &watch.named {
        put(&mut wanted, dir.clone(), Interest::Names { names: names.clone(), writes: false });
    }
    for file in &watch.files {
        if per_file {
            put(&mut wanted, file.clone(), Interest::All);
        }
        if let (Some(dir), Some(name)) = (file.parent(), file.file_name()) {
            let names = BTreeSet::from([name.to_os_string()]);
            put(&mut wanted, dir.to_path_buf(), Interest::Names { names, writes: true });
        }
    }
    wanted
}

#[derive(Clone)]
pub(super) struct Feed {
    running: Arc<Mutex<Option<Vec<String>>>>,
    stop: Arc<AtomicBool>,
    wake: Wake,
}

impl Feed {
    pub(super) fn send(&self, running: Vec<String>) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(running);
        (self.wake)();
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        (self.wake)();
    }
}

pub(super) struct GuardWorker {
    feed: Feed,
    handle: Option<JoinHandle<()>>,
    done: mpsc::Receiver<()>,
    log: fn(&str),
}

impl GuardWorker {
    #[cfg(any(target_os = "linux", target_os = "android", target_os = "macos"))]
    pub(super) fn spawn(log: fn(&str)) -> Option<GuardWorker> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let os = inotify::Inotify::new();
        #[cfg(target_os = "macos")]
        let os = {
            kqueue::raise_fd_limit(log);
            kqueue::Kqueue::new()
        };
        let os = os
            .map_err(|e| log(&format!("git guard: cannot watch checkouts ({e}): they are checked only at `run`, `start`, `stop` and `rm`")))
            .ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let live = Live::new(Box::new(notify), Arc::clone(&stop), log);
        GuardWorker::spawn_with(os, live, stop, log).map_err(|e| log(&format!("cannot start the git guard thread: {e}"))).ok()
    }

    #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
    pub(super) fn spawn(_: fn(&str)) -> Option<GuardWorker> {
        None
    }

    pub(super) fn spawn_with<O, P>(os: O, passes: P, stop: Arc<AtomicBool>, log: fn(&str)) -> io::Result<GuardWorker>
    where
        O: Os + Send + 'static,
        P: Passes + Send + 'static,
    {
        let feed = Feed { running: Arc::default(), stop: Arc::clone(&stop), wake: os.waker() };
        let running = Arc::clone(&feed.running);
        let (done_tx, done) = mpsc::channel::<()>();
        let handle = std::thread::Builder::new().name("serve-guard".into()).spawn(move || {
            let _done = done_tx;
            let stopping = || stop.load(Ordering::SeqCst);
            let mut watcher = Watcher::new(os, passes);
            let mut failing = false;
            while !stopping() {
                if let Some(running) = running.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    watcher.running(&running, Instant::now());
                }
                watcher.run_due(Instant::now(), &stopping);
                for warning in watcher.take_warnings() {
                    log(&warning);
                }
                if stopping() {
                    break;
                }
                let timeout = watcher.next_due().map(|d| d.saturating_duration_since(Instant::now()));
                match watcher.os.wait(timeout) {
                    Ok(raws) => {
                        failing = false;
                        watcher.events(raws, Instant::now());
                    }
                    Err(e) => {
                        if !failing {
                            log(&format!("git guard: cannot read file events: {e}"));
                            failing = true;
                        }
                        std::thread::sleep(DEBOUNCE);
                    }
                }
            }
        })?;
        Ok(GuardWorker { feed, handle: Some(handle), done, log })
    }

    pub(super) fn feed(&self) -> Feed {
        self.feed.clone()
    }

    pub(super) fn quiesce(&self) {
        self.feed.stop();
    }
}

impl Drop for GuardWorker {
    fn drop(&mut self) {
        self.feed.stop();
        let Some(handle) = self.handle.take() else { return };
        match self.done.recv_timeout(JOIN_WAIT) {
            Err(mpsc::RecvTimeoutError::Timeout) => (self.log)(&format!(
                "git guard: a watch pass still runs {}s after the stop; leaving it to finish",
                JOIN_WAIT.as_secs()
            )),
            _ => drop(handle.join()),
        }
    }
}

type Notify = Box<dyn Fn(&str, &str) + Send>;

struct Live {
    held: BTreeMap<String, Held>,
    told: BTreeMap<String, BTreeSet<String>>,
    acts: Acts,
    running: Vec<String>,
    popups: RateLimit,
    notify: Notify,
    stop: Arc<AtomicBool>,
    log: fn(&str),
}

impl Live {
    fn new(notify: Notify, stop: Arc<AtomicBool>, log: fn(&str)) -> Live {
        Live {
            held: BTreeMap::new(),
            told: BTreeMap::new(),
            acts: Acts::default(),
            running: Vec::new(),
            popups: RateLimit::default(),
            notify,
            stop,
            log,
        }
    }
}

impl Passes for Live {
    fn keys(&mut self, running: &[String]) -> Option<BTreeSet<String>> {
        self.running = running.to_vec();
        Some(binding_keys(&State::load().ok()?, running))
    }

    fn pass(&mut self, key: &str, deep: bool) -> Outcome {
        let now = Instant::now();
        if let Some(until) = self.acts.paused(key, now) {
            return Outcome::Until(until);
        }
        let Ok(state) = State::load() else { return Outcome::Kept };
        let held = self.held.entry(key.to_string()).or_default();
        let stop = Arc::clone(&self.stop);
        let guarded = git_guard::watch_pass(key, &state, &self.running, held, deep, &|| stop.load(Ordering::SeqCst));
        for tell in fresh_tells(self.told.entry(key.to_string()).or_default(), &guarded.tells) {
            (self.log)(&tell);
        }
        raise(&mut self.popups, &*self.notify, key, &guarded.acted, now);
        if let Some(path) = self.acts.count(key, &guarded.acted, now) {
            let line = paused(key, &path);
            (self.log)(&line);
            (self.notify)(key, &line);
        }
        Outcome::Armed(guarded.watch)
    }

    fn forget(&mut self, key: &str) {
        self.held.remove(key);
        self.told.remove(key);
        self.acts.forget(key);
    }
}

fn binding_keys(state: &State, running: &[String]) -> BTreeSet<String> {
    let binding = state.instances.iter().filter(|(_, i)| running.contains(&i.container) && git_guard::binds_checkout(i));
    binding.map(|(k, _)| k.clone()).collect()
}

fn fresh_tells(last: &mut BTreeSet<String>, tells: &[String]) -> Vec<String> {
    let fresh = tells.iter().filter(|t| !last.contains(*t)).cloned().collect();
    *last = tells.iter().cloned().collect();
    fresh
}

fn paused(instance: &str, path: &Path) -> String {
    git_guard::one_line(&format!(
        "git guard: `{instance}` keeps rewriting `{}`; checking it again at the next devsandbox command",
        path.display()
    ))
}

#[derive(Default)]
struct Acts {
    windows: BTreeMap<String, ActWindow>,
}

struct ActWindow {
    start: Instant,
    paths: BTreeMap<PathBuf, usize>,
    paused: bool,
}

impl Acts {
    fn paused(&mut self, key: &str, now: Instant) -> Option<Instant> {
        let window = self.windows.get(key)?;
        let end = window.start + ACTS_WINDOW;
        if now >= end {
            self.windows.remove(key);
            return None;
        }
        window.paused.then_some(end)
    }

    fn count(&mut self, key: &str, acted: &[Acted], now: Instant) -> Option<PathBuf> {
        if acted.is_empty() {
            return None;
        }
        let fresh = || ActWindow { start: now, paths: BTreeMap::new(), paused: false };
        let window = self.windows.entry(key.to_string()).or_insert_with(fresh);
        if now >= window.start + ACTS_WINDOW {
            *window = fresh();
        }
        for act in acted {
            *window.paths.entry(act.path.clone()).or_default() += 1;
        }
        if window.paused || window.paths.values().sum::<usize>() < MAX_WATCH_ACTS {
            return None;
        }
        window.paused = true;
        window.paths.iter().max_by_key(|(_, n)| **n).map(|(p, _)| p.clone())
    }

    fn forget(&mut self, key: &str) {
        self.windows.remove(key);
    }
}

fn raise(popups: &mut RateLimit, notify: &dyn Fn(&str, &str), instance: &str, acted: &[Acted], now: Instant) {
    for act in acted {
        if popups.allow(instance, Some(&act.path.to_string_lossy()), now) {
            notify(instance, &notice(act));
        }
    }
}

fn notify(instance: &str, body: &str) {
    let popup = crate::inbox::ShownPopup { key: None, level: crate::devsbd::notify::Level::Warn, body: body.to_string() };
    crate::devsbd::desktop::notify_desktop(instance, &popup);
}

fn notice(act: &Acted) -> String {
    let did = match (act.moved, &act.id) {
        (true, Some(id)) => format!("; devsandbox moved it into the sandbox's git config ({id}): `devsandbox guard keep {id}` if it was you"),
        (false, Some(id)) => format!("; devsandbox set it aside ({id}): `devsandbox guard keep {id}` if it was you"),
        (_, None) => String::new(),
    };
    let body = git_guard::one_line(&format!(
        "A sandbox changed {}, which your git reads{did}. Found: {}",
        act.path.display(),
        act.findings.join("; ")
    ));
    match body.char_indices().nth(MAX_NOTICE) {
        Some((at, _)) => format!("{}…", &body[..at]),
        None => body,
    }
}

#[cfg(test)]
mod tests;
