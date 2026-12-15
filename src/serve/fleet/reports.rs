//! The published link graph (docs/architecture/daemon/fleet.md, *Link
//! graph*): this host's own report built from its links ([`Tracker`], pure),
//! signed and sent to the control plane (`fleet.report`); every member's
//! exchanges of the reports it holds (`fleet.graph`) on a link coming up,
//! and a flood of each change to its linked peers ([`Flood`]), all on one
//! `serve-fleet-graph` thread ([`Publisher`]). [`Published`] is the graph a
//! daemon holds, in memory only: a restarted daemon rebuilds it from the
//! reports its peers hold.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::serve::api::{ApiError, parse};
use crate::serve::fleet::graph::{self, Graph, LinkReport, Report};
use crate::serve::fleet::identity::Statement;
use crate::serve::fleet::member::{self, ControlPlane};
use crate::serve::fleet::membership::Stored;
use crate::serve::fleet::{grants, membership_api, proof};
use crate::serve::machines::MachineKind;
use crate::serve::machines::service::Handle;
use crate::serve::snapshots::{LinkState, Machine};

pub const DEBOUNCE: Duration = Duration::from_millis(1500);

const IDLE_WAIT: Duration = Duration::from_secs(1);

/// A report as it travels: `{statement, report}` (`fleet.report`'s params,
/// each of `fleet.graph`'s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Signed {
    pub statement: Statement,
    pub report: Report,
}

/// `fleet.graph`'s params and answer, `graph.get`'s answer: reports, by
/// member name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reports {
    #[serde(default)]
    pub reports: Vec<Signed>,
}

/// `fleet.report`'s answer: whether the control plane's graph took it as new.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Took {
    pub changed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tracked {
    dials: bool,
    state: LinkState,
    since_ms: u64,
}

#[derive(Debug)]
pub struct Tracker {
    links: BTreeMap<String, Tracked>,
    due: Option<Instant>,
    debounce: Duration,
}

impl Default for Tracker {
    fn default() -> Tracker {
        Tracker { links: BTreeMap::new(), due: None, debounce: DEBOUNCE }
    }
}

pub fn links_of(machines: &[Machine]) -> Vec<(String, bool, LinkState)> {
    machines.iter().map(|m| (m.name.clone(), m.kind == MachineKind::Ssh, m.state)).collect()
}

impl Tracker {
    pub fn observe(&mut self, links: &[(String, bool, LinkState)], at: Instant, now_ms: u64) -> Vec<String> {
        let before = self.links.len();
        self.links.retain(|name, _| links.iter().any(|(n, ..)| n == name));
        let mut changed = self.links.len() != before;
        let mut up = Vec::new();
        for (peer, dials, state) in links {
            let is_up = *state == LinkState::Connected;
            let fresh = Tracked { dials: *dials, state: *state, since_ms: now_ms };
            match self.links.get_mut(peer) {
                Some(t) if (t.state == LinkState::Connected) == is_up => {
                    if t.dials != *dials {
                        t.dials = *dials;
                        changed = true;
                    }
                    continue;
                }
                Some(t) => *t = fresh,
                None => {
                    self.links.insert(peer.clone(), fresh);
                }
            }
            changed = true;
            if is_up {
                up.push(peer.clone());
            }
        }
        if changed && self.due.is_none() {
            self.due = Some(at + self.debounce);
        }
        up
    }

    pub fn now(&mut self, at: Instant) {
        self.due = Some(at);
    }

    pub fn due(&self) -> Option<Instant> {
        self.due
    }

    pub fn take_due(&mut self, at: Instant) -> bool {
        let due = self.due.is_some_and(|d| d <= at);
        if due {
            self.due = None;
        }
        due
    }

    pub fn report(&self, member: &str, trust: crate::worker_policy::Trust, always_on: bool, agent: Vec<String>, known: impl Fn(&str) -> bool) -> Report {
        let links = self
            .links
            .iter()
            .filter(|(peer, _)| peer.as_str() != member && known(peer))
            .map(|(peer, t)| LinkReport { peer: peer.clone(), dials: t.dials, state: t.state, since_ms: t.since_ms })
            .collect();
        Report { member: member.to_string(), trust, always_on, links, agent }
    }
}

pub fn take_into(graph: &mut Graph, last: &mut u64, stored: &Stored, me: &str, reports: &[Signed]) -> (bool, Vec<String>) {
    let mut changed = graph.prune(stored);
    let mut refused = Vec::new();
    for s in reports {
        match graph.apply(&s.statement, &s.report, stored) {
            Ok(c) => {
                changed |= c;
                if s.report.member == me {
                    *last = (*last).max(s.statement.version);
                }
            }
            Err(e) => refused.push(format!("{e:#}")),
        }
    }
    (changed, refused)
}

#[derive(Default)]
pub struct Published {
    state: Mutex<State>,
    cv: Condvar,
    on_change: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct State {
    graph: Graph,
    last: u64,
    tracker: Tracker,
    dirty: bool,
    exchange: BTreeSet<String>,
    push: Flood,
    stop: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Flood {
    #[default]
    None,
    From(String),
    All,
}

impl Flood {
    pub fn add(&mut self, from: Option<&str>) {
        *self = match (std::mem::take(self), from) {
            (Flood::None, Some(f)) => Flood::From(f.to_string()),
            (Flood::From(p), Some(f)) if p == f => Flood::From(p),
            _ => Flood::All,
        };
    }

    pub fn due(&self) -> bool {
        *self != Flood::None
    }

    pub fn sends_to(&self, peer: &str) -> bool {
        match self {
            Flood::None => false,
            Flood::From(p) => p != peer,
            Flood::All => true,
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl Published {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn poke(&self) {
        self.lock().dirty = true;
        self.cv.notify_all();
        self.changed();
    }

    pub fn republish(&self) {
        self.lock().tracker.now(Instant::now());
        self.cv.notify_all();
    }

    pub fn on_change(&self, f: Box<dyn Fn() + Send + Sync>) {
        let _ = self.on_change.set(f);
    }

    fn changed(&self) {
        if let Some(f) = self.on_change.get() {
            f();
        }
    }

    pub fn graph(&self) -> Graph {
        self.lock().graph.clone()
    }

    pub fn take(&self, stored: &Stored, me: &str, reports: &[Signed], from: &str, log: fn(&str)) -> bool {
        let mut st = self.lock();
        let State { graph, last, .. } = &mut *st;
        let (changed, refused) = take_into(graph, last, stored, me, reports);
        if changed {
            st.push.add(Some(from));
            self.cv.notify_all();
        }
        drop(st);
        if changed {
            self.changed();
        }
        for why in refused {
            log(&format!("link reports from {from}: refused one: {why}"));
        }
        changed
    }

    pub fn reports(&self, stored: Option<&Stored>) -> Reports {
        let mut st = self.lock();
        if let Some(stored) = stored {
            st.graph.prune(stored);
        }
        let reports = st.graph.reports().map(|(s, r)| Signed { statement: s.clone(), report: r.clone() }).collect();
        Reports { reports }
    }
}

fn to_value(x: impl Serialize) -> Result<Value, ApiError> {
    serde_json::to_value(x).map_err(|e| ApiError::internal(e.into()))
}

pub fn report_call(params: Value, from: &str, published: &Published, stored: &Stored, me: &str, log: fn(&str)) -> Result<Value, ApiError> {
    let s: Signed = parse(params)?;
    if s.report.member != from {
        return Err(ApiError::invalid(format!(
            "`fleet.report` from `{from}` carries `{}`'s report: a member reports its own links",
            s.report.member
        )));
    }
    let mut st = published.lock();
    let State { graph, last, .. } = &mut *st;
    graph.prune(stored);
    let changed = graph.apply(&s.statement, &s.report, stored).map_err(|e| ApiError::invalid(format!("{e:#}")))?;
    if s.report.member == me {
        *last = (*last).max(s.statement.version);
    }
    if changed {
        st.push.add(Some(from));
        published.cv.notify_all();
        drop(st);
        published.changed();
        log(&format!("link report from {from} (version {})", s.statement.version));
    }
    to_value(Took { changed })
}

pub fn graph_call(params: Value, from: &str, published: &Published, stored: &Stored, me: &str, log: fn(&str)) -> Result<Value, ApiError> {
    let theirs: Reports = parse(params)?;
    published.take(stored, me, &theirs.reports, from, log);
    to_value(published.reports(Some(stored)))
}

pub struct Io {
    pub member: PathBuf,
    pub hostname: String,
    pub links: Handle,
    pub control_plane: Arc<dyn Fn() -> ControlPlane + Send + Sync>,
    pub always_on: Arc<dyn Fn() -> bool + Send + Sync>,
    pub log: fn(&str),
    pub debounce: Duration,
}

pub struct Publisher {
    published: Arc<Published>,
    thread: Option<JoinHandle<()>>,
}

impl Publisher {
    pub fn spawn(published: Arc<Published>, io: Io) -> Publisher {
        let p = Arc::clone(&published);
        let thread = std::thread::Builder::new().name("serve-fleet-graph".into()).spawn(move || run(&p, &io));
        let thread = match thread {
            Ok(t) => Some(t),
            Err(e) => {
                crate::serve::daemon::log(&format!("cannot start the link-report thread: {e}"));
                None
            }
        };
        Publisher { published, thread }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.published.lock().stop = true;
        self.published.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Own {
    me: String,
    key: crate::serve::fleet::identity::SigningKey,
    stored: Stored,
}

fn own(io: &Io) -> Option<Own> {
    let stored = membership_api::load(&io.member).ok().flatten()?;
    stored.log.membership()?;
    let (me, key) = membership_api::own(&io.member, &io.hostname).ok()?;
    Some(Own { me, key, stored })
}

fn up(io: &Io, name: &str) -> bool {
    io.links.remotes().get(name).is_some_and(|m| m.state == LinkState::Connected)
}

fn run(p: &Published, io: &Io) {
    let mut st = p.lock();
    st.tracker.debounce = io.debounce;
    loop {
        if st.stop {
            return;
        }
        let at = Instant::now();
        let due = st.tracker.due().is_some_and(|d| d <= at);
        if !(st.dirty || st.push.due() || due || !st.exchange.is_empty()) {
            let wait = st.tracker.due().map_or(IDLE_WAIT, |d| d.saturating_duration_since(at).min(IDLE_WAIT));
            st = p.cv.wait_timeout(st, wait).unwrap_or_else(|e| e.into_inner()).0;
            continue;
        }
        let control_plane = (io.control_plane)();
        if std::mem::take(&mut st.dirty) {
            let came_up = st.tracker.observe(&links_of(&io.links.remotes().all()), at, now_ms());
            if let ControlPlane::Other(h) = &control_plane
                && came_up.contains(h)
            {
                st.tracker.now(at);
            }
            st.exchange.extend(came_up);
        }
        let report = st.tracker.take_due(Instant::now());
        let exchange = std::mem::take(&mut st.exchange);
        let push = std::mem::take(&mut st.push);
        drop(st);
        if let Some(own) = own(io) {
            if report {
                publish_own(p, io, &own, &control_plane);
            }
            for peer in &exchange {
                exchange_with(p, io, &own, peer);
            }
            for e in io.links.entries() {
                if push.sends_to(&e.name) && up(io, &e.name) {
                    exchange_with(p, io, &own, &e.name);
                }
            }
        }
        st = p.lock();
    }
}

fn publish_own(p: &Published, io: &Io, own: &Own, control_plane: &ControlPlane) {
    let Some(genesis) = own.stored.log.membership().map(|m| m.genesis) else { return };
    let file = member::load(&io.member).ok().flatten().unwrap_or_default();
    let agent = grants::granted_names(&file.agent, &own.stored).into_iter().collect();
    let mut st = p.lock();
    let report = st.tracker.report(&own.me, file.trust, (io.always_on)(), agent, |peer| proof::resolve(&own.stored, peer).is_some());
    let (statement, report) = graph::sign_report(&own.key, &genesis, &report, st.last, now_ms());
    st.last = statement.version;
    let signed = Signed { statement, report };
    let State { graph, last, .. } = &mut *st;
    let (changed, refused) = take_into(graph, last, &own.stored, &own.me, std::slice::from_ref(&signed));
    if changed {
        st.push.add(None);
    }
    drop(st);
    if changed {
        p.changed();
    }
    for why in refused {
        (io.log)(&format!("this host's own link report: refused: {why}"));
    }
    let ControlPlane::Other(control_plane) = control_plane else { return };
    if !up(io, control_plane) {
        return;
    }
    let params = match serde_json::to_value(&signed) {
        Ok(v) => v,
        Err(e) => return (io.log)(&format!("cannot encode this host's link report: {e}")),
    };
    if let Err(e) = crate::serve::machines::leave::call_on(&io.links, control_plane, "fleet.report", params) {
        (io.log)(&format!("link report to the control plane {control_plane}: {e}"));
    }
}

fn exchange_with(p: &Published, io: &Io, own: &Own, peer: &str) {
    let params = match serde_json::to_value(p.reports(Some(&own.stored))) {
        Ok(v) => v,
        Err(e) => return (io.log)(&format!("cannot encode the link reports: {e}")),
    };
    let answer = crate::serve::machines::leave::call_on(&io.links, peer, "fleet.graph", params)
        .and_then(|v| serde_json::from_value::<Reports>(v).map_err(|e| format!("fleet.graph: unexpected answer: {e}")));
    match answer {
        Ok(theirs) => {
            p.take(&own.stored, &own.me, &theirs.reports, peer, io.log);
        }
        Err(e) => (io.log)(&format!("link reports with {peer}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::fleet::identity::{Signer, SigningKey};
    use crate::serve::fleet::membership_api::test_support;
    use crate::worker_policy::Trust;

    fn machine(name: &str, kind: MachineKind, state: LinkState) -> Machine {
        Machine { name: name.into(), kind, state, ..Machine::default() }
    }

    fn link(peer: &str, dials: bool, state: LinkState) -> (String, bool, LinkState) {
        (peer.into(), dials, state)
    }

    #[test]
    fn links_say_who_dials() {
        let ms = [machine("box", MachineKind::Ssh, LinkState::Connected), machine("pi", MachineKind::Inbound, LinkState::Idle)];
        assert_eq!(links_of(&ms), [link("box", true, LinkState::Connected), link("pi", false, LinkState::Idle)]);
    }

    #[test]
    fn a_change_makes_a_report_due_after_the_debounce() {
        let t0 = Instant::now();
        let mut t = Tracker::default();
        assert!(t.observe(&[], t0, 1).is_empty());
        assert_eq!(t.due(), None, "no links, no change");
        assert!(t.observe(&[link("box", true, LinkState::Connecting)], t0, 1).is_empty());
        assert_eq!(t.due(), Some(t0 + DEBOUNCE));
        let up = t.observe(&[link("box", true, LinkState::Connected)], t0 + Duration::from_millis(500), 2);
        assert_eq!(up, ["box"]);
        assert_eq!(t.due(), Some(t0 + DEBOUNCE));
        assert!(!t.take_due(t0 + Duration::from_millis(1000)), "not yet");
        assert!(t.take_due(t0 + DEBOUNCE));
        assert!(!t.take_due(t0 + DEBOUNCE), "taken");
        assert!(t.observe(&[link("box", true, LinkState::Connected)], t0 + DEBOUNCE, 3).is_empty());
        assert_eq!(t.due(), None);
        t.observe(&[link("box", true, LinkState::Unreachable)], t0 + DEBOUNCE, 4);
        t.now(t0);
        assert!(t.take_due(t0));
    }

    #[test]
    fn a_report_says_up_or_down_since_when() {
        let t0 = Instant::now();
        let mut t = Tracker::default();
        t.observe(&[link("box", true, LinkState::Connecting), link("pi", false, LinkState::Connected), link("x", true, LinkState::Connected)], t0, 10);
        assert!(t.take_due(t0 + DEBOUNCE));
        assert!(t.observe(&[link("box", true, LinkState::Unreachable), link("pi", false, LinkState::Connected), link("x", true, LinkState::Connected)], t0, 20).is_empty());
        assert_eq!(t.due(), None);
        let r = t.report("lap", Trust::Worker, true, vec![], |p| p != "x");
        let want = vec![
            LinkReport { peer: "box".into(), dials: true, state: LinkState::Connecting, since_ms: 10 },
            LinkReport { peer: "pi".into(), dials: false, state: LinkState::Connected, since_ms: 10 },
        ];
        assert_eq!(r, Report { member: "lap".into(), trust: Trust::Worker, always_on: true, links: want, agent: vec![] }, "x isn't in the fleet");
        assert_eq!(t.observe(&[link("box", true, LinkState::Connected)], t0, 30), ["box"]);
        let r = t.report("lap", Trust::Full, false, vec!["pi".into()], |_| true);
        assert_eq!(r.links, [LinkReport { peer: "box".into(), dials: true, state: LinkState::Connected, since_ms: 30 }]);
        assert_eq!((r.trust, r.agent), (Trust::Full, vec!["pi".to_string()]));
    }

    #[test]
    fn a_republish_makes_a_report_due_now_whatever_the_links() {
        let p = Published::default();
        assert_eq!(p.lock().tracker.due(), None, "nothing changed");
        p.republish();
        let at = Instant::now();
        let mut st = p.lock();
        assert!(st.tracker.due().is_some_and(|d| d <= at), "due at once, no debounce");
        assert!(st.tracker.take_due(at));
    }

    fn stored() -> Stored {
        let k = |n: u8| SigningKey::from_seed([n; 32]);
        test_support::fleet("lap", &k(1), "box", &[("box", k(2).public_key()), ("pi", k(3).public_key())])
    }

    fn signed(stored: &Stored, member: &str, n: u8, version: u64) -> Signed {
        let g = stored.log.membership().unwrap().genesis;
        let r = Report { member: member.into(), trust: Trust::Worker, always_on: false, links: vec![], agent: vec![] };
        let (statement, report) = graph::sign_report(&SigningKey::from_seed([n; 32]), &g, &r, version - 1, 0);
        Signed { statement, report }
    }

    #[test]
    fn reports_are_taken_one_by_one_and_an_own_one_moves_last() {
        let s = stored();
        let mut g = Graph::default();
        let mut last = 0;
        let forged = Signed { report: Report { member: "box".into(), ..signed(&s, "pi", 3, 5).report }, ..signed(&s, "pi", 3, 5) };
        let (changed, refused) = take_into(&mut g, &mut last, &s, "pi", &[signed(&s, "box", 2, 4), forged, signed(&s, "pi", 3, 9)]);
        assert!(changed);
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert_eq!(last, 9, "pi's own report, back from a peer");
        assert_eq!(g.reports().count(), 2);
        let (changed, refused) = take_into(&mut g, &mut last, &s, "pi", &[signed(&s, "box", 2, 4)]);
        assert!(!changed && refused.is_empty(), "the one held");
        let (_, refused) = take_into(&mut g, &mut last, &s, "pi", &[signed(&s, "box", 2, 3)]);
        assert!(refused[0].contains("rollback"), "{refused:?}");
    }

    #[test]
    fn a_flood_skips_the_one_peer_its_changes_came_from() {
        let mut f = Flood::default();
        assert!(!f.due() && !f.sends_to("box"));
        f.add(Some("box"));
        f.add(Some("box"));
        assert_eq!(f, Flood::From("box".into()));
        assert!(f.due() && !f.sends_to("box") && f.sends_to("pi"));
        f.add(Some("pi"));
        assert_eq!(f, Flood::All, "changes from two peers: each may lack the other's");
        assert!(f.sends_to("box") && f.sends_to("pi"));
        let mut own = Flood::From("box".into());
        own.add(None);
        assert_eq!(own, Flood::All, "this host's own report goes to every peer");
        f.add(Some("box"));
        assert_eq!(f, Flood::All);
    }

    #[test]
    fn a_members_report_reaches_the_control_plane_and_the_control_planes_reaches_the_member() {
        use crate::serve::fleet::dialer::tests::{Pair, connect, wait_for};
        use serde_json::json;
        let fast = |o: &mut crate::serve::daemon::Options| o.report_debounce = Duration::from_millis(50);
        let pair = Pair::build("reports-pair", Vec::new(), fast, fast, |k, l| {
            test_support::fleet_of("box", &[("lap", l), ("box", k)]);
            for (toml, control_plane) in [(k, "self"), (l, "box")] {
                let mut m = member::load(toml).unwrap().unwrap();
                m.control_plane = control_plane.into();
                member::write_for_test(toml, &m);
            }
        });
        let get = |dir: &std::path::Path| connect(dir).call("graph.get", json!({})).unwrap().result.unwrap();
        let link = |g: &Value, member: &str, peer: &str| {
            let r = g["reports"].as_array()?.iter().find(|r| r["report"]["member"] == member)?;
            r["report"]["links"].as_array()?.iter().find(|l| l["peer"] == peer && l["state"] == "connected").cloned()
        };
        wait_for("lap's report on K", Duration::from_secs(20), || link(&get(&pair.k_dir), "lap", "box").is_some());
        wait_for("box's report on L", Duration::from_secs(20), || link(&get(&pair.l_dir), "box", "lap").is_some());
        let on_l = get(&pair.l_dir);
        crate::serve::dts::assert_matches("FleetGraph", &on_l);
        assert_eq!(link(&on_l, "box", "lap").unwrap()["dials"], json!(false), "lap dialed box");
        let on_k = get(&pair.k_dir);
        assert_eq!(link(&on_k, "lap", "box").unwrap()["dials"], json!(true));
        let always_on = |g: &Value, member: &str| g["reports"].as_array().unwrap().iter().find(|r| r["report"]["member"] == member).unwrap()["report"]["always_on"].clone();
        assert_eq!((always_on(&on_l, "box"), always_on(&on_k, "lap")), (json!(true), json!(false)), "the control plane never idles out");

        let trust = |g: &Value, member: &str| {
            g["reports"].as_array().and_then(|rs| rs.iter().find(|r| r["report"]["member"] == member)).map(|r| r["report"]["trust"].clone())
        };
        assert_eq!(trust(&on_k, "lap"), Some(json!("worker")));
        let set = connect(&pair.l_dir).call("member.set", json!({"trust": "full"})).unwrap();
        assert_eq!(set.result.unwrap()["trust"], "full");
        wait_for("lap's full trust on K", Duration::from_secs(20), || trust(&get(&pair.k_dir), "lap") == Some(json!("full")));

        let agent = |g: &Value, member: &str| {
            g["reports"].as_array().and_then(|rs| rs.iter().find(|r| r["report"]["member"] == member)).map(|r| r["report"]["agent"].clone())
        };
        assert_eq!(agent(&get(&pair.k_dir), "lap"), Some(json!([])));
        let set = connect(&pair.l_dir).call("machines.set", json!({"name": "box", "agent": true})).unwrap();
        assert!(set.error.is_none(), "{set:?}");
        wait_for("lap's grant of box on K", Duration::from_secs(20), || agent(&get(&pair.k_dir), "lap") == Some(json!(["box"])));
        crate::serve::dts::assert_matches("FleetGraph", &get(&pair.k_dir));
        let set = connect(&pair.l_dir).call("machines.set", json!({"name": "box", "agent": false})).unwrap();
        assert!(set.error.is_none(), "{set:?}");
        wait_for("withdrawn on K", Duration::from_secs(20), || agent(&get(&pair.k_dir), "lap") == Some(json!([])));
        pair.finish();
    }

    #[test]
    fn the_wire_shapes() {
        use crate::serve::dts::{assert_matches, prop_type};
        let s = stored();
        let one = signed(&s, "box", 2, 4);
        let wire = serde_json::to_value(&one).unwrap();
        assert_matches("FleetReport", &wire);
        assert_matches("FleetLinkReport", &wire["report"]);
        assert_eq!(serde_json::from_value::<Signed>(wire).unwrap(), one);
        let mut r = one.report.clone();
        r.links.push(LinkReport { peer: "lap".into(), dials: true, state: LinkState::Connected, since_ms: 1 });
        assert_matches("FleetLink", &serde_json::to_value(&r).unwrap()["links"][0]);
        assert_matches("FleetGraph", &serde_json::to_value(Reports { reports: vec![one] }).unwrap());
        assert_matches("FleetReported", &serde_json::to_value(Took { changed: true }).unwrap());
        assert_eq!(serde_json::from_value::<Reports>(serde_json::json!({})).unwrap(), Reports::default(), "a pull carries none");
        for (method, result) in [("fleet.report", "FleetReported"), ("fleet.graph", "FleetGraph"), ("graph.get", "FleetGraph")] {
            let ty = prop_type("ApiMethods", method).unwrap_or_else(|| panic!("ApiMethods lacks `{method}`"));
            assert!(ty.contains(&format!("result: {result} ")), "{method}: {ty}");
        }
    }
}
