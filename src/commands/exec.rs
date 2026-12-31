//! `devsandbox exec`: a command, the login shell or a session (`--attach`,
//! `--sessions`, `--end`) in an instance, or a command in a service container.
//! The argv builders ([`exec_argv_with`], [`ExecContext`],
//! [`ssh_auth_sock_env`], [`SHELL_FALLBACK_CMD`]) are shared with the
//! dashboard's integrated terminal, lifecycle execs and fleet `PTY` sessions
//! so they can't drift; the ssh-agent decision is a pure function of a
//! probed `host_agent`, so tests need no env mutation
//! (docs/architecture/helper/ssh-agent.md).
//!
//! A session id is `valid_run_id`-shaped so a name sort is start order; its
//! hex is std's per-process random hash, since a collision would attach to
//! the other session (docs/architecture/helper/in-container.md, *Sessions*).
//! A tty exec records this host as the instance's attachment (its opens come
//! here); a non-tty one (a script, cron, an agent) records nothing, so it
//! can't take a user's opens away. The ssh-agent relay ([`AgentRelay`])
//! never fails the command; its failures go to stderr after the command, so
//! stdout stays clean for `run --json`. `--reserve-255` (the reconnect loops
//! over ssh) reports a program's 255 as 254, so 255 only ever means ssh.

use std::io::IsTerminal;

use anyhow::{bail, Context, Result};

use super::resolve_instance;
use crate::devsbd::control::valid_run_id;
use crate::host_terminals::Elsewhere;
use crate::runtime::procs::{parse_session, Session};
use crate::runtime::ContainerRef;
use crate::state::{Instance, State};

pub const SHELL_FALLBACK_CMD: [&str; 3] = [
    "sh",
    "-lc",
    "command -v zsh >/dev/null 2>&1 && exec zsh -l; command -v bash >/dev/null 2>&1 && exec bash -l; exec sh -l",
];

pub enum Exec<'a> {
    Run { interactive: bool, tty: bool, command: &'a [String], session: Option<&'a str> },
    Attach(Option<&'a str>),
    Sessions,
    End(&'a str),
    Service { service: &'a str, command: &'a [String] },
}

pub fn exec(name: &str, what: Exec, from: Option<Elsewhere>, reserve_255: bool) -> Result<()> {
    std::process::exit(reported_code(exec_status(name, what, from)?, reserve_255));
}

pub(crate) fn reported_code(code: i32, reserve_255: bool) -> i32 {
    if reserve_255 && code == 255 { 254 } else { code }
}

pub fn exec_status(name: &str, what: Exec, from: Option<Elsewhere>) -> Result<i32> {
    let state = State::load()?;
    let key = resolve_instance(&state, name)?;
    let instance = state.instances.get(&key).expect("key came from state");
    let stdin_tty = std::io::stdin().is_terminal();
    let terminal = stdin_tty && std::io::stdout().is_terminal();
    let Some(container) = instance.container_ref() else {
        crate::host_terminals::enter(&key, instance, from)?;
        return on_host(&key, instance, what, from, stdin_tty, terminal);
    };
    if let Some(why) = super::no_container_yet(&key, instance.phase_view().as_ref()) {
        bail!("{why}");
    }
    let helper = instance.devsbd_arch.is_some();
    let rt = container.backend();

    match what {
        Exec::Service { service, command } => {
            if !stdin_tty {
                bail!("`exec --service` opens a terminal in the service's container: it needs a TTY");
            }
            let container = instance_service_container(&key, instance, &state, service)?;
            if !super::services::container_running(container.backend(), &container.name) {
                bail!("service `{service}` of `{key}` isn't running ({container})");
            }
            #[cfg(unix)]
            let _attach = crate::serve::client::attach_hold(&instance.instance_id, None);
            container.backend().run_inherit(&refs(&service_exec_argv(&container.name, command)))
        }
        Exec::Sessions => {
            if !helper {
                bail!("`{key}` has no devsbd helper, so no sessions");
            }
            let listing = rt.output(&refs(&session_argv(&container.name, instance, &["ls"])))?;
            if listing.is_empty() {
                eprintln!("{}", crate::style::Style::stderr().dim(&format!("no sessions in `{key}`")));
            } else {
                print!("{listing}");
            }
            Ok(0)
        }
        Exec::End(id) => {
            let id = checked_session_id(id)?;
            if !helper {
                bail!("`{key}` has no devsbd helper, so no sessions");
            }
            let argv = session_argv(&container.name, instance, &["rm", id]);
            let out = rt
                .command()
                .args(&argv)
                .stdin(std::process::Stdio::null())
                .output()
                .with_context(|| format!("failed to run {} (is it installed?)", rt.name()))?;
            ended(&key, id, out.status.code().unwrap_or(1), &String::from_utf8_lossy(&out.stderr))?;
            println!("{}", crate::style::Style::stdout().ok(&format!("ended session {id} in {key}")));
            Ok(0)
        }
        Exec::Attach(id) => {
            if !helper {
                bail!("`{key}` has no devsbd helper, so no sessions to attach to");
            }
            let id = match id {
                Some(id) => checked_session_id(id)?.to_string(),
                None => {
                    let listing = rt.output(&refs(&session_argv(&container.name, instance, &["ls"])))?;
                    choose_session(&key, &listing, stdin_tty, &mut |prompt, options| super::pick(prompt, options))?
                }
            };
            let (interactive, tty) = shell_flags(false, false, stdin_tty);
            run_in(&key, instance, &container, interactive, tty, &session_attach_command(&id))
        }
        Exec::Run { interactive, tty, command, session } => {
            if let Some(id) = session {
                checked_session_id(id)?;
            }
            let shell: Vec<String>;
            let (command, interactive, tty) = if command.is_empty() {
                shell = SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()).collect();
                let (i, t) = shell_flags(interactive, tty, stdin_tty);
                (shell.as_slice(), i, t)
            } else {
                let (i, t) = command_flags(interactive, tty, terminal);
                (command, i, t)
            };
            let wrapped = session_for(helper, tty, session, || mint_session_id(Instance::now()))
                .map(|id| session_new_command(&id, command));
            run_in(&key, instance, &container, interactive, tty, wrapped.as_deref().unwrap_or(command))
        }
    }
}

#[cfg(unix)]
fn on_host(key: &str, instance: &Instance, what: Exec, from: Option<Elsewhere>, stdin_tty: bool, terminal: bool) -> Result<i32> {
    super::run::host_session::exec(key, instance, what, from, stdin_tty, terminal)
}

#[cfg(not(unix))]
fn on_host(key: &str, instance: &Instance, what: Exec, _: Option<Elsewhere>, _: bool, _: bool) -> Result<i32> {
    match what {
        Exec::Run { command, session: None, .. } => super::run::host::exec(key, instance, command),
        _ => bail!("sessions on Windows: {}", crate::NOT_SUPPORTED_YET),
    }
}

fn instance_service_container(key: &str, instance: &Instance, state: &State, service: &str) -> Result<ContainerRef> {
    let Some(dir) = instance.config_dir.as_deref() else {
        bail!("`{key}` has no config root recorded, so its services can't be found");
    };
    let config = crate::config::Config::load(dir)?;
    let project = super::services::project_id(dir)?;
    super::port::service_container_for(&config, state, &project, key, service).map_err(anyhow::Error::msg)
}

fn service_exec_argv(container: &str, command: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["exec", "-i", "-t", container].map(String::from).to_vec();
    if command.is_empty() {
        args.extend(SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()));
    } else {
        args.extend(command.iter().cloned());
    }
    args
}

fn refs(args: &[String]) -> Vec<&str> {
    args.iter().map(String::as_str).collect()
}

fn run_in(key: &str, instance: &Instance, container: &ContainerRef, interactive: bool, tty: bool, command: &[String]) -> Result<i32> {
    let host_agent = crate::devsbd::relay_mode(instance) && has_host_agent();
    #[cfg(unix)]
    let relay = host_agent.then(|| AgentRelay::start(key));
    #[cfg(unix)]
    let _attach = tty.then(|| crate::serve::client::attach_hold(&instance.instance_id, None)).flatten();
    let args = exec_argv_with(&container.name, instance, interactive, tty, command, host_agent);
    let code = container.backend().run_inherit(&refs(&args))?;
    #[cfg(unix)]
    if let Some(relay) = relay {
        relay.finish(&container.name);
    }
    Ok(code)
}

#[cfg(unix)]
pub(crate) struct AgentRelay(std::thread::JoinHandle<Result<crate::serve::client::Conn>>);

#[cfg(unix)]
const LIFECYCLE_RELAY_WAIT: std::time::Duration = std::time::Duration::from_secs(12);

#[cfg(unix)]
fn relay_note(ready: Option<crate::devsbd::bridge::Readiness>) -> Option<String> {
    match ready {
        None => None,
        Some(r) if r.ready => None,
        Some(r) => Some(r.error.unwrap_or_else(|| "the bridge isn't ready".into())),
    }
}

#[cfg(unix)]
impl AgentRelay {
    pub(crate) fn start(key: &str) -> AgentRelay {
        let key = key.to_string();
        AgentRelay(std::thread::spawn(move || {
            let agent = crate::devsbd::bridge::own_agent();
            crate::serve::client::ensure_bridge(&key, agent.as_deref(), None).map(|(conn, _)| conn)
        }))
    }

    pub(crate) fn ready(key: &str, container: &str) -> Option<crate::serve::client::Conn> {
        let agent = crate::devsbd::bridge::own_agent();
        let (conn, note) = Self::wait(key, agent.as_deref());
        if let Some(why) = note {
            crate::note!("ssh-agent relay unavailable in `{container}`: {why}");
        }
        conn
    }

    pub(crate) fn wait(
        key: &str,
        agent: Option<&std::path::Path>,
    ) -> (Option<crate::serve::client::Conn>, Option<String>) {
        match crate::serve::client::ensure_bridge(key, agent, Some(LIFECYCLE_RELAY_WAIT)) {
            Ok((conn, ready)) => (Some(conn), relay_note(ready)),
            Err(e) => (None, Some(format!("{e:#}"))),
        }
    }

    pub(crate) fn wait_in_daemon(key: &str) -> Option<String> {
        let dir = match crate::serve::endpoint::socket_dir() {
            Ok(dir) => dir,
            Err(e) => return Some(format!("{e:#}")),
        };
        match crate::serve::client::ensure_bridge_running(&dir, key, None, Some(LIFECYCLE_RELAY_WAIT)) {
            Ok(Some((_conn, ready))) => relay_note(ready),
            Ok(None) => Some("devsandbox serve is exiting".into()),
            Err(e) => Some(format!("{e:#}")),
        }
    }

    pub(crate) fn finish(self, container: &str) {
        let result = self.0.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the request panicked")));
        if let Err(e) = result {
            crate::note!("ssh-agent relay unavailable in `{container}`: {e:#}");
        }
    }
}

pub(crate) fn shell_flags(interactive: bool, tty: bool, stdin_tty: bool) -> (bool, bool) {
    if interactive || tty {
        (interactive, tty)
    } else {
        (true, stdin_tty)
    }
}

pub(crate) fn command_flags(interactive: bool, tty: bool, terminal: bool) -> (bool, bool) {
    if interactive || tty { (interactive, tty) } else { (terminal, terminal) }
}

fn session_for(helper: bool, tty: bool, requested: Option<&str>, mint: impl FnOnce() -> String) -> Option<String> {
    match requested {
        _ if !helper => None,
        Some(id) => Some(id.to_string()),
        None => tty.then(mint),
    }
}

pub(crate) fn session_new_command(id: &str, command: &[String]) -> Vec<String> {
    let head = [crate::devsbd::BIN, "session", "new", "--id", id, "--"];
    head.iter().map(|s| s.to_string()).chain(command.iter().cloned()).collect()
}

pub(crate) fn session_attach_command(id: &str) -> Vec<String> {
    [crate::devsbd::BIN, "session", "attach", id].iter().map(|s| s.to_string()).collect()
}

fn session_argv(container: &str, instance: &Instance, args: &[&str]) -> Vec<String> {
    let command: Vec<String> =
        [crate::devsbd::BIN, "session"].iter().chain(args).map(|s| s.to_string()).collect();
    exec_argv_with(container, instance, false, false, &command, false)
}

pub(crate) const NO_SESSION_EXIT: i32 = 250;

fn ended(key: &str, id: &str, code: i32, stderr: &str) -> Result<()> {
    match code {
        0 => Ok(()),
        NO_SESSION_EXIT => bail!("no session {id} in {key} (devsandbox exec {key} --sessions)"),
        _ => {
            let why = stderr.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("non-zero exit");
            bail!("ending session {id} in {key} failed (exit {code}): {why}")
        }
    }
}

pub(crate) fn mint_session_id(now: u64) -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now);
    h.write_u32(std::process::id());
    format!("{now:010}-{:04x}", h.finish() as u16)
}

pub(crate) fn checked_session_id(id: &str) -> Result<&str> {
    if !valid_run_id(id) {
        bail!("bad session id `{id}` (expected <unix secs:010>-<4 hex>, see --sessions)");
    }
    Ok(id)
}

pub(crate) fn attach_candidates(listing: &str) -> Vec<(Session, &str)> {
    let mut running: Vec<(Session, &str)> = listing
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| (parse_session(line), line))
        .filter(|(s, _)| s.running())
        .collect();
    running.sort_by_key(|(s, _)| s.attached);
    if running.iter().filter(|(s, _)| !s.attached).count() == 1 {
        running.truncate(1);
    }
    running
}

pub(crate) fn choose_session(
    key: &str,
    listing: &str,
    tty: bool,
    pick: &mut dyn FnMut(&str, &[&str]) -> Result<usize>,
) -> Result<String> {
    let found = attach_candidates(listing);
    match found.as_slice() {
        [] => bail!("no running session in `{key}` (devsandbox exec {key} --sessions)"),
        [(s, _)] => Ok(s.id.clone()),
        _ if tty => {
            let lines: Vec<&str> = found.iter().map(|(_, line)| *line).collect();
            let i = pick(&format!("`{key}`: attach to a session (an attached one is taken over)"), &lines)?;
            Ok(found[i].0.id.clone())
        }
        _ => {
            let ids: Vec<String> = found
                .iter()
                .map(|(s, _)| format!("{} ({})", s.id, if s.attached { "attached" } else { "detached" }))
                .collect();
            bail!("`{key}` has several running sessions, pick one with --attach <id>: {}", ids.join(", "))
        }
    }
}

pub fn exec_argv(
    container: &str,
    instance: &Instance,
    interactive: bool,
    tty: bool,
    command: &[String],
) -> Vec<String> {
    let host_agent = crate::devsbd::relay_mode(instance) && has_host_agent();
    exec_argv_with(container, instance, interactive, tty, command, host_agent)
}

#[cfg(unix)]
pub(crate) fn has_host_agent() -> bool {
    crate::devsbd::bridge::has_host_agent()
}
#[cfg(not(unix))]
pub(crate) fn has_host_agent() -> bool {
    false
}

pub(crate) fn ssh_auth_sock_env(instance: &Instance, host_agent: bool) -> Option<&str> {
    match &instance.ssh_auth_sock {
        Some(sock) => Some(sock.as_str()),
        None if crate::devsbd::relay_mode(instance) && host_agent => {
            Some(crate::commands::run::SSH_AGENT_TARGET)
        }
        None => None,
    }
}

pub(crate) struct ExecContext<'a> {
    pub cwd: &'a str,
    pub user: Option<&'a str>,
    pub env: Vec<(String, String)>,
}

pub(crate) fn exec_context(instance: &Instance, host_agent: bool) -> ExecContext<'_> {
    let mut env: Vec<(String, String)> = instance.exec_env().into_iter().collect();
    if let Some(sock) = ssh_auth_sock_env(instance, host_agent) {
        env.push(("SSH_AUTH_SOCK".into(), sock.to_string()));
    }
    ExecContext { cwd: &instance.workspace, user: instance.remote_user.as_deref(), env }
}

pub(crate) fn exec_argv_with(
    container: &str,
    instance: &Instance,
    interactive: bool,
    tty: bool,
    command: &[String],
    host_agent: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into()];
    if interactive {
        args.push("-i".into());
    }
    if tty {
        args.push("-t".into());
    }
    let ctx = exec_context(instance, host_agent);
    args.extend(["-w".into(), ctx.cwd.to_string()]);
    if let Some(user) = ctx.user {
        args.push("-u".into());
        args.push(user.to_string());
    }
    for (key, value) in &ctx.env {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    args.push(container.to_string());
    args.extend(crate::runtime::EXEC_UMASK.map(String::from));
    args.extend(command.iter().cloned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn instance() -> Instance {
        Instance {
            sandbox: "repository-1".into(),
            instance_id: "repo-abc1".into(),
            project: "abc12345".into(),
            container: "devsandbox-repo-abc1".into(),
            runtime: None,
            services_on: None,
            folder: PathBuf::from("/home/u/repository-1"),
            base_folder: PathBuf::from("/home/u/repository-1"),
            checkout: None,
            worktree: None,
            branch: None,
            branch_created: true,
            folders: Vec::new(),
            shell_history: None,
            workspace: "/workspaces/repository-1".into(),
            workspace_file: None,
            remote_env: BTreeMap::new(),
            remote_user: None,
            home: None,
            browser_sandbox: None,
            tool_env: Default::default(),
            ssh_auth_sock: None,
            devsbd_arch: None,
            devsbd_error: None,
            volumes: Vec::new(),
            bind_dirs: Vec::new(),
            dispatcher: None,
            profile: None,
            placement: None,
            config_dir: None,
            extra_env: Default::default(),
            forwarded_ports: Default::default(),
            ports: Default::default(),
            done: None,
            incarnation: None,
            intercept: None,
            claims: Vec::new(),
            endpoints: Vec::new(),
            os_sandbox: Default::default(),
            progress: None,
            github_repos: Vec::new(),
            resend: None,
            placer_access: None,
            build_notes: Vec::new(),
            git_env: Default::default(),
            created_unix: 0,
        }
    }

    #[test]
    fn a_service_terminal_is_the_dashboards_service_tab() {
        let shell: Vec<String> = SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()).collect();
        let argv = service_exec_argv("devsandbox-svc-p-db", &[]);
        assert_eq!(argv[..4], ["exec", "-i", "-t", "devsandbox-svc-p-db"]);
        assert_eq!(argv[4..], shell);
        assert_eq!(service_exec_argv("c", &["psql".into()]), ["exec", "-i", "-t", "c", "psql"]);
    }

    fn unwrapped(mut argv: Vec<String>) -> Vec<String> {
        let at = argv.iter().position(|a| a == "devsandbox-repo-abc1").unwrap() + 1;
        assert_eq!(argv[at..at + 4], crate::runtime::EXEC_UMASK);
        argv.drain(at..at + 4);
        argv
    }

    #[test]
    fn argv_minimal() {
        let inst = instance();
        assert_eq!(
            exec_argv_with("devsandbox-repo-abc1", &inst, false, false, &["ls".into()], false),
            vec![
                "exec",
                "-w",
                "/workspaces/repository-1",
                "devsandbox-repo-abc1",
                crate::runtime::SH,
                "-c",
                "umask 022 && exec \"$@\"",
                "sh",
                "ls",
            ]
        );
    }

    #[test]
    fn argv_flag_ordering() {
        let mut inst = instance();
        inst.remote_user = Some("vscode".into());
        inst.remote_env.insert("FOO".into(), "bar".into());
        inst.remote_env.insert("BAZ".into(), "qux".into());
        assert_eq!(
            unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, true, true, &["bash".into(), "-l".into()], false)),
            vec![
                "exec",
                "-i",
                "-t",
                "-w",
                "/workspaces/repository-1",
                "-u",
                "vscode",
                "-e",
                "BAZ=qux",
                "-e",
                "FOO=bar",
                "devsandbox-repo-abc1",
                "bash",
                "-l",
            ]
        );
    }

    #[test]
    fn argv_includes_extra_env_over_remote_env() {
        let mut inst = instance();
        inst.remote_env.insert("FOO".into(), "remote".into());
        inst.remote_env.insert("BAZ".into(), "qux".into());
        inst.extra_env.insert("FOO".into(), "extra".into());
        inst.extra_env.insert("PR".into(), "42".into());
        assert_eq!(
            unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, false, false, &["ls".into()], false)),
            vec![
                "exec",
                "-w",
                "/workspaces/repository-1",
                "-e",
                "BAZ=qux",
                "-e",
                "FOO=extra",
                "-e",
                "PR=42",
                "devsandbox-repo-abc1",
                "ls",
            ]
        );
    }

    #[test]
    fn argv_ssh_auth_sock() {
        let mut inst = instance();
        inst.remote_env.insert("FOO".into(), "bar".into());
        inst.ssh_auth_sock = Some("/run/devsandbox/ssh-agent.sock".into());
        assert_eq!(
            unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, false, false, &["ls".into()], false)),
            vec![
                "exec",
                "-w",
                "/workspaces/repository-1",
                "-e",
                "FOO=bar",
                "-e",
                "SSH_AUTH_SOCK=/run/devsandbox/ssh-agent.sock",
                "devsandbox-repo-abc1",
                "ls",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn argv_relay_injects_only_with_host_agent() {
        let mut inst = instance();
        inst.devsbd_arch = Some(crate::devsbd::Arch::X86_64);
        assert_eq!(
            unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, false, false, &["ls".into()], true)),
            vec![
                "exec",
                "-w",
                "/workspaces/repository-1",
                "-e",
                "SSH_AUTH_SOCK=/run/devsandbox/ssh-agent.sock",
                "devsandbox-repo-abc1",
                "ls",
            ]
        );
        assert_eq!(
            unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, false, false, &["ls".into()], false)),
            vec!["exec", "-w", "/workspaces/repository-1", "devsandbox-repo-abc1", "ls"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn relay_note_only_for_a_relay_known_not_ready() {
        use crate::devsbd::bridge::Readiness;
        assert_eq!(relay_note(None), None, "older daemon: no verdict");
        assert_eq!(relay_note(Some(Readiness { ready: true, error: None })), None);
        let outdated = Readiness { ready: false, error: Some("helper in c is outdated".into()) };
        assert_eq!(relay_note(Some(outdated)).as_deref(), Some("helper in c is outdated"));
        assert_eq!(relay_note(Some(Readiness { ready: false, error: None })).as_deref(), Some("the bridge isn't ready"));
    }

    const ID: &str = "1790000000-a1b2";

    #[test]
    fn session_only_with_the_helper_and_a_tty_or_an_explicit_id() {
        let mint = || ID.to_string();
        let never = || -> String { panic!("minted") };
        assert_eq!(session_for(false, true, None, never), None);
        assert_eq!(session_for(false, true, Some("1790000000-0000"), never), None);
        assert_eq!(session_for(true, false, None, never), None);
        assert_eq!(session_for(true, true, None, mint).as_deref(), Some(ID));
        assert_eq!(session_for(true, false, Some("1790000000-0000"), never).as_deref(), Some("1790000000-0000"));
        assert_eq!(session_for(true, true, Some("1790000000-0000"), never).as_deref(), Some("1790000000-0000"));
    }

    #[test]
    fn session_argv_wraps_the_command_after_the_plain_flags() {
        let mut inst = instance();
        inst.remote_user = Some("vscode".into());
        inst.remote_env.insert("FOO".into(), "bar".into());
        let (i, t) = shell_flags(false, false, true);
        let shell: Vec<String> = SHELL_FALLBACK_CMD.iter().map(|s| s.to_string()).collect();
        let id = session_for(true, t, None, || ID.to_string()).unwrap();
        let argv = unwrapped(exec_argv_with("devsandbox-repo-abc1", &inst, i, t, &session_new_command(&id, &shell), false));
        let mut want: Vec<String> = [
            "exec", "-i", "-t", "-w", "/workspaces/repository-1", "-u", "vscode", "-e", "FOO=bar",
            "devsandbox-repo-abc1", crate::devsbd::BIN, "session", "new", "--id", ID, "--",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        want.extend(shell);
        assert_eq!(argv, want);
        assert_eq!(session_attach_command(ID), [crate::devsbd::BIN, "session", "attach", ID]);
        let plain = ["exec", "-w", "/workspaces/repository-1", "-u", "vscode", "-e", "FOO=bar", "devsandbox-repo-abc1", crate::devsbd::BIN, "session"];
        assert_eq!(unwrapped(session_argv("devsandbox-repo-abc1", &inst, &["ls"])), [&plain[..], &["ls"][..]].concat());
        assert_eq!(unwrapped(session_argv("devsandbox-repo-abc1", &inst, &["rm", ID])), [&plain[..], &["rm", ID][..]].concat());
    }

    #[test]
    fn ending_a_session_reads_the_code() {
        assert!(ended("web", ID, 0, "").is_ok());
        let gone = ended("web", ID, NO_SESSION_EXIT, "devsbd session: no session `x`\n").unwrap_err();
        assert_eq!(gone.to_string(), format!("no session {ID} in web (devsandbox exec web --sessions)"));
        let failed = ended("web", ID, 1, "devsbd session: permission denied\n\n").unwrap_err();
        assert_eq!(failed.to_string(), format!("ending session {ID} in web failed (exit 1): devsbd session: permission denied"));
        assert!(ended("web", ID, 126, "").unwrap_err().to_string().ends_with("(exit 126): non-zero exit"));
    }

    #[test]
    fn minted_ids_are_valid_run_ids() {
        for now in [0, 1_790_000_000, 9_999_999_999] {
            let id = mint_session_id(now);
            assert!(valid_run_id(&id), "{id}");
            assert!(id.starts_with(&format!("{now:010}-")), "{id}");
        }
        assert!(checked_session_id(ID).is_ok());
        for bad in ["", "abc", "1790000000-A1B2", "../../etc", "1790000000-a1b2 "] {
            assert!(checked_session_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn minted_ids_sort_in_start_order() {
        assert!(mint_session_id(9_999) < mint_session_id(10_000));
        assert!(mint_session_id(1_790_000_000) < mint_session_id(1_790_000_001));
    }

    const LISTING: &str = "\
1790000000-0001 exited 0 - 2026-09-21T10:00:00Z sh -lc x
1790000000-0002 running attached 2026-09-21T10:00:01Z zidane
1790000000-0003 running detached 2026-09-21T10:00:02Z claude
1790000000-0004 lost - 2026-09-21T10:00:03Z sh
1790000000-0005 killed 9 - 2026-09-21T10:00:04Z sh
";

    fn candidate_ids(listing: &str) -> Vec<String> {
        attach_candidates(listing).into_iter().map(|(s, _)| s.id).collect()
    }

    const ENDED: &str = "\
1790000000-0001 exited 0 - 2026-09-21T10:00:00Z sh -lc x
1790000000-0004 lost - 2026-09-21T10:00:03Z sh
1790000000-0005 killed 9 - 2026-09-21T10:00:04Z sh
";
    const D3: &str = "1790000000-0003 running detached 2026-09-21T10:00:02Z claude\n";
    const D6: &str = "1790000000-0006 running detached 2026-09-21T10:00:05Z zsh -l\n";
    const A2: &str = "1790000000-0002 running attached 2026-09-21T10:00:01Z zidane\n";
    const A7: &str = "1790000000-0007 running attached 2026-09-21T10:00:06Z sh\n";

    #[test]
    fn attach_candidates_follow_the_rule() {
        let cases: [(String, &[&str]); 7] = [
            (String::new(), &[]),
            (ENDED.to_string(), &[]),
            (LISTING.to_string(), &["1790000000-0003"]),
            (format!("{A2}{ENDED}{D3}{A7}"), &["1790000000-0003"]),
            (format!("{ENDED}{A2}"), &["1790000000-0002"]),
            (format!("{D3}{A2}{D6}"), &["1790000000-0003", "1790000000-0006", "1790000000-0002"]),
            (format!("{A7}{ENDED}{A2}"), &["1790000000-0007", "1790000000-0002"]),
        ];
        for (listing, want) in cases {
            assert_eq!(candidate_ids(&listing), want, "{listing}");
        }
        assert_eq!(attach_candidates(D3)[0].1, D3.trim_end(), "the ls line kept for the pick list");
    }

    #[test]
    fn attach_without_an_id_picks_the_detached_one() {
        let mut never = |_: &str, _: &[&str]| -> Result<usize> { panic!("picked") };
        assert_eq!(choose_session("web", LISTING, false, &mut never).unwrap(), "1790000000-0003");
        assert_eq!(choose_session("web", A2, false, &mut never).unwrap(), "1790000000-0002", "the one attached: taken over");
        let e = choose_session("web", ENDED, true, &mut never).unwrap_err().to_string();
        assert_eq!(e, "no running session in `web` (devsandbox exec web --sessions)");

        let several = format!("{A2}{D3}{D6}");
        let e = choose_session("web", &several, false, &mut never).unwrap_err().to_string();
        assert_eq!(
            e,
            "`web` has several running sessions, pick one with --attach <id>: \
             1790000000-0003 (detached), 1790000000-0006 (detached), 1790000000-0002 (attached)"
        );
        let mut third = |prompt: &str, options: &[&str]| {
            assert_eq!(prompt, "`web`: attach to a session (an attached one is taken over)");
            assert_eq!(options, [D3.trim_end(), D6.trim_end(), A2.trim_end()]);
            Ok(2)
        };
        assert_eq!(choose_session("web", &several, true, &mut third).unwrap(), "1790000000-0002");
        let two_attached = format!("{A2}{A7}");
        let e = choose_session("web", &two_attached, false, &mut never).unwrap_err().to_string();
        assert!(e.ends_with("1790000000-0002 (attached), 1790000000-0007 (attached)"), "{e}");
    }

    #[test]
    fn reserve_255_reports_a_programs_255_as_254() {
        assert_eq!(reported_code(255, true), 254);
        for code in [0, 1, 130, 250, 251, 252, 254] {
            assert_eq!(reported_code(code, true), code);
        }
        assert_eq!(reported_code(255, false), 255, "off: as is");
    }

    #[test]
    fn command_flags_default_to_a_tty_only_on_a_terminal() {
        assert_eq!(command_flags(false, false, true), (true, true));
        assert_eq!(command_flags(false, false, false), (false, false));
        assert_eq!(command_flags(true, false, true), (true, false));
        assert_eq!(command_flags(false, true, true), (false, true));
        assert_eq!(command_flags(true, true, false), (true, true));
    }

    #[test]
    fn shell_flags_default_only_without_explicit_flags() {
        assert_eq!(shell_flags(false, false, true), (true, true));
        assert_eq!(shell_flags(false, false, false), (true, false));
        assert_eq!(shell_flags(true, false, true), (true, false));
        assert_eq!(shell_flags(false, true, false), (false, true));
        assert_eq!(shell_flags(true, true, false), (true, true));
    }

    #[test]
    fn shell_fallback_cmd_probes_zsh_bash_sh() {
        assert_eq!(SHELL_FALLBACK_CMD[0], "sh");
        assert_eq!(SHELL_FALLBACK_CMD[1], "-lc");
        let at = |s: &str| SHELL_FALLBACK_CMD[2].find(s).unwrap();
        assert!(at("exec zsh -l") < at("exec bash -l"));
        assert!(at("exec bash -l") < at("exec sh -l"));
    }

    #[test]
    fn ssh_auth_sock_env_rule() {
        let mut mount = instance();
        mount.ssh_auth_sock = Some("/run/devsandbox/ssh-agent.sock".into());
        assert_eq!(ssh_auth_sock_env(&mount, false), Some("/run/devsandbox/ssh-agent.sock"));
        assert_eq!(ssh_auth_sock_env(&mount, true), Some("/run/devsandbox/ssh-agent.sock"));

        let mut relay = instance();
        relay.devsbd_arch = Some(crate::devsbd::Arch::X86_64);
        #[cfg(unix)]
        {
            assert_eq!(
                ssh_auth_sock_env(&relay, true),
                Some(crate::commands::run::SSH_AGENT_TARGET)
            );
            assert_eq!(ssh_auth_sock_env(&relay, false), None);
        }
        #[cfg(not(unix))]
        {
            assert_eq!(ssh_auth_sock_env(&relay, true), None);
        }

        let bare = instance();
        assert_eq!(ssh_auth_sock_env(&bare, true), None);
        assert_eq!(ssh_auth_sock_env(&bare, false), None);
    }
}
