//! `isolation = "none"`: an instance that is a folder on this host and no
//! container (docs/architecture/instances/lifecycle.md, *On the host*).
//! Whatever runs in one runs as this host's user, in the OS's own sandbox
//! ([`super::os_sandbox`]) unless its record says otherwise: [`command`] is
//! where that is read, for hooks, `exec`s and sessions ([`super::host_session`])
//! alike. That is less than a container, so nothing but that user, on this
//! host, may make or enter one: [`check_asked_here`] is the last word on a
//! `run`, whichever way it came.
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
use crate::commands::services;
use crate::config::{substitute, Config, ContainerEnv, LifecycleCommand, MountContext, ResolvedSandbox, SandboxProperties};
use crate::runtime::Runtime;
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

pub(super) fn services_on(sandbox: &ResolvedSandbox, default: Runtime) -> Option<Runtime> {
    let props = &sandbox.properties;
    let has_some = sandbox.on_host() && props.services.as_ref().is_some_and(|names| !names.is_empty());
    has_some.then(|| props.runtime.unwrap_or(default))
}

pub(super) struct Made<'a> {
    pub dir: &'a Path,
    pub config: &'a Config,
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
            true => run_host_commands(made.dir, cmd, |argv, mut command| {
                command.envs(info.port_env());
                attend(&info, argv, |_| Ok(Ok(Ready::bare(command))), Ready::spawn)?.context("nothing was started")
            }),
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
    services::ensure_for_host(made.config, made.dir, &info, props)?;

    let workspace = made.source.to_string_lossy().into_owned();
    let host = std::env::vars_os().filter_map(utf8_pair).chain(info.port_env()).collect();
    let env = resolve_env(props, &workspace, host, ctx);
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

pub(super) type Logins = Vec<(String, String)>;

#[cfg(unix)]
pub(super) use super::os_sandbox::{Begun, Ready};

#[cfg(not(unix))]
pub(super) struct Ready {
    pub command: Command,
}

#[cfg(not(unix))]
pub(super) struct Begun {
    child: std::process::Child,
}

#[cfg(not(unix))]
impl Ready {
    fn bare(command: Command) -> Ready {
        Ready { command }
    }

    fn spawn(mut self) -> io::Result<Begun> {
        Ok(Begun { child: self.command.spawn()? })
    }
}

pub(super) fn command(
    key: &str,
    info: &Instance,
    argv: &[String],
    cwd: &Path,
    run: &str,
    logins: impl FnOnce(&BTreeMap<String, String>) -> Logins,
) -> Result<io::Result<Ready>> {
    #[cfg(unix)]
    if !info.os_sandbox.off {
        return super::os_sandbox::command(&super::os_sandbox::Host::here()?, key, info, argv, cwd, run, logins).with_context(|| format!("nothing was started in `{key}`"));
    }
    let _ = (key, run);
    let mut env = info.exec_env();
    let mut base: BTreeMap<String, String> = std::env::vars_os().filter_map(utf8_pair).collect();
    base.extend(env.clone());
    env.extend(logins(&base));
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).current_dir(cwd).envs(env);
    #[cfg(unix)]
    command.env(crate::on_host::RUN_VAR, run);
    Ok(Ok(Ready::bare(command)))
}

fn attend(
    info: &Instance,
    argv: &[String],
    ready: impl FnOnce(&str) -> Result<io::Result<Ready>>,
    spawn: impl FnOnce(Ready) -> io::Result<Begun>,
) -> Result<io::Result<ExitStatus>> {
    #[cfg(unix)]
    let recording = crate::on_host::Kept::of(&info.instance_id)?.record(argv);
    #[cfg(unix)]
    let run = recording.id();
    #[cfg(not(unix))]
    let run = "";
    #[cfg(not(unix))]
    let _ = (info, argv);
    let ended = ready(run).map(|ready| {
        ready.and_then(spawn).and_then(|mut begun| {
            #[cfg(unix)]
            recording.started(begun.child.id(), begun.init);
            let status = begun.child.wait();
            #[cfg(unix)]
            eprint!("{}", Begun::said_by_the_sandbox(begun.said));
            status
        })
    });
    #[cfg(unix)]
    recording.ended();
    ended
}

fn run_hook(key: &str, info: &Instance, cwd: &Path, cmd: &LifecycleCommand) -> Result<()> {
    for argv in cmd.commands() {
        let Some(program) = argv.first() else { continue };
        let quietly = |mut ready: Ready| {
            ready.command.stdin(Stdio::null());
            ready.spawn()
        };
        let status = attend(info, &argv, |run| command(key, info, &argv, cwd, run, |_| Logins::new()), quietly)?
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

pub(crate) fn not_enterable(key: &str, info: &Instance) -> Option<String> {
    crate::commands::in_flight(key, info.progress.as_ref(), info.phase_view().as_ref())
        .or_else(|| enterable(key, info).err().map(|e| format!("{e:#}")))
}

pub(crate) fn enterable(key: &str, info: &Instance) -> Result<()> {
    if let Some(why) = nowhere_yet(key, info.phase_view().as_ref()) {
        bail!("{why}");
    }
    if !info.folder.is_dir() {
        bail!("`{key}`'s folder `{}` is gone: `devsandbox rm {key}` forgets the instance", info.folder.display());
    }
    Ok(())
}

pub(crate) fn or_shell(argv: &[String]) -> Vec<String> {
    match argv.is_empty() {
        true => login_shell(std::env::var("SHELL").ok().filter(|s| !s.is_empty()).or_else(shell_of_the_account)),
        false => argv.to_vec(),
    }
}

pub(crate) fn exec(key: &str, info: &Instance, argv: &[String]) -> Result<i32> {
    enterable(key, info)?;
    let argv = or_shell(argv);
    let program = argv.first().context("no command")?;
    let bwraps = cfg!(target_os = "linux") && !info.os_sandbox.off;
    let mut interrupts = None;
    let ready = |run: &str| command(key, info, &argv, &info.folder, run, |base| logins(key, info, base, program));
    let status = attend(info, &argv, ready, |mut ready| {
        let interrupts = interrupts.insert(Interrupts::ignored());
        if !bwraps {
            interrupts.restored_in(&mut ready.command);
        }
        ready.spawn()
    });
    drop(interrupts);
    #[cfg(unix)]
    super::os_sandbox::after(info);
    match status? {
        Ok(status) => Ok(exit_code(status)),
        Err(e) => {
            crate::warning!("cannot run `{program}` in `{key}`: {e}");
            Ok(cannot_run_code(&e))
        }
    }
}

pub(super) fn cannot_run_code(e: &io::Error) -> i32 {
    if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 }
}

#[cfg(unix)]
pub(super) fn logins(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str) -> Logins {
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

#[cfg(unix)]
fn shell_of_the_account() -> Option<String> {
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut text = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    let failed = unsafe { libc::getpwuid_r(libc::getuid(), &mut entry, text.as_mut_ptr(), text.len(), &mut found) };
    if failed != 0 || found.is_null() || entry.pw_shell.is_null() {
        return None;
    }
    unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) }.to_str().ok().map(String::from)
}

#[cfg(not(unix))]
fn shell_of_the_account() -> Option<String> {
    None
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
const KEYS: [libc::c_int; 2] = [libc::SIGINT, libc::SIGQUIT];

#[cfg(unix)]
struct Interrupts([libc::sighandler_t; 2]);

#[cfg(unix)]
impl Interrupts {
    fn ignored() -> Interrupts {
        Interrupts(KEYS.map(|key| unsafe { libc::signal(key, libc::SIG_IGN) }))
    }

    fn restored_in(&self, child: &mut Command) {
        use std::os::unix::process::CommandExt;
        let before = self.0;
        unsafe {
            child.pre_exec(move || {
                for (key, handler) in KEYS.into_iter().zip(before) {
                    libc::signal(key, handler);
                }
                Ok(())
            })
        };
    }
}

#[cfg(unix)]
impl Drop for Interrupts {
    fn drop(&mut self) {
        for (key, handler) in KEYS.into_iter().zip(self.0) {
            unsafe { libc::signal(key, handler) };
        }
    }
}

#[cfg(not(unix))]
struct Interrupts;

#[cfg(not(unix))]
impl Interrupts {
    fn ignored() -> Interrupts {
        Interrupts
    }

    fn restored_in(&self, _: &mut Command) {}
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
    fn only_services_need_a_runtime_and_it_is_the_pinned_one_or_the_default() {
        let on = |sandbox: &str| {
            let config = format!("[services.db]\nimage = \"i\"\n[sandbox.app]\nfolder = \".\"\n{sandbox}\n");
            services_on(&Config::parse(&config).unwrap().resolve_sandbox("app").unwrap(), Runtime::Docker)
        };
        assert_eq!(on("isolation = \"none\""), None);
        assert_eq!(on("isolation = \"none\"\nservices = []"), None);
        assert_eq!(on("isolation = \"none\"\nservices = [\"db\"]"), Some(Runtime::Docker));
        assert_eq!(on("isolation = \"none\"\nservices = [\"db\"]\nruntime = \"podman\""), Some(Runtime::Podman));
        assert_eq!(on("image = \"i\"\nservices = [\"db\"]"), None, "its container's runtime is recorded as such");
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
        #[cfg(unix)]
        assert!(shell_of_the_account().is_none_or(|s| s.is_empty() || s.starts_with('/')));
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
        let interrupts = Interrupts::ignored();
        let run = |script: &str| {
            let mut child = Command::new("sh");
            interrupts.restored_in(child.args(["-c", script]));
            exit_code(child.status().unwrap())
        };
        assert_eq!((run("exit 7"), run("kill -TERM $$"), run("kill -INT $$")), (7, 143, 130), "Ctrl-C still reaches the child");
    }
}
