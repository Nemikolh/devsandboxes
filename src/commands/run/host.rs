//! `isolation = "none"`: an instance that is a folder on this host and no
//! container (docs/architecture/instances/lifecycle.md, *On the host*).
//! Whatever runs in one runs as this host's user, in the OS's own sandbox
//! ([`super::os_sandbox`]) unless its record says otherwise: [`command`] is
//! where that is read, for hooks and `exec`s alike. That is less than a
//! container, so nothing but that user, on this host, may make or enter
//! one: [`check_asked_here`] is the last word on a `run`, whichever way it
//! came.
//!
//! The env is resolved once, at `run`, and recorded; an `exec` adds
//! devsandbox's logins to it ([`super::host_logins`]). The host's env stands
//! where an image's would: `${containerEnv:…}` reads it, and
//! `${containerWorkspaceFolder}` is the folder on this host.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};

use anyhow::{bail, Context, Result};

use super::lifecycle::{lifecycle_steps, run_host_commands};
use super::worktree::{copy_worktree_includes, link_shared_files, lock_worktree};
use super::{link_store, notes, remotes, RunExtras, Tracker};
use crate::config::{substitute, ContainerEnv, LifecycleCommand, MountContext, SandboxProperties};
use crate::state::{Instance, OsSandbox, Phase, PhaseView};

pub(super) fn check_asked_here(sandbox: &str, extras: &RunExtras) -> Result<()> {
    let who = match extras {
        RunExtras { dispatcher: Some(_), .. } => "a dispatcher",
        RunExtras { placement: Some(_), .. } => "another host",
        RunExtras { no_host: true, .. } => "another machine, a web page, a client of the API or `--place`",
        _ => return check_platform(),
    };
    bail!(
        "sandbox `{sandbox}` says `isolation = \"none\"`: it runs on this host without a container, as its user, so \
         {who} can't start it"
    )
}

fn check_platform() -> Result<()> {
    if cfg!(windows) {
        bail!("`isolation = \"none\"` on Windows: {}", crate::NOT_SUPPORTED_YET);
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn settle_sandbox(sandbox: &str, props: &SandboxProperties, ctx: &MountContext, folder: &Path, base: &Path) -> Result<OsSandbox> {
    let linked = props.worktree_link.as_ref().is_some_and(|l| !l.is_empty());
    let store = linked.then(|| link_store(Path::new(ctx.config_dir), base, ctx.workspace_folder_basename));
    super::os_sandbox::settle(sandbox, props, ctx, folder, store)
}

#[cfg(not(unix))]
pub(super) fn settle_sandbox(_: &str, _: &SandboxProperties, _: &MountContext, _: &Path, _: &Path) -> Result<OsSandbox> {
    Ok(OsSandbox::default())
}

pub(super) struct Made<'a> {
    pub dir: &'a Path,
    pub instance: &'a str,
    pub folder: &'a Path,
    pub source: &'a Path,
    pub worktree: Option<&'a Path>,
    pub checkout: Option<&'a Path>,
}

pub(super) fn materialize(made: &Made, props: &SandboxProperties, ctx: &MountContext, tracker: &mut Tracker) -> Result<()> {
    if let Some(checkout) = made.checkout {
        notes::note(super::clone::note(made.instance, checkout, made.folder));
    }
    let mut info = None;
    tracker.record(|i| info = Some(i.clone()))?;
    let mut info = info.with_context(|| format!("instance `{}` is gone", made.instance))?;
    #[cfg(unix)]
    if let Some(note) = super::os_sandbox::simulator_note(made.instance).filter(|_| !info.os_sandbox.off) {
        notes::note(note);
    }
    if let Some(cmd) = &props.initialize_command {
        let ran = match info.os_sandbox.off {
            true => run_host_commands(made.dir, cmd),
            false => {
                let before_env = Instance { extra_env: Default::default(), ..info.clone() };
                run_hook(made.instance, &before_env, Path::new(ctx.config_dir), cmd)
            }
        };
        ran.context("initializeCommand failed")?;
    }
    if let Some(links) = props.worktree_link.as_deref().filter(|l| !l.is_empty()) {
        let trees: Vec<&Path> = std::iter::once(made.folder).chain(made.worktree).collect();
        let store = link_store(Path::new(ctx.config_dir), made.folder, ctx.workspace_folder_basename);
        link_shared_files(&store, &trees, links)?;
    }
    if made.worktree.is_some() {
        copy_worktree_includes(made.folder, made.source, props.worktree_include.as_deref().unwrap_or_default());
    }
    let github_repos = remotes::record(&[made.folder])?;
    if let Some(worktree) = made.worktree {
        lock_worktree(made.folder, worktree);
    }

    let workspace = made.source.to_string_lossy().into_owned();
    let env = resolve_env(props, &workspace, std::env::vars_os().filter_map(utf8_pair).collect(), ctx);
    tracker.record(|i| {
        i.workspace = workspace;
        i.remote_env = env;
        i.github_repos = github_repos;
        info = i.clone();
    })?;
    for step in lifecycle_steps(&[], props) {
        tracker.enter(Phase::Lifecycle(step.label.clone()))?;
        run_hook(made.instance, &info, made.source, step.cmd).with_context(|| format!("{} failed", step.label))?;
    }
    tracker.finish()
}

fn utf8_pair((k, v): (std::ffi::OsString, std::ffi::OsString)) -> Option<(String, String)> {
    Some((k.into_string().ok()?, v.into_string().ok()?))
}

fn resolve_env(
    props: &SandboxProperties,
    workspace: &str,
    host: Vec<(String, String)>,
    ctx: &MountContext,
) -> BTreeMap<String, String> {
    let here = |env: &Option<BTreeMap<String, String>>| -> BTreeMap<String, String> {
        let set = env.iter().flatten();
        set.map(|(k, v)| (k.clone(), v.replace("${containerWorkspaceFolder}", workspace))).collect()
    };
    let home = host.iter().find(|(k, _)| k == "HOME").map(|(_, v)| v.clone()).unwrap_or_default();
    let resolved = ContainerEnv::resolve(Some(&here(&props.container_env)), host, home, ctx);
    let ctx = MountContext { container_env: Some(&resolved), ..*ctx };
    let remote: Vec<(String, String)> =
        here(&props.remote_env).into_iter().map(|(k, v)| (k, substitute(&v, &ctx))).collect();
    resolved.sandbox.iter().map(|(k, v)| (k.clone(), v.clone())).chain(remote).collect()
}

type Logins = Vec<(String, String)>;

fn command(
    key: &str,
    info: &Instance,
    argv: &[String],
    cwd: &Path,
    logins: impl FnOnce(&BTreeMap<String, String>) -> Logins,
) -> Result<io::Result<Command>> {
    #[cfg(unix)]
    if !info.os_sandbox.off {
        return super::os_sandbox::command(&super::os_sandbox::Host::here()?, key, info, argv, cwd, logins).with_context(|| format!("nothing was started in `{key}`"));
    }
    let _ = key;
    let mut env = info.exec_env();
    let mut base: BTreeMap<String, String> = std::env::vars_os().filter_map(utf8_pair).collect();
    base.extend(env.clone());
    env.extend(logins(&base));
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(cwd).envs(env);
    Ok(Ok(command))
}

fn run_hook(key: &str, info: &Instance, cwd: &Path, cmd: &LifecycleCommand) -> Result<()> {
    for argv in cmd.commands() {
        let Some(program) = argv.first() else { continue };
        let status = command(key, info, &argv, cwd, |_| Logins::new())?
            .and_then(|mut c| c.stdin(Stdio::null()).status())
            .with_context(|| format!("cannot run `{program}`"))?;
        #[cfg(unix)]
        super::os_sandbox::after(info);
        if !status.success() {
            bail!("`{}` exited with status {}", argv.join(" "), exit_code(status));
        }
    }
    Ok(())
}

pub(super) fn kept_hint(instance: &str) -> String {
    format!(
        "instance `{instance}` kept as failed: `devsandbox rm {instance}` removes it, and `devsandbox run` tries again"
    )
}

pub(crate) fn exec(key: &str, info: &Instance, argv: &[String]) -> Result<i32> {
    if let Some(why) = nowhere_yet(key, info.phase_view().as_ref()) {
        bail!("{why}");
    }
    if !info.folder.is_dir() {
        bail!("`{key}`'s folder `{}` is gone: `devsandbox rm {key}` forgets the instance", info.folder.display());
    }
    let shell: Vec<String>;
    let argv = if argv.is_empty() {
        shell = login_shell(std::env::var("SHELL").ok());
        &shell
    } else {
        argv
    };
    let program = argv.first().context("no command")?;
    let started = command(key, info, argv, &info.folder, |base| logins(key, info, base, program))?;
    let bwraps = cfg!(target_os = "linux") && !info.os_sandbox.off;
    let status = started.and_then(|mut child| status_past_interrupts(&mut child, !bwraps));
    #[cfg(unix)]
    super::os_sandbox::after(info);
    match status {
        Ok(status) => Ok(exit_code(status)),
        Err(e) => {
            crate::warning!("cannot run `{program}` in `{key}`: {e}");
            Ok(if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 })
        }
    }
}

#[cfg(unix)]
fn logins(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str) -> Logins {
    super::host_logins::env(key, info, base, program)
}

#[cfg(not(unix))]
fn logins(_: &str, _: &Instance, _: &BTreeMap<String, String>, _: &str) -> Logins {
    Logins::new()
}

fn nowhere_yet(key: &str, view: Option<&PhaseView>) -> Option<String> {
    let preparing = Phase::Preparing;
    match view? {
        PhaseView::InFlight(label) if label == preparing.label() => Some(format!("`{key}` is still {label}")),
        PhaseView::Failed { at, error } if at == preparing.label() => {
            Some(format!("`{key}` failed at {at}: {error}; {}", kept_hint(key)))
        }
        _ => None,
    }
}

fn login_shell(shell: Option<String>) -> Vec<String> {
    vec![shell.filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into()), "-l".into()]
}

fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

#[cfg(unix)]
fn status_past_interrupts(child: &mut Command, child_sees_them: bool) -> io::Result<ExitStatus> {
    use std::os::unix::process::CommandExt;
    const KEYS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGQUIT];
    let before = KEYS.map(|key| unsafe { libc::signal(key, libc::SIG_IGN) });
    let restore = move || {
        for (key, handler) in KEYS.into_iter().zip(before) {
            unsafe { libc::signal(key, handler) };
        }
    };
    unsafe {
        child.pre_exec(move || {
            if child_sees_them {
                restore();
            }
            Ok(())
        })
    };
    let status = child.status();
    restore();
    status
}

#[cfg(not(unix))]
fn status_past_interrupts(child: &mut Command, _: bool) -> io::Result<ExitStatus> {
    child.status()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars() -> MountContext<'static> {
        MountContext {
            config_dir: "/cfg",
            workspace_folder: "/src/app",
            workspace_folder_basename: "app",
            shared_volumes: "/cfg/shared-volumes",
            instance: "app-2",
            container_env: None,
        }
    }

    #[test]
    fn only_a_run_asked_for_here_makes_one() {
        let refused = |extras: RunExtras| check_asked_here("web", &extras).unwrap_err().to_string();
        let dispatched = refused(RunExtras { dispatcher: Some("d".into()), ..Default::default() });
        assert!(dispatched.contains("a dispatcher can't start it") && dispatched.contains("`isolation = \"none\"`"), "{dispatched}");
        let placed = refused(RunExtras { placement: Some("p".into()), ..Default::default() });
        assert!(placed.contains("another host can't start it"), "{placed}");
        let elsewhere = refused(RunExtras { no_host: true, ..Default::default() });
        assert!(elsewhere.contains("a web page, a client of the API or `--place` can't start it"), "{elsewhere}");
        assert_eq!(check_asked_here("web", &RunExtras::default()).is_ok(), !cfg!(windows));
    }

    #[test]
    fn the_env_reads_this_host_where_an_image_would_be() {
        let props: SandboxProperties = toml::from_str(
            "[containerEnv]\nPATH = \"${containerWorkspaceFolder}/bin:${containerEnv:PATH}\"\nWHO = \"container\"\n\
             [remoteEnv]\nWHO = \"remote ${containerEnv:PATH}\"\nID = \"${instance} ${localWorkspaceFolder}\"\nAT = \"${containerEnv:HOME}\"\n",
        )
        .unwrap();
        let host = vec![("PATH".into(), "/usr/bin".into()), ("HOME".into(), "/home/u".into())];
        let env = resolve_env(&props, "/cfg/.worktrees/app-2", host, &vars());
        let want = [
            ("AT", "/home/u"),
            ("ID", "app-2 /src/app"),
            ("PATH", "/cfg/.worktrees/app-2/bin:/usr/bin"),
            ("WHO", "remote /cfg/.worktrees/app-2/bin:/usr/bin"),
        ];
        assert_eq!(env, want.map(|(k, v)| (k.to_string(), v.to_string())).into());
    }

    #[test]
    fn the_login_shell_is_the_users_own() {
        assert_eq!(login_shell(Some("/bin/zsh".into())), ["/bin/zsh", "-l"]);
        for unset in [None, Some(String::new())] {
            assert_eq!(login_shell(unset), ["/bin/sh", "-l"]);
        }
    }

    #[test]
    fn an_exec_waits_for_the_folder_not_for_the_hooks() {
        let failed = |at: &str| PhaseView::Failed { at: at.into(), error: "boom".into() };
        assert_eq!(nowhere_yet("web", None), None);
        assert_eq!(nowhere_yet("web", Some(&PhaseView::InFlight("preparing".into()))).unwrap(), "`web` is still preparing");
        let why = nowhere_yet("web", Some(&failed("preparing"))).unwrap();
        assert!(why.contains("boom") && why.contains("`devsandbox rm web`") && !why.contains("rebuild"), "{why}");
        assert_eq!(nowhere_yet("web", Some(&failed("postCreateCommand"))), None);
    }

    #[cfg(unix)]
    #[test]
    fn exit_codes_are_the_childs_a_signal_counted_from_128() {
        let run = |script: &str| exit_code(status_past_interrupts(Command::new("sh").args(["-c", script]), true).unwrap());
        assert_eq!((run("exit 7"), run("kill -TERM $$"), run("kill -INT $$")), (7, 143, 130), "Ctrl-C still reaches the child");
    }
}
