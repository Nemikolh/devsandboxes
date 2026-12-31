//! `ps`: the instances the dashboard's Instances tree shows
//! ([`InstanceRow`]s of a [`Snapshot`]), as a table, or the snapshot itself
//! as `--json`. It reads what the dashboard reads: the daemon's federated
//! snapshot of the root (`instances.watch {machines: true}`, one push waited
//! for), machines' rows included. Under `--in-process`, off unix, or with no
//! daemon to ask, this host's own collection instead.
//! A runtime being down is data, not a failure: the rows still come from
//! state and its entry in the snapshot's `runtimes` says why. This host's rows show `@` as
//! their MACHINE, as `@/<name>` names one of them. `watch_once` takes the last
//! push once one is complete or the deadline passes; its `Err` is the reason
//! for the local fallback's warning.

use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;
use serde_json::Value;
#[cfg(unix)]
use serde_json::json;

use crate::commands::Envelope;
use crate::render::{humanize_secs, table, Cell};
use crate::runtime::of;
use crate::style::{Role, Style};
use crate::snapshot::{collect_with, ContainerStatus, Depth, InstanceRow, PhaseRow, RuntimeRow, Snapshot};
#[cfg(unix)]
use crate::serve::{
    client::Conn,
    proto::{Notification, Response},
    snapshots::{LinkState, SnapshotMachine},
};

pub(crate) const LOCAL_MACHINE: &str = "@";

pub fn ps(dir: &Path, all: bool, json: bool) -> Result<()> {
    #[cfg(unix)]
    if !crate::serve::client::in_process() {
        match from_daemon(dir, Depth::Full) {
            Ok(params) => return show_push(params, all, json),
            Err(why) => crate::warning!("devsandbox serve: {why} (listing this host only)"),
        }
    }
    let snapshot = collect_with(dir, Depth::Full);
    if !json {
        no_state(&snapshot)?;
        for e in runtime_errors(&snapshot) {
            crate::warning!("{e}");
        }
    }
    print!("{}", render(Style::stdout(), snapshot, &[], all, json)?);
    Ok(())
}

fn no_state(snapshot: &Snapshot) -> Result<()> {
    if let Some(e) = snapshot.error.as_deref().filter(|e| e.starts_with("state: ")) {
        bail!("{e}");
    }
    Ok(())
}

#[cfg(unix)]
const WAIT_FOR_PUSH: Duration = Duration::from_secs(5);

#[cfg(unix)]
pub(crate) fn from_daemon(dir: &Path, want: Depth) -> Result<Value, String> {
    let deadline = Instant::now() + WAIT_FOR_PUSH;
    let absolute_dir = dir.canonicalize().or_else(|_| std::path::absolute(dir)).unwrap_or_else(|_| dir.to_path_buf());
    let mut conn = crate::serve::endpoint::socket_dir()
        .and_then(|sock| crate::serve::client::connect(&sock, "cli"))
        .map_err(|e| format!("{e:#}"))?;
    watch_once(&mut conn, &absolute_dir, want, deadline, &Instant::now)
}

#[cfg(unix)]
fn show_push(mut params: Value, all: bool, json: bool) -> Result<()> {
    let machines = match params.as_object_mut().and_then(|o| o.remove("machines")) {
        Some(Value::Array(machines)) => machines,
        _ => Vec::new(),
    };
    let list: crate::serve::api::InstancesList =
        serde_json::from_value(params).context("bad instances.snapshot from devsandbox serve")?;
    let snapshot = list.snapshot;
    if !json {
        no_state(&snapshot)?;
        for e in runtime_errors(&snapshot) {
            crate::warning!("{e}");
        }
        if snapshot.depth == Depth::Disk && !snapshot.no_runtime() {
            crate::warning!("the runtime wasn't listed in time: statuses unknown");
        }
    }
    for line in machine_warnings(&machines) {
        eprintln!("{line}");
    }
    print!("{}", render(Style::stdout(), snapshot, &machines, all, json)?);
    Ok(())
}

fn runtime_errors(snapshot: &Snapshot) -> impl Iterator<Item = &str> {
    snapshot.runtimes.iter().filter_map(|r| r.error.as_deref())
}

#[cfg(unix)]
pub(crate) trait Watcher {
    fn call(&mut self, method: &str, params: Value) -> Result<Response>;
    fn next_notification(&mut self, timeout: Duration) -> Result<Option<Notification>>;
}

#[cfg(unix)]
impl Watcher for Conn {
    fn call(&mut self, method: &str, params: Value) -> Result<Response> {
        self.call_within(method, params, WAIT_FOR_PUSH)?.with_context(|| format!("devsandbox serve didn't answer {method}"))
    }

    fn next_notification(&mut self, timeout: Duration) -> Result<Option<Notification>> {
        Conn::next_notification(self, timeout)
    }
}

#[cfg(unix)]
pub(crate) fn watch_once(conn: &mut dyn Watcher, dir: &Path, want: Depth, deadline: Instant, now: &dyn Fn() -> Instant) -> Result<Value, String> {
    let ask = |conn: &mut dyn Watcher, method: &str, params: Value| match conn.call(method, params) {
        Err(e) => Err(format!("{e:#}")),
        Ok(Response { error: Some(e), .. }) => Err(format!("{method}: {}", e.message)),
        Ok(_) => Ok(()),
    };
    ask(conn, "subscribe", json!({ "topics": ["instances"] }))?;
    let dir = dir.to_string_lossy();
    ask(conn, "instances.watch", json!({ "dir": dir, "machines": true }))?;
    let (mut last, mut lost) = (None, None);
    loop {
        let left = deadline.saturating_duration_since(now());
        if left.is_zero() {
            break;
        }
        match conn.next_notification(left) {
            Ok(Some(n)) if n.method == "instances.snapshot" => {
                let done = complete(&n.params, want);
                last = Some(n.params);
                if done {
                    break;
                }
            }
            Ok(_) => {}
            Err(e) => {
                lost = Some(format!("{e:#}"));
                break;
            }
        }
    }
    let _ = conn.call("instances.unwatch", json!({ "dir": dir }));
    last.ok_or_else(|| lost.unwrap_or_else(|| format!("no snapshot within {}s", WAIT_FOR_PUSH.as_secs())))
}

#[cfg(unix)]
pub(crate) fn complete(params: &Value, want: Depth) -> bool {
    let depth: Depth = params.get("depth").cloned().and_then(|d| serde_json::from_value(d).ok()).unwrap_or_default();
    let runtimes: Vec<RuntimeRow> = params.get("runtimes").cloned().and_then(|r| serde_json::from_value(r).ok()).unwrap_or_default();
    let mut installed = runtimes.iter().filter(|r| r.installed).peekable();
    let none = !runtimes.is_empty() && installed.peek().is_none();
    let here = none || depth >= want || (depth == Depth::Listing && installed.all(|r| r.error.is_some()));
    here && machines_of(params).iter().all(settled)
}

#[cfg(unix)]
fn machines_of(params: &Value) -> Vec<SnapshotMachine> {
    let entries = params.get("machines").and_then(Value::as_array).into_iter().flatten();
    entries.filter_map(|m| serde_json::from_value(m.clone()).ok()).collect()
}

#[cfg(unix)]
fn settled(m: &SnapshotMachine) -> bool {
    m.error.is_some() || (m.state == LinkState::Connected && m.depth.is_some_and(|d| d >= Depth::Listing || m.runtime.is_none()))
}

#[cfg(unix)]
fn machine_warnings(machines: &[Value]) -> Vec<String> {
    let machines: Vec<SnapshotMachine> = machines.iter().filter_map(|m| serde_json::from_value(m.clone()).ok()).collect();
    machines
        .iter()
        .filter_map(|m| {
            let why = match &m.error {
                Some(e) => e.strip_prefix(m.name.as_str()).and_then(|e| e.strip_prefix(": ")).unwrap_or(e.as_str()),
                None if settled(m) => return None,
                None if m.state == LinkState::Connected => "its rows aren't in yet",
                None => "not connected yet",
            };
            Some(format!("warning: machine `{}`: {why}", m.name))
        })
        .collect()
}

#[derive(Serialize)]
struct Listed<'a> {
    #[serde(flatten)]
    snapshot: &'a Snapshot,
    #[serde(skip_serializing_if = "no_machines")]
    machines: &'a [Value],
}

fn no_machines(machines: &&[Value]) -> bool {
    machines.is_empty()
}

pub(crate) fn render(style: Style, mut snapshot: Snapshot, machines: &[Value], all: bool, json: bool) -> Result<String> {
    snapshot.instances = rows(std::mem::take(&mut snapshot.instances), all);
    if json {
        let out = serde_json::to_string_pretty(&Envelope::new(Listed { snapshot: &snapshot, machines })).context("serialize ps")?;
        return Ok(format!("{out}\n"));
    }
    Ok(table_of(style, &snapshot.instances, !machines.is_empty()))
}

pub(crate) fn rows(mut rows: Vec<InstanceRow>, all: bool) -> Vec<InstanceRow> {
    rows.retain(|r| all || matches!(r.status, ContainerStatus::Running(_) | ContainerStatus::Host) || matches!(r.phase, Some(PhaseRow::InFlight { .. })));
    rows.sort_by(|a, b| (&a.machine, &a.name).cmp(&(&b.machine, &b.name)));
    rows
}

fn table_of(style: Style, rows: &[InstanceRow], machines: bool) -> String {
    let profiles = rows.iter().any(|r| r.profile.is_some());
    let runtimes = rows.windows(2).any(|w| w[0].runtime != w[1].runtime);
    let mut headers = vec!["NAME", "SANDBOX", "STATUS", "UPTIME", "CPU", "MEM"];
    if profiles {
        headers.push("PROFILE");
    }
    if runtimes {
        headers.push("RUNTIME");
    }
    if machines {
        headers.push("MACHINE");
    }
    let dash = || Cell::new("-", Role::Dim);
    let cells: Vec<Vec<Cell>> = rows
        .iter()
        .map(|r| {
            let status = r.status_label();
            let more: Vec<String> =
                (!r.activity.is_empty()).then(|| r.activity.text()).into_iter().chain(r.done.then(|| "done".to_string())).collect();
            let status = if more.is_empty() { status.to_string() } else { format!("{status} ({})", more.join(", ")) };
            let status = Cell::new(status, status_role(r));
            let uptime = match r.status {
                ContainerStatus::Running(_) => humanize_secs(r.uptime_secs).into(),
                _ => dash(),
            };
            let opt = |v: &Option<String>| v.as_deref().map_or_else(dash, Cell::from);
            let mut row = vec![Cell::new(r.name.as_str(), Role::Name), r.sandbox.as_str().into(), status, uptime, opt(&r.cpu), opt(&r.mem)];
            if profiles {
                row.push(match (&r.profile, r.profile_disallowed) {
                    (Some(p), true) => Cell::new(format!("{p} (not allowed)"), Role::Warn),
                    (Some(p), false) => p.as_str().into(),
                    (None, _) => "".into(),
                });
            }
            if runtimes {
                row.push(r.runtime.map_or_else(dash, |rt| of(rt).name().into()));
            }
            if machines {
                row.push(r.machine.as_deref().unwrap_or(LOCAL_MACHINE).into());
            }
            row
        })
        .collect();
    table(style, &headers, &cells).lines().map(|l| format!("{}\n", l.trim_end())).collect()
}

fn status_role(r: &InstanceRow) -> Role {
    match (&r.phase, &r.status) {
        (Some(PhaseRow::Failed { .. }), _) => Role::Danger,
        (Some(PhaseRow::InFlight { .. }), _) => Role::Note,
        (None, ContainerStatus::Running(_)) => Role::Ok,
        (None, ContainerStatus::Missing | ContainerStatus::Host) => Role::Warn,
        (None, ContainerStatus::Exited(_) | ContainerStatus::Unknown) => Role::Dim,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::runtime::{default_runtime, Runtime};

    fn row(name: &str, status: ContainerStatus) -> InstanceRow {
        InstanceRow {
            name: name.into(),
            sandbox: "web".into(),
            container: Some(format!("devsandbox-{name}")),
            runtime: Some(default_runtime()),
            os_sandbox: None,
            ports: Default::default(),
            status,
            uptime_secs: 2 * 3600 + 5 * 60,
            cpu: None,
            mem: None,
            folder: "/w".into(),
            worktree: false,
            services: Vec::new(),
            workspace: "/w".into(),
            remote_user: None,
            remote_env_len: 0,
            base_folder: "/w".into(),
            drift: None,
            instance_id: String::new(),
            dispatcher: None,
            done: false,
            profile: None,
            profile_disallowed: false,
            browser_sandbox: None, github_repos: Vec::new(), build_notes: Vec::new(), endpoints: Vec::new(),
            phase: None,
            root: None,
            mesh_root: None,
            activity: Default::default(),
            machine: None,
        }
    }

    fn up(name: &str) -> InstanceRow {
        row(name, ContainerStatus::Running("Up 2 hours".into()))
    }

    fn snapshot(instances: Vec<InstanceRow>) -> Snapshot {
        Snapshot {
            instances,
            sandboxes: Vec::new(),
            services: Vec::new(),
            sandbox_count: 0,
            runtimes: vec![RuntimeRow { name: default_runtime(), installed: true, version: None, error: None }],
            collected_at: Instant::now(),
            depth: crate::snapshot::Depth::Full,
            error: None,
        }
    }

    fn names(rows: &[InstanceRow]) -> Vec<(Option<&str>, &str)> {
        rows.iter().map(|r| (r.machine.as_deref(), r.name.as_str())).collect()
    }

    #[test]
    fn rows_are_the_running_ones_unless_all() {
        let mut building = row("b", ContainerStatus::Missing);
        building.phase = Some(PhaseRow::InFlight { step: "building".into() });
        let mut failed = row("f", ContainerStatus::Exited("Exited (1)".into()));
        failed.phase = Some(PhaseRow::Failed { step: "postStartCommand".into(), error: "exit 1".into() });
        let mut remote = up("a");
        remote.machine = Some("lap".into());
        let all = || vec![up("z"), remote.clone(), row("s", ContainerStatus::Exited("Exited (0)".into())), building.clone(), failed.clone(), row("m", ContainerStatus::Missing)];
        assert_eq!(names(&rows(all(), false)), [(None, "b"), (None, "z"), (Some("lap"), "a")]);
        assert_eq!(names(&rows(all(), true)), [(None, "b"), (None, "f"), (None, "m"), (None, "s"), (None, "z"), (Some("lap"), "a")]);
    }

    #[test]
    fn the_table_shows_status_uptime_and_usage() {
        let mut done = up("a");
        done.done = true;
        done.cpu = Some("1.5%".into());
        done.mem = Some("20MiB / 1GiB".into());
        let mut building = row("b", ContainerStatus::Missing);
        building.phase = Some(PhaseRow::InFlight { step: "building".into() });
        let stopped = row("c", ContainerStatus::Exited("Exited (0)".into()));
        let out = render(Style::plain(), snapshot(vec![done, building, stopped]), &[], true, false).unwrap();
        assert_eq!(
            out,
            "NAME  SANDBOX  STATUS          UPTIME  CPU   MEM\n\
             a     web      running (done)  2h05m   1.5%  20MiB / 1GiB\n\
             b     web      building        -       -     -\n\
             c     web      exited          -       -     -\n"
        );
    }

    #[test]
    fn an_instance_on_the_host_says_how_much_runs_in_it() {
        let host = |name: &str, sessions, runs| {
            let mut host = row(name, ContainerStatus::Host);
            host.activity = crate::snapshot::HostActivity { sessions, runs };
            host
        };
        let mut done = host("c", 0, 1);
        done.done = true;
        let out = render(Style::plain(), snapshot(vec![host("a", 0, 0), host("b", 1, 2), done]), &[], false, false).unwrap();
        let status: Vec<&str> = out.lines().skip(1).map(|l| l[15..].split("  ").next().unwrap()).collect();
        assert_eq!(status, ["host", "host (1 session, 2 runs)", "host (1 run, done)"]);
    }

    #[test]
    fn profile_and_machine_columns_show_when_they_apply() {
        let mut a = up("a");
        a.profile = Some("work".into());
        let mut b = up("b");
        b.profile = Some("work".into());
        b.profile_disallowed = true;
        b.machine = Some("lap".into());
        let c = up("c");
        let out = render(Style::plain(), snapshot(vec![a, b, c.clone()]), &[serde_json::json!({"name": "lap"})], false, false).unwrap();
        assert_eq!(
            out,
            "NAME  SANDBOX  STATUS   UPTIME  CPU  MEM  PROFILE             MACHINE\n\
             a     web      running  2h05m   -    -    work                @\n\
             c     web      running  2h05m   -    -                        @\n\
             b     web      running  2h05m   -    -    work (not allowed)  lap\n"
        );
        let out = render(Style::plain(), snapshot(vec![c.clone()]), &[], false, false).unwrap();
        assert_eq!(out, "NAME  SANDBOX  STATUS   UPTIME  CPU  MEM\nc     web      running  2h05m   -    -\n");
        let mut p = c;
        p.profile = Some("home".into());
        let out = render(Style::plain(), snapshot(vec![p, up("d")]), &[], false, false).unwrap();
        assert!(out.lines().all(|l| l == l.trim_end()), "no trailing padding: {out:?}");
    }

    #[test]
    fn a_runtime_column_shows_when_the_rows_are_on_several() {
        let on = |name: &str, runtime| InstanceRow { runtime: Some(runtime), ..up(name) };
        let table = |rows| render(Style::plain(), snapshot(rows), &[], false, false).unwrap();
        assert_eq!(
            table(vec![on("a", Runtime::Docker), on("b", Runtime::Podman)]),
            "NAME  SANDBOX  STATUS   UPTIME  CPU  MEM  RUNTIME\n\
             a     web      running  2h05m   -    -    docker\n\
             b     web      running  2h05m   -    -    podman\n"
        );
        assert!(!table(vec![on("a", Runtime::Podman), on("b", Runtime::Podman)]).contains("RUNTIME"));
    }

    #[test]
    fn json_is_the_snapshot_envelope_with_the_shown_instances() {
        let rows = vec![up("up"), row("gone", ContainerStatus::Missing)];
        let json: serde_json::Value = serde_json::from_str(&render(Style::plain(), snapshot(rows.clone()), &[], false, true).unwrap()).unwrap();
        assert_eq!(json["schema"], 1);
        let names: Vec<&str> = json["data"]["instances"].as_array().unwrap().iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["up"]);
        assert_eq!(json["data"]["instances"][0]["status"], serde_json::json!({"state": "running", "text": "Up 2 hours"}));
        assert!(json["data"].get("collected_at").is_none());
        let json: serde_json::Value = serde_json::from_str(&render(Style::plain(), snapshot(rows.clone()), &[], true, true).unwrap()).unwrap();
        assert_eq!(json["data"]["instances"][0]["status"], serde_json::json!({"state": "missing"}), "sorted by name");
        assert_eq!(json["data"]["depth"], "full");
        assert!(json["data"].get("machines").is_none(), "no machines: none");
    }

    #[cfg(unix)]
    mod watch {
        use std::cell::Cell;
        use std::collections::VecDeque;
        use std::rc::Rc;

        use serde_json::json;

        use super::super::*;

        fn machine(name: &str, state: &str, error: Option<&str>, depth: Option<&str>) -> Value {
            json!({"name": name, "kind": "ssh", "target": format!("me@{name}"), "state": state, "error": error,
                "behind": null, "behind_here": null, "version": null, "runtime": "docker", "depth": depth,
                "command": null, "agent": false, "capacity": null, "via": null, "exposed_by": null})
        }

        fn runtime(name: &str, error: Option<&str>) -> Value {
            json!({"name": name, "installed": true, "version": null, "error": error})
        }

        fn push(depth: &str, machines: Vec<Value>) -> Value {
            json!({"dir": "/cfg", "instances": [], "sandboxes": [], "services": [], "sandbox_count": 0,
                "runtimes": [runtime("docker", None)], "error": null,
                "depth": depth, "thread_children": {}, "machines": machines})
        }

        fn note(params: Value) -> Result<Option<Notification>, String> {
            Ok(Some(Notification { method: "instances.snapshot".into(), params }))
        }

        struct Fake {
            calls: Vec<(String, Value)>,
            refuse: Option<&'static str>,
            notes: VecDeque<Result<Option<Notification>, String>>,
            clock: Rc<Cell<Instant>>,
        }

        impl Watcher for Fake {
            fn call(&mut self, method: &str, params: Value) -> Result<Response> {
                self.calls.push((method.into(), params));
                match self.refuse {
                    Some(m) if m == method => Ok(Response::err(None, "invalid", "no")),
                    Some("io") => bail!("closed"),
                    _ => Ok(Response::ok(None, json!({"ok": true}))),
                }
            }

            fn next_notification(&mut self, timeout: Duration) -> Result<Option<Notification>> {
                match self.notes.pop_front() {
                    Some(Ok(Some(n))) => Ok(Some(n)),
                    Some(Err(e)) => bail!("{e}"),
                    Some(Ok(None)) | None => {
                        self.clock.set(self.clock.get() + timeout);
                        Ok(None)
                    }
                }
            }
        }

        fn run(refuse: Option<&'static str>, notes: Vec<Result<Option<Notification>, String>>) -> (Result<Value, String>, Fake, Instant) {
            let t0 = Instant::now();
            let clock = Rc::new(Cell::new(t0));
            let mut fake = Fake { calls: Vec::new(), refuse, notes: notes.into(), clock: Rc::clone(&clock) };
            let got = watch_once(&mut fake, Path::new("/cfg"), Depth::Full, t0 + WAIT_FOR_PUSH, &|| clock.get());
            (got, fake, t0)
        }

        fn methods(f: &Fake) -> Vec<&str> {
            f.calls.iter().map(|(m, _)| m.as_str()).collect()
        }

        #[test]
        fn a_complete_first_push_is_taken_at_once_and_unwatched() {
            let (got, fake, t0) = run(None, vec![note(push("full", vec![])), note(push("disk", vec![]))]);
            assert_eq!(got.unwrap()["depth"], "full");
            assert_eq!(methods(&fake), ["subscribe", "instances.watch", "instances.unwatch"]);
            assert_eq!(fake.calls[0].1, json!({"topics": ["instances"]}));
            assert_eq!(fake.calls[1].1, json!({"dir": "/cfg", "machines": true}));
            assert_eq!(fake.calls[2].1, json!({"dir": "/cfg"}));
            assert_eq!(fake.notes.len(), 1, "stopped at the first complete push");
            assert_eq!(fake.clock.get(), t0, "no waiting");
        }

        #[test]
        fn a_disk_only_push_is_waited_through() {
            let other = Ok(Some(Notification { method: "instances.changed".into(), params: json!({}) }));
            let (got, fake, _) = run(None, vec![note(push("disk", vec![])), other, note(push("listing", vec![])), note(push("full", vec![]))]);
            assert_eq!(got.unwrap()["depth"], "full");
            assert!(fake.notes.is_empty());
            assert_eq!(methods(&fake).last(), Some(&"instances.unwatch"));
        }

        #[test]
        fn the_deadline_takes_the_last_push_with_a_machine_still_connecting() {
            let connecting = push("full", vec![machine("box", "connecting", None, None), machine("lap", "connected", None, Some("full"))]);
            let (got, fake, t0) = run(None, vec![note(connecting.clone())]);
            let got = got.unwrap();
            assert_eq!(got, connecting);
            assert!(fake.clock.get() >= t0 + WAIT_FOR_PUSH);
            assert_eq!(methods(&fake).last(), Some(&"instances.unwatch"));
            let machines = got["machines"].as_array().unwrap();
            assert_eq!(machine_warnings(machines), ["warning: machine `box`: not connected yet"]);
        }

        #[test]
        fn a_refusal_or_a_lost_connection_is_the_fallbacks_reason() {
            let (got, fake, _) = run(Some("subscribe"), vec![]);
            assert_eq!(got.unwrap_err(), "subscribe: no");
            assert_eq!(methods(&fake), ["subscribe"]);
            let (got, fake, _) = run(Some("instances.watch"), vec![]);
            assert_eq!(got.unwrap_err(), "instances.watch: no");
            assert_eq!(methods(&fake), ["subscribe", "instances.watch"]);
            let (got, _, _) = run(Some("io"), vec![]);
            assert_eq!(got.unwrap_err(), "closed");
            let (got, fake, _) = run(None, vec![Err("devsandbox serve closed the connection".into())]);
            assert_eq!(got.unwrap_err(), "devsandbox serve closed the connection");
            assert_eq!(methods(&fake).last(), Some(&"instances.unwatch"), "best effort");
            let (got, _, _) = run(None, vec![note(push("disk", vec![])), Err("gone".into())]);
            assert_eq!(got.unwrap()["depth"], "disk");
            let (got, _, _) = run(None, vec![]);
            assert_eq!(got.unwrap_err(), "no snapshot within 5s");
        }

        #[test]
        fn completeness_needs_this_hosts_stats_and_every_machine_settled() {
            let full = |params: &Value| complete(params, Depth::Full);
            assert!(!full(&push("listing", vec![])));
            assert!(complete(&push("listing", vec![]), Depth::Listing), "statuses are enough for a pick");
            let mut down = push("listing", vec![]);
            down["runtimes"] = json!([runtime("docker", Some("docker unavailable: refused"))]);
            assert!(full(&down), "runtime down: no stats pass follows");
            down["runtimes"].as_array_mut().unwrap().push(runtime("podman", None));
            assert!(!full(&down), "another is up: its stats follow");
            let mut driver = push("disk", vec![]);
            driver["runtimes"][0]["installed"] = json!(false);
            assert!(full(&driver), "no runtime: nothing more to ask");
            let unreachable = machine("box", "unreachable", Some("box: Connection refused"), None);
            assert!(full(&push("full", vec![unreachable.clone(), machine("lap", "connected", None, Some("listing"))])));
            assert!(!full(&push("full", vec![machine("lap", "connected", None, None)])), "rows not in");
            assert!(!full(&push("full", vec![machine("lap", "connected", None, Some("disk"))])));
            let mut no_runtime = machine("drv", "connected", None, Some("disk"));
            no_runtime["runtime"] = Value::Null;
            assert!(full(&push("full", vec![no_runtime])), "a driver machine never lists");
            assert_eq!(
                machine_warnings(&[unreachable, machine("lap", "connected", None, None)]),
                ["warning: machine `box`: Connection refused", "warning: machine `lap`: its rows aren't in yet"]
            );
        }

        #[test]
        fn a_federated_push_renders_with_its_machines() {
            let mut params = push("full", vec![machine("box", "unreachable", Some("x"), None)]);
            let machines = params.as_object_mut().unwrap().remove("machines").unwrap();
            let machines = machines.as_array().unwrap();
            let list: crate::serve::api::InstancesList = serde_json::from_value(params).unwrap();
            let out = render(Style::plain(), list.snapshot.clone(), machines, true, true).unwrap();
            let json: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(json["data"]["machines"][0]["name"], "box");
            crate::serve::dts::assert_matches("PsSnapshot", &json["data"]);
            crate::serve::dts::assert_matches("RuntimeRow", &json["data"]["runtimes"][0]);
            assert!(render(Style::plain(), list.snapshot, machines, true, false).unwrap().starts_with("NAME  SANDBOX  STATUS  UPTIME  CPU  MEM  MACHINE"));
        }
    }
}
