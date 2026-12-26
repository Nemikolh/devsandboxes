//! The live host side the daemon runs (docs/architecture/daemon/host-poll.md):
//! one bridge per running instance with a helper (`devsbd::bridge::Bridges`),
//! so outboxes drain, popups fire and control ops answer with the dashboard
//! closed; the git guard's watch of every running instance's bound checkout
//! (`guard/`); plus the once-per-boot `autostart = true` pass at start and the
//! scheduled feature updates (`updates.rs`).
//!
//! A `serve-poll` thread is the daemon's one container poll: one listing of
//! each runtime in use (`runtimes.rs`) per pass feeds everything that reads
//! it, bridges first so an urgent bridge never waits on stats.
//! [`Observers::on_snapshot`] and [`OnRunning`] run on that thread and must
//! not block. A failing runtime or state load keeps the last list and count:
//! bridges and holders aren't torn down on a blip.
//!
//! [`Host::quiesce`] stops only the poll and hands back the live bridges,
//! quiesced, for a draining daemon's lame duck (docs/architecture/daemon/role.md,
//! *Drain*); the other threads are joined when the [`Host`] drops.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::capacity::HostCapacity;
use super::capacity::Own;
use super::guard::{Feed, GuardWorker};
use super::runtimes::{Runtimes, StreamFn};
use super::snapshots::{self, Join, Snapshots};
use crate::devsbd::bridge::{self, BridgeBoard, BridgeWorker, Bridges, Readiness, SinkHooks};
use crate::runtime::{ContainerRef, Runtime, default_runtime};
use crate::snapshot::{Engines, runtimes_in_use};
use crate::state::{Running, State};

pub const POLL: Duration = Duration::from_secs(5);

pub const QUIET_POLL: Duration = Duration::from_secs(60);

pub type OnRunning = Box<dyn Fn(&Running) + Send>;

pub struct Observers {
    pub watched: Box<dyn Fn() -> BTreeSet<PathBuf> + Send>,
    pub cache: Arc<Snapshots>,
    pub join: Join,
    pub on_snapshot: Box<dyn Fn(&Path, Arc<Value>) + Send>,
    pub own: Box<dyn Fn() -> Own + Send>,
    pub capacity: Arc<HostCapacity>,
    pub engines: Arc<dyn Engines>,
    pub stream: StreamFn,
    pub state: Box<dyn Fn() -> anyhow::Result<State> + Send>,
}

#[derive(Default)]
struct Signal {
    stop: bool,
    urgent: Vec<(ContainerRef, u64)>,
    refresh: bool,
    answered: bool,
}

type Shared = Arc<(Mutex<Signal>, Condvar)>;

#[derive(Clone)]
pub struct Waker(Shared, BridgeBoard);

impl Waker {
    pub fn wake(&self, container: ContainerRef) -> u64 {
        let ticket = self.1.ticket();
        let (lock, cvar) = &*self.0;
        lock.lock().unwrap_or_else(|e| e.into_inner()).urgent.push((container, ticket));
        cvar.notify_all();
        ticket
    }

    pub fn refresh(&self) {
        refresh(&self.0);
    }
}

fn refresh(shared: &Shared) {
    signal(shared, |s| s.refresh = true);
}

fn signal(shared: &Shared, set: impl FnOnce(&mut Signal)) {
    let (lock, cvar) = &**shared;
    set(&mut lock.lock().unwrap_or_else(|e| e.into_inner()));
    cvar.notify_all();
}

impl super::api::Bridging for Waker {
    fn container(&self, instance: &str) -> anyhow::Result<Option<ContainerRef>> {
        State::load()?.instances.get(instance).map(|i| i.contained(instance, "it has no bridge")).transpose()
    }

    fn report_agent(&self, path: PathBuf) {
        bridge::report_agent(path);
    }

    fn reconcile_now(&self, container: ContainerRef) -> u64 {
        self.wake(container)
    }

    fn wait_ready(&self, container: &ContainerRef, ticket: u64, timeout: Duration) -> Readiness {
        self.1.wait(container, ticket, timeout)
    }
}

pub struct Host {
    stop: Shared,
    board: BridgeBoard,
    live: Arc<AtomicUsize>,
    autostarting: Arc<AtomicUsize>,
    updating: Arc<AtomicUsize>,
    changes: Arc<AtomicU64>,
    poll: Option<JoinHandle<BridgeWorker>>,
    guard: Option<GuardWorker>,
    threads: Vec<JoinHandle<()>>,
}

impl Host {
    pub fn start(
        log: fn(&str),
        sink: SinkHooks,
        on_running: OnRunning,
        observers: Observers,
        asks: Arc<crate::broker::asks::Registry>,
        broker: Option<Arc<crate::broker::serve::Service>>,
    ) -> Host {
        let stop: Shared = Arc::default();
        let board = BridgeBoard::default();
        let shared = Arc::clone(&stop);
        board.on_failed(Box::new(move || refresh(&shared)));
        let live = Arc::new(AtomicUsize::new(0));
        let autostarting = Arc::new(AtomicUsize::new(1));
        let updating = Arc::new(AtomicUsize::new(1));
        let changes = Arc::new(AtomicU64::new(0));
        let mut threads = Vec::new();
        let guard = GuardWorker::spawn(log);
        let spawned = {
            let (stop, live, changes, board) = (Arc::clone(&stop), Arc::clone(&live), Arc::clone(&changes), board.clone());
            let feed = guard.as_ref().map(GuardWorker::feed);
            std::thread::Builder::new()
                .name("serve-poll".into())
                .spawn(move || poll(&stop, &live, &changes, log, sink, on_running, &observers, board, asks, broker, feed))
        };
        let poll = spawned.map_err(|e| log(&format!("cannot start the bridge thread: {e}"))).ok();
        let spawned = {
            let autostarting = Arc::clone(&autostarting);
            std::thread::Builder::new().name("serve-autostart".into()).spawn(move || {
                autostart_all();
                autostarting.store(0, Ordering::Release);
            })
        };
        match spawned {
            Ok(t) => threads.push(t),
            Err(e) => {
                autostarting.store(0, Ordering::Release);
                log(&format!("cannot start the autostart thread: {e}"));
            }
        }
        let spawned = {
            let (stop, updating) = (Arc::clone(&stop), Arc::clone(&updating));
            std::thread::Builder::new().name("serve-updates".into()).spawn(move || updates_loop(&stop, &updating, log))
        };
        match spawned {
            Ok(t) => threads.push(t),
            Err(e) => {
                updating.store(0, Ordering::Release);
                log(&format!("cannot start the updates thread: {e}"));
            }
        }
        Host { stop, board, live, autostarting, updating, changes, poll, guard, threads }
    }

    pub fn quiesce(&mut self) -> Option<Bridges> {
        let worker = self.stop_poll();
        if let Some(guard) = &self.guard {
            guard.quiesce();
        }
        let bridges = worker?.stop()?;
        bridges.quiesce();
        Some(bridges)
    }

    fn stop_poll(&mut self) -> Option<BridgeWorker> {
        let (lock, cvar) = &*self.stop;
        lock.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        cvar.notify_all();
        self.poll.take()?.join().ok()
    }

    #[cfg(test)]
    pub(crate) fn holding(bridges: Bridges) -> Host {
        let stop: Shared = Arc::default();
        let poll = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let (lock, cvar) = &*stop;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                drop(cvar.wait_while(guard, |s| !s.stop));
                BridgeWorker::holding(bridges)
            })
        };
        let zero = || Arc::new(AtomicUsize::new(0));
        Host { stop, board: BridgeBoard::default(), live: zero(), autostarting: zero(), updating: zero(), changes: Arc::default(), poll: Some(poll), guard: None, threads: Vec::new() }
    }

    pub fn waker(&self) -> Waker {
        Waker(Arc::clone(&self.stop), self.board.clone())
    }

    pub fn board(&self) -> BridgeBoard {
        self.board.clone()
    }

    pub fn changes(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.changes)
    }

    pub fn live_instances(&self) -> usize {
        self.live.load(Ordering::Acquire)
    }

    pub fn control(&self) -> usize {
        bridge::control_in_flight()
    }

    pub fn autostarting(&self) -> usize {
        self.autostarting.load(Ordering::Acquire)
    }

    pub fn updating(&self) -> usize {
        self.updating.load(Ordering::Acquire)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let worker = self.stop_poll();
        drop(self.guard.take());
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        drop(worker);
    }
}

#[allow(clippy::too_many_arguments, reason = "the poll loop owns every host-wide hook the daemon wires in at start")]
fn poll(
    stop: &Shared,
    live: &AtomicUsize,
    changes: &AtomicU64,
    log: fn(&str),
    sink: SinkHooks,
    on_running: OnRunning,
    observers: &Observers,
    board: BridgeBoard,
    asks: Arc<crate::broker::asks::Registry>,
    broker: Option<Arc<crate::broker::serve::Service>>,
    guard: Option<Feed>,
) -> BridgeWorker {
    let broker = broker.map(|b| b as Arc<dyn bridge::Broker>);
    let worker = Bridges::spawn_worker(Some(sink), broker, Some(Arc::clone(&asks)), board.clone());
    let default = default_runtime();
    let mut runtimes = {
        let (changed, answered) = (Arc::clone(stop), Arc::clone(stop));
        let answered = Arc::new(move || signal(&answered, |s| s.answered = true));
        Runtimes::new(default, Arc::clone(&observers.engines), Arc::clone(&observers.stream), Arc::new(move || refresh(&changed)), answered, log)
    };
    let mut in_use: BTreeSet<Runtime> = BTreeSet::from([default]);
    let mut last: BTreeSet<ContainerRef> = BTreeSet::new();
    let mut urgent: Vec<(ContainerRef, u64)> = Vec::new();
    let (mut asking, mut woken) = (true, false);
    let mut watching = false;
    let mut asked_at = Instant::now();
    loop {
        if asking {
            if let Ok(state) = (observers.state)() {
                in_use = runtimes_in_use(default, &state).into_iter().collect();
            }
            in_use.extend(urgent.iter().map(|(c, _)| c.runtime));
            runtimes.follow(&in_use);
            runtimes.list(std::mem::take(&mut urgent), woken);
        }
        if asking || runtimes.absorb() {
            if let Some((running, served)) = runtimes.take_running() {
                if running.up != last {
                    changes.fetch_add(1, Ordering::Release);
                    last.clone_from(&running.up);
                }
                if let Ok(state) = (observers.state)() {
                    live.store(live_instances(&running, &state, |key| expects_host(&state, key)), Ordering::Release);
                    observers.capacity.set_running(running_instances(&running, &state));
                }
                on_running(&running);
                if let Some(guard) = &guard {
                    guard.send(running.clone());
                }
                worker.send(running, served);
            }
            let watched = (observers.watched)();
            watching = !watched.is_empty();
            observers.cache.prune(&watched);
            if watching {
                let publish = |pushed: Vec<(PathBuf, Arc<Value>)>| {
                    for (dir, params) in pushed {
                        (observers.on_snapshot)(&dir, params);
                    }
                };
                if !runtimes.default_holds() {
                    let own = (observers.own)();
                    observers.cache.set_capacity(&observers.capacity.report(&own));
                }
                let due = asking && runtimes.answering() && observers.cache.stats_due(&watched, Instant::now());
                let mut view = runtimes.take_view();
                if due {
                    publish(observers.cache.collect(&view, &observers.cache.uncached(&watched), &*observers.join));
                    runtimes.sample();
                    view = runtimes.take_view();
                }
                publish(observers.cache.collect(&view, &watched, &*observers.join));
            }
            asks.prune();
        }
        if asking {
            asked_at = Instant::now();
        }
        let next = asked_at + tick(watching, runtimes.quiet(), board.settled());
        let (lock, cvar) = &**stop;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let left = next.saturating_duration_since(Instant::now());
        let (mut guard, _) = cvar
            .wait_timeout_while(guard, left, |s| !s.stop && s.urgent.is_empty() && !s.refresh && !s.answered)
            .unwrap_or_else(|e| e.into_inner());
        if guard.stop {
            break worker;
        }
        woken = guard.refresh || !guard.urgent.is_empty();
        asking = woken || Instant::now() >= next;
        (guard.refresh, guard.answered) = (false, false);
        urgent.append(&mut guard.urgent);
    }
}

fn tick(watched: bool, quiet: bool, bridges_settled: bool) -> Duration {
    if watched {
        snapshots::LISTING_INTERVAL
    } else if quiet && bridges_settled {
        QUIET_POLL
    } else {
        POLL
    }
}

fn expects_host(state: &State, key: &str) -> bool {
    state.instances.get(key).is_some_and(|i| {
        !i.claims.is_empty()
            || i.intercept.as_ref().is_some_and(|x| !x.caches.is_empty())
            || crate::git_guard::binds_checkout(i)
    }) || crate::commands::dispatch::current_sandbox(key).is_some_and(|(info, props)| holds_host(&info, &props))
}

fn holds_host(info: &crate::state::Instance, props: &crate::config::SandboxProperties) -> bool {
    use crate::commands::dispatch::{is_dispatcher, is_inbox_owner};
    is_dispatcher(info, props) || is_inbox_owner(props)
}

fn live_instances(running: &Running, state: &State, expects: impl Fn(&str) -> bool) -> usize {
    state
        .instances
        .iter()
        .filter(|(key, info)| running.has(info) && expects(key))
        .count()
}

fn running_instances(running: &Running, state: &State) -> usize {
    live_instances(running, state, |_| true)
}

pub(super) fn config_roots(state: &State) -> Vec<PathBuf> {
    let roots: BTreeSet<PathBuf> = state.instances.values().filter_map(|i| i.config_dir.clone()).collect();
    roots.into_iter().collect()
}

fn updates_loop(stop: &Shared, updating: &AtomicUsize, log: fn(&str)) {
    let stopped = || stop.0.lock().unwrap_or_else(|e| e.into_inner()).stop;
    loop {
        updating.store(1, Ordering::Release);
        super::updates::pass(&mut super::updates::Live::new(&stopped), &log);
        updating.store(0, Ordering::Release);
        let deadline = Instant::now() + super::updates::CHECK_EVERY;
        let (lock, cvar) = &**stop;
        let mut signal = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !signal.stop {
            let Some(left) = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) else { break };
            signal = cvar.wait_timeout(signal, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        if signal.stop {
            return;
        }
    }
}

fn autostart_all() {
    let Ok(state) = State::load() else { return };
    for root in config_roots(&state) {
        crate::commands::autostart::autostart(&root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::runtimes::tests::{Fakes, other_runtime};
    use crate::snapshot::RuntimeView;

    fn state(text: &str) -> State {
        toml::from_str(text).unwrap()
    }

    const STATE: &str = r#"
        [instance.disp]
        sandbox = "disp"
        container = "devsandbox-disp"
        folder = "/w/disp"
        workspace = "/workspaces/disp"
        created_unix = 0
        config_dir = "/cfg/a"

        [instance.disp-pr-1]
        sandbox = "web"
        container = "devsandbox-disp-pr-1"
        folder = "/w/web"
        workspace = "/workspaces/web"
        created_unix = 0
        dispatcher = "disp"
        config_dir = "/cfg/a"

        [instance.other]
        sandbox = "disp"
        container = "devsandbox-other"
        folder = "/w/disp"
        workspace = "/workspaces/disp"
        created_unix = 0
        config_dir = "/cfg/b"

        [instance.old]
        sandbox = "web"
        container = "devsandbox-old"
        folder = "/w/web"
        workspace = "/workspaces/web"
        created_unix = 0
    "#;

    #[test]
    fn holders_declare_dispatcher_or_inbox() {
        let s = state(STATE);
        let props = |toml: &str| {
            let config = crate::config::Config::parse(&format!("[sandbox.x]\n{toml}")).unwrap();
            config.resolve_sandbox("x").unwrap().properties
        };
        let (top, child) = (&s.instances["disp"], &s.instances["disp-pr-1"]);
        let dispatcher = props("dispatcher = { spawn = [] }\n");
        let inbox = props("inbox = true\n");
        assert!(holds_host(top, &dispatcher));
        assert!(holds_host(top, &inbox));
        assert!(!holds_host(top, &props("inbox = false\n")));
        assert!(!holds_host(top, &props("")));
        assert!(!holds_host(child, &dispatcher));
        assert!(holds_host(child, &inbox));
    }

    #[test]
    fn an_instance_with_a_claim_holds_the_host() {
        let s = state(&format!(
            "{STATE}\n[[instance.old.claims]]\nkind = \"sentry\"\nfeatures = [\"./s\"]\nversion = \"v\"\nclaim = \"{{}}\"\nphantom = \"p\"\n"
        ));
        assert!(expects_host(&s, "old"));
        assert_eq!(live_instances(&Running::on_default(&["devsandbox-old"]), &s, |k| expects_host(&s, k)), 1);
    }

    #[test]
    fn an_instance_binding_a_checkout_holds_the_host_so_the_guard_watches_it() {
        let root = std::env::temp_dir().join(format!("devsandbox-host-checkout-{}", std::process::id()));
        let (repo, plain, sub) = (root.join("repo"), root.join("plain"), root.join("sub"));
        for dir in [repo.join(".git"), plain.clone(), sub.join(".git")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let with = |base: &Path, folders: &str| {
            state(&STATE.replace(
                "[instance.old]\n        sandbox = \"web\"",
                &format!("[instance.old]\n        base_folder = \"{}\"\n{folders}        sandbox = \"web\"", base.display()),
            ))
        };
        assert!(!expects_host(&state(STATE), "old"), "no base folder");
        assert!(expects_host(&with(&repo, ""), "old"));
        assert!(!expects_host(&with(&plain, ""), "old"));
        let folders = format!("        folders = [{{ target = \"/w/sub\", base = \"{}\" }}]\n", sub.display());
        assert!(expects_host(&with(&plain, &folders), "old"), "a folders entry that is a checkout");
        let s = with(&repo, "");
        assert_eq!(live_instances(&Running::on_default(&["devsandbox-old"]), &s, |k| expects_host(&s, k)), 1);
        assert_eq!(live_instances(&Running::default(), &s, |k| expects_host(&s, k)), 0, "stopped, it holds nothing");
        assert_eq!(live_instances(&Running::on_default(&["devsandbox-other"]), &s, |k| expects_host(&s, k)), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_instance_with_package_cache_hosts_holds_the_host() {
        let intercept = |caches: &str| {
            state(&format!(
                "{STATE}\n[instance.old.intercept]\nport = 29000\nhosts = [\"registry.npmjs.org\"]\ncaches = {caches}\nbundle = \"/b\"\n"
            ))
        };
        assert!(expects_host(&intercept("[\"registry.npmjs.org\"]"), "old"));
        assert!(!expects_host(&intercept("[]"), "old"));
    }

    #[test]
    fn live_instances_are_running_ones_that_expect_a_host() {
        let s = state(STATE);
        let dispatchers = |k: &str| k == "disp" || k == "other";
        let running = Running::on_default;
        assert_eq!(live_instances(&running(&[]), &s, dispatchers), 0);
        assert_eq!(live_instances(&running(&["devsandbox-disp", "devsandbox-disp-pr-1"]), &s, dispatchers), 1);
        assert_eq!(live_instances(&running(&["devsandbox-disp", "devsandbox-other"]), &s, dispatchers), 2);
        assert_eq!(live_instances(&running(&["devsandbox-disp-pr-1", "devsandbox-old"]), &s, dispatchers), 0);
        assert_eq!(live_instances(&running(&["devsandbox-stray"]), &s, |_| true), 0);
        let all = running(&["devsandbox-disp", "devsandbox-disp-pr-1", "devsandbox-old", "devsandbox-svc-pg"]);
        assert_eq!(running_instances(&all, &s), 3);
        let elsewhere = Running { up: all.up.iter().map(|c| ContainerRef::new(other_runtime(), &c.name)).collect(), ..all };
        assert_eq!(running_instances(&elsewhere, &s), 0, "another runtime's containers by those names");
    }

    #[test]
    fn the_tick_follows_watches_streams_and_bridges() {
        for (live, settled) in [(false, false), (false, true), (true, false), (true, true)] {
            assert_eq!(tick(true, live, settled), snapshots::LISTING_INTERVAL, "watched wins");
        }
        assert_eq!(tick(false, true, true), QUIET_POLL, "events live, or no runtime installed");
        assert_eq!(tick(false, false, true), POLL, "no event stream");
        assert_eq!(tick(false, true, false), POLL, "a bridge pending or failed");
        assert_eq!(tick(false, false, false), POLL);
    }

    static LOGGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    fn logged(line: &str) {
        LOGGED.lock().unwrap().push(line.to_string());
    }

    #[test]
    fn without_a_runtime_the_poll_asks_none() {
        use serde_json::json;
        use std::sync::atomic::AtomicBool;
        let stop: Shared = Arc::default();
        let (live, changes) = (AtomicUsize::new(0), AtomicU64::new(0));
        let listed = Arc::new(AtomicBool::new(false));
        let on_running: OnRunning = {
            let listed = Arc::clone(&listed);
            Box::new(move |_| listed.store(true, Ordering::SeqCst))
        };
        let fakes = Arc::new(Fakes { absent: BTreeSet::from([default_runtime()]), ..Fakes::default() });
        let pushed: Arc<Mutex<Vec<Arc<Value>>>> = Arc::default();
        let observers = {
            let pushed = Arc::clone(&pushed);
            Observers {
                watched: Box::new(|| BTreeSet::from([PathBuf::from("/r")])),
                cache: Arc::default(),
                join: Arc::new(|_, view: &RuntimeView| super::super::api::InstancesList {
                    snapshot: {
                        let mut s = snapshots::tests::snapshot(Vec::new(), view.depth == crate::snapshot::Depth::Full);
                        s.runtimes = view.rows();
                        s
                    },
                    thread_children: Default::default(),
                }),
                on_snapshot: Box::new(move |_, params| pushed.lock().unwrap().push(params)),
                own: Box::new(Own::default),
                capacity: Arc::new(HostCapacity::new(Arc::new(|| panic!("info asked")), Arc::new(|| panic!("gpu asked")), Arc::new(Vec::new))),
                engines: Arc::clone(&fakes) as Arc<dyn Engines>,
                stream: Arc::new(|_| panic!("a stream started")),
                state: Box::new(|| Ok(State::default())),
            }
        };
        let sink = SinkHooks { on_shown: None, opener: Arc::new(|_, _, _| {}), on_open_done: None, log: logged, wait_on_placer: None };
        let thread = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || poll(&stop, &live, &changes, logged, sink, on_running, &observers, BridgeBoard::default(), Arc::new(crate::broker::asks::Registry::new(std::env::temp_dir())), None, None))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while pushed.lock().unwrap().len() < 2 && Instant::now() < deadline {
            refresh(&stop);
            std::thread::sleep(Duration::from_millis(20));
        }
        {
            let (lock, cvar) = &*stop;
            lock.lock().unwrap().stop = true;
            cvar.notify_all();
        }
        thread.join().unwrap();
        let pushed = pushed.lock().unwrap();
        assert!(pushed.len() >= 2, "{pushed:?}");
        for p in pushed.iter() {
            let runtime = &p["runtimes"][0];
            assert_eq!((&runtime["installed"], &runtime["error"], &p["capacity"]["runtimes"]), (&json!(false), &Value::Null, &json!([])), "{p}");
        }
        assert!(!listed.load(Ordering::SeqCst), "nothing listed");
        assert!(fakes.asked.lock().unwrap().is_empty(), "nothing asked");
        let lines = LOGGED.lock().unwrap();
        assert_eq!(lines.iter().filter(|l| l.starts_with("no container runtime")).count(), 1, "{lines:?}");
    }

    #[test]
    fn config_roots_are_distinct_and_skip_unrecorded() {
        let roots = config_roots(&state(STATE));
        assert_eq!(roots, [PathBuf::from("/cfg/a"), PathBuf::from("/cfg/b")]);
        assert!(config_roots(&State::default()).is_empty());
    }
}
