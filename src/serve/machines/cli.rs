//! The CLI side of machines (docs/architecture/daemon/machines.md, *The CLI:
//! `cli.rs`*): where a command's `<name>` points, and how the commands that
//! don't go through the daemon as verbs (`logs`, `exec`, `inspect`, `done`,
//! `rename`, …) run when it points at a machine, as do the nameless ones
//! given `--machine`: over the machine's link (`fleet-<name>.sock`), so
//! within its trust, never a `devsandbox …` run there.
//!
//! The verbs (`run`, `rebuild`, …, `gc`) resolve in `verbs_client` instead,
//! from the same pieces ([`resolve_params`], [`found_of`], [`choose`]);
//! [`route`] only checks their names here: with machines, a verb keeps its
//! qualifier, since an `@/` dropped here would make it look everywhere.
//!
//! The decisions are pure; [`route`] does the I/O: the daemon lookups,
//! then API calls through the daemon ([`calls`]) or `PTY` dials from this
//! process (`fleet::pty_client`). A connection that made calls is dropped
//! before an exec's dials, or it would hold the daemon for the exec's life.
//!
//! A tty `exec` on a machine runs in a helper session this process names,
//! in a loop: a lost link (the dial's 255) re-dials an attach to it
//! ([`Reconnect`], shared with the dashboard's remote tabs). An exec
//! without a tty, an `--attach` and an `exec --service` are one dial each,
//! never re-dialed.

pub(crate) mod calls;

pub(crate) use calls::config_roots;

use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::api::MachineInfo;
use super::{Entry, Where, check_name, no_machine, parse_name};
use crate::serve::api::{Found, Resolved};
use crate::serve::client::{self, Conn};
use crate::serve::endpoint;
use crate::serve::fleet::pty_client;
use crate::{Command, ServiceCommand};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MachineUse {
    Calls,
    Verb,
    Port,
    Named,
    Refused(&'static str),
}

pub(crate) fn machine_use(command: Option<&Command>) -> MachineUse {
    let Some(command) = command else { return MachineUse::Refused("the dashboard") };
    match command {
        Command::Ps { .. } | Command::Ls { .. } | Command::Service { cmd: ServiceCommand::Ls { .. } } => MachineUse::Calls,
        Command::Gc { .. } | Command::Service { cmd: ServiceCommand::Rebuild { .. } } => MachineUse::Verb,
        Command::Rebuild { all: true, .. } | Command::Stop { all: true, .. } | Command::Start { all: true, .. } => {
            MachineUse::Verb
        }
        Command::Run { .. }
        | Command::Rebuild { .. }
        | Command::Stop { .. }
        | Command::Start { .. }
        | Command::Rm { .. }
        | Command::Rename { .. }
        | Command::Profile { .. }
        | Command::Logs { .. }
        | Command::Inspect { .. }
        | Command::Done { .. }
        | Command::Undone { .. }
        | Command::Exec { .. } => MachineUse::Named,
        Command::Inbox { .. } => MachineUse::Refused("inbox"),
        Command::Vscode { .. } => MachineUse::Refused("vscode"),
        Command::Fetch { .. } => MachineUse::Refused("fetch"),
        Command::Endpoint { .. } => MachineUse::Refused("endpoint"),
        Command::Update { .. } => MachineUse::Refused("update"),
        Command::Port { .. } if port_nameless(command) => MachineUse::Port,
        Command::Port { .. } => MachineUse::Named,
        Command::Serve { .. } => MachineUse::Refused("serve"),
        Command::Api { .. } => MachineUse::Refused("api"),
        Command::FleetLink { .. } => MachineUse::Refused("fleet-link"),
        Command::FleetHello => MachineUse::Refused("fleet-hello"),
        Command::ServeWeb { .. } => MachineUse::Refused("serve-web"),
        Command::Machine { .. } => MachineUse::Refused("machine"),
        Command::Login { .. } => MachineUse::Refused("login"),
        Command::Access { .. } => MachineUse::Refused("access"),
        Command::Guard { .. } => MachineUse::Refused("guard"),
        Command::Web { .. } => MachineUse::Refused("web"),
    }
}

fn name_mut(command: &mut Command) -> Option<&mut String> {
    match command {
        Command::Run { sandbox: Some(n), .. }
        | Command::Rebuild { name: Some(n), .. }
        | Command::Stop { name: Some(n), .. }
        | Command::Start { name: Some(n), .. }
        | Command::Port { name: Some(n), .. }
        | Command::Rename { name: Some(n), .. }
        | Command::Profile { name: n, .. }
        | Command::Rm { name: Some(n), .. }
        | Command::Logs { name: n, .. }
        | Command::Inspect { name: n, .. }
        | Command::Vscode { name: n, .. }
        | Command::Done { name: n }
        | Command::Undone { name: n }
        | Command::Exec { name: Some(n), .. } => Some(n),
        _ => None,
    }
}

fn name_of(command: &Command) -> Option<&str> {
    match command {
        Command::Run { sandbox: Some(n), .. }
        | Command::Rebuild { name: Some(n), .. }
        | Command::Stop { name: Some(n), .. }
        | Command::Start { name: Some(n), .. }
        | Command::Port { name: Some(n), .. }
        | Command::Rename { name: Some(n), .. }
        | Command::Profile { name: n, .. }
        | Command::Rm { name: Some(n), .. }
        | Command::Logs { name: n, .. }
        | Command::Inspect { name: n, .. }
        | Command::Vscode { name: n, .. }
        | Command::Done { name: n }
        | Command::Undone { name: n }
        | Command::Exec { name: Some(n), .. } => Some(n),
        _ => None,
    }
}

fn port_nameless(command: &Command) -> bool {
    match command {
        Command::Port { name: None, .. } => true,
        Command::Port { name: Some(n), service: Some(_), .. } => crate::commands::port::parse_port_spec(n).is_ok(),
        _ => false,
    }
}

fn is_verb(command: &Command) -> bool {
    matches!(command, Command::Run { .. } | Command::Rebuild { .. } | Command::Stop { .. } | Command::Start { .. } | Command::Rm { .. })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Plan {
    Here,
    HereAs(String),
    Machine(String, MachineUse),
    Resolve(Where, String),
}

pub(crate) fn plan(command: &Command, machine: Option<&str>, in_process: bool, machines: &[String]) -> Result<Plan> {
    if in_process {
        if machine.is_some() {
            bail!("--machine isn't for --in-process");
        }
        return Ok(Plan::Here);
    }
    if let Some(m) = machine {
        check_name(m)?;
        if matches!(command, Command::Run { place: true, .. }) {
            bail!("--place asks the control plane where to run it; it doesn't go with --machine {m}");
        }
        let named = name_of(command).is_some();
        let usage = machine_use(Some(command));
        match &usage {
            MachineUse::Named => bail!("--machine is for commands without a name; qualify the name instead: {m}/<name>"),
            MachineUse::Refused(what) if named => {
                bail!("--machine is for commands without a name; `{what}` doesn't run on machines yet")
            }
            MachineUse::Refused(what) => bail!("--machine isn't for `devsandbox {what}`"),
            _ => {}
        }
        if !machines.iter().any(|n| n == m) {
            return Err(no_machine(m));
        }
        return Ok(match usage {
            MachineUse::Verb => Plan::Here,
            usage => Plan::Machine(m.to_string(), usage),
        });
    }
    let Some(arg) = name_of(command) else { return Ok(Plan::Here) };
    if port_nameless(command) {
        return Ok(Plan::Here);
    }
    let (wherever, name) = parse_name(arg)?;
    if let Where::Machine(m) = &wherever
        && !machines.contains(m)
    {
        return Err(no_machine(m));
    }
    if is_verb(command) && !machines.is_empty() {
        return Ok(Plan::Here);
    }
    match wherever {
        Where::Local => return Ok(Plan::HereAs(name)),
        Where::Any if machines.is_empty() => return Ok(Plan::Here),
        _ => {}
    }
    if is_verb(command) {
        return Ok(Plan::Here);
    }
    if matches!(command, Command::Logs { .. } | Command::Inspect { .. })
        && wherever == Where::Any
        && name.starts_with(crate::runtime::NAME_PREFIX)
    {
        return Ok(Plan::Here);
    }
    Ok(Plan::Resolve(wherever, name))
}

pub(crate) fn renamed(mut command: Command, name: String) -> Command {
    if let Some(n) = name_mut(&mut command) {
        *n = name;
    }
    command
}

pub(crate) fn localize(command: Command) -> Result<Command> {
    let Some(arg) = name_of(&command) else { return Ok(command) };
    match parse_name(arg)? {
        (Where::Local, name) => Ok(renamed(command, name)),
        (Where::Machine(m), _) => bail!("`{arg}` is on machine `{m}`: that needs devsandbox serve"),
        (Where::Any, _) => Ok(command),
    }
}

pub(crate) fn resolve_params(wherever: &Where, name: &str) -> Value {
    match wherever {
        Where::Any => json!({ "name": name, "machines": true }),
        Where::Machine(m) => json!({ "name": name, "machine": m }),
        Where::Local => json!({ "name": name }),
    }
}

pub(crate) fn found_of(answer: Value, wherever: &Where) -> Result<Vec<Found>> {
    let r: Resolved = serde_json::from_value(answer).context("bad instances.resolve result from devsandbox serve")?;
    let found = if r.found.len() == r.matches.len() {
        r.found
    } else {
        r.matches.into_iter().map(|name| Found { name, machine: None, root: None, sandbox: None }).collect()
    };
    Ok(match wherever {
        Where::Machine(m) => found.into_iter().map(|f| Found { machine: Some(m.clone()), ..f }).collect(),
        _ => found,
    })
}

pub(crate) fn labels(found: &[Found]) -> Vec<String> {
    let remote = found.iter().any(|f| f.machine.is_some());
    found
        .iter()
        .map(|f| match &f.machine {
            Some(m) => format!("{m}/{}", f.name),
            None if remote => format!("@/{}", f.name),
            None => f.name.clone(),
        })
        .collect()
}

pub(crate) type Pick<'a> = dyn FnMut(&str, &[String]) -> Result<usize> + 'a;

pub(crate) fn choose(name: &str, mut found: Vec<Found>, tty: bool, pick: &mut Pick) -> Result<Option<Found>> {
    match found.len() {
        0 => Ok(None),
        1 => Ok(found.pop()),
        _ => {
            let labels = labels(&found);
            if !tty {
                bail!("{}", crate::commands::ambiguous_instance(name, &labels));
            }
            let at = pick(&crate::commands::ambiguous_prompt(name), &labels)?;
            if at >= found.len() {
                bail!("selection out of range");
            }
            Ok(Some(found.swap_remove(at)))
        }
    }
}

#[derive(Debug)]
pub(crate) struct Info {
    pub entry: Entry,
    pub default_root: Result<PathBuf, String>,
}

impl Info {
    pub(crate) fn root_or_default(&self, root: Option<PathBuf>) -> Result<PathBuf> {
        match root {
            Some(root) => Ok(root),
            None => self.default_root.clone().map_err(anyhow::Error::msg),
        }
    }
}

pub(crate) fn machine_info(call: &mut dyn FnMut(&str, Value) -> Result<crate::serve::proto::Response>, m: &str) -> Result<Info> {
    machine_info_with(call, m, None)
}

fn machine_info_with(
    call: &mut dyn FnMut(&str, Value) -> Result<crate::serve::proto::Response>,
    m: &str,
    own_agent: Option<PathBuf>,
) -> Result<Info> {
    let r = call("machines.get", info_params(m, own_agent))?;
    if let Some(e) = r.error {
        if e.code == "not-found" {
            return Err(no_machine(m));
        }
        bail!("{}", e.message);
    }
    let info: MachineInfo =
        serde_json::from_value(r.result.unwrap_or(Value::Null)).context("bad machines.get result from devsandbox serve")?;
    let kind = super::Kind::from_wire(info.kind, info.target).with_context(|| format!("machine `{m}`"))?;
    let default_root = info.default_root.ok_or_else(|| super::no_default_root(m, &info.roots, info.listed));
    Ok(Info { entry: Entry { name: info.name, kind, roots: info.roots, command: info.command }, default_root })
}

pub(crate) const SSH_FAILED: i32 = 255;

pub(crate) fn resolve_lost(qualified: bool, command: &Command, code: &str) -> bool {
    qualified && matches!(command, Command::Exec { reserve_255: true, .. }) && !matches!(code, "not-found" | "denied")
}

pub(crate) const NO_SESSION_EXIT: i32 = crate::commands::exec::NO_SESSION_EXIT;

pub(crate) const DETACHED_EXIT: i32 = 251;

pub(crate) const VERSION_EXIT: i32 = 252;

pub(crate) const CONNECTED_AFTER: Duration = Duration::from_secs(5);

pub(crate) const BACKOFF_CAP: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Next {
    Retry { wait: Duration, attempt: u32 },
    Done { code: i32, gone: bool },
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Reconnect {
    connected: bool,
    attempt: u32,
}

impl Reconnect {
    pub(crate) fn after(&mut self, code: i32, ran: Duration) -> Next {
        if code != SSH_FAILED {
            return Next::Done { code, gone: code == NO_SESSION_EXIT };
        }
        if ran >= CONNECTED_AFTER {
            self.connected = true;
            self.attempt = 0;
        }
        if !self.connected {
            return Next::Done { code, gone: false };
        }
        self.attempt += 1;
        Next::Retry { wait: backoff(self.attempt), attempt: self.attempt }
    }
}

pub(crate) fn backoff(attempt: u32) -> Duration {
    let secs = 1u64 << attempt.saturating_sub(1).min(8);
    Duration::from_secs(secs).min(BACKOFF_CAP)
}

pub(crate) fn retry_note(attempt: u32) -> String {
    match attempt {
        1 => "connection lost, reconnecting… (Ctrl-C to stop)".to_string(),
        n => format!("reconnecting… (attempt {n})"),
    }
}

pub(crate) fn gone_note(id: &str) -> String {
    format!("session `{id}` is gone (unknown or lost there, as after a container restart): nothing to reattach to")
}

pub(crate) fn reconnect_session(command: &Command, terminal: bool, mint: impl FnOnce() -> String) -> Result<Option<String>> {
    let Command::Exec { interactive, tty, attach: None, sessions: false, end: None, session, service: None, command, .. } = command else {
        return Ok(None);
    };
    let tty = if command.is_empty() {
        crate::commands::exec::shell_flags(*interactive, *tty, terminal).1
    } else {
        crate::commands::exec::command_flags(*interactive, *tty, terminal).1
    };
    if !tty {
        return Ok(None);
    }
    Ok(Some(match session {
        Some(id) => crate::commands::exec::checked_session_id(id)?.to_string(),
        None => mint(),
    }))
}

pub(crate) fn pipe_mode(command: &Command, terminal: bool) -> Result<Option<pty_client::Mode>> {
    let Command::Exec { interactive, tty, attach: None, sessions: false, end: None, session, service: None, command, .. } = command else {
        return Ok(None);
    };
    let (argv, interactive) = if command.is_empty() {
        let (interactive, tty) = crate::commands::exec::shell_flags(*interactive, *tty, terminal);
        if tty {
            return Ok(None);
        }
        (crate::commands::exec::SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()).collect(), interactive)
    } else {
        let (interactive, tty) = crate::commands::exec::command_flags(*interactive, *tty, terminal);
        if tty {
            return Ok(None);
        }
        (command.clone(), interactive)
    };
    let argv = match session {
        Some(id) => crate::commands::exec::session_new_command(crate::commands::exec::checked_session_id(id)?, &argv),
        None => argv,
    };
    Ok(Some(pty_client::Mode::Pipe { argv, interactive }))
}

pub(crate) fn service_mode(command: &Command) -> Option<pty_client::Mode> {
    let Command::Exec { service: Some(name), command, .. } = command else { return None };
    Some(pty_client::Mode::Service { name: name.clone(), argv: command.clone() })
}

pub(crate) fn dials(command: &Command, name: &str, root: &Path, id: &str) -> Result<(pty_client::Request, pty_client::Request)> {
    let Command::Exec { command, .. } = command else { bail!("not an exec") };
    let request = |create| pty_client::Request {
        root: root.to_path_buf(),
        instance: name.to_string(),
        mode: pty_client::Mode::Session { id: id.to_string(), create },
    };
    Ok((request(Some(command.clone())), request(None)))
}

fn reconnect_loop(id: &str, mut dial: impl FnMut(bool) -> Result<i32>) -> Result<Routed> {
    let mut state = Reconnect::default();
    let mut redial = false;
    loop {
        let started = Instant::now();
        let code = dial(redial)?;
        match state.after(code, started.elapsed()) {
            Next::Retry { wait, attempt } => {
                eprintln!("{}", retry_note(attempt));
                std::thread::sleep(wait);
                redial = true;
            }
            Next::Done { code, gone } => {
                if gone {
                    eprintln!("{}", gone_note(id));
                }
                return Ok(Routed::Exit(code));
            }
        }
    }
}

pub(crate) fn root_banners(m: &str, roots: &[PathBuf], json: bool) -> Result<Vec<String>> {
    if roots.is_empty() {
        bail!("machine `{m}` has no config roots (devsandbox machine ls)");
    }
    if json && roots.len() > 1 {
        let list: Vec<String> = roots.iter().map(|r| r.display().to_string()).collect();
        bail!("--json with machine `{m}`'s {} roots would print one document each: {}", roots.len(), list.join(", "));
    }
    Ok(roots.iter().map(|root| banner(m, root)).collect())
}

pub(crate) fn banner(m: &str, root: &Path) -> String {
    format!("==> {m}:{}", root.display())
}

pub(crate) enum Routed {
    Here(Command),
    Exit(i32),
    Port {
        entry: Entry,
        root: PathBuf,
        name: Option<String>,
        service: Option<String>,
        address: std::net::IpAddr,
        ports: Vec<String>,
    },
}

fn routed_port(command: Command, entry: Entry, root: PathBuf, name: Option<String>) -> Result<Routed> {
    let Command::Port { name: typed, service, address, ports } = command else { bail!("not a port command") };
    let ports = match name {
        Some(_) => ports,
        None => crate::commands::port::split_target(typed, service.is_some(), ports).1,
    };
    Ok(Routed::Port { entry, root, name, service, address, ports })
}

fn on_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn connect() -> Result<Conn> {
    endpoint::socket_dir().and_then(|dir| client::connect(&dir, "cli"))
}

pub fn machine_names() -> Vec<String> {
    let mut names = super::registered_names();
    let Ok(dir) = endpoint::socket_dir() else { return names };
    let Ok(files) = std::fs::read_dir(&dir) else { return names };
    let files: Vec<String> = files.flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect();
    if !foreign_link_sockets(&dir, &files, &names) {
        return names;
    }
    let version = crate::serve::proto::Version::current();
    let Ok(Some(mut conn)) = client::connect_running(&dir, "cli", &version, Duration::from_secs(2)) else { return names };
    let rows = conn.call("machines.list", Value::Null).ok().and_then(|r| r.result).unwrap_or(Value::Null);
    let rows: Vec<super::api::MachineRow> = serde_json::from_value(rows).unwrap_or_default();
    for r in rows {
        if r.kind != super::MachineKind::Ssh && !names.contains(&r.name) {
            names.push(r.name);
        }
    }
    names
}

pub(crate) fn foreign_link_sockets(dir: &Path, files: &[String], registered: &[String]) -> bool {
    let name = |p: PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let ours: Vec<String> = registered.iter().map(|m| name(endpoint::fleet_socket(dir, m))).collect();
    files.iter().any(|f| {
        f.ends_with(".sock") && ((f.starts_with("fleet-") && !ours.contains(f)) || f.starts_with(endpoint::ROUTE_PREFIX))
    })
}

pub(crate) fn info_params(m: &str, own_agent: Option<PathBuf>) -> Value {
    let mut params = json!({ "name": m });
    if let Some(agent) = own_agent.filter(|a| a.is_absolute()) {
        params["agent"] = json!(agent);
    }
    params
}

pub(crate) fn route(machine: Option<&str>, in_process: bool, machines: &[String], command: Command) -> Result<Routed> {
    match plan(&command, machine, in_process, machines)? {
        Plan::Here => Ok(Routed::Here(command)),
        Plan::HereAs(name) => Ok(Routed::Here(renamed(command, name))),
        Plan::Machine(m, usage) => {
            let mut conn = connect().context("--machine needs devsandbox serve")?;
            let own_agent = crate::devsbd::bridge::own_agent();
            let info = machine_info_with(&mut |method, params| conn.call(method, params), &m, own_agent)?;
            match usage {
                MachineUse::Calls => {
                    let u = calls::use_of(&command);
                    let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr());
                    let call = &mut |method: &str, params| conn.call(method, params);
                    let code = match u {
                        calls::Use::Ps { .. } => {
                            let root = info.root_or_default(None).or_else(|e| info.entry.roots.first().cloned().ok_or(e))?;
                            calls::listing(call, &u, &m, &root, crate::style::Style::stdout(), &mut out)?
                        }
                        _ => calls::per_root(call, &u, &m, &info.entry.roots, crate::style::Style::stdout(), &mut out, &mut err)?,
                    };
                    Ok(Routed::Exit(code))
                }
                MachineUse::Port => {
                    drop(conn);
                    let root = info.root_or_default(None)?;
                    routed_port(command, info.entry, root, None)
                }
                MachineUse::Verb | MachineUse::Named | MachineUse::Refused(_) => unreachable!("plan never routes these"),
            }
        }
        Plan::Resolve(wherever, name) => resolve_and_route(command, wherever, name),
    }
}

fn resolve_and_route(command: Command, wherever: Where, name: String) -> Result<Routed> {
    let qualified = matches!(wherever, Where::Machine(_));
    let containers = matches!(command, Command::Logs { .. } | Command::Inspect { .. });
    let mut conn = match connect() {
        Ok(conn) => conn,
        Err(e) if qualified => return Err(e.context(format!("`{}` needs devsandbox serve", name_of(&command).unwrap_or_default()))),
        Err(_) => return Ok(Routed::Here(command)),
    };
    let r = conn.call("instances.resolve", resolve_params(&wherever, &name))?;
    let found = match (r.error, r.result) {
        (None, result) => found_of(result.unwrap_or(Value::Null), &wherever)?,
        (Some(e), _) if e.code == "unknown-method" && !qualified => return Ok(Routed::Here(command)),
        (Some(e), _) if resolve_lost(qualified, &command, &e.code) => {
            eprintln!("{}", e.message);
            return Ok(Routed::Exit(SSH_FAILED));
        }
        (Some(e), _) if e.code == "not-found" && containers => {
            if !qualified {
                return Ok(Routed::Here(command));
            }
            Vec::new()
        }
        (Some(e), _) => bail!("{}", e.message),
    };
    let found = exact_name_only_for_rename_and_profile(&command, found, &name);
    let chosen = match choose(&name, found, std::io::stdin().is_terminal(), &mut |prompt, options| {
        let refs: Vec<&str> = options.iter().map(String::as_str).collect();
        crate::commands::pick(prompt, &refs)
    })? {
        Some(found) => found,
        None if qualified && containers => Found { name: name.clone(), machine: None, root: None, sandbox: None },
        None if !qualified => return Ok(Routed::Here(command)),
        None => bail!("{}", crate::commands::no_instance_matches(name_of(&command).unwrap_or_default())),
    };
    let m = match (&chosen.machine, &wherever) {
        (Some(m), _) | (None, Where::Machine(m)) => m.clone(),
        (None, _) => return Ok(Routed::Here(renamed(command, chosen.name))),
    };
    let own_agent = crate::devsbd::bridge::own_agent();
    let info = machine_info_with(&mut |method, params| conn.call(method, params), &m, own_agent)?;
    let u = calls::use_of(&command);
    if let calls::Use::Refused(what) = u {
        return Err(calls::refusal(&m, what));
    }
    let root = info.root_or_default(chosen.root.clone())?;
    if matches!(command, Command::Port { .. }) {
        drop(conn);
        return routed_port(command, info.entry, root, Some(chosen.name));
    }
    let root = root.as_path();
    if u != calls::Use::Link {
        let tty = std::io::stdout().is_terminal();
        let (mut out, mut err) = (std::io::stdout().lock(), std::io::stderr());
        let call = &mut |method: &str, params| conn.call(method, params);
        return Ok(Routed::Exit(calls::named(call, &u, &m, &chosen.name, root, tty, crate::style::Style::stdout(), &mut out, &mut err)?));
    }
    let terminal = on_terminal();
    let reserve_255 = matches!(command, Command::Exec { reserve_255: true, .. });
    let attach = |mode: &pty_client::Mode| records_attach(mode).then(|| client::attach_hold(&chosen.name, Some(&m))).flatten();
    let one_dial = |mode: pty_client::Mode| -> Result<Routed> {
        let request = pty_client::Request { root: root.to_path_buf(), instance: chosen.name.clone(), mode };
        let _attach = attach(&request.mode);
        Ok(Routed::Exit(pty_client::dial(&endpoint::socket_dir()?, &m, &request, reserve_255)))
    };
    if let Some(mode) = service_mode(&command) {
        if !terminal {
            bail!("`exec --service` on machine `{m}` opens a terminal in the service's container: it needs a TTY");
        }
        drop(conn);
        return one_dial(mode);
    }
    let session = session_exec(&command, &mut |method, params| conn.call(method, params), &m, &chosen.name, root, terminal)?;
    match session {
        Some(SessionExec::Done) => return Ok(Routed::Exit(0)),
        Some(SessionExec::Dial(request)) => {
            drop(conn);
            let _attach = attach(&request.mode);
            return Ok(Routed::Exit(pty_client::dial(&endpoint::socket_dir()?, &m, &request, reserve_255)));
        }
        None => {}
    }
    drop(conn);
    if let Some(id) = reconnect_session(&command, terminal, || crate::commands::exec::mint_session_id(crate::state::Instance::now()))? {
        let (first, again) = dials(&command, &chosen.name, root, &id)?;
        let _attach = attach(&first.mode);
        let dir = endpoint::socket_dir()?;
        return reconnect_loop(&id, |redial| Ok(pty_client::dial(&dir, &m, if redial { &again } else { &first }, true)));
    }
    let mode = pipe_mode(&command, terminal)?.context("this command doesn't run on a machine")?;
    one_dial(mode)
}

fn exact_name_only_for_rename_and_profile(command: &Command, found: Vec<Found>, name: &str) -> Vec<Found> {
    match command {
        Command::Rename { .. } | Command::Profile { .. } => found.into_iter().filter(|f| f.name == name).collect(),
        _ => found,
    }
}

pub(crate) fn records_attach(mode: &pty_client::Mode) -> bool {
    !matches!(mode, pty_client::Mode::Pipe { .. })
}

#[derive(Debug, PartialEq)]
enum SessionExec {
    Done,
    Dial(pty_client::Request),
}

fn session_exec(
    command: &Command,
    call: &mut calls::Call,
    m: &str,
    name: &str,
    root: &Path,
    terminal: bool,
) -> Result<Option<SessionExec>> {
    let Command::Exec { attach, sessions, end, .. } = command else { return Ok(None) };
    if !*sessions && attach.is_none() && end.is_none() {
        return Ok(None);
    }
    let key = format!("{m}/{name}");
    if let Some(id) = end {
        let id = crate::commands::exec::checked_session_id(id)?;
        let r = call("sessions.rm", json!({ "root": root, "instance": name, "id": id, "machine": m }))?;
        if let Some(e) = r.error {
            bail!("`{key}`: {}", e.message);
        }
        println!("{}", crate::style::Style::stdout().ok(&format!("ended session {id} in {key}")));
        return Ok(Some(SessionExec::Done));
    }
    let mut list = || -> Result<Vec<String>> {
        let r = call("sessions.list", json!({ "root": root, "instance": name, "machine": m }))?;
        if let Some(e) = r.error {
            bail!("`{key}`: {}", e.message);
        }
        let lines = r.result.as_ref().and_then(|r| r.get("sessions")).cloned().unwrap_or(Value::Null);
        serde_json::from_value(lines).context("bad sessions.list result from devsandbox serve")
    };
    if *sessions {
        let lines = list()?;
        if lines.is_empty() {
            eprintln!("{}", crate::style::Style::stderr().dim(&format!("no sessions in `{key}`")));
        }
        for line in lines {
            println!("{line}");
        }
        return Ok(Some(SessionExec::Done));
    }
    let id = match attach {
        Some(Some(id)) => crate::commands::exec::checked_session_id(id)?.to_string(),
        _ => {
            let listing = list()?.join("\n");
            crate::commands::exec::choose_session(&key, &listing, std::io::stdin().is_terminal(), &mut |prompt, options| {
                crate::commands::pick(prompt, options)
            })?
        }
    };
    Ok(Some(SessionExec::Dial(pty_client::Request { root: root.to_path_buf(), instance: name.to_string(), mode: attach_mode(id, terminal) })))
}

pub(crate) fn attach_mode(id: String, terminal: bool) -> pty_client::Mode {
    if terminal {
        return pty_client::Mode::Session { id, create: None };
    }
    pty_client::Mode::Pipe { argv: crate::commands::exec::session_attach_command(&id), interactive: true }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::Cli;

    fn command(args: &[&str]) -> Command {
        let cli = Cli::try_parse_from(std::iter::once("devsandbox").chain(args.iter().copied())).unwrap_or_else(|e| panic!("{e}"));
        cli.command.unwrap()
    }

    fn ms(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    fn plan_of(args: &[&str], machine: Option<&str>, machines: &[&str]) -> Result<Plan> {
        plan(&command(args), machine, false, &ms(machines))
    }

    #[test]
    fn without_machines_everything_stays_here() {
        for args in [&["exec", "web"][..], &["logs", "web"], &["stop", "web"], &["run", "web"], &["ps"], &["rename", "a", "b"], &["profile", "a"]] {
            assert_eq!(plan_of(args, None, &[]).unwrap(), Plan::Here, "{args:?}");
        }
        assert_eq!(plan_of(&["exec", "@/web"], None, &[]).unwrap(), Plan::HereAs("web".into()));
        assert_eq!(plan_of(&["stop", "@/web"], None, &[]).unwrap(), Plan::HereAs("web".into()));
        let e = plan_of(&["exec", "m/web"], None, &[]).unwrap_err();
        assert_eq!(e.to_string(), "no machine named `m` (devsandbox machine ls)");
        assert_eq!(plan_of(&["ps"], Some("m"), &[]).unwrap_err().to_string(), "no machine named `m` (devsandbox machine ls)");
        assert!(plan_of(&["exec", "a b/web"], None, &[]).is_err());
    }

    #[test]
    fn in_process_never_fans_out_as_its_names_are_resolved_already() {
        for args in [&["exec", "web"][..], &["exec", "m/web"], &["stop", "@/w"], &["rm", "a/b"]] {
            assert_eq!(plan(&command(args), None, true, &ms(&["m"])).unwrap(), Plan::Here, "{args:?}");
        }
        assert!(plan(&command(&["ps"]), Some("m"), true, &ms(&["m"])).is_err());
    }

    #[test]
    fn with_machines_names_resolve_and_verbs_are_left_to_the_client() {
        let m = &["box"];
        assert_eq!(plan_of(&["exec", "web"], None, m).unwrap(), Plan::Resolve(Where::Any, "web".into()));
        assert_eq!(plan_of(&["done", "box/web"], None, m).unwrap(), Plan::Resolve(Where::Machine("box".into()), "web".into()));
        assert_eq!(plan_of(&["exec", "@/web"], None, m).unwrap(), Plan::HereAs("web".into()));
        assert_eq!(plan_of(&["exec", "nope/web"], None, m).unwrap_err().to_string(), "no machine named `nope` (devsandbox machine ls)");
        assert_eq!(plan_of(&["stop", "box/web"], None, m).unwrap(), Plan::Here, "the verbs resolve in verbs_client");
        assert_eq!(plan_of(&["run", "web"], None, m).unwrap(), Plan::Here);
        assert_eq!(plan_of(&["run", "@/web"], None, m).unwrap(), Plan::Here, "`@/` reaches verbs_client as typed, or it'd look everywhere");
        assert_eq!(plan_of(&["rm", "@/web"], None, m).unwrap(), Plan::Here);
        assert!(plan_of(&["rm", "nope/web"], None, m).is_err(), "a verb's machine is checked here");
        assert_eq!(plan_of(&["logs", "devsandbox-web"], None, m).unwrap(), Plan::Here, "a container name stays local unless qualified");
        assert_eq!(
            plan_of(&["inspect", "box/devsandbox-web"], None, m).unwrap(),
            Plan::Resolve(Where::Machine("box".into()), "devsandbox-web".into())
        );
        assert_eq!(plan_of(&["vscode", "web"], None, m).unwrap(), Plan::Resolve(Where::Any, "web".into()));
        assert_eq!(plan_of(&["ps"], None, m).unwrap(), Plan::Here);
        assert_eq!(plan_of(&["port", "--service", "db", "5432"], None, m).unwrap(), Plan::Here);
        assert_eq!(plan_of(&["port", "box/web", "3000"], None, m).unwrap(), Plan::Resolve(Where::Machine("box".into()), "web".into()));
        assert_eq!(
            plan_of(&["port", "box/web", "--service", "db", "5432"], None, m).unwrap(),
            Plan::Resolve(Where::Machine("box".into()), "web".into())
        );
        assert_eq!(plan_of(&["port", "web", "3000"], None, m).unwrap(), Plan::Resolve(Where::Any, "web".into()));
        assert_eq!(plan_of(&["port", "@/web", "3000"], None, m).unwrap(), Plan::HereAs("web".into()));
    }

    #[test]
    fn the_machine_flag_is_for_nameless_commands() {
        let m = &["box"];
        assert_eq!(plan_of(&["ps", "-a"], Some("box"), m).unwrap(), Plan::Machine("box".into(), MachineUse::Calls));
        assert_eq!(plan_of(&["service", "ls", "--json"], Some("box"), m).unwrap(), Plan::Machine("box".into(), MachineUse::Calls));
        assert_eq!(plan_of(&["stop", "--all"], Some("box"), m).unwrap(), Plan::Here);
        assert_eq!(plan_of(&["gc", "--force"], Some("box"), m).unwrap(), Plan::Here, "`gc` is the daemon's verb: `verbs_client` sends it");
        assert_eq!(plan_of(&["gc"], Some("nope"), m).unwrap_err().to_string(), "no machine named `nope` (devsandbox machine ls)");
        assert_eq!(plan_of(&["service", "rebuild", "db"], Some("box"), m).unwrap(), Plan::Here);
        let e = plan_of(&["exec", "web"], Some("box"), m).unwrap_err().to_string();
        assert!(e.ends_with("qualify the name instead: box/<name>"), "{e}");
        let e = plan_of(&["stop", "web"], Some("box"), m).unwrap_err().to_string();
        assert!(e.ends_with("qualify the name instead: box/<name>"), "{e}");
        for args in [&["run", "web", "--place"][..], &["run", "--place"]] {
            let e = plan_of(args, Some("box"), m).unwrap_err().to_string();
            assert_eq!(e, "--place asks the control plane where to run it; it doesn't go with --machine box", "{args:?}");
        }
        for (args, what) in [(&["inbox", "ls"][..], "inbox"), (&["machine", "ls"], "machine"), (&["machine", "trust", "full"], "machine"),
            (&["machine", "roots", "add", "/x"], "machine"), (&["machine", "allow", "--gpus", "on"], "machine"), (&["serve"], "serve"), (&["api", "--stdio"], "api"),
            (&["web", "devices"], "web"), (&["web", "approve", "482913"], "web")]
        {
            let e = plan_of(args, Some("box"), m).unwrap_err().to_string();
            assert_eq!(e, format!("--machine isn't for `devsandbox {what}`"));
        }
        assert_eq!(
            plan_of(&["port", "--service", "redis", "6379"], Some("box"), m).unwrap(),
            Plan::Machine("box".into(), MachineUse::Port),
            "a nameless `port` (a global service) runs on the machine"
        );
        assert_eq!(
            plan_of(&["port", "--service", "redis", "1:6379", "6380"], Some("box"), m).unwrap(),
            Plan::Machine("box".into(), MachineUse::Port)
        );
        let e = plan_of(&["port", "--service", "redis", "6379"], Some("nope"), m).unwrap_err().to_string();
        assert_eq!(e, "no machine named `nope` (devsandbox machine ls)");
        for args in [&["port", "web", "3000"][..], &["port", "web", "--service", "db", "5432"], &["port", "3000"]] {
            let e = plan_of(args, Some("box"), m).unwrap_err().to_string();
            assert!(e.ends_with("qualify the name instead: box/<name>"), "a named `port` qualifies the name: {args:?}: {e}");
        }
        let e = plan_of(&["vscode", "web"], Some("box"), m).unwrap_err().to_string();
        assert!(e.contains("`vscode` doesn't run on machines yet"), "{e}");
        assert_eq!(machine_use(None), MachineUse::Refused("the dashboard"));
        assert!(plan_of(&["ps"], Some("a/b"), m).is_err(), "a bad machine name");
    }

    #[test]
    fn each_nameless_command_has_its_use() {
        let once = |args: &[&str]| machine_use(Some(&command(args)));
        for args in [&["ps", "--json"][..], &["ls"], &["service", "ls"]] {
            assert_eq!(once(args), MachineUse::Calls, "{args:?}");
        }
        assert_eq!(once(&["gc", "--force"]), MachineUse::Verb);
        assert_eq!(once(&["rebuild", "--all"]), MachineUse::Verb);
        assert_eq!(once(&["start", "--all", "-d"]), MachineUse::Verb);
        assert_eq!(once(&["port", "--service", "redis", "6379"]), MachineUse::Port);
        assert_eq!(once(&["port", "--service", "redis"]), MachineUse::Port);
        assert_eq!(once(&["port", "web", "3000"]), MachineUse::Named);
        assert_eq!(once(&["port", "web", "--service", "db", "5432"]), MachineUse::Named);
    }

    #[test]
    fn every_machine_command_is_a_call_a_stream_or_refused() {
        use calls::{Refused, Use};
        let nameless = |args: &[&str]| (machine_use(Some(&command(args))), calls::use_of(&command(args)));
        assert_eq!(nameless(&["ls"]), (MachineUse::Calls, Use::Ls { json: false }));
        assert_eq!(nameless(&["ps"]), (MachineUse::Calls, Use::Ps { all: false, json: false }));
        assert_eq!(nameless(&["service", "ls"]), (MachineUse::Calls, Use::ServiceLs { json: false }));
        assert_eq!(nameless(&["gc"]), (MachineUse::Verb, Use::Link));
        assert_eq!(nameless(&["port", "--service", "redis", "6379"]), (MachineUse::Port, Use::Link));

        let named = |args: &[&str]| calls::use_of(&command(args));
        assert_eq!(named(&["logs", "box/web"]), Use::Logs { lines: 50 });
        assert_eq!(named(&["logs", "--build", "box/web"]), Use::BuildLog { follow: false });
        assert_eq!(named(&["logs", "--build", "-f", "box/web"]), Use::BuildLog { follow: true });
        assert_eq!(named(&["inspect", "box/web"]), Use::Inspect { json: false });
        assert_eq!(named(&["done", "box/web"]), Use::Done(true));
        assert_eq!(named(&["undone", "box/web"]), Use::Done(false));
        assert_eq!(named(&["rename", "box/web", "x"]), Use::Rename("x".into()));
        assert_eq!(named(&["profile", "box/web", "work"]), Use::Profile(Some("work".into())));
        assert_eq!(named(&["profile", "box/web"]), Use::Profile(None));
        assert_eq!(
            plan_of(&["profile", "box/web", "work"], None, &["box"]).unwrap(),
            Plan::Resolve(Where::Machine("box".into()), "web".into())
        );
        assert_eq!(plan_of(&["profile", "@/web"], None, &["box"]).unwrap(), Plan::HereAs("web".into()));
        assert!(plan_of(&["profile", "web"], Some("box"), &["box"]).is_err(), "qualify the name instead");
        assert_eq!(named(&["vscode", "box/web"]), Use::Refused(Refused::Vscode));
        let ls = command(&["exec", "box/web", "--", "ls"]);
        assert_eq!(named(&["exec", "box/web", "--", "ls"]), Use::Link);
        assert_eq!(reconnect_session(&ls, false, || ID.into()).unwrap(), None);
        assert_eq!(
            pipe_mode(&ls, false).unwrap(),
            Some(pty_client::Mode::Pipe { argv: ms(&["ls"]), interactive: false }),
            "a non-tty exec is a piped `PTY`"
        );
    }

    fn entry() -> Entry {
        Entry { roots: vec![PathBuf::from("/r")], ..Entry::ssh("box", "me@box") }
    }

    #[test]
    fn a_re_runs_lookup_reports_the_agent_when_absolute() {
        assert_eq!(info_params("box", Some("/tmp/agent.sock".into())), json!({"name": "box", "agent": "/tmp/agent.sock"}));
        assert_eq!(info_params("box", Some("rel.sock".into())), json!({"name": "box"}));
        assert_eq!(info_params("box", None), json!({"name": "box"}));
    }

    #[test]
    fn only_a_foreign_link_socket_asks_for_inbound_machines() {
        let dir = Path::new("/run/devsandbox");
        let files = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let own = files(&["serve.sock", "fleet-box.sock", "agent-link-box.sock"]);
        assert!(!foreign_link_sockets(dir, &own, &ms(&["box"])), "box's own");
        assert!(foreign_link_sockets(dir, &own, &[]), "box isn't registered");
        assert!(!foreign_link_sockets(dir, &files(&["serve.sock", "fleet.sock"]), &[]), "no machine's");
        let with_lap = [own, files(&["fleet-lap.sock"])].concat();
        assert!(foreign_link_sockets(dir, &with_lap, &ms(&["box"])), "lap's link is up here");
        assert!(!foreign_link_sockets(dir, &with_lap, &ms(&["box", "lap"])));
        let routed = [files(&["serve.sock", "fleet-box.sock"]), files(&["route-b.sock"])].concat();
        assert!(foreign_link_sockets(dir, &routed, &ms(&["box"])), "b is routed: ask the daemon");
    }

    #[test]
    fn port_routes_carry_the_split_ports() {
        let Routed::Port { root, name, service, ports, .. } =
            routed_port(command(&["port", "--service", "redis", "6379", "7000:6380"]), entry(), "/r".into(), None).unwrap()
        else {
            panic!("not a port route")
        };
        assert_eq!(
            (root, name, service, ports),
            (PathBuf::from("/r"), None, Some("redis".into()), ms(&["6379", "7000:6380"])),
            "a nameless one's port comes out of `name`"
        );
        let Routed::Port { name, service, ports, entry: e, .. } =
            routed_port(command(&["port", "box/web", "--service", "db", "5432"]), entry(), "/r".into(), Some("web-2".into())).unwrap()
        else {
            panic!("not a port route")
        };
        assert_eq!(
            (name, service, ports, e.name),
            (Some("web-2".into()), Some("db".into()), ms(&["5432"]), "box".to_string()),
            "a resolved instance keeps the ports as given"
        );
    }

    #[test]
    fn root_bound_commands_list_once_per_root() {
        let roots = vec![PathBuf::from("/r/a"), PathBuf::from("/r/b b")];
        assert_eq!(root_banners("box", &roots, false).unwrap(), ["==> box:/r/a", "==> box:/r/b b"]);
        let e = root_banners("box", &roots, true).unwrap_err().to_string();
        assert!(e.contains("/r/a, /r/b b"), "{e}");
        assert_eq!(root_banners("box", &roots[..1], true).unwrap().len(), 1);
        assert!(root_banners("box", &[], false).is_err());
    }

    #[test]
    fn service_execs_are_one_terminal_never_a_session_nor_a_pipe() {
        let svc = command(&["exec", "box/web", "--service", "db"]);
        assert_eq!(reconnect_session(&svc, true, || ID.into()).unwrap(), None, "no session to reconnect to");
        assert_eq!(pipe_mode(&svc, false).unwrap(), None);
        assert_eq!(service_mode(&svc), Some(pty_client::Mode::Service { name: "db".into(), argv: vec![] }));
        let psql = command(&["exec", "-it", "box/web", "--service", "db", "psql", "-l"]);
        assert_eq!(service_mode(&psql), Some(pty_client::Mode::Service { name: "db".into(), argv: ms(&["psql", "-l"]) }));
        assert_eq!(reconnect_session(&psql, true, || ID.into()).unwrap(), None);
        assert_eq!(service_mode(&command(&["exec", "box/web"])), None);
        assert_eq!(calls::use_of(&svc), calls::Use::Link);
    }

    const ID: &str = "1790000000-a1b2";

    #[test]
    fn a_tab_dials_resolve_failure_is_a_lost_link() {
        let again = command(&["exec", "--reserve-255", "--attach=1790000000-a1b2", "--", "box/web"]);
        assert!(resolve_lost(true, &again, "failed"), "a 255 to wait out, not the tab's end");
        assert!(!resolve_lost(true, &again, "not-found"), "a name the machine doesn't know still fails");
        assert!(!resolve_lost(true, &again, "denied"), "a refusal isn't an outage");
        assert!(!resolve_lost(false, &again, "failed"), "a bare name isn't one machine's link");
        assert!(!resolve_lost(true, &command(&["exec", "box/web"]), "failed"), "not a tab's dial");
    }

    #[test]
    fn reconnect_retries_lost_connections_only() {
        let long = CONNECTED_AFTER;
        let short = Duration::from_millis(200);
        assert_eq!(
            Reconnect::default().after(255, short),
            Next::Done { code: 255, gone: false },
            "a first dial refused at once (bad host, auth): no loop"
        );
        assert_eq!(Reconnect::default().after(0, short), Next::Done { code: 0, gone: false }, "the program's code, whatever ran: done");
        assert_eq!(Reconnect::default().after(254, long), Next::Done { code: 254, gone: false });
        assert_eq!(Reconnect::default().after(1, long), Next::Done { code: 1, gone: false });

        let mut r = Reconnect::default();
        assert_eq!(r.after(255, long), Next::Retry { wait: Duration::from_secs(1), attempt: 1 });
        let re_dials_of_one_outage_failing_fast: Vec<Next> = (0..6).map(|_| r.after(255, short)).collect();
        let secs = [2, 4, 8, 10, 10, 10];
        for (i, (next, s)) in re_dials_of_one_outage_failing_fast.into_iter().zip(secs).enumerate() {
            assert_eq!(next, Next::Retry { wait: Duration::from_secs(s), attempt: i as u32 + 2 }, "the counter and the wait grow");
        }
        assert_eq!(r.after(255, long), Next::Retry { wait: Duration::from_secs(1), attempt: 1 }, "connected again, then lost: a new outage");
        assert_eq!(r.clone().after(NO_SESSION_EXIT, short), Next::Done { code: 250, gone: true }, "the session is gone");
        assert_eq!(r.clone().after(1, short), Next::Done { code: 1, gone: false }, "the program ended");
        assert_eq!(r.clone().after(252, short), Next::Done { code: 252, gone: false }, "another devsbd's session: there, not gone");
        assert_eq!(backoff(1000), BACKOFF_CAP);
        assert_eq!(retry_note(1), "connection lost, reconnecting… (Ctrl-C to stop)");
        assert_eq!(retry_note(3), "reconnecting… (attempt 3)");
    }

    #[test]
    fn only_tty_execs_get_a_session_to_reconnect_to_keeping_a_given_id() {
        let mint = || ID.to_string();
        let rs = |args: &[&str], terminal| reconnect_session(&command(args), terminal, mint).unwrap();
        assert_eq!(rs(&["exec", "box/web"], true).as_deref(), Some(ID), "the shell on a terminal");
        assert_eq!(rs(&["exec", "box/web"], false), None, "piped: no tty");
        assert_eq!(rs(&["exec", "-i", "box/web"], true), None, "explicit flags as given");
        assert_eq!(rs(&["exec", "-t", "box/web"], false).as_deref(), Some(ID));
        assert_eq!(rs(&["exec", "box/web", "zidane"], true).as_deref(), Some(ID), "a command on a terminal too");
        assert_eq!(rs(&["exec", "box/web", "zidane"], false), None);
        assert_eq!(rs(&["exec", "-i", "box/web", "zidane"], true), None, "explicit flags as given");
        assert_eq!(rs(&["exec", "-it", "box/web", "zidane"], true).as_deref(), Some(ID));
        assert_eq!(rs(&["exec", "--session", "1790000000-0000", "box/web"], true).as_deref(), Some("1790000000-0000"));
        assert_eq!(rs(&["exec", "box/web", "--attach"], true), None);
        assert_eq!(rs(&["exec", "box/web", "--sessions"], true), None);
        assert_eq!(rs(&["exec", "box/web", "--end", ID], true), None, "an end is no session of its own");
        assert_eq!(rs(&["logs", "box/web"], true), None);
        assert!(reconnect_session(&command(&["exec", "--session", "nope", "box/web"]), true, mint).is_err());
    }

    #[test]
    fn non_tty_execs_are_piped_as_a_local_exec_decides() {
        use pty_client::Mode::Pipe;
        let pm = |args: &[&str], terminal| pipe_mode(&command(args), terminal).unwrap();
        let shell: Vec<String> = crate::commands::exec::SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()).collect();
        assert_eq!(pm(&["exec", "box/web", "ls"], false), Some(Pipe { argv: ms(&["ls"]), interactive: false }));
        assert_eq!(pm(&["exec", "box/web", "ls"], true), None, "a command on a terminal: a session");
        assert_eq!(pm(&["exec", "-i", "box/web", "ls"], true), Some(Pipe { argv: ms(&["ls"]), interactive: true }), "explicit -i: no tty");
        assert_eq!(pm(&["exec", "-i", "box/web", "cat"], false), Some(Pipe { argv: ms(&["cat"]), interactive: true }));
        assert_eq!(pm(&["exec", "box/web"], false), Some(Pipe { argv: shell.clone(), interactive: true }), "the shell keeps stdin");
        assert_eq!(pm(&["exec", "-i", "box/web"], true), Some(Pipe { argv: shell.clone(), interactive: true }), "explicit -i: no tty");
        assert_eq!(pm(&["exec", "box/web"], true), None, "the shell on a terminal: a session");
        assert_eq!(pm(&["exec", "-t", "box/web", "ls"], false), None);
        let new = |argv: &[String]| crate::commands::exec::session_new_command("1790000000-0000", argv);
        assert_eq!(
            pm(&["exec", "--session", "1790000000-0000", "box/web", "ls"], false),
            Some(Pipe { argv: new(&ms(&["ls"])), interactive: false })
        );
        assert_eq!(pm(&["exec", "--session", "1790000000-0000", "box/web"], false), Some(Pipe { argv: new(&shell), interactive: true }));
        assert_eq!(pm(&["exec", "--session", "1790000000-0000", "box/web"], true), None, "a tty: the reconnecting session");
        assert!(pipe_mode(&command(&["exec", "--session", "nope", "box/web", "ls"]), false).is_err());
        assert_eq!(pm(&["exec", "box/web", "--attach"], false), None);
        assert_eq!(pm(&["exec", "box/web", "--sessions"], false), None);
        assert_eq!(pm(&["exec", "box/web", "--end", ID], false), None, "never dialed");
        assert_eq!(pm(&["logs", "box/web"], false), None);
    }

    #[test]
    fn attaches_without_a_terminal_are_piped_stdin_kept() {
        assert_eq!(attach_mode(ID.into(), true), pty_client::Mode::Session { id: ID.into(), create: None });
        let piped = pty_client::Mode::Pipe { argv: crate::commands::exec::session_attach_command(ID), interactive: true };
        assert_eq!(attach_mode(ID.into(), false), piped);
    }

    #[test]
    fn end_is_a_sessions_rm_call() {
        use crate::serve::proto::{ErrorBody, Response};
        let run = |args: &[&str], answer: Option<&str>| {
            let mut calls: Vec<(String, Value)> = Vec::new();
            let r = session_exec(
                &command(args),
                &mut |method, params| {
                    calls.push((method.to_string(), params));
                    Ok(match answer {
                        None => Response { id: None, result: Some(json!({})), error: None },
                        Some(why) => Response {
                            id: None,
                            result: None,
                            error: Some(ErrorBody { code: "failed".into(), message: why.into(), data: Default::default() }),
                        },
                    })
                },
                "box",
                "web",
                Path::new("/r/cfg"),
                true,
            );
            (r, calls)
        };
        let (r, calls) = run(&["exec", "box/web", "--end", ID], None);
        assert_eq!(r.unwrap(), Some(SessionExec::Done));
        assert_eq!(calls, [("sessions.rm".to_string(), json!({"root": "/r/cfg", "instance": "web", "id": ID, "machine": "box"}))]);
        let (r, _) = run(&["exec", "box/web", "--end", ID], Some("no session `1790000000-a1b2`"));
        assert_eq!(r.unwrap_err().to_string(), "`box/web`: no session `1790000000-a1b2`");
        let (r, calls) = run(&["exec", "box/web", "--end", "nope"], None);
        assert!(r.is_err());
        assert!(calls.is_empty(), "a bad id fails before any call");
        let (r, calls) = run(&["exec", "box/web"], None);
        assert_eq!(r.unwrap(), None);
        assert!(calls.is_empty(), "any other exec makes no call here");
    }

    #[test]
    fn attach_without_an_id_lists_and_chooses() {
        let run = |sessions: Value| {
            let mut calls: Vec<String> = Vec::new();
            let r = session_exec(
                &command(&["exec", "box/web", "--attach"]),
                &mut |method, _| {
                    calls.push(method.to_string());
                    Ok(crate::serve::proto::Response { id: None, result: Some(json!({ "sessions": sessions })), error: None })
                },
                "box",
                "web",
                Path::new("/r/cfg"),
                true,
            );
            (r, calls)
        };
        let (r, calls) = run(json!([format!("{ID} running attached 2026-09-21T10:00:01Z sh"), "1790000000-0001 exited 0 - 2026-09-21T10:00:00Z sh"]));
        assert_eq!(calls, ["sessions.list"]);
        let want = pty_client::Request { root: "/r/cfg".into(), instance: "web".into(), mode: attach_mode(ID.into(), true) };
        assert_eq!(r.unwrap(), Some(SessionExec::Dial(want)), "a lone attached session is dialed (taken over)");
        let (r, _) = run(json!(["1790000000-0001 lost - 2026-09-21T10:00:00Z sh"]));
        assert_eq!(r.unwrap_err().to_string(), "no running session in `box/web` (devsandbox exec box/web --sessions)", "none running");
    }

    #[test]
    fn only_terminal_dials_record_an_attach_so_a_script_never_takes_the_users_opens() {
        assert!(records_attach(&attach_mode(ID.into(), true)));
        assert!(!records_attach(&attach_mode(ID.into(), false)));
        assert!(records_attach(&pty_client::Mode::Session { id: ID.into(), create: Some(vec![]) }));
        assert!(records_attach(&pty_client::Mode::Service { name: "db".into(), argv: vec![] }));
        assert!(!records_attach(&pty_client::Mode::Pipe { argv: vec!["make".into()], interactive: false }));
    }

    #[test]
    fn tty_execs_dial_create_or_attach_then_attach_only() {
        let root = Path::new("/w/fleet/control_plane/cfg");
        let exec = command(&["exec", "-it", "box/web", "zidane", "-c"]);
        let request = |create: Option<Vec<String>>| pty_client::Request {
            root: "/w/fleet/control_plane/cfg".into(),
            instance: "web-2".into(),
            mode: pty_client::Mode::Session { id: ID.into(), create },
        };
        assert_eq!(dials(&exec, "web-2", root, ID).unwrap(), (request(Some(ms(&["zidane", "-c"]))), request(None)));
        let shell = dials(&command(&["exec", "box/web"]), "web-2", root, ID).unwrap();
        assert_eq!(shell, (request(Some(Vec::new())), request(None)));
        assert!(dials(&command(&["logs", "web"]), "web", root, ID).is_err());
    }

    #[test]
    fn a_command_takes_the_machines_default_root() {
        let info = |v: Value| {
            let mut answer = Some(v);
            let call = &mut |_: &str, _| Ok(crate::serve::proto::Response { id: None, result: answer.take(), error: None });
            machine_info(call, "box").unwrap()
        };
        let base = json!({"name": "box", "kind": "ssh", "target": "box", "command": null, "agent": false});
        let with = |extra: Value| {
            let mut v = base.clone();
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            info(v)
        };
        let listed = with(json!({"roots": ["/a", "/t/cfg"], "default_root": "/t/cfg", "listed": true}));
        assert_eq!(listed.root_or_default(None).unwrap(), PathBuf::from("/t/cfg"));
        assert_eq!(listed.root_or_default(Some("/a".into())).unwrap(), PathBuf::from("/a"), "its own root wins");
        assert_eq!(listed.entry.roots, [PathBuf::from("/a"), PathBuf::from("/t/cfg")]);
        let several = with(json!({"roots": ["/a", "/b"], "listed": true}));
        let e = several.root_or_default(None).unwrap_err().to_string();
        assert_eq!(e, "machine `box` has 2 config roots and none is its default: box:/a, box:/b");
        let unlisted = with(json!({"roots": []}));
        let e = unlisted.root_or_default(None).unwrap_err().to_string();
        assert_eq!(e, "machine `box`'s link hasn't listed its roots yet (devsandbox machine ls)");
    }

    #[test]
    fn renaming_and_localizing() {
        let c = renamed(command(&["exec", "web", "ls"]), "web-2".into());
        assert!(matches!(&c, Command::Exec { name: Some(name), command, .. } if name == "web-2" && command == &["ls"]));
        let c = localize(command(&["stop", "@/web"])).unwrap();
        assert!(matches!(&c, Command::Stop { name: Some(n), .. } if n == "web"));
        assert!(matches!(localize(command(&["run", "web"])).unwrap(), Command::Run { sandbox: Some(s), .. } if s == "web"));
        let Err(e) = localize(command(&["rm", "box/web"])) else { panic!("localized") };
        assert!(e.to_string().contains("needs devsandbox serve"), "{e}");
        assert!(matches!(localize(command(&["stop", "--all"])).unwrap(), Command::Stop { name: None, .. }));
    }

    fn found(name: &str, machine: Option<&str>, root: Option<&str>) -> Found {
        Found { name: name.into(), machine: machine.map(Into::into), root: root.map(PathBuf::from), sandbox: None }
    }

    #[test]
    fn resolve_answers_become_matches() {
        assert_eq!(resolve_params(&Where::Any, "w"), json!({"name": "w", "machines": true}));
        assert_eq!(resolve_params(&Where::Machine("a".into()), "w"), json!({"name": "w", "machine": "a"}));
        assert_eq!(resolve_params(&Where::Local, "w"), json!({"name": "w"}));

        let fed = json!({"matches": ["a/w-2", "w-1"], "found": [
            {"name": "w-2", "machine": "a", "root": "/r"}, {"name": "w-1", "machine": null, "root": "/here"}]});
        let f = found_of(fed, &Where::Any).unwrap();
        assert_eq!(f, vec![found("w-2", Some("a"), Some("/r")), found("w-1", None, Some("/here"))]);
        assert_eq!(labels(&f), ["a/w-2", "@/w-1"]);
        let there = json!({"matches": ["w"], "found": [{"name": "w", "machine": null, "root": "/r"}]});
        assert_eq!(
            found_of(there, &Where::Machine("a".into())).unwrap(),
            vec![found("w", Some("a"), Some("/r"))],
            "a machine's own answer: its matches are that machine's"
        );
        let old_daemon_without_found = found_of(json!({"matches": ["w", "w-2"]}), &Where::Any).unwrap();
        assert_eq!(old_daemon_without_found, vec![found("w", None, None), found("w-2", None, None)]);
        assert_eq!(labels(&old_daemon_without_found), ["w", "w-2"], "all local: as today");
    }

    #[test]
    fn several_matches_pick_on_a_tty_else_name_them() {
        let both = || vec![found("w-2", Some("a"), None), found("w-1", None, None)];
        let mut never = |_: &str, _: &[String]| -> Result<usize> { panic!("picked") };
        assert_eq!(choose("w", vec![], false, &mut never).unwrap(), None);
        assert_eq!(choose("w", vec![found("w", None, None)], false, &mut never).unwrap(), Some(found("w", None, None)));
        let e = choose("w", both(), false, &mut never).unwrap_err().to_string();
        assert_eq!(e, "`w` is ambiguous: a/w-2, @/w-1");
        let mut second = |prompt: &str, options: &[String]| {
            assert_eq!((prompt, options), ("`w` matches multiple instances", &ms(&["a/w-2", "@/w-1"])[..]));
            Ok(1)
        };
        assert_eq!(choose("w", both(), true, &mut second).unwrap(), Some(found("w-1", None, None)));
    }
}
