//! The instance a command names, asked for when the name is missing: on a
//! TTY a pick list, off one clap's own missing-argument error
//! (`crate::missing_argument`), so a bare `stop` fails in a script exactly
//! as a required argument does. It runs before routing (`main`), so the
//! picked name (`<machine>/<name>` for a machine's) then goes through the
//! same machine routing and resolution as a typed one; under `--machine m`
//! the list is that machine's and the name comes back qualified, the flag
//! dropped.
//!
//! The list is the `ps` snapshot (the daemon's federated one, else this
//! host's), filtered per verb ([`Want`]). `port <port>` alone is a port
//! with the instance missing; `rename` asks for the new name too.

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{Result, bail};

use crate::Command;
use crate::ask::{self, Answer, Choice};
use crate::snapshot::{ContainerStatus, InstanceRow, PhaseRow};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    Any,
    Running,
    Live,
    Stopped,
    Rebuild,
}

type Pick<'a> = dyn FnMut(&str, &[Choice]) -> Result<Option<usize>> + 'a;

pub(crate) struct Io<'a> {
    pub rows: &'a mut dyn FnMut() -> Result<Vec<InstanceRow>>,
    pub pick: &'a mut Pick<'a>,
    pub line: &'a mut dyn FnMut(&str) -> Result<Option<String>>,
}

pub(crate) fn fill(dir: &Path, machine: Option<String>, in_process: bool, command: Command) -> Result<(Command, Option<String>)> {
    if in_process && machine.is_some() {
        return Ok((command, machine));
    }
    let mut rows = || rows(dir, in_process);
    let mut pick = |question: &str, choices: &[Choice]| {
        Ok(match ask::select(question, choices, 0)? {
            Answer::Picked(i) => Some(i),
            Answer::Cancelled => None,
        })
    };
    let mut line = |question: &str| ask::line(question);
    let io = Io { rows: &mut rows, pick: &mut pick, line: &mut line };
    fill_with(command, machine, std::io::stdin().is_terminal(), io)
}

pub(crate) fn fill_with(mut command: Command, machine: Option<String>, tty: bool, io: Io) -> Result<(Command, Option<String>)> {
    #[cfg(unix)]
    if let Command::Port { name, ports, .. } = &mut command {
        if ports.is_empty() && name.as_deref().is_some_and(|n| super::port::parse_port_spec(n).is_ok()) {
            ports.extend(name.take());
        }
        if ports.is_empty() {
            return Err(crate::missing_argument("port", &["<PORTS>..."], None));
        }
    }
    let Some((verb, want, slot, new_name)) = slot(&mut command) else { return Ok((command, machine)) };
    let mut machine = machine;
    if slot.is_none() {
        if !tty {
            let mut missing = vec!["<NAME>"];
            if new_name.as_ref().is_some_and(|n| n.is_none()) {
                missing.push("<NEW_NAME>");
            }
            return Err(crate::missing_argument(verb, &missing, Some("`devsandbox ps -a` lists the instances".into())));
        }
        let all = (io.rows)()?;
        let remote = all.iter().any(|r| r.machine.is_some());
        let rows = candidates(all, want, machine.as_deref());
        if rows.is_empty() {
            let on = machine.as_deref().map(|m| format!(" on machine `{m}`")).unwrap_or_default();
            bail!("no {} to {}{on}", noun(want), phrase(verb));
        }
        let choices = choices(&rows, remote);
        let Some(at) = (io.pick)(&format!("Select an instance to {}", phrase(verb)), &choices)? else { bail!("cancelled") };
        *slot = Some(choices.into_iter().nth(at).map(|c| c.label).ok_or_else(|| anyhow::anyhow!("selection out of range"))?);
        machine = None;
    }
    if let Some(new_name) = new_name
        && new_name.is_none()
    {
        if !tty {
            return Err(crate::missing_argument(verb, &["<NEW_NAME>"], None));
        }
        let name = slot.as_deref().unwrap_or_default();
        let Some(answer) = (io.line)(&format!("New name for `{name}`"))? else { bail!("cancelled") };
        *new_name = Some(answer);
    }
    Ok((command, machine))
}

type Slot<'a> = (&'static str, Want, &'a mut Option<String>, Option<&'a mut Option<String>>);

fn slot(command: &mut Command) -> Option<Slot<'_>> {
    Some(match command {
        Command::Rebuild { name, all: false, .. } => ("rebuild", Want::Rebuild, name, None),
        Command::Start { name, all: false, .. } => ("start", Want::Stopped, name, None),
        Command::Stop { name, all: false, .. } => ("stop", Want::Running, name, None),
        Command::Rm { name, .. } => ("rm", Want::Any, name, None),
        Command::Exec { name, .. } => ("exec", Want::Live, name, None),
        Command::Rename { name, new_name } => ("rename", Want::Any, name, Some(new_name)),
        Command::Port { name, service: None, .. } => ("port", Want::Any, name, None),
        _ => return None,
    })
}

fn phrase(verb: &str) -> &str {
    match verb {
        "rm" => "remove",
        "exec" => "run a command in",
        "port" => "forward a port from",
        verb => verb,
    }
}

fn noun(want: Want) -> &'static str {
    match want {
        Want::Running | Want::Live => "running instance",
        Want::Stopped => "stopped instance",
        Want::Any | Want::Rebuild => "instance",
    }
}

fn candidates(rows: Vec<InstanceRow>, want: Want, machine: Option<&str>) -> Vec<InstanceRow> {
    let mut rows: Vec<InstanceRow> = rows
        .into_iter()
        .filter(|r| machine.is_none_or(|m| r.machine.as_deref() == Some(m)))
        .filter(|r| fits(r, want))
        .collect();
    rows.sort_by(|a, b| (a.machine.is_some(), &a.machine, &a.name).cmp(&(b.machine.is_some(), &b.machine, &b.name)));
    if want == Want::Rebuild {
        rows.sort_by_key(|r| r.drift.is_none());
    }
    rows
}

fn fits(row: &InstanceRow, want: Want) -> bool {
    let in_flight = matches!(row.phase, Some(PhaseRow::InFlight { .. }));
    let running = matches!(row.status, ContainerStatus::Running(_) | ContainerStatus::Unknown);
    let stopped = !matches!(row.status, ContainerStatus::Running(_));
    if row.on_host() {
        return match want {
            Want::Any => true,
            Want::Live => row.machine.is_none(),
            Want::Running => row.machine.is_none() && !in_flight && !(row.activity.is_empty() && row.services.is_empty()),
            Want::Stopped => row.machine.is_none() && !in_flight && !row.services.is_empty(),
            Want::Rebuild => false,
        };
    }
    match want {
        Want::Any => true,
        Want::Running => running && !in_flight,
        Want::Live => running,
        Want::Stopped => stopped && !in_flight,
        Want::Rebuild => !in_flight,
    }
}

fn choices(rows: &[InstanceRow], remote: bool) -> Vec<Choice> {
    rows.iter()
        .map(|r| {
            let label = match &r.machine {
                Some(m) => format!("{m}/{}", r.name),
                None if remote => format!("@/{}", r.name),
                None => r.name.clone(),
            };
            let mut hint = format!("{} · {}", r.sandbox, r.status_label());
            if let Some(drift) = &r.drift {
                hint.push_str(&format!(" · {drift}"));
            }
            Choice::new(label).hint(hint)
        })
        .collect()
}

fn rows(dir: &Path, in_process: bool) -> Result<Vec<InstanceRow>> {
    #[cfg(unix)]
    if !in_process {
        match super::ps::from_daemon(dir, crate::snapshot::Depth::Listing) {
            Ok(mut params) => {
                if let Some(o) = params.as_object_mut() {
                    o.remove("machines");
                }
                let list: crate::serve::api::InstancesList = serde_json::from_value(params)
                    .map_err(|e| anyhow::anyhow!("bad instances.snapshot from devsandbox serve: {e}"))?;
                return Ok(list.snapshot.instances);
            }
            Err(why) => crate::warning!("devsandbox serve: {why} (listing this host only)"),
        }
    }
    let _ = in_process;
    let snapshot = crate::snapshot::collect_with(dir, crate::snapshot::Depth::Listing);
    if let Some(e) = snapshot.error.as_deref().filter(|e| e.starts_with("state: ")) {
        bail!("{e}");
    }
    Ok(snapshot.instances)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use clap::Parser;

    use super::*;

    fn row(name: &str, machine: Option<&str>, status: ContainerStatus) -> InstanceRow {
        InstanceRow {
            name: name.into(),
            sandbox: "web".into(),
            container: Some(format!("devsandbox-{name}")),
            runtime: Some(crate::runtime::default_runtime()),
            os_sandbox: None,
            ports: Default::default(),
            status,
            uptime_secs: 0,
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
            browser_sandbox: None,
            github_repos: Vec::new(),
            build_notes: Vec::new(),
            endpoints: Vec::new(),
            phase: None,
            root: None,
            mesh_root: None,
            activity: Default::default(),
            machine: machine.map(Into::into),
        }
    }

    fn up(name: &str, machine: Option<&str>) -> InstanceRow {
        row(name, machine, ContainerStatus::Running("Up".into()))
    }

    fn down(name: &str, machine: Option<&str>) -> InstanceRow {
        row(name, machine, ContainerStatus::Exited("Exited (0)".into()))
    }

    fn command(args: &[&str]) -> Command {
        crate::Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied())).unwrap().command.unwrap()
    }

    struct Run {
        out: Result<(Command, Option<String>)>,
        asked: Vec<(String, Vec<String>)>,
        lines: Vec<String>,
        listed: bool,
    }

    fn run(args: &[&str], machine: Option<&str>, tty: bool, rows: Vec<InstanceRow>, at: Option<usize>, answer: Option<&str>) -> Run {
        let asked = RefCell::new(Vec::new());
        let lines = RefCell::new(Vec::new());
        let listed = RefCell::new(false);
        let mut rows_of = || {
            *listed.borrow_mut() = true;
            Ok(rows.clone())
        };
        let mut pick = |q: &str, c: &[Choice]| {
            asked.borrow_mut().push((q.to_string(), c.iter().map(|c| c.label.clone()).collect()));
            Ok(at)
        };
        let mut line = |q: &str| {
            lines.borrow_mut().push(q.to_string());
            Ok(answer.map(str::to_string))
        };
        let io = Io { rows: &mut rows_of, pick: &mut pick, line: &mut line };
        let out = fill_with(command(args), machine.map(str::to_string), tty, io);
        Run { out, asked: asked.into_inner(), lines: lines.into_inner(), listed: listed.into_inner() }
    }

    #[test]
    fn an_instance_on_the_host_is_offered_to_what_can_act_on_it() {
        let host = |name: &str, machine| InstanceRow { container: None, runtime: None, ..row(name, machine, ContainerStatus::Host) };
        let rows = || {
            let mut there = host("there", Some("a"));
            there.activity.sessions = 1;
            let mut busy = host("busy", None);
            busy.activity.runs = 1;
            let with_db = InstanceRow { services: vec!["db".into()], ..host("with-db", None) };
            vec![host("here", None), busy, there, with_db, up("web", None), down("old", None)]
        };
        let offered = |verb: &str| run(&[verb], None, true, rows(), Some(0), None).asked[0].1.clone();
        assert_eq!(offered("exec"), ["@/busy", "@/here", "@/web", "@/with-db"]);
        assert_eq!(offered("rm"), ["@/busy", "@/here", "@/old", "@/web", "@/with-db", "a/there"]);
        assert_eq!(offered("stop"), ["@/busy", "@/web", "@/with-db"]);
        assert_eq!(offered("start"), ["@/old", "@/with-db"]);
        assert_eq!(offered("rebuild"), ["@/old", "@/web"]);
    }

    fn err(r: Run) -> anyhow::Error {
        match r.out {
            Err(e) => e,
            Ok(_) => panic!("filled"),
        }
    }

    fn named(r: Run) -> (Option<String>, Option<String>) {
        let Ok((command, machine)) = r.out else { panic!("{:#}", err(r)) };
        let name = match command {
            Command::Rebuild { name, .. }
            | Command::Start { name, .. }
            | Command::Stop { name, .. }
            | Command::Rm { name, .. }
            | Command::Exec { name, .. }
            | Command::Rename { name, .. }
            | Command::Port { name, .. } => name,
            _ => panic!("not an instance verb"),
        };
        (name, machine)
    }

    fn some(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    #[test]
    fn a_named_command_is_left_alone_and_lists_nothing() {
        for args in [&["stop", "web"][..], &["stop", "--all"], &["rm", "web"], &["exec", "web", "ls"], &["rename", "a", "b"], &["ps"]] {
            let r = run(args, None, true, vec![], None, None);
            assert!(!r.listed, "{args:?}");
            assert!(r.out.is_ok(), "{args:?}");
        }
    }

    #[test]
    fn off_a_terminal_a_missing_name_is_clap_missing_argument_error() {
        for (args, missing) in [
            (&["stop"][..], "<NAME>"),
            (&["start"], "<NAME>"),
            (&["rebuild"], "<NAME>"),
            (&["rm"], "<NAME>"),
            (&["exec"], "<NAME>"),
            (&["port", "3000"], "<NAME>"),
            (&["rename", "web"], "<NEW_NAME>"),
        ] {
            let r = run(args, None, false, vec![up("web", None)], None, None);
            assert!(!r.listed, "{args:?}: nothing to list off a terminal");
            let e = err(r);
            let usage = e.downcast_ref::<clap::Error>().unwrap_or_else(|| panic!("{args:?}: {e}"));
            assert_eq!(usage.kind(), clap::error::ErrorKind::MissingRequiredArgument);
            let text = usage.to_string();
            assert!(text.contains(missing) && text.contains(&format!("Usage: devsandbox {}", args[0])), "{text}");
        }
        let e = err(run(&["rename"], None, false, vec![], None, None)).to_string();
        assert!(e.contains("<NAME>") && e.contains("<NEW_NAME>"), "{e}");
    }

    #[test]
    fn each_verb_lists_the_instances_it_can_act_on() {
        let mut building = down("b", None);
        building.phase = Some(PhaseRow::InFlight { step: "building".into() });
        let mut drifted = up("d", None);
        drifted.drift = Some(crate::snapshot::Drift { kind: crate::snapshot::DriftKind::Build, parts: vec!["dockerfile".into()] });
        let rows = || vec![up("u", None), down("s", None), building.clone(), drifted.clone(), up("r", Some("box"))];
        let labels = |args: &[&str]| run(args, None, true, rows(), Some(0), None).asked.remove(0);
        assert_eq!(labels(&["stop"]), ("Select an instance to stop".into(), vec!["@/d".into(), "@/u".into(), "box/r".into()]));
        assert_eq!(labels(&["start"]).1, ["@/s"]);
        assert_eq!(labels(&["rebuild"]).1, ["@/d", "@/s", "@/u", "box/r"], "drifted first");
        assert_eq!(labels(&["rm"]), ("Select an instance to remove".into(), vec!["@/b".into(), "@/d".into(), "@/s".into(), "@/u".into(), "box/r".into()]));
        assert_eq!(labels(&["exec"]), ("Select an instance to run a command in".into(), vec!["@/d".into(), "@/u".into(), "box/r".into()]));
        let mut post_create = up("p", None);
        post_create.phase = Some(PhaseRow::InFlight { step: "postCreateCommand".into() });
        assert_eq!(run(&["exec"], None, true, vec![post_create, down("s", None)], Some(0), None).asked[0].1, ["p"], "a running lifecycle step can be shelled into");
        let local = run(&["exec"], None, true, vec![up("u", None)], Some(0), None);
        assert_eq!(local.asked[0].1, ["u"], "no machines: bare names");
        assert_eq!(named(local), (some("u"), None));
    }

    #[test]
    fn the_pick_is_the_name_qualified_and_machine_flag_is_folded_in() {
        let rows = || vec![up("u", None), up("r", Some("box")), up("q", Some("lap"))];
        assert_eq!(named(run(&["stop"], None, true, rows(), Some(1), None)), (some("box/r"), None));
        let r = run(&["stop"], Some("lap"), true, rows(), Some(0), None);
        assert_eq!(r.asked[0].1, ["lap/q"]);
        assert_eq!(named(r), (some("lap/q"), None));
        let e = err(run(&["start"], Some("box"), true, rows(), Some(0), None)).to_string();
        assert_eq!(e, "no stopped instance to start on machine `box`");
        assert_eq!(err(run(&["stop"], None, true, vec![], Some(0), None)).to_string(), "no running instance to stop");
        assert_eq!(err(run(&["stop"], None, true, rows(), None, None)).to_string(), "cancelled");
        let Ok((_, machine)) = run(&["stop", "--all"], Some("box"), true, rows(), None, None).out else { panic!("failed") };
        assert_eq!(machine, some("box"), "a nameless verb keeps --machine");
    }

    #[test]
    fn rename_picks_then_asks_the_new_name() {
        let r = run(&["rename"], None, true, vec![up("web-1", None)], Some(0), Some("web"));
        assert_eq!(r.lines, ["New name for `web-1`"]);
        let Ok((Command::Rename { name, new_name }, _)) = r.out else { panic!("not rename") };
        assert_eq!((name, new_name), (some("web-1"), some("web")));
        let r = run(&["rename", "web-1"], None, true, vec![], None, Some("web"));
        assert!(!r.listed && r.lines.len() == 1);
        assert_eq!(err(run(&["rename", "web-1"], None, true, vec![], None, None)).to_string(), "cancelled");
    }

    #[cfg(unix)]
    #[test]
    fn port_takes_a_lone_port_as_the_port_and_needs_one() {
        let r = run(&["port", "3000"], None, true, vec![up("u", None)], Some(0), None);
        let Ok((Command::Port { name, ports, .. }, _)) = r.out else { panic!("not port") };
        assert_eq!((name, ports), (some("u"), vec!["3000".to_string()]));
        for args in [&["port"][..], &["port", "web"], &["port", "--service", "db"]] {
            let e = err(run(args, None, true, vec![up("u", None)], Some(0), None));
            assert!(e.to_string().contains("<PORTS>..."), "{args:?}: {e}");
        }
        let r = run(&["port", "--service", "redis", "6379"], None, true, vec![], None, None);
        assert!(!r.listed, "a global service needs no instance");
        let Ok((Command::Port { name, ports, .. }, _)) = r.out else { panic!("not port") };
        assert_eq!((name, ports), (None, vec!["6379".to_string()]));
    }
}
