//! The daemon's `run` verb placed (docs/architecture/daemon/fleet.md,
//! *Placement*): a `run` that names no `machine` and asks for it (`place`,
//! `run --place`: [`asked`]) goes where [`place::place`] says among this
//! host, every machine whose link is up and every routed machine a path
//! reaches. On a machine, its sandbox's code moves first, into this host's
//! fleet root there, then the request is forwarded as a `machine` one
//! would be, in the moved config root. A run the user typed without `place`
//! runs here: nothing asks the control plane or probes a worker's capacity
//! for it. On a member the control plane decides ([`for_member`]) and the
//! member moves the code and forwards over its own paths
//! ([`by_control_plane`]). Pure but for the `prepare` the daemon passes
//! [`decide`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::code::{Prepared, Unprepared};
use super::placements::Ended;
use crate::serve::machines::forward::Forwarded;
use super::place::{self, Candidate, MachineRef, NoPlace, Placement, Spec};
use crate::config::{Config, GpuNeed, ResolvedSandbox};
use crate::runtime::Runtime;
use crate::serve::api::RootCandidate;
use crate::serve::capacity::Capacity;
use crate::serve::snapshots::{Machine, Routed};
use crate::serve::verbs;

pub fn workers(machines: &[Machine]) -> impl Iterator<Item = &Machine> {
    machines.iter()
}

pub fn fleet_root(rows: &[RootCandidate]) -> Option<PathBuf> {
    rows.iter().find(|r| r.fleet).map(|r| r.root.clone())
}

pub const CAPACITY_WAIT: Duration = Duration::from_secs(2);

pub const PLACE_WAIT: Duration = Duration::from_secs(6);

pub fn asked(params: &Value) -> bool {
    params.get("place").and_then(Value::as_bool) == Some(true)
}

pub fn tied(ties: &[String]) -> Option<Placed> {
    (!ties.is_empty()).then(|| Placed::LocalWithNote(format!("note: not placed: {}; running here", ties.join(", "))))
}

pub fn reachable_workers(machines: &[Machine], routed: &[Routed]) -> Vec<String> {
    let direct = workers(machines).filter(|m| place::reachable(m.state)).map(|m| m.name.clone());
    direct.chain(routed.iter().filter(|r| place::reachable(r.state)).map(|r| r.name.clone())).collect()
}

pub fn worth_placing(machines: &[Machine], routed: &[Routed]) -> bool {
    !reachable_workers(machines, routed).is_empty()
}

pub fn with_fresh(c: Candidate, fresh: Option<&Capacity>) -> Candidate {
    match fresh {
        Some(f) => Candidate { capacity: Some(f.clone()), ..c },
        None => c,
    }
}

pub fn gpu_need(config: &Config, sandbox: &ResolvedSandbox) -> Option<GpuNeed> {
    let own = sandbox.properties.host_requirements.as_ref().and_then(|h| h.gpu_need());
    let services = sandbox.properties.services.iter().flatten().filter_map(|name| {
        config.resolve_service(name).ok()?.spec.host_requirements.as_ref()?.gpu_need()
    });
    let needs: Vec<GpuNeed> = own.into_iter().chain(services).collect();
    if needs.contains(&GpuNeed::Required) {
        Some(GpuNeed::Required)
    } else {
        needs.first().copied()
    }
}

pub fn spec(sandbox: &str, gpu: Option<GpuNeed>, root: Option<&Value>) -> Spec {
    let row = root
        .and_then(|r| r.get("sandboxes")?.as_array()?.iter().find(|s| s.get("name").and_then(Value::as_str) == Some(sandbox)));
    let hash = |k: &str| row.and_then(|s| s.get(k)?.as_str()).filter(|h| !h.is_empty()).map(str::to_owned);
    Spec {
        sandbox: sandbox.to_string(),
        config_hash: hash("config_hash"),
        build_hash: hash("build_hash"),
        repo: None,
        requester: MachineRef::Local,
        pinned: None,
        gpu,
        runtime: None,
    }
}

pub fn candidates(
    spec: &Spec,
    capacity: Option<Capacity>,
    local_roots: &[Arc<Value>],
    machines: &[Machine],
    routed: &[Routed],
    fresh: &BTreeMap<String, Capacity>,
) -> Vec<Candidate> {
    let mut out = vec![Candidate::local(spec, capacity, local_roots.iter().map(|v| v.as_ref()))];
    out.extend(workers(machines).map(|m| with_fresh(Candidate::from_machine(spec, m), fresh.get(&m.name))));
    out.extend(routed.iter().map(|r| with_fresh(Candidate::from_routed(r), fresh.get(&r.name))));
    out
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Ask<'a> {
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Placed<T = ()> {
    Local,
    LocalWithNote(String),
    Here(Vec<String>),
    Worker { name: String, root: PathBuf, base: Option<String>, lines: Vec<String>, folder: Option<MovedFolder>, hosts: Vec<PathBuf>, with: T },
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovedFolder {
    pub local: PathBuf,
    pub remote: PathBuf,
    pub branch: String,
    pub repo: String,
}

impl MovedFolder {
    pub fn of(prepared: &Prepared) -> Option<MovedFolder> {
        let ((local, remote, branch), sent) = prepared.folders.first().zip(prepared.sent.first())?;
        (sent.host == *local).then(|| MovedFolder { local: local.clone(), remote: remote.clone(), branch: branch.clone(), repo: sent.id.clone() })
    }
}

pub fn decide<T>(
    ask: &Ask,
    spec: &Spec,
    candidates: &[Candidate],
    prepare: impl FnOnce(&str) -> Result<(Prepared, T), Unprepared>,
) -> Placed<T> {
    let placement = match place::place(spec, candidates) {
        Ok(placement) => placement,
        Err(why) => return Placed::LocalWithNote(format!("note: not placed: {why}; running here")),
    };
    let MachineRef::Machine(name) = &placement.machine else { return Placed::Local };
    moved(ask, name, lines(&placement), prepare)
}

pub fn moved<T>(ask: &Ask, name: &str, lines: Vec<String>, prepare: impl FnOnce(&str) -> Result<(Prepared, T), Unprepared>) -> Placed<T> {
    match prepare(name) {
        Err(Unprepared::NotMovable(why)) => Placed::LocalWithNote(format!("note: not placed on {name}: {why}; running here")),
        Err(Unprepared::Failed(e)) => Placed::Failed(format!("cannot place on {name}: {e:#}")),
        Ok((prepared, with)) => Placed::Worker {
            with,
            name: name.to_string(),
            root: prepared.remote_root.clone(),
            base: start_point(ask, &prepared),
            folder: MovedFolder::of(&prepared),
            hosts: prepared.folders.iter().map(|(host, _, _)| host.clone()).collect(),
            lines: lines.into_iter().chain(prepared.notes).collect(),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceSpec {
    pub sandbox: String,
    pub config_hash: Option<String>,
    pub build_hash: Option<String>,
    pub gpu: Option<GpuNeed>,
    pub runtime: Option<Runtime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceParams {
    pub spec: PlaceSpec,
    pub capacity: Capacity,
    pub reachable: Vec<String>,
}

impl PlaceParams {
    pub fn of(spec: &Spec, capacity: Capacity, reachable: Vec<String>) -> PlaceParams {
        let spec = PlaceSpec {
            sandbox: spec.sandbox.clone(),
            config_hash: spec.config_hash.clone(),
            build_hash: spec.build_hash.clone(),
            gpu: spec.gpu,
            runtime: spec.runtime,
        };
        PlaceParams { spec, capacity, reachable }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaceOn {
    Requester,
    ControlPlane,
    Machine,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaceAnswer {
    pub on: PlaceOn,
    pub machine: String,
    pub lines: Vec<String>,
}

pub fn member_workers(ask: &PlaceParams, from: &str, machines: &[Machine], routed: &[Routed]) -> Vec<String> {
    reachable_workers(machines, routed).into_iter().filter(|m| m != from && ask.reachable.contains(m)).collect()
}

#[allow(clippy::too_many_arguments, reason = "placement reads the ask, the caller and every capacity source at once")]
pub fn for_member(
    ask: &PlaceParams,
    from: &str,
    control_plane: &str,
    capacity: Capacity,
    control_plane_roots: &[Arc<Value>],
    machines: &[Machine],
    routed: &[Routed],
    fresh: &BTreeMap<String, Capacity>,
) -> Result<PlaceAnswer, NoPlace> {
    let requester = MachineRef::Machine(from.to_string());
    let spec = Spec {
        sandbox: ask.spec.sandbox.clone(),
        config_hash: ask.spec.config_hash.clone(),
        build_hash: ask.spec.build_hash.clone(),
        repo: None,
        requester: requester.clone(),
        pinned: None,
        gpu: ask.spec.gpu,
        runtime: ask.spec.runtime,
    };
    let asker = match machines.iter().find(|m| m.name == from) {
        Some(m) => Candidate { reachable: true, capacity: Some(ask.capacity.clone()), ..Candidate::from_machine(&spec, m) },
        None => Candidate { machine: requester.clone(), reachable: true, capacity: Some(ask.capacity.clone()), has_image: false, has_repo: false },
    };
    let this = Candidate { machine: MachineRef::Machine(control_plane.to_string()), ..Candidate::local(&spec, Some(capacity), control_plane_roots.iter().map(|v| v.as_ref())) };
    let others = member_workers(ask, from, machines, routed);
    let mut candidates = vec![asker, this];
    candidates.extend(
        workers(machines)
            .filter(|m| others.contains(&m.name))
            .map(|m| with_fresh(Candidate::from_machine(&spec, m), fresh.get(&m.name))),
    );
    candidates.extend(
        routed.iter().filter(|r| others.contains(&r.name)).map(|r| with_fresh(Candidate::from_routed(r), fresh.get(&r.name))),
    );
    let placement = place::place(&spec, &candidates)?;
    let MachineRef::Machine(name) = &placement.machine else { unreachable!("every candidate is named") };
    let on = if placement.machine == requester {
        PlaceOn::Requester
    } else if name == control_plane {
        PlaceOn::ControlPlane
    } else {
        PlaceOn::Machine
    };
    Ok(PlaceAnswer { on, machine: name.clone(), lines: lines(&placement) })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unplaced {
    Unreachable(String),
    Refused(String),
}

pub fn by_control_plane<T>(
    ask: &Ask,
    control_plane: &str,
    answer: Result<PlaceAnswer, Unplaced>,
    reachable: &[String],
    prepare: impl FnOnce(&str) -> Result<(Prepared, T), Unprepared>,
) -> Placed<T> {
    let a = match answer {
        Ok(a) => a,
        Err(Unplaced::Unreachable(why)) => return Placed::LocalWithNote(format!("note: the control plane `{control_plane}` is unreachable ({why}): running here")),
        Err(Unplaced::Refused(why)) => return Placed::LocalWithNote(format!("note: the control plane `{control_plane}` didn't place it ({why}): running here")),
    };
    let name = match a.on {
        PlaceOn::Requester => return Placed::Here(a.lines),
        PlaceOn::ControlPlane => control_plane.to_string(),
        PlaceOn::Machine => a.machine,
    };
    if !reachable.contains(&name) {
        return Placed::LocalWithNote(format!("note: the control plane `{control_plane}` placed it on {name}, which this host has no path to: running here"));
    }
    moved(ask, &name, a.lines, prepare)
}

pub fn start_point(ask: &Ask, prepared: &Prepared) -> Option<String> {
    if let Some(base) = ask.base {
        return Some(base.to_string());
    }
    let (_, _, sent) = prepared.folders.first()?;
    match ask.branch {
        Some(b) if b != sent => Some(sent.clone()),
        _ => None,
    }
}

pub fn lines(p: &Placement) -> Vec<String> {
    let reasons: Vec<&str> = p.reasons.iter().map(String::as_str).filter(|r| !r.starts_with("over cap")).collect();
    let mut out = vec![if reasons.is_empty() {
        format!("placed on {}", p.machine)
    } else {
        format!("placed on {} ({})", p.machine, reasons.join(", "))
    }];
    out.extend(p.warnings.iter().map(|w| format!("warning: {w}")));
    out
}

pub struct Forward<'a> {
    pub worker: &'a str,
    pub root: &'a Path,
    pub base: Option<&'a str>,
    pub placement: &'a str,
    pub profile: Option<&'a str>,
}

pub fn forwarded(mut params: Value, f: &Forward) -> Value {
    if let Some(p) = params.as_object_mut() {
        p.insert("machine".into(), json!(f.worker));
        p.insert("root".into(), json!(f.root));
        p.remove("place");
        if let Some(base) = f.base {
            p.insert("base".into(), json!(base));
        }
        p.insert("placement".into(), json!(f.placement));
        match f.profile {
            Some(profile) => p.insert("profile".into(), json!(profile)),
            None => p.remove("profile"),
        };
    }
    params
}

pub fn ended(forwarded: &Forwarded) -> Ended<'_> {
    match forwarded {
        Forwarded::Unsettled(_) => Ended::Unsettled,
        Forwarded::NotSent(_) => Ended::NoInstance,
        Forwarded::Answered(r) => {
            let at = match &r.error {
                None => r.result.as_ref(),
                Some(e) => e.data.as_ref(),
            };
            match at.and_then(|v| v.get("instance")).and_then(Value::as_str) {
                Some(name) => Ended::Named(name),
                None => Ended::NoInstance,
            }
        }
    }
}

pub fn tag_answer(mut r: crate::serve::proto::Response, worker: &str) -> crate::serve::proto::Response {
    if let Some(Value::Object(result)) = &mut r.result {
        result.insert("machine".into(), json!(worker));
    }
    r
}

pub struct Tagged<'a> {
    pub inner: &'a dyn verbs::Peer,
    pub machine: &'a str,
}

impl verbs::Peer for Tagged<'_> {
    fn notify(&self, method: &str, mut params: Value) -> std::io::Result<()> {
        if method == "progress"
            && let Some(p) = params.as_object_mut()
        {
            p.insert("machine".into(), json!(self.machine));
        }
        self.inner.notify(method, params)
    }

    fn hung_up(&self, tick: std::time::Duration) -> bool {
        self.inner.hung_up(tick)
    }

    fn draining(&self) -> bool {
        self.inner.draining()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    use super::*;
    use crate::serve::capacity::Caps;
    use crate::serve::machines::MachineKind;
    use crate::serve::snapshots::LinkState;

    const G: u64 = 1 << 30;

    #[test]
    fn the_members_wait_covers_the_control_planes_two_rounds_of_capacity_asks() {
        assert!(PLACE_WAIT >= 2 * CAPACITY_WAIT);
    }

    #[test]
    fn a_tied_sandbox_runs_here_with_its_ties_named() {
        assert_eq!(tied(&[]), None);
        assert_eq!(
            tied(&["`initializeCommand`".into(), "privileged".into()]),
            Some(Placed::LocalWithNote("note: not placed: `initializeCommand`, privileged; running here".into()))
        );
    }

    fn cap(avail: u64, running: usize, caps: Option<Caps>) -> Capacity {
        Capacity {
            runtimes: Capacity::default().runtimes,
            cpus: Some(8),
            mem_total: Some(32 * G),
            mem_available: Some(avail * G),
            disk_free: Some(250 * G),
            disk_total: Some(500 * G),
            running,
            caps,
            gpu: None,
        }
    }

    fn worker(name: &str, kind: MachineKind, state: LinkState, capacity: Option<Capacity>) -> Machine {
        let root = PathBuf::from("/fleet/control_plane");
        let mut rows = BTreeMap::new();
        if let Some(c) = capacity {
            rows.insert(root.clone(), Arc::new(json!({ "dir": root, "capacity": c })));
        }
        Machine { name: name.into(), kind, state, roots: vec![root], rows, ..Machine::default() }
    }

    fn ready(branch: &str) -> Result<(Prepared, ()), Unprepared> {
        Ok((prepared(branch), ()))
    }

    fn never(_: &str) -> Result<(Prepared, ()), Unprepared> {
        unreachable!()
    }

    fn prepared(branch: &str) -> Prepared {
        Prepared {
            remote_root: "/fleet/control_plane/roots/0123456789abcdef/cfg".into(),
            folders: vec![("/w/web".into(), "/fleet/control_plane/roots/0123456789abcdef/web".into(), branch.into())],
            sent: Vec::new(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn worth_placing_wants_a_connected_machine() {
        use LinkState::*;
        let roomy = || Some(cap(28, 0, None));
        assert!(!worth_placing(&[], &[]), "no machines");
        for kind in [MachineKind::Ssh, MachineKind::Inbound] {
            assert!(worth_placing(&[worker("m", kind, Connected, roomy())], &[]), "{kind:?}: every kind is a candidate");
            for down in [Idle, Connecting, Unreachable] {
                assert!(!worth_placing(&[worker("m", kind, down, roomy())], &[]), "{kind:?} {down:?}: its link is down");
            }
        }
        assert!(worth_placing(&[worker("lap", MachineKind::Inbound, Connected, None)], &[]));
        let all = [
            worker("a", MachineKind::Inbound, Connected, None),
            worker("b", MachineKind::Inbound, Unreachable, None),
            worker("c", MachineKind::Inbound, Connected, None),
            worker("d", MachineKind::Ssh, Connected, None),
            worker("e", MachineKind::Ssh, Idle, None),
        ];
        assert_eq!(reachable_workers(&all, &[]), ["a", "c", "d"]);
    }

    #[test]
    fn the_fleet_root_is_the_flagged_row() {
        let row = |root: &str, fleet| RootCandidate { root: root.into(), sandboxes: vec![], error: None, fleet, copy: None, home: false };
        assert_eq!(fleet_root(&[row("/own", false), row("/d/fleet/control_plane", true)]), Some(PathBuf::from("/d/fleet/control_plane")));
        assert_eq!(fleet_root(&[row("/own", false)]), None);
        let rows: Vec<RootCandidate> = serde_json::from_value(json!([
            {"root": "/own", "sandboxes": [], "error": null},
            {"root": "/d/fleet/control_plane", "sandboxes": [], "error": null, "fleet": true},
        ]))
        .unwrap();
        assert_eq!(fleet_root(&rows), Some(PathBuf::from("/d/fleet/control_plane")));
        crate::serve::dts::assert_matches("RootCandidate", &serde_json::to_value(&rows[1]).unwrap());
        crate::serve::dts::assert_matches("RootCandidate", &serde_json::to_value(&rows[0]).unwrap());
    }

    #[test]
    fn a_fresh_report_replaces_the_saved_one() {
        let s = spec("web", None, None);
        let saved = cap(4, 6, None);
        let m = worker("lap", MachineKind::Inbound, LinkState::Connected, Some(saved.clone()));
        let fresh = cap(28, 0, None);
        let c = with_fresh(Candidate::from_machine(&s, &m), Some(&fresh));
        assert_eq!(c.capacity.as_ref(), Some(&fresh));
        let c = with_fresh(Candidate::from_machine(&s, &m), None);
        assert_eq!(c.capacity.as_ref(), Some(&saved));
        let neutral = worker("lap", MachineKind::Inbound, LinkState::Connected, None);
        let stale = candidates(&s, None, &[], std::slice::from_ref(&neutral), &[], &BTreeMap::new());
        assert_eq!(decide(&Ask::default(), &s, &stale, never), Placed::Local, "neutral both: this host's bias");
        let fresh_map = BTreeMap::from([("lap".to_string(), fresh)]);
        let c = candidates(&s, None, &[], &[neutral], &[], &fresh_map);
        assert!(matches!(decide(&Ask::default(), &s, &c, |_| ready("main")), Placed::Worker { .. }));
    }

    #[test]
    fn a_required_gpu_nothing_takes_runs_here_with_why() {
        let s = spec("web", Some(GpuNeed::Required), None);
        let m = worker("lap", MachineKind::Inbound, LinkState::Connected, Some(cap(28, 0, None)));
        let c = candidates(&s, None, &[], &[m], &[], &BTreeMap::new());
        let Placed::LocalWithNote(note) = decide(&Ask::default(), &s, &c, never) else { panic!() };
        assert!(note.starts_with("note: not placed: ") && note.contains("no GPU") && note.ends_with("; running here"), "{note}");
    }

    #[test]
    fn the_spec_takes_the_roots_hashes() {
        let root = json!({"dir": "/r", "sandboxes": [{"name": "api", "config_hash": "c9"}, {"name": "web", "config_hash": "c1", "build_hash": ""}]});
        let s = spec("web", None, Some(&root));
        assert_eq!((s.config_hash.as_deref(), s.build_hash, s.requester, s.pinned), (Some("c1"), None, MachineRef::Local, None));
        assert_eq!(spec("web", None, None).config_hash, None);
        assert_eq!(spec("nope", None, Some(&root)).config_hash, None);
    }

    #[test]
    fn candidates_are_this_host_and_every_machine() {
        let machines = [
            worker("srv", MachineKind::Ssh, LinkState::Connected, None),
            worker("lap", MachineKind::Inbound, LinkState::Connected, None),
            worker("nb", MachineKind::Inbound, LinkState::Connected, None),
            worker("off", MachineKind::Ssh, LinkState::Unreachable, None),
        ];
        let c = candidates(&spec("web", None, None), Some(cap(16, 2, None)), &[], &machines, &[], &BTreeMap::new());
        let names: Vec<_> = c.iter().map(|c| (c.machine.to_string(), c.reachable)).collect();
        let want = [("this host", true), ("srv", true), ("lap", true), ("nb", true), ("off", false)];
        assert_eq!(names, want.map(|(n, r)| (n.to_string(), r)));

        let mut control_plane = worker("k", MachineKind::Ssh, LinkState::Connected, None);
        control_plane.fleet = Some(Arc::new(json!({"machines": [{"name": "x", "state": "connected"}], "instances": []})));
        let seen = candidates(&spec("web", None, None), None, &[], std::slice::from_ref(&control_plane), &[], &BTreeMap::new());
        assert_eq!(seen.iter().map(|c| c.machine.to_string()).collect::<Vec<_>>(), ["this host", "k"]);
        assert_eq!(reachable_workers(std::slice::from_ref(&control_plane), &[]), ["k"]);
        assert_eq!(c[0].capacity.as_ref().map(|c| c.running), Some(2));

        let over = Some(Caps { instances: Some(1), ..Caps::default() });
        for kind in [MachineKind::Inbound, MachineKind::Ssh] {
            let roomy = [worker("m", kind, LinkState::Connected, Some(cap(28, 0, None)))];
            let c = candidates(&spec("web", None, None), Some(cap(4, 3, over.clone())), &[], &roomy, &[], &BTreeMap::new());
            let placed = decide(&Ask::default(), &spec("web", None, None), &c, |_| ready("main"));
            assert!(matches!(&placed, Placed::Worker { name, .. } if name == "m"), "{kind:?}: {placed:?}");
        }
    }

    fn routed(name: &str, state: LinkState, capacity: Option<Capacity>) -> Routed {
        Routed { name: name.into(), via: Some("k".into()), state, capacity, ..Routed::default() }
    }

    #[test]
    fn routed_machines_are_candidates() {
        let machines = [worker("k", MachineKind::Ssh, LinkState::Connected, None)];
        let r = [routed("b", LinkState::Connected, None), routed("far", LinkState::Unreachable, Some(cap(30, 0, None)))];
        assert_eq!(reachable_workers(&machines, &r), ["k", "b"]);
        assert!(worth_placing(&[], &r[..1]), "a routed one alone is worth placing");
        assert!(!worth_placing(&[], &r[1..]), "no path up: not");
        let s = spec("web", None, None);
        let c = candidates(&s, Some(cap(16, 2, None)), &[], &machines, &r, &BTreeMap::new());
        let names: Vec<_> = c.iter().map(|c| (c.machine.to_string(), c.reachable, c.has_image)).collect();
        assert_eq!(names, [("this host", true, false), ("k", true, false), ("b", true, false), ("far", false, false)].map(|(n, r, i)| (n.to_string(), r, i)));
        assert_eq!(c[3].capacity.as_ref().map(|c| c.running), Some(0), "the control-plane view's report");

        let over = Some(Caps { instances: Some(1), ..Caps::default() });
        let fresh = BTreeMap::from([("b".to_string(), cap(28, 0, None))]);
        let c = candidates(&s, Some(cap(4, 3, over.clone())), &[], &[], &r, &fresh);
        let placed = decide(&Ask::default(), &s, &c, |w| {
            assert_eq!(w, "b");
            ready("main")
        });
        assert!(matches!(&placed, Placed::Worker { name, .. } if name == "b"), "{placed:?}");
        let c = candidates(&s, Some(cap(4, 3, over)), &[], &[], &r[1..], &BTreeMap::new());
        assert_eq!(decide(&Ask::default(), &s, &c, never), Placed::Local);
    }

    #[test]
    fn the_control_plane_places_on_a_routed_machine_both_reach() {
        let over = Some(Caps { instances: Some(1), ..Caps::default() });
        let machines = [worker("lap", MachineKind::Inbound, LinkState::Connected, None)];
        let r = [routed("b", LinkState::Connected, None), routed("c", LinkState::Connected, None)];
        let a = PlaceParams::of(&spec("web", None, None), cap(4, 3, over.clone()), names(&["box", "b"]));
        assert_eq!(member_workers(&a, "lap", &machines, &r), ["b"], "c: lap doesn't reach it");
        let fresh = BTreeMap::from([("b".to_string(), cap(30, 0, None)), ("c".to_string(), cap(31, 0, None))]);
        let got = for_member(&a, "lap", "box", cap(4, 3, over), &[], &machines, &r, &fresh).unwrap();
        assert_eq!((got.on, got.machine.as_str()), (PlaceOn::Machine, "b"));
        let Placed::Worker { name, .. } = by_control_plane(&Ask::default(), "box", Ok(got), &a.reachable, |_| ready("main")) else { panic!() };
        assert_eq!(name, "b");
    }

    #[test]
    fn the_decision() {
        let over = Some(Caps { instances: Some(1), ..Caps::default() });
        let busy_here = || candidates(&spec("web", None, None), Some(cap(4, 3, over.clone())), &[], &[worker("lap", MachineKind::Inbound, LinkState::Connected, Some(cap(28, 0, None)))], &[], &BTreeMap::new());
        let idle_here = || candidates(&spec("web", None, None), Some(cap(28, 0, None)), &[], &[worker("lap", MachineKind::Inbound, LinkState::Connected, Some(cap(4, 6, None)))], &[], &BTreeMap::new());
        let asked = RefCell::new(Vec::new());
        let ok = |branch: &'static str| {
            let asked = &asked;
            move |w: &str| {
                asked.borrow_mut().push(w.to_string());
                ready(branch)
            }
        };
        let s = spec("web", None, None);
        let ask = Ask::default();

        assert_eq!(decide(&ask, &s, &idle_here(), ok("main")), Placed::Local);
        assert!(asked.borrow().is_empty());

        let Placed::Worker { name, root, base, lines, folder, hosts, with: () } = decide(&ask, &s, &busy_here(), ok("main")) else { panic!() };
        assert_eq!((name.as_str(), root, base), ("lap", PathBuf::from("/fleet/control_plane/roots/0123456789abcdef/cfg"), None));
        assert_eq!(folder, None, "no repo sent");
        assert_eq!(hosts, [PathBuf::from("/w/web")], "every folder's checkout here");
        let sent = |_: &str| {
            let p = prepared("main");
            let sent = crate::serve::fleet::code::Sent { id: "fedcba9876543210".into(), host: "/w/web".into(), refs: Default::default() };
            Ok((Prepared { sent: vec![sent], ..p }, ()))
        };
        let Placed::Worker { folder, .. } = decide(&ask, &s, &busy_here(), sent) else { panic!() };
        assert_eq!(
            folder,
            Some(MovedFolder {
                local: "/w/web".into(),
                remote: "/fleet/control_plane/roots/0123456789abcdef/web".into(),
                branch: "main".into(),
                repo: "fedcba9876543210".into(),
            })
        );
        assert_eq!(lines, ["placed on lap (mem 87% free, disk 50% free, cpu 100% free)"]);
        assert_eq!(*asked.borrow(), ["lap"]);
        let noted = |_: &str| Ok((Prepared { notes: vec!["note: the control plane has no copy".into()], ..prepared("main") }, ()));
        let Placed::Worker { lines, .. } = decide(&ask, &s, &busy_here(), noted) else { panic!() };
        assert_eq!(lines, ["placed on lap (mem 87% free, disk 50% free, cpu 100% free)", "note: the control plane has no copy"]);

        let not_movable = |_: &str| Err::<(Prepared, ()), _>(Unprepared::NotMovable("/w/web has a detached HEAD".into()));
        assert_eq!(
            decide(&ask, &s, &busy_here(), not_movable),
            Placed::LocalWithNote("note: not placed on lap: /w/web has a detached HEAD; running here".into())
        );
        let failed = |_: &str| Err::<(Prepared, ()), _>(Unprepared::Failed(anyhow::anyhow!("transfer refused: full")));
        assert_eq!(decide(&ask, &s, &busy_here(), failed), Placed::Failed("cannot place on lap: transfer refused: full".into()));

        let over_mem = Some(Caps { mem: Some(G), ..Caps::default() });
        let all_over = candidates(&s, Some(cap(4, 3, over.clone())), &[], &[worker("lap", MachineKind::Inbound, LinkState::Connected, Some(cap(28, 0, over_mem)))], &[], &BTreeMap::new());
        let Placed::Worker { lines, .. } = decide(&ask, &s, &all_over, ok("main")) else { panic!() };
        assert_eq!(lines, ["placed on lap (mem 0% free, disk 50% free, cpu 100% free)", "warning: lap: over cap: mem 4G/1G"]);
    }

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_control_plane_places_a_members_run() {
        let over = Some(Caps { instances: Some(1), ..Caps::default() });
        let ask = |capacity: Capacity, reachable: &[&str]| PlaceParams::of(&spec("web", None, None), capacity, names(reachable));
        let machines = [
            worker("lap", MachineKind::Inbound, LinkState::Connected, Some(cap(28, 0, None))),
            worker("srv", MachineKind::Ssh, LinkState::Connected, None),
            worker("nb", MachineKind::Inbound, LinkState::Connected, None),
            worker("off", MachineKind::Ssh, LinkState::Unreachable, None),
        ];
        let a = ask(cap(4, 3, over.clone()), &["box", "srv", "off", "lap"]);
        assert_eq!(member_workers(&a, "lap", &machines, &[]), ["srv"]);

        let none = BTreeMap::new();
        let busy_srv = BTreeMap::from([("srv".to_string(), cap(2, 6, over.clone()))]);
        let got = for_member(&a, "lap", "box", cap(28, 0, None), &[], &machines, &[], &busy_srv).unwrap();
        assert_eq!((got.on, got.machine.as_str()), (PlaceOn::ControlPlane, "box"));
        assert_eq!(got.lines, ["placed on box (mem 87% free, disk 50% free, cpu 100% free)"]);

        let a = ask(cap(28, 0, None), &["box"]);
        let got = for_member(&a, "lap", "box", cap(28, 0, None), &[], &machines, &[], &none).unwrap();
        assert_eq!((got.on, got.machine.as_str()), (PlaceOn::Requester, "lap"));
        assert!(got.lines[0].starts_with("placed on lap (") && got.lines[0].contains("requester's host"), "{:?}", got.lines);

        let a = ask(cap(4, 3, over.clone()), &["box", "srv"]);
        let roomy_srv = BTreeMap::from([("srv".to_string(), cap(30, 0, None))]);
        let got = for_member(&a, "lap", "box", cap(4, 3, over.clone()), &[], &machines, &[], &roomy_srv).unwrap();
        assert_eq!((got.on, got.machine.as_str()), (PlaceOn::Machine, "srv"));
        let a = ask(cap(4, 3, over.clone()), &["box"]);
        let got = for_member(&a, "lap", "box", cap(16, 1, None), &[], &machines, &[], &roomy_srv).unwrap();
        assert_eq!(got.on, PlaceOn::ControlPlane);

        let a = ask(cap(4, 3, over.clone()), &["box"]);
        let got = for_member(&a, "lap", "box", cap(28, 2, over.clone()), &[], &[], &[], &none).unwrap();
        assert_eq!(got.machine, "box");
        assert_eq!(got.lines[1], "warning: box: over cap: instances 2/1");

        let params = serde_json::to_value(&a).unwrap();
        assert_eq!(serde_json::from_value::<PlaceParams>(params.clone()).unwrap(), a);
        crate::serve::dts::assert_matches("FleetPlaceParams", &params);
        let answer = serde_json::to_value(&got).unwrap();
        assert_eq!(answer["on"], "control_plane");
        crate::serve::dts::assert_matches("FleetPlaced", &answer);
        crate::serve::dts::assert_matches("FleetPlaceSpec", &params["spec"]);
        let on: Vec<String> = [PlaceOn::Requester, PlaceOn::ControlPlane, PlaceOn::Machine]
            .iter()
            .map(|o| format!("'{}'", serde_json::to_value(o).unwrap().as_str().unwrap()))
            .collect();
        assert_eq!(crate::serve::dts::union_members("FleetPlaceOn"), on);
    }

    #[test]
    fn the_control_plane_places_a_members_gpu() {
        use crate::serve::capacity::GpuReport;
        let with_gpu = |c: Capacity, lent| Capacity { gpu: Some(GpuReport { count: None, lent }), ..c };
        let gpu_spec = |need| Spec { gpu: Some(need), ..spec("web", None, None) };
        let machines = [worker("srv", MachineKind::Ssh, LinkState::Connected, None)];
        let fresh = BTreeMap::from([("srv".to_string(), with_gpu(cap(4, 3, None), true))]);
        let a = PlaceParams::of(&gpu_spec(GpuNeed::Required), cap(28, 0, None), names(&["box", "srv"]));
        let got = for_member(&a, "lap", "box", cap(28, 0, None), &[], &machines, &[], &fresh).unwrap();
        assert_eq!((got.on, got.machine.as_str()), (PlaceOn::Machine, "srv"));
        let a = PlaceParams::of(&gpu_spec(GpuNeed::Required), with_gpu(cap(4, 3, None), false), names(&["box", "srv"]));
        let got = for_member(&a, "lap", "box", cap(28, 0, None), &[], &machines, &[], &BTreeMap::new()).unwrap();
        assert_eq!(got.on, PlaceOn::Requester);
        let a = PlaceParams::of(&gpu_spec(GpuNeed::Required), cap(28, 0, None), names(&["box"]));
        let e = for_member(&a, "lap", "box", with_gpu(cap(28, 0, None), false), &[], &machines, &[], &BTreeMap::new()).unwrap_err();
        assert_eq!(e.to_string(), "no machine takes new work (lap: no GPU, box: GPU not lent)");

        let params = serde_json::to_value(PlaceParams::of(&gpu_spec(GpuNeed::Optional), cap(4, 3, None), names(&["box"]))).unwrap();
        assert_eq!(params["spec"]["gpu"], "optional");
        assert_eq!(serde_json::from_value::<PlaceParams>(params.clone()).unwrap().spec.gpu, Some(GpuNeed::Optional));
        crate::serve::dts::assert_matches("FleetPlaceSpec", &params["spec"]);
        let params = serde_json::to_value(PlaceParams::of(&gpu_spec(GpuNeed::Required), cap(4, 3, None), names(&["box"]))).unwrap();
        assert_eq!(params["spec"]["gpu"], "required");
        crate::serve::dts::assert_matches("FleetPlaceSpec", &params["spec"]);
        assert_eq!(serde_json::to_value(PlaceParams::of(&spec("web", None, None), cap(4, 3, None), vec![])).unwrap()["spec"]["gpu"], Value::Null);
    }

    #[test]
    fn the_control_plane_places_a_members_pinned_sandbox_where_its_runtime_is() {
        use crate::serve::capacity::host_runtimes;
        let with = |runtimes: &[Runtime]| Capacity { runtimes: host_runtimes(Runtime::Docker, |rt| runtimes.contains(&rt)), ..cap(4, 3, None) };
        let pinned = Spec { runtime: Some(Runtime::Podman), ..spec("web", None, None) };
        let machines = [worker("srv", MachineKind::default(), LinkState::Connected, None)];
        let fresh = BTreeMap::from([("srv".to_string(), with(&[Runtime::Docker, Runtime::Podman]))]);
        let ask = PlaceParams::of(&pinned, with(&[Runtime::Docker]), names(&["box", "srv"]));
        let wire = serde_json::to_value(&ask).unwrap();
        assert_eq!(wire["spec"]["runtime"], "podman");
        crate::serve::dts::assert_matches("FleetPlaceSpec", &wire["spec"]);
        let ask: PlaceParams = serde_json::from_value(wire).unwrap();
        let a = for_member(&ask, "lap", "box", with(&[Runtime::Docker]), &[], &machines, &[], &fresh).unwrap();
        assert_eq!((a.on, a.machine.as_str()), (PlaceOn::Machine, "srv"));
        let e = for_member(&ask, "lap", "box", with(&[]), &[], &[], &[], &BTreeMap::new()).unwrap_err().to_string();
        assert!(e.contains("lap: no podman, which the sandbox's `runtime` asks for") && e.contains("box: no container runtime"), "{e}");
    }

    #[test]
    fn the_gpu_need_counts_the_services() {
        let need = |extra: &str| {
            let text = format!(
                "[services.gpu]\nimage = \"ollama\"\nhostRequirements.gpu = true\n\
                 [services.opt]\nimage = \"ollama\"\nhostRequirements.gpu = \"optional\"\n\
                 [services.db]\nimage = \"postgres\"\n\
                 [sandbox.s]\nimage = \"alpine\"\n{extra}\n"
            );
            let config = Config::parse(&text).unwrap();
            gpu_need(&config, &config.resolve_sandbox("s").unwrap())
        };
        assert_eq!(need(""), None);
        assert_eq!(need("services = [\"db\"]"), None);
        assert_eq!(need("hostRequirements.gpu = false\nservices = [\"db\"]"), None);
        assert_eq!(need("hostRequirements.gpu = true"), Some(GpuNeed::Required));
        assert_eq!(need("hostRequirements.gpu = \"optional\""), Some(GpuNeed::Optional));
        assert_eq!(need("services = [\"db\", \"opt\"]"), Some(GpuNeed::Optional));
        assert_eq!(need("services = [\"opt\", \"gpu\"]"), Some(GpuNeed::Required));
        assert_eq!(need("hostRequirements.gpu = \"optional\"\nservices = [\"gpu\"]"), Some(GpuNeed::Required));
    }

    #[test]
    fn a_member_runs_where_the_control_plane_says() {
        let ask = Ask::default();
        let answer = |on, machine: &str| Ok(PlaceAnswer { on, machine: machine.into(), lines: names(&[&format!("placed on {machine}")]) });
        let reach = names(&["box", "srv"]);
        let asked = RefCell::new(Vec::new());
        let ok = |w: &str| {
            asked.borrow_mut().push(w.to_string());
            ready("main")
        };
        assert_eq!(by_control_plane(&ask, "box", answer(PlaceOn::Requester, "lap"), &reach, ok), Placed::Here(names(&["placed on lap"])));
        assert!(asked.borrow().is_empty());
        let Placed::Worker { name, lines, .. } = by_control_plane(&ask, "box", answer(PlaceOn::ControlPlane, "k-name"), &reach, ok) else { panic!() };
        assert_eq!((name.as_str(), lines), ("box", names(&["placed on k-name"])), "the control plane, by this host's name for it");
        let Placed::Worker { name, .. } = by_control_plane(&ask, "box", answer(PlaceOn::Machine, "srv"), &reach, ok) else { panic!() };
        assert_eq!(name, "srv");
        assert_eq!(*asked.borrow(), ["box", "srv"]);
        assert_eq!(
            by_control_plane(&ask, "box", answer(PlaceOn::Machine, "nb"), &reach, ok),
            Placed::LocalWithNote("note: the control plane `box` placed it on nb, which this host has no path to: running here".into())
        );
        assert_eq!(
            by_control_plane(&ask, "box", Err(Unplaced::Unreachable("its link is down".into())), &reach, ok),
            Placed::LocalWithNote("note: the control plane `box` is unreachable (its link is down): running here".into())
        );
        assert_eq!(
            by_control_plane(&ask, "box", Err(Unplaced::Refused("fleet.place: denied".into())), &reach, ok),
            Placed::LocalWithNote("note: the control plane `box` didn't place it (fleet.place: denied): running here".into())
        );
        let not_movable = |_: &str| Err::<(Prepared, ()), _>(Unprepared::NotMovable("/w/web has a detached HEAD".into()));
        assert_eq!(
            by_control_plane(&ask, "box", answer(PlaceOn::ControlPlane, "box"), &reach, not_movable),
            Placed::LocalWithNote("note: not placed on box: /w/web has a detached HEAD; running here".into())
        );
        assert_eq!(*asked.borrow(), ["box", "srv"]);
    }

    #[test]
    fn only_a_place_request_is_placed() {
        assert!(asked(&json!({"root": "/w/cfg", "sandbox": "web", "place": true})));
        for params in [json!({"root": "/w/cfg", "sandbox": "web"}), json!({"sandbox": "web", "place": false}), json!({"place": "yes"})] {
            assert!(!asked(&params), "{params}");
        }
    }

    #[test]
    fn a_new_branch_starts_at_the_bundled_tip() {
        let ask = |branch, base| Ask { branch, base };
        assert_eq!(start_point(&ask(Some("feature"), None), &prepared("feature")), None);
        assert_eq!(start_point(&ask(Some("new-one"), None), &prepared("main")).as_deref(), Some("main"));
        assert_eq!(start_point(&ask(None, None), &prepared("main")), None);
        assert_eq!(start_point(&ask(Some("new-one"), Some("v1")), &prepared("main")).as_deref(), Some("v1"));
    }

    #[test]
    fn the_worker_gets_the_request_in_its_root() {
        let params = json!({"root": "/w/cfg", "env": {}, "sandbox": "web", "branch": "new-one", "base": null, "place": true});
        let to = |root, base, profile| Forward { worker: "lap", root, base, placement: "P-0123456789AB", profile };
        let p = forwarded(params, &to(Path::new("/fleet/control_plane/roots/h/cfg"), Some("main"), Some("work")));
        assert_eq!(
            p,
            json!({"root": "/fleet/control_plane/roots/h/cfg", "env": {}, "sandbox": "web", "branch": "new-one", "base": "main",
                   "machine": "lap", "placement": "P-0123456789AB", "profile": "work"})
        );
        assert!(!asked(&p));
        let p = forwarded(json!({"root": "/w/cfg", "base": "v1", "profile": "typed"}), &to(Path::new("/x"), None, None));
        assert_eq!((&p["base"], &p["placement"], p.get("profile")), (&json!("v1"), &json!("P-0123456789AB"), None), "the placer's profile, not the typed one");

        let r = tag_answer(crate::serve::proto::Response::ok(Some(1), json!({"instance": "web-2", "exit": 0})), "lap");
        assert_eq!(r.result, Some(json!({"instance": "web-2", "exit": 0, "machine": "lap"})));
        crate::serve::dts::assert_matches("VerbResult", r.result.as_ref().unwrap());
        let r = tag_answer(crate::serve::proto::Response::err(Some(1), "failed", "x"), "lap");
        assert!(r.result.is_none());
    }

    #[test]
    fn the_forwards_end_says_whether_the_instance_may_exist() {
        use crate::serve::proto::Response;
        let ok = |v: Value| Forwarded::Answered(Response::ok(Some(1), v));
        let failed = |data: Option<Value>| Forwarded::Answered(Response::err_with(Some(1), "failed", "x", data));
        assert_eq!(ended(&ok(json!({"instance": "web-2", "exit": 0}))), Ended::Named("web-2"));
        assert_eq!(ended(&ok(json!({"exit": 0, "instance": null}))), Ended::NoInstance);
        assert_eq!(ended(&failed(Some(json!({"exit": 3, "instance": "kept"})))), Ended::Named("kept"), "a kept failed instance");
        assert_eq!(ended(&failed(Some(json!({"exit": 3, "instance": null})))), Ended::NoInstance, "rolled back");
        assert_eq!(ended(&failed(None)), Ended::NoInstance);
        assert_eq!(ended(&Forwarded::NotSent(Response::err(Some(1), "failed", "lap: unreachable"))), Ended::NoInstance);
        assert_eq!(ended(&Forwarded::Unsettled(None)), Ended::Unsettled, "the client left");
        assert_eq!(ended(&Forwarded::Unsettled(Some(Response::err(Some(1), "failed", "lost")))), Ended::Unsettled, "the link was lost");
    }

    #[test]
    fn progress_names_the_worker() {
        struct Seen(RefCell<Vec<(String, Value)>>);
        impl verbs::Peer for Seen {
            fn notify(&self, method: &str, params: Value) -> std::io::Result<()> {
                self.0.borrow_mut().push((method.into(), params));
                Ok(())
            }
            fn hung_up(&self, _: std::time::Duration) -> bool {
                false
            }
            fn draining(&self) -> bool {
                false
            }
        }
        let seen = Seen(RefCell::default());
        let tagged = Tagged { inner: &seen, machine: "lap" };
        verbs::Peer::notify(&tagged, "progress", json!({"request": 1, "instance": "web-2", "phase": "building"})).unwrap();
        verbs::Peer::notify(&tagged, "output", json!({"request": 1, "stream": "stdout", "data": "x"})).unwrap();
        let seen = seen.0.into_inner();
        assert_eq!(seen[0].1["machine"], "lap");
        crate::serve::dts::assert_matches("VerbProgress", &seen[0].1);
        assert!(seen[1].1.get("machine").is_none());
    }
}
