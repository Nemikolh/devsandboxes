//! Machines in the dashboard (docs/architecture/daemon/machines.md, *Dashboard*): the tree merges
//! every registered machine's rows (`instances.watch {machines: true}`), so
//! an instance is (machine, name), not a name.
//!
//! The one key everywhere the dashboard keys by name (the process cache,
//! the in-flight sets, the pending actions, the terminal tabs, a sandbox
//! row's route) is [`qualify`]'s: the bare name for this host's rows, `box/web-2`
//! for machine `box`'s. A name can't hold `/` (docker container names
//! can't), so the key is unambiguous. `App` queues keys; the I/O edges ([`route`] in the event
//! loop, the daemon worker, the poll) split them back into the request's
//! `machine` and the row's remote `root`. The tree's groups are keyed by
//! config root instead (`super::data::GroupKey`): a signed root's rows are
//! one group across machines.
//!
//! Pure over the snapshot and its `machines` entries, tested here.

use crate::serve::machines::{Where, parse_name};
use crate::serve::snapshots::{LinkState, SnapshotMachine};
use crate::snapshot::{InstanceRow, SandboxRow, ServiceRow, Snapshot};

pub fn qualify(machine: Option<&str>, name: &str) -> String {
    match machine {
        Some(m) => format!("{m}/{name}"),
        None => name.to_string(),
    }
}

pub fn split(key: &str) -> (Option<&str>, &str) {
    match key.split_once('/') {
        Some((m, name)) => (Some(m), name),
        None => (None, key),
    }
}

pub fn instance_key(r: &InstanceRow) -> String {
    qualify(r.machine.as_deref(), &r.name)
}

pub fn sandbox_key(r: &SandboxRow) -> String {
    qualify(r.machine.as_deref(), &r.name)
}

pub fn service_key(r: &ServiceRow) -> String {
    qualify(r.machine.as_deref(), &r.name)
}

pub fn find_instance<'a>(s: &'a Snapshot, key: &str) -> Option<&'a InstanceRow> {
    s.instances.iter().find(|r| instance_key(r) == key)
}

pub fn instance_sandbox<'a>(s: &'a Snapshot, r: &InstanceRow) -> Option<&'a SandboxRow> {
    let mut rows = s.sandboxes.iter().filter(|b| b.machine == r.machine && b.name == r.sandbox).peekable();
    let first = rows.peek().copied();
    rows.find(|b| r.root.is_some() && b.root == r.root).or(first)
}

pub fn machine<'a>(machines: &'a [SnapshotMachine], name: &str) -> Option<&'a SnapshotMachine> {
    machines.iter().find(|m| m.name == name)
}

pub fn unreachable(machines: &[SnapshotMachine], row_machine: Option<&str>) -> bool {
    row_machine.is_some_and(|m| machine(machines, m).is_none_or(|m| m.state != LinkState::Connected))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Route {
    pub machine: Option<String>,
    pub root: Option<String>,
}

pub fn machine_root(s: &Snapshot, machine: &str) -> Option<String> {
    let on = |m: &Option<String>| m.as_deref() == Some(machine);
    let sandboxes = s.sandboxes.iter().filter(|r| on(&r.machine)).map(|r| &r.root);
    let services = s.services.iter().filter(|r| on(&r.machine)).map(|r| &r.root);
    sandboxes.chain(services).find_map(Clone::clone)
}

pub fn instance_route(s: &Snapshot, key: &str) -> Route {
    let (machine, _) = split(key);
    let Some(machine) = machine else { return Route::default() };
    let root = find_instance(s, key).and_then(|r| r.root.clone()).or_else(|| machine_root(s, machine));
    Route { machine: Some(machine.to_string()), root }
}

pub fn sandbox_route(s: &Snapshot, key: &str) -> Route {
    let (machine, _) = split(key);
    let Some(machine) = machine else { return Route::default() };
    let root = s
        .sandboxes
        .iter()
        .find(|r| sandbox_key(r) == key)
        .and_then(|r| r.root.clone())
        .or_else(|| machine_root(s, machine));
    Route { machine: Some(machine.to_string()), root }
}

pub fn service_route(s: &Snapshot, key: &str) -> Route {
    let (machine, _) = split(key);
    let Some(machine) = machine else { return Route::default() };
    let root = s
        .services
        .iter()
        .find(|r| service_key(r) == key)
        .and_then(|r| r.root.clone())
        .or_else(|| machine_root(s, machine));
    Route { machine: Some(machine.to_string()), root }
}

pub type Exe<'a> = &'a dyn Fn() -> Result<String, String>;

fn on_machine(m: &SnapshotMachine, flags: &[&str], name: &str, command: &[String], exe: Exe) -> Result<Vec<String>, String> {
    let mut args = vec![exe()?];
    args.extend(flags.iter().map(|s| s.to_string()));
    args.extend(["--".to_string(), qualify(Some(&m.name), name)]);
    args.extend(command.iter().cloned());
    Ok(args)
}

pub fn exec_argv(m: &SnapshotMachine, name: &str, command: &[String], exe: Exe) -> Result<Vec<String>, String> {
    on_machine(m, &["exec", "-i", "-t"], name, command, exe)
}

pub fn session_exec_argv(m: &SnapshotMachine, name: &str, id: &str, exe: Exe) -> Result<Vec<String>, String> {
    let session = format!("--session={id}");
    on_machine(m, &["exec", "-i", "-t", "--reserve-255", &session], name, &[], exe)
}

pub fn attach_argv(m: &SnapshotMachine, name: &str, id: &str, exe: Exe) -> Result<Vec<String>, String> {
    let attach = format!("--attach={id}");
    on_machine(m, &["exec", "--reserve-255", &attach], name, &[], exe)
}

pub fn service_instance<'a>(row: &'a ServiceRow, container: &str) -> Option<&'a str> {
    if row.scope == "isolated" {
        let at = row.containers.iter().position(|(c, _, _)| c == container)?;
        return row.used_by.get(at).map(String::as_str);
    }
    row.used_by.first().map(String::as_str)
}

pub fn service_argv(m: &SnapshotMachine, row: &ServiceRow, container: &str, exe: Exe) -> Result<Vec<String>, String> {
    let instance = service_instance(row, container).ok_or_else(|| {
        format!("no instance on `{}` uses service `{}`: a machine's service terminal goes through one", m.name, row.name)
    })?;
    let service = format!("--service={}", row.name);
    on_machine(m, &["exec", &service], instance, &[], exe)
}

pub fn machines_note(machines: &[SnapshotMachine], s: &Snapshot, why: bool) -> Option<String> {
    let has_rows = |name: &str| {
        let on = |m: &Option<String>| m.as_deref() == Some(name);
        s.instances.iter().any(|r| on(&r.machine))
            || s.sandboxes.iter().any(|r| on(&r.machine))
            || s.services.iter().any(|r| on(&r.machine))
    };
    let behind = |who: String, because: &str| if why { format!("{who}: behind: {}", short(because)) } else { format!("{who}: behind") };
    let here = machines.iter().filter(|m| m.state == LinkState::Connected).find_map(|m| m.behind_here.as_deref());
    let notes: Vec<String> = here
        .map(|because| behind("this host".into(), because))
        .into_iter()
        .chain(machines.iter().filter_map(|m| match (m.state, &m.error) {
            (LinkState::Connected, _) => m.behind.as_deref().map(|because| behind(label(m), because)),
            _ if has_rows(&m.name) => None,
            (LinkState::Unreachable, Some(e)) if why => Some(format!("{}: unreachable: {}", label(m), short(&why_of(&m.name, e)))),
            (LinkState::Unreachable, _) => Some(format!("{}: unreachable", label(m))),
            _ => Some(format!("{}: connecting", label(m))),
        }))
        .collect();
    (!notes.is_empty()).then(|| notes.join(" · "))
}

fn label(m: &SnapshotMachine) -> String {
    if m.agent { format!("{} (agent)", m.name) } else { m.name.clone() }
}

pub fn why_of(machine: &str, error: &str) -> String {
    error.strip_prefix(machine).and_then(|e| e.strip_prefix(": ")).unwrap_or(error).to_string()
}

fn short(why: &str) -> String {
    const HEADER_REASON_MAX_CHARS: usize = 40;
    match why.char_indices().nth(HEADER_REASON_MAX_CHARS) {
        Some((at, _)) => format!("{}…", &why[..at]),
        None => why.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Instance,
    Sandbox,
    Service,
}

pub fn resolve(s: &Snapshot, arg: &str, kind: Kind) -> Result<String, String> {
    let (place, name) = parse_name(arg).map_err(|e| format!("{e:#}"))?;
    let mut found: Vec<Option<&str>> = machines_of(s, &name, kind)
        .into_iter()
        .filter(|m| match &place {
            Where::Local => m.is_none(),
            Where::Machine(want) => *m == Some(want.as_str()),
            Where::Any => true,
        })
        .collect();
    found.sort();
    found.dedup();
    match (found.as_slice(), &place) {
        ([one], _) => Ok(qualify(*one, &name)),
        ([], Where::Machine(m)) => Ok(qualify(Some(m), &name)),
        ([], _) => Ok(name),
        (many, _) => {
            let listed: Vec<String> = many.iter().map(|m| qualify(Some(m.unwrap_or("@")), &name)).collect();
            Err(format!("`{name}` is on several machines: {}", listed.join(", ")))
        }
    }
}

fn machines_of<'a>(s: &'a Snapshot, name: &str, kind: Kind) -> Vec<Option<&'a str>> {
    match kind {
        Kind::Instance => s.instances.iter().filter(|r| r.name == name).map(|r| r.machine.as_deref()).collect(),
        Kind::Sandbox => s.sandboxes.iter().filter(|r| r.name == name).map(|r| r.machine.as_deref()).collect(),
        Kind::Service => s.services.iter().filter(|r| r.name == name).map(|r| r.machine.as_deref()).collect(),
    }
}

pub fn typed(s: &Snapshot, key: &str, kind: Kind) -> String {
    match split(key) {
        (None, name) if machines_of(s, name, kind).iter().any(Option::is_some) => format!("@/{name}"),
        _ => key.to_string(),
    }
}

pub fn candidates(s: &Snapshot, kind: Kind) -> Vec<String> {
    let mut out: Vec<String> = match kind {
        Kind::Instance => s.instances.iter().map(instance_key).collect(),
        Kind::Sandbox => s.sandboxes.iter().map(sandbox_key).collect(),
        Kind::Service => s.services.iter().map(service_key).collect(),
    };
    for k in &mut out {
        *k = typed(s, k, kind);
    }
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|k| seen.insert(k.clone()));
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sm(name: &str, state: LinkState) -> SnapshotMachine {
        SnapshotMachine {
            name: name.into(),
            kind: Default::default(),
            target: Some(format!("me@{name}")),
            state,
            error: None,
            version: None,
            runtime: None,
            depth: None,
            command: None,
            agent: false,
            capacity: None,
            via: None,
            exposed_by: None,
            behind: None,
            behind_here: None,
        }
    }

    fn snap(instances: &[(&str, Option<&str>, Option<&str>)], sandboxes: &[(&str, Option<&str>, Option<&str>)]) -> Snapshot {
        let inst: Vec<_> = instances
            .iter()
            .map(|(n, m, root)| {
                let mut r = crate::serve::snapshots::tests::row(n, true, None);
                r.machine = m.map(String::from);
                r.root = root.map(String::from);
                r
            })
            .collect();
        let mut s = crate::serve::snapshots::tests::snapshot(inst, false);
        s.sandboxes = sandboxes
            .iter()
            .map(|(n, m, root)| {
                serde_json::from_value(serde_json::json!({
                    "name": n, "source": "image x", "folder": null, "services": [], "extends": [],
                    "config_hash": "", "build_hash": "", "issues": [], "dispatcher": false,
                    "worktree_branch": null, "root": root, "machine": m,
                }))
                .unwrap()
            })
            .collect();
        s
    }

    #[test]
    fn keys_qualify_remote_names_only() {
        assert_eq!(qualify(None, "web"), "web");
        assert_eq!(qualify(Some("box"), "web-2"), "box/web-2");
        assert_eq!(split("box/web-2"), (Some("box"), "web-2"));
        assert_eq!(split("web"), (None, "web"));
    }

    #[test]
    fn routes_carry_the_rows_remote_root() {
        let s = snap(
            &[("web", None, Some("/here")), ("web", Some("box"), Some("/r/two")), ("old", Some("box"), None)],
            &[("web", Some("box"), Some("/r/one")), ("api", Some("box"), Some("/r/two"))],
        );
        assert_eq!(instance_route(&s, "web"), Route::default());
        assert_eq!(instance_route(&s, "box/web"), Route { machine: Some("box".into()), root: Some("/r/two".into()) });
        assert_eq!(instance_route(&s, "box/old").root.as_deref(), Some("/r/one"), "no recorded root: the machine's first");
        assert_eq!(sandbox_route(&s, "box/api").root.as_deref(), Some("/r/two"));
        assert_eq!(sandbox_route(&s, "web"), Route::default());
    }

    #[test]
    fn an_instances_sandbox_row_is_its_machines_from_its_root() {
        let s = snap(
            &[("a", None, None), ("b", Some("box"), Some("/r/two")), ("c", Some("box"), None), ("d", Some("lap"), None)],
            &[("s", None, Some("/here")), ("s", Some("box"), Some("/r/one")), ("s", Some("box"), Some("/r/two"))],
        );
        let of = |i: usize| instance_sandbox(&s, &s.instances[i]).map(|r| (r.machine.as_deref(), r.root.as_deref()));
        assert_eq!(of(0), Some((None, Some("/here"))));
        assert_eq!(of(1), Some((Some("box"), Some("/r/two"))));
        assert_eq!(of(2), Some((Some("box"), Some("/r/one"))), "no root: the first");
        assert_eq!(of(3), None);
    }

    #[test]
    fn bare_names_resolve_when_unique_and_qualified_ones_where_they_say() {
        let s = snap(
            &[("web", None, None), ("web", Some("box"), None), ("api", Some("box"), None), ("db", None, None)],
            &[("web", None, None), ("web", Some("box"), None), ("web", Some("box"), None)],
        );
        assert_eq!(resolve(&s, "api", Kind::Instance), Ok("box/api".into()));
        assert_eq!(resolve(&s, "db", Kind::Instance), Ok("db".into()));
        assert_eq!(resolve(&s, "web", Kind::Instance), Err("`web` is on several machines: @/web, box/web".into()));
        assert_eq!(resolve(&s, "@/web", Kind::Instance), Ok("web".into()));
        assert_eq!(resolve(&s, "box/web", Kind::Instance), Ok("box/web".into()));
        assert_eq!(resolve(&s, "web-folder", Kind::Instance), Ok("web-folder".into()), "not a row's exact name: passed on for the daemon");
        assert_eq!(resolve(&s, "box/x", Kind::Instance), Ok("box/x".into()));
        assert!(resolve(&s, "b@d/x", Kind::Instance).is_err());
        assert_eq!(resolve(&s, "box/web", Kind::Sandbox), Ok("box/web".into()), "one machine's two roots are one match");
        assert!(resolve(&s, "web", Kind::Sandbox).is_err());
        assert_eq!(candidates(&s, Kind::Sandbox), ["@/web", "box/web"], "a local name a machine has too completes as it must be typed");
        assert_eq!(candidates(&s, Kind::Instance), ["@/web", "box/web", "box/api", "db"]);
        assert_eq!(typed(&s, "web", Kind::Instance), "@/web");
        assert_eq!(typed(&s, "db", Kind::Instance), "db");
        assert_eq!(typed(&s, "box/web", Kind::Instance), "box/web");
        for key in s.instances.iter().map(instance_key) {
            assert_eq!(resolve(&s, &typed(&s, &key, Kind::Instance), Kind::Instance), Ok(key));
        }
    }

    #[test]
    fn terminal_argvs_run_the_local_cli_on_the_qualified_name() {
        use clap::Parser;
        let parsed = |args: &[String]| {
            let args = args[1..].iter().map(String::as_str);
            crate::Cli::try_parse_from(std::iter::once("devsandbox").chain(args)).unwrap().command.unwrap()
        };
        let id = "1790000000-a1b2";
        let exe = || Ok("/opt/devsandbox".to_string());
        let exe: Exe = &exe;
        let mut ssh = sm("box", LinkState::Connected);
        ssh.target = Some("ssh://me@box:2222".into());
        ssh.command = Some("~/bin/devsandbox".into());
        let lap = SnapshotMachine { kind: crate::serve::machines::MachineKind::Inbound, target: None, ..sm("lap", LinkState::Connected) };
        let routed_via_the_control_plane = SnapshotMachine {
            kind: crate::serve::machines::MachineKind::Routed,
            via: Some("k".into()),
            target: None,
            ..sm("x", LinkState::Connected)
        };
        for (m, w) in [(&ssh, "box/w"), (&lap, "lap/w"), (&routed_via_the_control_plane, "x/w")] {
            assert_eq!(exec_argv(m, "w", &[], exe).unwrap(), ["/opt/devsandbox", "exec", "-i", "-t", "--", w]);
            assert_eq!(exec_argv(m, "w", &["ls".into()], exe).unwrap(), ["/opt/devsandbox", "exec", "-i", "-t", "--", w, "ls"]);
            let first = session_exec_argv(m, "w", id, exe).unwrap();
            assert_eq!(first, ["/opt/devsandbox", "exec", "-i", "-t", "--reserve-255", "--session=1790000000-a1b2", "--", w]);
            assert!(matches!(
                parsed(&first),
                crate::Command::Exec { reserve_255: true, session: Some(ref s), name: Some(ref name), .. } if s == id && name == w
            ));
            let again = attach_argv(m, "w", id, exe).unwrap();
            assert_eq!(again, ["/opt/devsandbox", "exec", "--reserve-255", "--attach=1790000000-a1b2", "--", w]);
            assert!(matches!(
                parsed(&again),
                crate::Command::Exec { reserve_255: true, attach: Some(Some(ref a)), name: Some(ref name), ref command, .. } if a == id && name == w && command.is_empty()
            ));
        }
        let no = || Err("no exe".to_string());
        assert_eq!(exec_argv(&ssh, "w", &[], &no), Err("no exe".into()));
        let iso = service_row("isolated", &["devsandbox-svc-p-a-db", "devsandbox-svc-p-b-db"], &["a", "b"]);
        for (m, b) in [(&ssh, "box/b"), (&lap, "lap/b")] {
            let argv = service_argv(m, &iso, "devsandbox-svc-p-b-db", exe).unwrap();
            assert_eq!(argv, ["/opt/devsandbox", "exec", "--service=db", "--", b]);
            assert!(matches!(
                parsed(&argv),
                crate::Command::Exec { service: Some(ref s), name: Some(ref name), ref command, .. } if s == "db" && name == b && command.is_empty()
            ));
        }
        let global = service_row("global", &["devsandbox-svc-p-db"], &["b", "a"]);
        assert_eq!(service_argv(&lap, &global, "devsandbox-svc-p-db", exe).unwrap()[4], "lap/b", "any user: the first");
        let unused = service_row("global", &["devsandbox-svc-p-db"], &[]);
        assert!(service_argv(&ssh, &unused, "devsandbox-svc-p-db", exe).unwrap_err().contains("no instance on `box` uses service `db`"));
        assert_eq!(service_instance(&iso, "devsandbox-svc-other"), None);
    }

    fn service_row(scope: &str, containers: &[&str], used_by: &[&str]) -> ServiceRow {
        ServiceRow {
            name: "db".into(),
            scope: scope.into(),
            source: "image postgres".into(),
            ports: Vec::new(),
            containers: containers.iter().map(|c| (c.to_string(), crate::snapshot::ContainerStatus::Missing, crate::runtime::default_runtime())).collect(),
            used_by: used_by.iter().map(|s| s.to_string()).collect(),
            env_len: 0,
            command: None,
            config_hash: String::new(),
            drift: None,
            root: None,
            mesh_root: None,
            machine: Some("lap".into()),
        }
    }

    #[test]
    fn unreachable_and_pending_machines() {
        let mut down = sm("down", LinkState::Unreachable);
        down.error = Some("Permission denied".into());
        let machines = [sm("up", LinkState::Connected), down, sm("new", LinkState::Connecting)];
        assert!(!unreachable(&machines, None));
        assert!(!unreachable(&machines, Some("up")));
        assert!(unreachable(&machines, Some("down")));
        assert!(unreachable(&machines, Some("new")));
        assert!(unreachable(&machines, Some("gone")));
        let s = snap(&[("web", Some("up"), None)], &[]);
        assert_eq!(machines_note(&machines, &s, true).as_deref(), Some("down: unreachable: Permission denied · new: connecting"));
        assert_eq!(machines_note(&machines, &s, false).as_deref(), Some("down: unreachable · new: connecting"));
        assert_eq!(machines_note(&machines[..1], &s, true), None);
        let mut machines = machines;
        machines[1].agent = true;
        machines[1].error = Some("down: Permission denied".into());
        assert_eq!(
            machines_note(&machines, &s, true).as_deref(),
            Some("down (agent): unreachable: Permission denied · new: connecting"),
            "`agent` marks the name; the error's own `<machine>: ` still goes"
        );
        assert_eq!(why_of("box", "box: ssh: refused"), "ssh: refused");
        assert_eq!(why_of("box", "boxer: x"), "boxer: x");
        assert_eq!(short(&"é".repeat(50)), format!("{}…", "é".repeat(40)));
    }

    #[test]
    fn behind_machines_and_this_host_are_noted() {
        let up = |name: &str, behind: Option<&str>, here: Option<&str>| SnapshotMachine {
            behind: behind.map(String::from),
            behind_here: here.map(String::from),
            ..sm(name, LinkState::Connected)
        };
        let s = snap(&[("web", Some("box"), None)], &[]);
        let machines = [up("box", Some("dev build: not taken"), None), up("pi", None, None)];
        assert_eq!(machines_note(&machines, &s, true).as_deref(), Some("box: behind: dev build: not taken"), "rows or not");
        assert_eq!(machines_note(&machines, &s, false).as_deref(), Some("box: behind"));
        let here = "dev build: can't run on macos/aarch64";
        let mut machines = [up("box", None, Some(here)), up("pi", Some("x"), Some(here)), sm("new", LinkState::Connecting)];
        machines[1].agent = true;
        let want = format!("this host: behind: {} · pi (agent): behind: x · new: connecting", short(here));
        assert_eq!(machines_note(&machines, &s, true), Some(want));
        assert_eq!(machines_note(&machines, &s, false).as_deref(), Some("this host: behind · pi (agent): behind · new: connecting"));
        let down = SnapshotMachine { behind: Some("x".into()), behind_here: Some(here.into()), ..sm("far", LinkState::Unreachable) };
        assert_eq!(machines_note(&[down], &s, false).as_deref(), Some("far: unreachable"), "only a connected link's word counts");
    }
}
