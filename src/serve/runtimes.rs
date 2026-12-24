//! The host poll's side of every container runtime in use
//! (docs/architecture/daemon/host-poll.md, *Several runtimes*): what each last
//! answered, its event stream, and the calls in flight to it.
//!
//! Each call runs on its own thread, and a pass waits for the answers only so
//! long ([`Patience`]): a runtime that hangs holds nothing up. While its call
//! is in flight it isn't asked again; the answer wakes the poll, which takes
//! it in with [`Runtimes::absorb`]. A runtime that fails keeps its last list.
//!
//! An urgent container waits for a listing of its own runtime begun after it
//! was asked for, so no other runtime's answer is taken as an answer for it.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::events::{EVENTS_RETRY, EventWatcher};
use super::host::POLL;
use crate::runtime::{ContainerRef, ContainerRow, Runtime, StatsRow, of};
use crate::snapshot::{Depth, EngineView, Engines, NO_ANSWER, RuntimeView};
use crate::state::Running;

pub type StreamFn = Arc<dyn Fn(Runtime) -> (String, Option<Vec<String>>) + Send + Sync>;

pub type Wake = Arc<dyn Fn() + Send + Sync>;

type Urgent = (ContainerRef, u64);

enum Answer {
    Listed(anyhow::Result<Vec<ContainerRow>>, Option<String>),
    Sampled(anyhow::Result<Vec<StatsRow>>),
}

struct Reply {
    runtime: Runtime,
    track: u64,
    answer: Answer,
}

#[derive(Clone, Copy)]
struct Patience {
    all: Duration,
    others: Duration,
}

const LISTING: Patience = Patience { all: Duration::from_secs(2), others: Duration::from_millis(500) };

const STATS: Patience = Patience { all: Duration::from_secs(4), others: Duration::from_secs(3) };

const ALONE: Duration = Duration::from_secs(10);

const SLOW: Duration = Duration::from_secs(10);

struct Asking {
    since: Instant,
    urgent: Vec<Urgent>,
}

struct Track {
    id: u64,
    view: EngineView,
    events: Option<EventWatcher>,
    asking: Option<Asking>,
    sampling: bool,
    urgent: Vec<Urgent>,
    again: bool,
    answering: bool,
    down: bool,
    absent: bool,
}

impl Track {
    fn new(id: u64) -> Track {
        Track {
            id,
            view: EngineView::default(),
            events: None,
            asking: None,
            sampling: false,
            urgent: Vec::new(),
            again: false,
            answering: false,
            down: false,
            absent: false,
        }
    }

    fn slow(&self) -> bool {
        self.asking.as_ref().is_some_and(|a| a.since.elapsed() >= SLOW)
    }
}

pub struct Runtimes {
    default: Runtime,
    engines: Arc<dyn Engines>,
    stream: StreamFn,
    changed: Wake,
    answered: Wake,
    log: fn(&str),
    tracks: BTreeMap<Runtime, Track>,
    next_track: u64,
    absent: bool,
    fresh: bool,
    served: Vec<Urgent>,
    listing: Patience,
    alone: Duration,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
}

impl Runtimes {
    pub fn new(default: Runtime, engines: Arc<dyn Engines>, stream: StreamFn, changed: Wake, answered: Wake, log: fn(&str)) -> Runtimes {
        let (tx, rx) = mpsc::channel();
        Runtimes {
            default,
            engines,
            stream,
            changed,
            answered,
            log,
            tracks: BTreeMap::new(),
            next_track: 0,
            absent: false,
            fresh: false,
            served: Vec::new(),
            listing: LISTING,
            alone: ALONE,
            tx,
            rx,
        }
    }

    pub fn follow(&mut self, in_use: &BTreeSet<Runtime>) {
        self.tracks.retain(|rt, _| in_use.contains(rt));
        for rt in in_use {
            self.next_track += 1;
            let track = self.tracks.entry(*rt).or_insert_with(|| Track::new(self.next_track));
            track.view.installed = self.engines.installed(*rt);
        }
        let none = self.no_runtime();
        if none != self.absent {
            (self.log)(&match none {
                false => "a container runtime is installed".to_string(),
                true => format!(
                    "no container runtime ({}): this host drives other machines and runs nothing",
                    crate::runtime::installed::missing_note(self.default)
                ),
            });
            self.absent = none;
        }
        for (rt, track) in &mut self.tracks {
            let name = of(*rt).name();
            if !track.view.installed {
                track.events = None;
                track.answering = false;
                track.urgent.clear();
                if !none && !track.absent {
                    (self.log)(&format!("{name} isn't installed ({})", crate::runtime::installed::missing_note(*rt)));
                    track.absent = true;
                }
                continue;
            }
            if std::mem::take(&mut track.absent) {
                (self.log)(&format!("{name} is installed"));
            }
            if track.events.is_none() {
                let (program, argv) = (self.stream)(*rt);
                let changed = Arc::clone(&self.changed);
                track.events = Some(EventWatcher::start(&program, argv, Box::new(move || changed()), self.log, EVENTS_RETRY));
            }
        }
    }

    pub fn no_runtime(&self) -> bool {
        self.tracks.values().all(|t| !t.view.installed)
    }

    pub fn list(&mut self, urgent: Vec<Urgent>, woken: bool) {
        self.drain();
        for (container, ticket) in urgent {
            if let Some(track) = self.tracks.get_mut(&container.runtime).filter(|t| t.view.installed) {
                track.urgent.push((container, ticket));
            }
        }
        for (rt, track) in self.tracks.iter_mut().filter(|(_, t)| t.asking.is_some()) {
            track.again |= woken;
            if track.slow() {
                track.answering = false;
                if !std::mem::replace(&mut track.down, true) {
                    (self.log)(&format!("cannot list {} containers ({NO_ANSWER}); waiting for it", of(*rt).name()));
                }
            }
        }
        self.ask_listing(|_| true);
    }

    pub fn absorb(&mut self) -> bool {
        let answered = self.drain();
        let asked = self.ask_listing(|t| t.again);
        answered || asked || self.fresh
    }

    fn drain(&mut self) -> bool {
        let mut any = false;
        while let Ok(reply) = self.rx.try_recv() {
            any |= self.apply(reply);
        }
        any
    }

    pub fn sample(&mut self) {
        let due: BTreeSet<Runtime> = self.tracks.iter().filter(|(_, t)| t.answering && t.asking.is_none() && !t.sampling).map(|(rt, _)| *rt).collect();
        for rt in &due {
            if let Some(track) = self.tracks.get_mut(rt) {
                track.sampling = true;
            }
            self.ask(*rt, |engines, rt| Answer::Sampled(engines.stats(rt)));
        }
        self.settle(due, STATS, |t| !t.sampling);
    }

    pub fn answering(&self) -> bool {
        self.tracks.values().any(|t| t.answering)
    }

    pub fn default_holds(&self) -> bool {
        self.tracks.get(&self.default).is_some_and(|t| t.asking.is_some())
    }

    pub fn take_running(&mut self) -> Option<(Running, Vec<Urgent>)> {
        if !std::mem::take(&mut self.fresh) {
            return None;
        }
        let mut running = Running::default();
        for (rt, track) in &self.tracks {
            if track.answering {
                running.answering.insert(*rt);
            }
            let Some(rows) = &track.view.ps else { continue };
            running.listed.insert(*rt);
            running.up.extend(rows.iter().filter(|r| r.is_running()).map(|r| ContainerRef::new(*rt, &r.name)));
        }
        Some((running, std::mem::take(&mut self.served)))
    }

    pub fn take_view(&mut self) -> RuntimeView {
        if self.no_runtime() {
            let others = self.tracks.keys().copied().filter(|rt| *rt != self.default);
            let in_use: Vec<Runtime> = std::iter::once(self.default).chain(others).collect();
            return RuntimeView::unasked(&in_use, |_| false);
        }
        let mut engines = BTreeMap::new();
        for (rt, track) in &mut self.tracks {
            let stats = track.view.stats.take();
            let mut engine = EngineView { stats, ..track.view.clone() };
            if track.asking.is_some() && (engine.ps.is_none() || track.slow()) {
                engine.unavailable(*rt, NO_ANSWER);
            }
            engines.insert(*rt, engine);
        }
        let sampled = engines.values().any(|e: &EngineView| e.stats.is_some());
        let depth = if sampled { Depth::Full } else { Depth::Listing };
        RuntimeView { depth, at: Instant::now(), default: self.default, engines }.naming_absent()
    }

    pub fn quiet(&self) -> bool {
        self.tracks.values().filter(|t| t.view.installed).all(|t| t.events.as_ref().is_some_and(EventWatcher::is_live))
    }

    fn ask_listing(&mut self, wanted: impl Fn(&Track) -> bool) -> bool {
        let mut asked = BTreeSet::new();
        for (rt, track) in self.tracks.iter_mut().filter(|(_, t)| t.view.installed && t.asking.is_none() && wanted(t)) {
            track.again = false;
            track.asking = Some(Asking { since: Instant::now(), urgent: std::mem::take(&mut track.urgent) });
            asked.insert(*rt);
        }
        for rt in &asked {
            self.ask(*rt, |engines, rt| {
                let listing = engines.list(rt);
                let version = listing.is_ok().then(|| engines.version(rt)).flatten();
                Answer::Listed(listing, version)
            });
        }
        let any = !asked.is_empty();
        self.settle(asked, self.listing, |t| t.asking.is_none());
        any
    }

    fn ask(&self, runtime: Runtime, work: fn(&dyn Engines, Runtime) -> Answer) {
        let Some(track) = self.tracks.get(&runtime).map(|t| t.id) else { return };
        let (engines, tx, answered) = (Arc::clone(&self.engines), self.tx.clone(), Arc::clone(&self.answered));
        std::thread::spawn(move || {
            let _ = tx.send(Reply { runtime, track, answer: work(&*engines, runtime) });
            answered();
        });
    }

    fn settle(&mut self, mut asked: BTreeSet<Runtime>, patience: Patience, done: fn(&Track) -> bool) {
        let alone = self.tracks.values().filter(|t| t.view.installed).count() < 2;
        let mut deadline = Instant::now() + if alone { self.alone } else { patience.all };
        while !asked.is_empty() {
            let Ok(reply) = self.rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else { return };
            let runtime = reply.runtime;
            self.apply(reply);
            if self.tracks.get(&runtime).is_some_and(done) && asked.remove(&runtime) {
                deadline = deadline.min(Instant::now() + patience.others);
            }
        }
    }

    fn apply(&mut self, reply: Reply) -> bool {
        let Some(track) = self.tracks.get_mut(&reply.runtime).filter(|t| t.id == reply.track) else { return false };
        let name = of(reply.runtime).name();
        match reply.answer {
            Answer::Sampled(stats) => {
                track.sampling = false;
                if track.answering {
                    track.view.sampled(reply.runtime, stats);
                }
            }
            Answer::Listed(listing, version) => {
                let urgent = track.asking.take().map(|a| a.urgent).unwrap_or_default();
                match &listing {
                    Ok(_) => {
                        if std::mem::take(&mut track.down) {
                            (self.log)(&format!("{name} answers again"));
                        }
                        track.answering = true;
                        self.fresh = true;
                        self.served.extend(urgent);
                    }
                    Err(e) => {
                        if !std::mem::replace(&mut track.down, true) {
                            (self.log)(&format!("cannot list {name} containers ({e:#}); retrying every {}s", POLL.as_secs()));
                        }
                        track.answering = false;
                        track.urgent.splice(0..0, urgent);
                    }
                }
                track.view.listed(reply.runtime, listing, version);
            }
        }
        true
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::runtime::default_runtime;
    use crate::snapshot::ContainerStatus;

    #[derive(Default)]
    pub(crate) struct Fakes {
        pub absent: BTreeSet<Runtime>,
        pub down: Mutex<BTreeSet<Runtime>>,
        pub hung: Mutex<BTreeMap<Runtime, mpsc::Receiver<()>>>,
        pub asked: Mutex<Vec<(&'static str, Runtime)>>,
    }

    impl Fakes {
        fn hang(&self, rt: Runtime) -> mpsc::Sender<()> {
            let (release, until) = mpsc::channel();
            self.hung.lock().unwrap().insert(rt, until);
            release
        }

        fn asked(&self, what: &str, rt: Runtime) -> usize {
            self.asked.lock().unwrap().iter().filter(|a| **a == (what, rt)).count()
        }
    }

    impl Engines for Fakes {
        fn installed(&self, rt: Runtime) -> bool {
            !self.absent.contains(&rt)
        }

        fn list(&self, rt: Runtime) -> anyhow::Result<Vec<ContainerRow>> {
            self.asked.lock().unwrap().push(("list", rt));
            let until = self.hung.lock().unwrap().remove(&rt);
            if let Some(until) = until {
                let _ = until.recv();
            }
            if self.down.lock().unwrap().contains(&rt) {
                anyhow::bail!("refused");
            }
            let row = |name: &str, state: &str| ContainerRow { name: name.into(), state: state.into(), status: of(rt).name().into(), ..Default::default() };
            let own = format!("devsandbox-on-{}", of(rt).name());
            Ok(vec![row("devsandbox-both", "running"), row(&own, "running"), row("devsandbox-off", "exited")])
        }

        fn stats(&self, rt: Runtime) -> anyhow::Result<Vec<StatsRow>> {
            self.asked.lock().unwrap().push(("stats", rt));
            Ok(vec![StatsRow { name: "devsandbox-both".into(), cpu: of(rt).name().into(), mem: "1MiB".into() }])
        }

        fn version(&self, rt: Runtime) -> Option<String> {
            self.asked.lock().unwrap().push(("version", rt));
            Some("1".into())
        }
    }

    pub(crate) fn other_runtime() -> Runtime {
        if default_runtime() == Runtime::Podman { Runtime::Docker } else { Runtime::Podman }
    }

    fn quiet_log(_: &str) {}

    fn no_stream() -> StreamFn {
        Arc::new(|_| ("true".into(), None))
    }

    struct World {
        fakes: Arc<Fakes>,
        runtimes: Runtimes,
        answers: mpsc::Receiver<()>,
    }

    fn world(fakes: Fakes, in_use: &[Runtime], stream: StreamFn) -> World {
        let fakes = Arc::new(fakes);
        let (tx, answers) = mpsc::channel();
        let tx = Mutex::new(tx);
        let answered: Wake = Arc::new(move || {
            let _ = tx.lock().unwrap().send(());
        });
        let mut runtimes =
            Runtimes::new(default_runtime(), Arc::clone(&fakes) as Arc<dyn Engines>, stream, Arc::new(|| {}), answered, quiet_log);
        runtimes.listing = Patience { all: Duration::from_secs(60), others: Duration::ZERO };
        runtimes.follow(&in_use.iter().copied().collect());
        World { fakes, runtimes, answers }
    }

    impl World {
        fn both(fakes: Fakes) -> World {
            let mut w = world(fakes, &[default_runtime(), other_runtime()], no_stream());
            w.runtimes.listing.others = Duration::from_secs(60);
            w
        }

        fn absorb_next(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !self.runtimes.absorb() {
                assert!(Instant::now() < deadline, "no answer came");
                let _ = self.answers.recv_timeout(Duration::from_secs(1));
            }
        }
    }

    fn up(names: &[(&str, Runtime)]) -> BTreeSet<ContainerRef> {
        names.iter().map(|(n, rt)| ContainerRef::new(*rt, *n)).collect()
    }

    #[test]
    fn one_runtime_in_use_is_one_listing_a_pass_and_nothing_else_is_asked() {
        let here = default_runtime();
        let mut w = world(Fakes::default(), &[here], no_stream());
        w.runtimes.list(Vec::new(), false);
        assert_eq!(*w.fakes.asked.lock().unwrap(), [("list", here), ("version", here)]);
        assert!(w.runtimes.take_running().is_some());
        assert!(!w.runtimes.absorb(), "its answer was waited for");
        w.runtimes.list(Vec::new(), true);
        assert_eq!((w.fakes.asked("list", here), w.fakes.asked("stats", here)), (2, 0));
        w.runtimes.sample();
        assert_eq!(w.fakes.asked("stats", here), 1);
        assert!(w.fakes.asked.lock().unwrap().iter().all(|(_, rt)| *rt == here));
        let view = w.runtimes.take_view();
        assert_eq!((view.depth, view.rows().len()), (Depth::Full, 1));
        assert_eq!(w.runtimes.take_view().depth, Depth::Listing, "a sample is shown once");
    }

    #[test]
    fn both_runtimes_containers_are_up_each_on_its_own() {
        let (here, other) = (default_runtime(), other_runtime());
        let mut w = World::both(Fakes::default());
        w.runtimes.list(Vec::new(), false);
        let (running, _) = w.runtimes.take_running().unwrap();
        let own = |rt: Runtime| format!("devsandbox-on-{}", of(rt).name());
        assert_eq!(
            running.up,
            up(&[("devsandbox-both", here), (&own(here), here), ("devsandbox-both", other), (&own(other), other)])
        );
        assert_eq!(running.listed, BTreeSet::from([here, other]));
        assert!(w.runtimes.take_running().is_none(), "nothing new");
        let view = w.runtimes.take_view();
        for rt in [here, other] {
            assert_eq!(view.status(rt, "devsandbox-both"), ContainerStatus::Running(of(rt).name().into()));
        }
        assert_eq!(view.status(here, &own(other)), ContainerStatus::Missing);
    }

    #[test]
    fn a_down_runtime_keeps_its_last_list_and_is_named() {
        let (here, other) = (default_runtime(), other_runtime());
        for down in [here, other] {
            let up = if down == here { other } else { here };
            let mut w = World::both(Fakes::default());
            w.fakes.down.lock().unwrap().insert(down);
            w.runtimes.list(Vec::new(), false);
            let view = w.runtimes.take_view();
            assert_eq!(view.status(down, "devsandbox-both"), ContainerStatus::Unknown, "never listed: not gone");
            assert!(matches!(view.status(up, "devsandbox-both"), ContainerStatus::Running(_)));

            w.fakes.down.lock().unwrap().clear();
            w.runtimes.list(Vec::new(), false);
            assert!(w.runtimes.take_view().rows().iter().all(|r| r.error.is_none()));
            w.fakes.down.lock().unwrap().insert(down);
            w.runtimes.list(Vec::new(), false);
            let view = w.runtimes.take_view();
            assert!(matches!(view.status(down, "devsandbox-both"), ContainerStatus::Running(_)), "its last list");
            let error = |rt| view.engines[&rt].error.clone();
            assert_eq!(error(down), Some(format!("{} unavailable: refused", of(down).name())));
            assert_eq!(error(up), None);
            let (running, _) = w.runtimes.take_running().unwrap();
            assert!(running.up.contains(&ContainerRef::new(down, "devsandbox-both")), "its bridges stay");
            assert_eq!(running.answering, BTreeSet::from([up]));
        }
    }

    #[test]
    fn a_hanging_runtime_holds_nothing_up_and_its_late_answer_counts() {
        let (here, other) = (default_runtime(), other_runtime());
        let mut w = world(Fakes::default(), &[here, other], no_stream());
        let release = w.fakes.hang(here);
        w.runtimes.list(vec![(ContainerRef::new(here, "a"), 1), (ContainerRef::new(other, "b"), 2)], false);
        let (running, served) = w.runtimes.take_running().unwrap();
        assert_eq!(running.listed, BTreeSet::from([other]));
        assert_eq!(served, [(ContainerRef::new(other, "b"), 2)], "the hanging one's waits for its own listing");
        let view = w.runtimes.take_view();
        assert_eq!(view.status(here, "devsandbox-both"), ContainerStatus::Unknown);
        assert_eq!(view.engines[&here].error, Some(format!("{} unavailable: {NO_ANSWER}", of(here).name())));

        assert!(w.runtimes.default_holds());

        let deadline = Instant::now() + Duration::from_secs(60);
        while w.fakes.asked("list", here) == 0 {
            assert!(Instant::now() < deadline, "never asked");
            std::thread::yield_now();
        }
        w.runtimes.list(vec![(ContainerRef::new(here, "c"), 3)], true);
        assert_eq!((w.fakes.asked("list", here), w.fakes.asked("list", other)), (1, 2), "not asked again meanwhile");
        w.runtimes.take_running();

        drop(release);
        w.absorb_next();
        let mut served = w.runtimes.take_running().unwrap().1;
        while served.len() < 2 {
            w.absorb_next();
            served.extend(w.runtimes.take_running().map(|(_, s)| s).unwrap_or_default());
        }
        assert_eq!(served, [(ContainerRef::new(here, "a"), 1), (ContainerRef::new(here, "c"), 3)]);
        assert_eq!((w.fakes.asked("list", here), w.fakes.asked("list", other)), (2, 2), "asked again for `c`, alone");
        assert!(matches!(w.runtimes.take_view().status(here, "devsandbox-both"), ContainerStatus::Running(_)));
        assert!(!w.runtimes.default_holds());
    }

    #[test]
    fn a_late_answer_counts_when_a_new_pass_comes_before_it_is_absorbed() {
        let here = default_runtime();
        let mut w = world(Fakes::default(), &[here], no_stream());
        w.runtimes.alone = Duration::ZERO;
        let release = w.fakes.hang(here);
        w.runtimes.list(vec![(ContainerRef::new(here, "a"), 1)], false);
        assert!(w.runtimes.take_running().is_none());
        drop(release);
        w.answers.recv_timeout(Duration::from_secs(60)).unwrap();
        w.runtimes.alone = Duration::from_secs(60);
        w.runtimes.list(vec![(ContainerRef::new(here, "b"), 2)], true);
        assert_eq!(w.fakes.asked("list", here), 2, "asked again");
        let served = w.runtimes.take_running().unwrap().1;
        assert_eq!(served, [(ContainerRef::new(here, "a"), 1), (ContainerRef::new(here, "b"), 2)]);
    }

    #[test]
    fn a_late_answer_taken_in_while_waiting_for_another_is_still_asked_again() {
        let (here, other) = (default_runtime(), other_runtime());
        let mut w = world(Fakes::default(), &[here, other], no_stream());
        let release_here = w.fakes.hang(here);
        w.runtimes.list(Vec::new(), false);
        w.runtimes.take_running();
        w.answers.recv_timeout(Duration::from_secs(60)).unwrap();

        w.runtimes.listing.others = Duration::from_secs(60);
        let release_other = w.fakes.hang(other);
        let answers = std::mem::replace(&mut w.answers, mpsc::channel().1);
        let fakes = Arc::clone(&w.fakes);
        let here_first = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(60);
            while fakes.asked("list", other) < 2 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            drop(release_here);
            let _ = answers.recv_timeout(Duration::from_secs(60));
            drop(release_other);
        });
        w.runtimes.list(vec![(ContainerRef::new(here, "c"), 3)], true);
        here_first.join().unwrap();
        assert_eq!(w.fakes.asked("list", here), 1);
        assert!(w.runtimes.take_running().unwrap().1.is_empty(), "`c` came after that listing began");
        assert!(w.runtimes.absorb());
        assert_eq!(w.fakes.asked("list", here), 2);
        assert_eq!(w.runtimes.take_running().unwrap().1, [(ContainerRef::new(here, "c"), 3)]);
    }

    #[test]
    fn a_failed_listing_keeps_its_urgent_containers_for_the_next() {
        let here = default_runtime();
        let mut w = world(Fakes::default(), &[here], no_stream());
        w.fakes.down.lock().unwrap().insert(here);
        w.runtimes.list(vec![(ContainerRef::new(here, "a"), 1)], true);
        assert!(w.runtimes.take_running().is_none());
        w.fakes.down.lock().unwrap().clear();
        w.runtimes.list(vec![(ContainerRef::new(here, "b"), 2)], true);
        let served = w.runtimes.take_running().unwrap().1;
        assert_eq!(served, [(ContainerRef::new(here, "a"), 1), (ContainerRef::new(here, "b"), 2)]);
    }

    #[test]
    fn a_runtime_that_is_not_installed_is_named_never_asked() {
        let (here, other) = (default_runtime(), other_runtime());
        let mut w = World::both(Fakes { absent: BTreeSet::from([other]), ..Fakes::default() });
        w.runtimes.list(vec![(ContainerRef::new(other, "a"), 1)], true);
        assert_eq!(w.fakes.asked("list", other), 0);
        let view = w.runtimes.take_view();
        assert_eq!(view.status(other, "devsandbox-both"), ContainerStatus::Unknown);
        assert!(view.engines[&other].error.as_ref().unwrap().starts_with(of(other).name()));
        assert_eq!(view.engines[&here].error, None);
        assert!(!w.runtimes.no_runtime());
        let mut driver = World::both(Fakes { absent: BTreeSet::from([here, other]), ..Fakes::default() });
        driver.runtimes.list(Vec::new(), false);
        let view = driver.runtimes.take_view();
        assert!(view.no_runtime() && view.depth == Depth::Disk && view.rows().iter().all(|r| r.error.is_none()));
        assert!(driver.fakes.asked.lock().unwrap().is_empty());
    }

    #[test]
    fn event_streams_follow_the_runtimes_in_use() {
        let (here, other) = (default_runtime(), other_runtime());
        let started: Arc<Mutex<Vec<Runtime>>> = Arc::default();
        let stream: StreamFn = {
            let started = Arc::clone(&started);
            Arc::new(move |rt| {
                started.lock().unwrap().push(rt);
                let script = if rt == here { "while :; do sleep 1; done" } else { "exit 1" };
                ("sh".into(), Some(vec!["-c".into(), script.into()]))
            })
        };
        let mut w = world(Fakes::default(), &[here], stream);
        w.runtimes.follow(&BTreeSet::from([here]));
        assert_eq!(*started.lock().unwrap(), [here], "once, and none for a runtime nobody uses");
        let until = |what: &str, w: &World, done: &dyn Fn(&World) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !done(w) {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        until("the stream never came up", &w, &|w| w.runtimes.quiet());

        w.runtimes.follow(&BTreeSet::from([here, other]));
        assert_eq!(*started.lock().unwrap(), [here, other]);
        until("the dead stream still counts", &w, &|w| !w.runtimes.quiet());
        let live = |rt: Runtime, w: &World| w.runtimes.tracks[&rt].events.as_ref().unwrap().is_live();
        assert!(live(here, &w), "the other's death doesn't touch it");

        w.runtimes.follow(&BTreeSet::from([here]));
        assert_eq!(w.runtimes.tracks.keys().collect::<Vec<_>>(), [&here], "stopped with its last instance");
        assert!(w.runtimes.quiet());
        assert_eq!(started.lock().unwrap().len(), 2);
    }
}
