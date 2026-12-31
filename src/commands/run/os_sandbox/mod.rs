//! The OS's own sandbox around whatever devsandbox starts for an instance
//! with no container: bubblewrap on Linux, Seatbelt on macOS
//! (docs/architecture/instances/os-sandbox.md). [`command`] is the one way
//! to start such a process, and there is no way back to a bare one: what is
//! missing or refused is an error, and only the instance's record, written
//! at `run` by [`settle`], turns the sandbox off.
//!
//! [`policy`] says what may be touched, from what [`places`] finds, and
//! [`seatbelt`] and [`bwrap`] write it out; this file does the rest of the
//! I/O. What a process inside could have changed since (its folder, its own
//! dirs, an extra writable path) is only used where it still is what was
//! recorded, never through a link put in its place.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::config::{MountContext, SandboxProperties, substitute};
use crate::credentials::host_logins::{CLAUDE_TOKEN, CODEX_HOME};
use crate::deps::{Dep, INSTALL, Missing};
use crate::state::{Instance, OsSandbox, State};
#[cfg(not(target_os = "macos"))]
use crate::commands::install;

#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "only Linux starts bubblewrap; its tests run everywhere"))]
mod bwrap;
mod caches;
mod places;
mod policy;
mod seatbelt;

use places::Git;
use policy::{Access, Kind, Policy, Rule};

pub(crate) const INSIDE: &str = "DEVSANDBOX_INSIDE";

const CLAUDE_DIR: &str = "CLAUDE_CONFIG_DIR";

pub(super) const GH_DIR: &str = "GH_CONFIG_DIR";

const NPMRC: &str = "npm_config_userconfig";

const OWN_VARS: [&str; 7] = ["TMPDIR", "TMUX_TMPDIR", CLAUDE_DIR, CODEX_HOME, GH_DIR, NPMRC, "XDG_RUNTIME_DIR"];

const DROPPED: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "DOCKER_HOST",
    "CONTAINER_HOST",
    "DBUS_SESSION_BUS_ADDRESS",
    "TMUX",
    "TMUX_PANE",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "VSCODE_IPC_HOOK",
    "VSCODE_IPC_HOOK_CLI",
    "NPM_CONFIG_USERCONFIG",
];

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no bwrap to look for"))]
const BWRAP_DIRS: &[&str] = &["/usr/bin", "/bin", "/usr/local/bin", "/run/wrappers/bin", "/run/current-system/sw/bin"];

#[cfg(target_os = "macos")]
const SEATBELT: &str = "/usr/bin/sandbox-exec";

const SIMULATOR: &str = "/Library/Developer/PrivateFrameworks/CoreSimulator.framework";

const WITHOUT: &str = "`os-sandbox = false` on the sandbox runs its new instances without it, with all your user can reach";

type Env = BTreeMap<OsString, OsString>;

pub(crate) fn own_dir(data: &Path, instance_id: &str) -> PathBuf {
    data.join("on-host").join(instance_id)
}

pub(crate) fn forget(data: &Path, instance_id: &str) -> Result<()> {
    let dir = own_dir(data, instance_id);
    let removed = std::fs::remove_dir_all(&dir).or_else(|e| match e.kind() {
        io::ErrorKind::PermissionDenied => {
            open_dirs(&dir);
            std::fs::remove_dir_all(&dir)
        }
        _ => Err(e),
    });
    match removed {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e).with_context(|| format!("cannot remove {}", dir.display())),
        _ => Ok(()),
    }
}

fn open_dirs(dir: &Path) {
    let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).for_each(|e| open_dirs(&e.path()));
}

pub(crate) fn refuse_inside() -> Result<()> {
    match std::env::var(INSIDE) {
        Ok(key) => bail!(
            "this is inside the sandbox of `{key}`, where devsandbox's data is out of reach: run `devsandbox` from a \
             terminal outside it"
        ),
        Err(_) => Ok(()),
    }
}

pub(super) fn simulator_note(instance: &str) -> Option<String> {
    (cfg!(target_os = "macos") && Path::new(SIMULATOR).exists()).then(|| {
        format!(
            "`{instance}` can use the iOS simulator, and what runs in a simulator is outside its sandbox: it can read and \
             change what your user can"
        )
    })
}

struct Own {
    temp: PathBuf,
    claude: PathBuf,
    codex: PathBuf,
    gh: PathBuf,
    npm: PathBuf,
    cache: PathBuf,
    ca: PathBuf,
}

impl Own {
    fn make(data: &Path, instance_id: &str) -> Result<Own> {
        let dir = own_dir(data, instance_id);
        let made = |name: &str| -> Result<PathBuf> {
            let path = dir.join(name);
            let mut builder = std::fs::DirBuilder::new();
            std::os::unix::fs::DirBuilderExt::mode(builder.recursive(true), 0o700);
            builder.create(&path).with_context(|| format!("cannot create {}", path.display()))?;
            path.canonicalize().with_context(|| format!("cannot resolve {}", path.display()))
        };
        let unlinked = |name: &str| -> Result<PathBuf> {
            made(name)?;
            let path = dir.canonicalize().with_context(|| format!("cannot resolve {}", dir.display()))?.join(name);
            unmoved(&path)?;
            Ok(path)
        };
        let own = Own {
            temp: made("tmp")?,
            claude: made("claude")?,
            codex: unlinked(super::codex_home::DIR)?,
            gh: unlinked("gh")?,
            npm: made("npm")?,
            cache: made("cache")?,
            ca: made("ca")?,
        };
        create_if_missing(&own.npmrc(), "")?;
        Ok(own)
    }

    fn npmrc(&self) -> PathBuf {
        self.npm.join("npmrc")
    }
}

fn create_if_missing(path: &Path, text: &str) -> Result<()> {
    let mut options = std::fs::File::options();
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.write(true).create_new(true).open(path) {
        Ok(mut file) => io::Write::write_all(&mut file, text.as_bytes()).with_context(|| format!("cannot write {}", path.display())),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("cannot create {}", path.display())),
    }
}

pub(crate) fn owns(name: &str) -> bool {
    name == INSIDE || OWN_VARS.contains(&name) || DROPPED.contains(&name) || caches::moves(name)
}

fn env_inside(
    key: &str,
    host: &Env,
    recorded: &BTreeMap<String, String>,
    own: &Own,
    home: &Path,
    opened: &[PathBuf],
    linux: Option<u32>,
) -> Env {
    let mut env = host.clone();
    env.retain(|name, _| !DROPPED.iter().any(|d| name == d));
    let temp = if linux.is_some() { Path::new("/tmp") } else { &own.temp };
    env.insert("TMPDIR".into(), temp.into());
    env.insert("TMUX_TMPDIR".into(), temp.into());
    env.insert(CLAUDE_DIR.into(), own.claude.clone().into());
    env.insert(CODEX_HOME.into(), own.codex.clone().into());
    env.insert(GH_DIR.into(), own.gh.clone().into());
    env.insert(NPMRC.into(), own.npmrc().into());
    if let Some(uid) = linux {
        env.insert("XDG_RUNTIME_DIR".into(), bwrap::runtime_dir(uid).into());
    }
    caches::set(&mut env, home, &own.cache, opened, linux.is_none());
    env.retain(|name, _| !recorded.keys().any(|k| caches::same_variable(name, k)));
    env.extend(recorded.iter().map(|(k, v)| (k.into(), v.into())));
    env.insert(INSIDE.into(), key.into());
    env
}

#[cfg(not(target_os = "macos"))]
struct Enter {
    program: PathBuf,
    args: &'static [&'static str],
}

#[cfg(all(test, not(target_os = "macos")))]
const ENTER_IN_TESTS: &[&str] =
    &["-c", "[ $# = 0 ] && exit; in=$1 out=$2 err=$3; shift 3; exec \"$@\" <&$in >&$out 2>&$err {in}<&- {out}<&- {err}<&-", "sh"];

pub(super) struct Host {
    env: Env,
    #[cfg(not(target_os = "macos"))]
    enter: Enter,
}

impl Host {
    pub(super) fn here() -> Result<Host> {
        Ok(Host {
            env: std::env::vars_os().collect(),
            #[cfg(not(target_os = "macos"))]
            enter: Enter { program: crate::exe::devsandbox().context("cannot find the devsandbox binary")?, args: &[ENTER_ARG] },
        })
    }

    #[cfg(test)]
    pub(super) fn with_env(env: &BTreeMap<String, String>) -> Host {
        Host {
            env: env.iter().map(|(k, v)| (k.into(), v.into())).collect(),
            #[cfg(not(target_os = "macos"))]
            enter: Enter { program: Path::new("/bin/bash").canonicalize().unwrap(), args: ENTER_IN_TESTS },
        }
    }

    fn var(&self, name: &str) -> Option<OsString> {
        self.env.get(OsStr::new(name)).cloned()
    }

    fn home(&self) -> Result<PathBuf> {
        let home = self.var("HOME").filter(|h| !h.is_empty()).context("$HOME isn't set")?;
        Path::new(&home).canonicalize().with_context(|| format!("cannot resolve $HOME, {}", Path::new(&home).display()))
    }

    fn data_dir(&self) -> Result<PathBuf> {
        crate::daemon_config::data_dir_from(self.var("XDG_DATA_HOME"), self.var("HOME"))
    }

    fn hidden(&self, home: &Path) -> Vec<Rule> {
        let var = |name: &str| self.var(name);
        let mut paths = places::hidden(home, &var);
        paths.extend(places::devsandboxes(home, &var));
        if cfg!(target_os = "linux") {
            paths.extend(var("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute() && !home.starts_with(p)));
        }
        places::rules(paths, Access::Hidden)
    }
}

pub(crate) fn check() -> Result<()> {
    Host::here()?.ready().map(drop)
}

pub(super) fn settle(
    sandbox: &str,
    props: &SandboxProperties,
    ctx: &MountContext,
    folder: &Path,
    shared_files: Option<PathBuf>,
) -> Result<OsSandbox> {
    if props.os_sandbox == Some(false) {
        return Ok(OsSandbox { off: true, write: Vec::new() });
    }
    let host = Host::here()?;
    host.ready()?;
    let home = host.home()?;
    let hidden: Vec<PathBuf> = host.hidden(&home).into_iter().map(|r| r.path).collect();
    check_folder(folder, &home, &hidden).with_context(|| format!("sandbox `{sandbox}`"))?;
    let mut write = Vec::new();
    for entry in props.os_sandbox_write.iter().flatten() {
        let path = writable(entry, ctx, &home, &hidden).with_context(|| format!("sandbox `{sandbox}`: `os-sandbox-write`: `{entry}`"))?;
        write.push(path);
    }
    write.extend(shared_files.and_then(|p| crate::worker_policy::resolve(&p)));
    write.sort();
    write.dedup();
    Ok(OsSandbox { off: false, write })
}

fn writable(entry: &str, ctx: &MountContext, home: &Path, hidden: &[PathBuf]) -> Result<PathBuf> {
    let said = substitute(entry, ctx);
    let path = match said.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => Path::new(ctx.config_dir).join(&said),
    };
    let real = crate::worker_policy::resolve(&crate::key_guard::lexical(&path)).context("it leads to a broken link")?;
    policy::check_name(&real)?;
    match policy::refused(&real, home, hidden) {
        Some(why) => bail!("it can't be writable: {why}"),
        None => Ok(real),
    }
}

fn check_folder(folder: &Path, home: &Path, hidden: &[PathBuf]) -> Result<()> {
    if home.starts_with(folder) || hidden.iter().any(|h| h == folder) {
        bail!(
            "its folder `{}` holds your home directory or is hidden from sandboxes, so it can't run in one: pick a \
             narrower folder. {WITHOUT}",
            folder.display()
        );
    }
    Ok(())
}
pub(super) struct Ready {
    pub command: Command,
    pub init: Option<io::PipeReader>,
    pub handed: Option<Handed>,
}

pub(crate) struct Begun {
    pub child: std::process::Child,
    pub init: Option<u32>,
    pub said: Option<std::fs::File>,
}

impl Begun {
    pub(crate) fn said_by_the_sandbox(said: Option<std::fs::File>) -> String {
        let mut text = Vec::new();
        if let Some(mut said) = said {
            let _ = io::Seek::rewind(&mut said).and_then(|()| io::Read::read_to_end(&mut said, &mut text));
        }
        String::from_utf8_lossy(&text).into_owned()
    }
}

pub(super) struct Handed {
    stdio: [std::fs::File; 3],
    nothing: std::fs::File,
    said: std::fs::File,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "only bubblewrap stays behind with the caller's stdio"))]
impl Handed {
    fn new(said: std::fs::File) -> io::Result<Handed> {
        let null = || std::fs::File::options().read(true).write(true).open("/dev/null");
        Ok(Handed { stdio: [null()?, null()?, null()?], nothing: null()?, said })
    }

    fn numbers(&self) -> [String; 3] {
        use std::os::fd::AsRawFd;
        self.stdio.each_ref().map(|file| file.as_raw_fd().to_string())
    }

    fn move_stdio(&self) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let to = |from: libc::c_int, to: libc::c_int| match unsafe { libc::dup2(from, to) } {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        };
        for (at, file) in (0..).zip(&self.stdio) {
            to(at, file.as_raw_fd())?;
        }
        to(self.nothing.as_raw_fd(), 0)?;
        to(self.nothing.as_raw_fd(), 1)?;
        to(self.said.as_raw_fd(), 2)
    }
}

impl Ready {
    pub(super) fn bare(command: Command) -> Ready {
        Ready { command, init: None, handed: None }
    }

    pub(super) fn spawn(self) -> io::Result<Begun> {
        use std::os::unix::process::CommandExt;
        let Ready { mut command, init, handed } = self;
        let said = handed.as_ref().map(|handed| handed.said.try_clone()).transpose()?;
        if let Some(handed) = handed {
            unsafe { command.pre_exec(move || handed.move_stdio()) };
        }
        let child = command.spawn()?;
        drop(command);
        Ok(Begun { child, init: init.and_then(|pipe| first_in_namespace(&one_object(pipe))), said })
    }
}

fn one_object(mut from: impl io::Read) -> String {
    let mut said = Vec::new();
    let mut buf = [0u8; 512];
    while !said.contains(&b'}') {
        match from.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => said.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&said).into_owned()
}

fn first_in_namespace(said: &str) -> Option<u32> {
    let said: serde_json::Value = serde_json::from_str(said).ok()?;
    said["child-pid"].as_u64()?.try_into().ok()
}

fn unmoved(path: &Path) -> Result<()> {
    let real = path.canonicalize().with_context(|| format!("cannot resolve `{}`", path.display()))?;
    if real != path {
        bail!(
            "`{}` now leads to `{}`: something replaced it with a link since the instance was made, so nothing is \
             started there",
            path.display(),
            real.display()
        );
    }
    Ok(())
}

pub(super) fn command(
    host: &Host,
    key: &str,
    info: &Instance,
    argv: &[String],
    cwd: &Path,
    run: &str,
    logins: impl FnOnce(&BTreeMap<String, String>) -> Vec<(String, String)>,
) -> Result<io::Result<Ready>> {
    let tool = host.ready()?;
    let (home, data) = (host.home()?, host.data_dir()?);
    unmoved(&info.folder)?;
    for path in &info.os_sandbox.write {
        if path.symlink_metadata().is_err() {
            std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
        }
        unmoved(path)?;
    }
    let own = Own::make(&data, &info.instance_id)?;
    let uid = unsafe { libc::getuid() };
    let recorded = info.exec_env();
    let mut env = env_inside(key, &host.env, &recorded, &own, &home, &info.os_sandbox.write, cfg!(target_os = "linux").then_some(uid));
    let readable = env.iter().filter_map(|(k, v)| Some((k.to_str()?.to_string(), v.to_str()?.to_string()))).collect();
    env.extend(logins(&readable).into_iter().map(|(k, v)| (k.into(), v.into())));
    if env.contains_key(OsStr::new(CLAUDE_TOKEN)) {
        create_if_missing(&own.claude.join(".claude.json"), "{\"hasCompletedOnboarding\":true}\n")?;
    }

    let git = Git::of(info)?;
    if cfg!(target_os = "linux") {
        git.fill_in()?;
        refuse_commondir(&git);
    }
    let policy = policy_of(host, info, &home, &own, &git, &recorded)?;
    if let Err(e) = runnable(&argv[0], env.get(OsStr::new("PATH")).map(OsString::as_os_str), cwd) {
        return Ok(Err(e));
    }
    let ready = match cfg!(target_os = "macos") {
        true => {
            let mut command = Command::new(tool);
            command.arg("-p").arg(seatbelt::profile(&policy, run)).args(argv).current_dir(cwd).env_clear().envs(&env);
            Ready::bare(command)
        }
        false => in_bwrap(host, &tool, &policy, &own, uid, cwd, &env, argv)?,
    };
    Ok(Ok(ready))
}

pub(crate) fn after(info: &Instance) {
    if cfg!(target_os = "linux") && !info.os_sandbox.off {
        match Git::of(info) {
            Ok(git) => refuse_commondir(&git),
            Err(e) => crate::warning!("{e:#}"),
        }
    }
}

fn refuse_commondir(git: &Git) {
    match git.common.as_deref().map(places::set_aside_commondir) {
        Some(Ok(Some(to))) => crate::warning!(
            "a sandbox left a `commondir` in a git dir, which would point your own git at another repository's config: moved \
             to `{}`",
            to.display()
        ),
        Some(Err(e)) => crate::warning!("{e:#}"),
        _ => {}
    }
}

fn policy_of(host: &Host, info: &Instance, home: &Path, own: &Own, git: &Git, recorded: &BTreeMap<String, String>) -> Result<Policy> {
    let var = |name: &str| host.var(name);
    let hidden = host.hidden(home);
    let paths: Vec<PathBuf> = hidden.iter().map(|r| r.path.clone()).collect();
    check_folder(&info.folder, home, &paths)?;

    let mut rules = hidden;
    if cfg!(target_os = "linux") {
        rules.retain(|r| r.kind != Kind::Absent);
    }
    let written = [&info.folder, &own.temp, &own.claude, &own.codex, &own.gh, &own.npm, &own.cache].into_iter().chain(&info.os_sandbox.write);
    rules.extend(places::rules(written.cloned(), Access::Writable));
    rules.extend(places::rules(shared_temp(), Access::SharedTemp));
    rules.extend(git.rules());
    rules.extend(places::rules([own.ca.clone(), places::cache(home, &var)], Access::ReadOnly));
    let mut roots: Vec<PathBuf> = State::load_at(&host.data_dir()?.join("state.toml"))?.instances.into_values().filter_map(|i| i.config_dir).collect();
    roots.extend(info.config_dir.clone());
    roots.sort();
    roots.dedup();
    rules.extend(roots.iter().flat_map(|dir| crate::config::names_in(dir)).flat_map(|file| places::kept(&file)));

    let asked = |name: &str| recorded.get(name).and_then(|v| places::socket_in(OsStr::new(v)));
    let open: Vec<PathBuf> =
        ["SSH_AUTH_SOCK", "DOCKER_HOST"].into_iter().filter_map(|n| places::real_socket(&asked(n)?)).collect();
    let writable = |p: &PathBuf| p.starts_with(&info.folder) || info.os_sandbox.write.iter().any(|w| p.starts_with(w));
    let listening = places::listening_sockets().into_iter().filter_map(|p| places::real_socket(&p));
    let mut closed: Vec<PathBuf> = places::named_sockets(&var).iter().filter_map(|p| places::real_socket(p)).collect();
    closed.extend(listening.filter(|p| p.starts_with(home) && !writable(p)));
    closed.retain(|p| !open.contains(p));
    closed.sort();
    closed.dedup();

    let policy = Policy::new(home, rules, closed, open)?;
    if let Some(link) = policy.rules.iter().find(|r| r.kind == Kind::Link && cfg!(target_os = "linux")) {
        bail!(
            "`{}` is a symlink, which can't be kept from being replaced inside a sandbox here: put what it leads to in its \
             place",
            link.path.display()
        );
    }
    Ok(policy)
}

fn named(program: &str, path: Option<&OsStr>, cwd: &Path) -> Vec<(PathBuf, std::fs::Metadata)> {
    let places: Vec<PathBuf> = match program.contains('/') {
        true => vec![cwd.join(program)],
        false => std::env::split_paths(path.unwrap_or(OsStr::new("/usr/bin:/bin"))).map(|dir| cwd.join(dir).join(program)).collect(),
    };
    places.into_iter().filter_map(|p| p.metadata().ok().map(|m| (p, m))).collect()
}

fn runs(file: &std::fs::Metadata) -> bool {
    file.is_file() && std::os::unix::fs::PermissionsExt::mode(&file.permissions()) & 0o111 != 0
}

pub(super) fn find_program(program: &str, path: Option<&str>, cwd: &Path) -> Option<PathBuf> {
    named(program, path.map(OsStr::new), cwd).into_iter().find(|(_, m)| runs(m)).map(|(p, _)| p)
}

fn runnable(program: &str, path: Option<&OsStr>, cwd: &Path) -> io::Result<()> {
    let found = named(program, path, cwd);
    if found.iter().any(|(_, m)| runs(m)) {
        return Ok(());
    }
    Err(if found.is_empty() { io::ErrorKind::NotFound } else { io::ErrorKind::PermissionDenied }.into())
}

#[cfg(target_os = "macos")]
fn shared_temp() -> Vec<PathBuf> {
    let dir = |name: libc::c_int| {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let len = unsafe { libc::confstr(name, buf.as_mut_ptr().cast(), buf.len()) };
        buf.truncate(len.checked_sub(1).filter(|n| *n < buf.len())?);
        Some(PathBuf::from(<OsString as std::os::unix::ffi::OsStringExt>::from_vec(buf)))
    };
    let own = [libc::_CS_DARWIN_USER_TEMP_DIR, libc::_CS_DARWIN_USER_CACHE_DIR];
    own.into_iter().filter_map(dir).chain(["/private/tmp".into()]).collect()
}

#[cfg(not(target_os = "macos"))]
fn shared_temp() -> Vec<PathBuf> {
    Vec::new()
}

impl Host {
    #[cfg(target_os = "macos")]
    pub(super) fn ready(&self) -> Result<PathBuf> {
        unsafe extern "C" {
            fn sandbox_check(pid: libc::pid_t, operation: *const libc::c_char, kind: libc::c_int, ...) -> libc::c_int;
        }
        if unsafe { sandbox_check(libc::getpid(), std::ptr::null(), 0) } != 0 {
            bail!(
                "`isolation = \"none\"` runs in a sandbox of macOS, which can't start inside another one, and this process is in \
                 one already (an agent's own, for example): run `devsandbox` from a terminal outside it"
            );
        }
        Ok(SEATBELT.into())
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn ready(&self) -> Result<PathBuf> {
        if !cfg!(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))) {
            bail!("the OS's sandbox around `isolation = \"none\"` on this system: {}. {WITHOUT}", crate::NOT_SUPPORTED_YET);
        }
        let tool = bwrap_in(BWRAP_DIRS, install::package_installable)?;
        let mut probe = Command::new(&tool);
        probe.env_clear().args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/run"]);
        probe.args(bwrap::NAMESPACES).args(["--perms", "0700", "--dir", "/run/probe", "--ro-bind"]);
        probe.arg(&self.enter.program).args([bwrap::ENTER, "--", bwrap::ENTER]).args(self.enter.args);
        let out = probe.output().with_context(|| format!("cannot run {}", tool.display()))?;
        if out.status.success() {
            return Ok(tool);
        }
        let restricted = std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns");
        let restricted = restricted.is_ok_and(|v| v.trim() == "1");
        Err(bwrap_refused(&String::from_utf8_lossy(&out.stderr), restricted, || install::profile_obstacle(&tool)))
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no bwrap to look for; its tests run there too"))]
fn bwrap_in(dirs: &[&str], installable: impl FnOnce() -> bool) -> Result<PathBuf> {
    if let Some(found) = dirs.iter().map(|d| Path::new(d).join("bwrap")).find(|p| p.is_file()) {
        return Ok(found);
    }
    let dep = installable().then_some(Dep::Bubblewrap);
    let how = match dep {
        Some(_) => format!("{INSTALL} installs it"),
        None => "install the `bubblewrap` package of your distribution".into(),
    };
    Err(Missing::refusal(dep, format!("`isolation = \"none\"` runs inside bubblewrap, and this host has no `bwrap`: {how}. {WITHOUT}")))
}

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no bwrap to be refused; its tests run there too"))]
fn bwrap_refused(said: &str, restricted: bool, obstacle: impl FnOnce() -> Option<String>) -> anyhow::Error {
    let said = said.trim();
    if !restricted {
        let why = format!("`isolation = \"none\"` runs inside bubblewrap, which doesn't work on this host: {said}. {WITHOUT}");
        return Missing::refusal(None, why);
    }
    let (dep, how) = match obstacle() {
        None => (Some(Dep::BubblewrapProfile), format!("{INSTALL} loads one")),
        Some(by_hand) => (None, by_hand),
    };
    Missing::refusal(
        dep,
        format!(
            "`isolation = \"none\"` runs inside bubblewrap, and this host's AppArmor refuses `bwrap` until a profile allows it \
             ({said}): {how}. {WITHOUT}"
        ),
    )
}

#[cfg(not(target_os = "macos"))]
const ENTER_ARG: &str = "__os-sandbox-enter";

const TERMINAL_VAR: &str = "DEVSANDBOX_TAKES_TERMINAL";

pub(super) fn hand_terminal(bwrap: &mut Command, terminal: &std::fs::File) -> io::Result<()> {
    use std::os::unix::process::CommandExt;
    bwrap.stdin(terminal.try_clone()?).stdout(terminal.try_clone()?).stderr(terminal.try_clone()?).env(TERMINAL_VAR, "1");
    unsafe {
        bwrap.pre_exec(|| match libc::setsid() {
            -1 => Err(io::Error::last_os_error()),
            _ => Ok(()),
        })
    };
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn enter_if_asked() {
    use std::os::unix::process::CommandExt;
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(ENTER_ARG)) {
        return;
    }
    let stdio: Vec<libc::c_int> = args.by_ref().take(3).filter_map(|n| n.to_str()?.parse().ok()).collect();
    let Some(program) = args.next() else { std::process::exit(0) };
    for (at, from) in (0..).zip(stdio) {
        unsafe {
            libc::dup2(from, at);
            libc::close(from);
        }
    }
    for key in [libc::SIGINT, libc::SIGQUIT] {
        unsafe { libc::signal(key, libc::SIG_DFL) };
    }
    if std::env::var_os(TERMINAL_VAR).is_some() {
        unsafe {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
        }
    }
    let e = Command::new(&program).args(args).env_remove(TERMINAL_VAR).exec();
    eprintln!("cannot run `{}`: {e}", program.display());
    std::process::exit(if e.kind() == io::ErrorKind::NotFound { 127 } else { 126 });
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments, reason = "one caller, which has just made each of them")]
fn in_bwrap(host: &Host, tool: &Path, policy: &Policy, own: &Own, uid: u32, cwd: &Path, env: &Env, argv: &[String]) -> Result<Ready> {
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;

    let real_dir = |p: &PathBuf| p.symlink_metadata().is_ok_and(|m| m.is_dir());
    let private: Vec<PathBuf> = ["/tmp", "/var/tmp", "/run"].map(PathBuf::from).into_iter().filter(real_dir).collect();
    let devices = devices();
    let linux = bwrap::Linux { policy, temp: &own.temp, private: &private, devices: &devices, enter: &host.enter.program, uid, folder: cwd, env };
    let filter = memory_file(&bwrap::typing_filter())?;
    let mut args = linux.args();
    let (init, tell) = io::pipe().context("cannot make a pipe")?;
    args.extend(["--seccomp".into(), filter.as_raw_fd().to_string().into()]);
    args.extend(["--info-fd".into(), tell.as_raw_fd().to_string().into()]);
    let args: Vec<u8> = args.iter().flat_map(|a| a.as_bytes().iter().copied().chain([0])).collect();
    let args = memory_file(&args)?;

    let mut command = Command::new(tool);
    command.env_clear().arg("--args").arg(args.as_raw_fd().to_string());
    let handed = Handed::new(memory_file(b"")?).context("cannot open /dev/null")?;
    command.args(["--", bwrap::ENTER]).args(host.enter.args).args(handed.numbers()).args(argv);
    unsafe {
        command.pre_exec(move || {
            for file in [args.as_raw_fd(), filter.as_raw_fd(), tell.as_raw_fd()] {
                if libc::fcntl(file, libc::F_SETFD, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        })
    };
    Ok(Ready { command, init: Some(init), handed: Some(handed) })
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::too_many_arguments, reason = "the signature is Linux's")]
fn in_bwrap(_: &Host, _: &Path, _: &Policy, _: &Own, _: u32, _: &Path, _: &Env, _: &[String]) -> Result<Ready> {
    bail!("bubblewrap is Linux's")
}

#[cfg(target_os = "linux")]
fn memory_file(bytes: &[u8]) -> Result<std::fs::File> {
    use std::io::{Seek, Write};
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::memfd_create(c"devsandbox".as_ptr(), libc::MFD_CLOEXEC) };
    if fd == -1 {
        return Err(io::Error::last_os_error()).context("cannot create a file in memory");
    }
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(bytes).and_then(|()| file.rewind()).context("cannot write a file in memory")?;
    Ok(file)
}

#[cfg(target_os = "linux")]
fn devices() -> Vec<PathBuf> {
    let nvidia = std::fs::read_dir("/dev").into_iter().flatten().flatten().map(|e| e.path());
    let nvidia = nvidia.filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("nvidia")));
    let usual = ["/dev/kvm", "/dev/dri", "/dev/kfd"].map(PathBuf::from).into_iter().filter(|p| p.exists());
    usual.chain(nvidia).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
    }

    fn own() -> Own {
        let dir = |name: &str| Path::new("/d/web").join(name);
        Own { temp: dir("tmp"), claude: dir("claude"), codex: dir("codex"), gh: dir("gh"), npm: dir("npm"), cache: dir("cache"), ca: dir("ca") }
    }

    fn inside(host: &Env, recorded: &BTreeMap<String, String>, linux: Option<u32>) -> Env {
        env_inside("web", host, recorded, &own(), Path::new("/nowhere/u"), &[], linux)
    }

    #[test]
    fn the_env_loses_what_leads_outside_unless_the_sandbox_sets_it() {
        let host = env(&[("SSH_AUTH_SOCK", "/a"), ("DISPLAY", ":0"), ("TMPDIR", "/t"), ("NPM_CONFIG_USERCONFIG", "/n"), ("LANG", "C"), ("CODEX_HOME", "/u/.codex")]);
        let mut mac = inside(&host, &BTreeMap::new(), None);
        mac.retain(|_, v| !Path::new(v).starts_with("/d/web/cache"));
        let want = env(&[
            ("LANG", "C"),
            ("TMPDIR", "/d/web/tmp"),
            ("TMUX_TMPDIR", "/d/web/tmp"),
            ("CLAUDE_CONFIG_DIR", "/d/web/claude"),
            ("CODEX_HOME", "/d/web/codex"),
            ("GH_CONFIG_DIR", "/d/web/gh"),
            ("npm_config_userconfig", "/d/web/npm/npmrc"),
            ("DEVSANDBOX_INSIDE", "web"),
        ]);
        assert_eq!(mac, want);
        let recorded = [("SSH_AUTH_SOCK", "/mine"), ("CLAUDE_CONFIG_DIR", "/c"), ("CODEX_HOME", "/x"), ("GH_CONFIG_DIR", "/g"), (INSIDE, "no")].map(|(k, v)| (k.into(), v.into())).into();
        let linux = inside(&host, &recorded, Some(7));
        let got = |name: &str| linux.get(OsStr::new(name)).and_then(|v| v.to_str());
        assert_eq!((got("SSH_AUTH_SOCK"), got("CLAUDE_CONFIG_DIR"), got(INSIDE)), (Some("/mine"), Some("/c"), Some("web")));
        assert_eq!((got("CODEX_HOME"), got("GH_CONFIG_DIR")), (Some("/x"), Some("/g")));
        assert_eq!((got("TMPDIR"), got("XDG_RUNTIME_DIR"), got("DISPLAY")), (Some("/tmp"), Some("/run/user/7"), None));
    }

    #[test]
    fn every_variable_it_sets_or_drops_is_known_as_its_own() {
        for linux in [None, Some(7)] {
            for name in inside(&Env::new(), &BTreeMap::new(), linux).keys() {
                assert!(owns(name.to_str().unwrap()), "{name:?}");
            }
        }
        assert!(DROPPED.iter().all(|name| owns(name)) && owns("NPM_CONFIG_CACHE") && !owns("PORT"));
    }

    #[test]
    fn the_sandboxs_own_env_places_a_cache_before_the_instances_does() {
        let host = env(&[("CARGO_HOME", "/host/cargo"), ("npm_config_cache", "/host/npm")]);
        let recorded = [("CARGO_HOME", "/mine/cargo"), ("NPM_CONFIG_CACHE", "/mine/npm")].map(|(k, v)| (k.into(), v.into())).into();
        for linux in [None, Some(7)] {
            let got = inside(&host, &recorded, linux);
            let got = |name: &str| got.get(OsStr::new(name)).and_then(|v| v.to_str());
            assert_eq!((got("CARGO_HOME"), got("NPM_CONFIG_CACHE")), (Some("/mine/cargo"), Some("/mine/npm")));
            assert_eq!(got("npm_config_cache"), None, "npm would read either");
            assert_eq!(got("UV_CACHE_DIR"), Some("/d/web/cache/uv"));
        }
    }

    #[test]
    fn an_own_dir_with_read_only_dirs_in_it_is_deleted_and_what_it_links_to_is_not() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("dsv-os-sandbox-forget-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (module, outside) = (own_dir(&root, "web").join("cache/go/pkg/mod/m@v1/sub"), root.join("outside"));
        for dir in [&module, &outside] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("file"), "").unwrap();
        }
        std::os::unix::fs::symlink(&outside, module.join("link")).unwrap();
        for dir in [&*module, module.parent().unwrap(), &*outside] {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        forget(&root, "web").unwrap();
        assert!(!own_dir(&root, "web").exists());
        assert!(outside.join("file").is_file());
        assert_eq!(outside.metadata().unwrap().permissions().mode() & 0o777, 0o555);
        forget(&root, "web").unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_link_in_the_place_of_the_codex_or_gh_dir_is_not_made_writable() {
        for name in ["codex", "gh"] {
            let root = std::env::temp_dir().join(format!("dsv-os-sandbox-own-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let outside = root.join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            let own = Own::make(&root, "web").unwrap();
            assert!(own.codex.is_dir() && own.gh.is_dir());
            let planted = own_dir(&root, "web").join(name);
            std::fs::remove_dir(&planted).unwrap();
            std::os::unix::fs::symlink(&outside, &planted).unwrap();
            let e = Own::make(&root, "web").err().unwrap().to_string();
            assert!(e.contains("replaced it with a link"), "{e}");
            forget(&root, "web").unwrap();
            assert!(outside.is_dir());
            std::fs::remove_dir_all(&root).unwrap();
        }
    }

    #[test]
    fn a_host_without_bwrap_or_whose_kernel_refuses_it_is_told_what_to_do() {
        let dep = |e: &anyhow::Error| e.downcast_ref::<Missing>().map(|m| m.deps.clone());
        let nowhere = &["/nowhere", "/nor/here"];
        let e = bwrap_in(nowhere, || true).unwrap_err();
        assert_eq!(dep(&e), Some(vec![Dep::Bubblewrap]));
        assert!(e.to_string().contains(INSTALL) && e.to_string().contains("`os-sandbox = false`"), "{e}");
        let e = bwrap_in(nowhere, || false).unwrap_err();
        assert_eq!(dep(&e), None);
        assert!(e.to_string().contains("install the `bubblewrap` package") && !e.to_string().contains(INSTALL), "{e}");

        let said = "bwrap: setting up uid map: Permission denied\n";
        let e = bwrap_refused(said, true, || None);
        assert_eq!(dep(&e), Some(vec![Dep::BubblewrapProfile]));
        assert!(e.to_string().contains("uid map: Permission denied") && e.to_string().contains(INSTALL), "{e}");
        let e = bwrap_refused(said, true, || Some("load it yourself".into()));
        assert_eq!(dep(&e), None);
        assert!(e.to_string().contains("load it yourself") && !e.to_string().contains(INSTALL), "{e}");
        let e = bwrap_refused("bwrap: no", false, || panic!("AppArmor isn't what refused"));
        assert_eq!(dep(&e), None);
        assert!(!e.to_string().contains("AppArmor") && e.to_string().contains("bwrap: no") && e.to_string().contains("`os-sandbox = false`"), "{e}");
    }

    #[test]
    fn an_extra_writable_path_is_resolved_once_from_the_home_or_the_config_dir() {
        let root = std::env::temp_dir().join(format!("dsv-os-sandbox-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("home/.ssh")).unwrap();
        std::fs::create_dir_all(root.join("cfg")).unwrap();
        let root = root.canonicalize().unwrap();
        let (home, cfg) = (root.join("home"), root.join("cfg"));
        std::os::unix::fs::symlink(home.join(".ssh"), cfg.join("link")).unwrap();
        let ctx = MountContext {
            config_dir: cfg.to_str().unwrap(),
            workspace_folder: "/src/app",
            workspace_folder_basename: "app",
            shared_volumes: "/v",
            instance: "app-2",
            container_env: None,
        };
        let hidden = [home.join(".ssh")];
        let got = |entry: &str| writable(entry, &ctx, &home, &hidden).map_err(|e| format!("{e:#}"));
        assert_eq!(got("~/new/cache"), Ok(home.join("new/cache")));
        assert_eq!(got("logs/${instance}"), Ok(cfg.join("logs/app-2")));
        for (entry, why) in [("~", "is your home"), ("..", "holds your home"), ("link/keys", "inside"), ("~/x/../.ssh", "holds"), ("/", "holds your home")] {
            assert!(got(entry).unwrap_err().contains(why), "{entry}: {:?}", got(entry));
        }
        unmoved(&home).unwrap();
        let e = unmoved(&cfg.join("link")).unwrap_err().to_string();
        assert!(e.contains("replaced it with a link"), "{e}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn bubblewrap_says_which_process_ends_all_the_others() {
        let said = "{\n    \"child-pid\": 4242,\n    \"pid-namespace\": 4026532750\n}\n";
        assert_eq!(first_in_namespace(said), Some(4242));
        assert_eq!(one_object(io::Read::chain(said.as_bytes(), io::repeat(b' '))).trim_end(), said.trim_end(), "read no further");
        for said in ["", "{}", "{\"child-pid\": \"x\"}", "bwrap: no"] {
            assert_eq!(first_in_namespace(said), None, "{said}");
        }
    }

    #[test]
    fn a_program_is_looked_for_on_the_path_it_will_have() {
        let kind = |program: &str, path: &str| runnable(program, Some(OsStr::new(path)), Path::new("/")).map_err(|e| e.kind());
        assert_eq!(kind("sh", "/nowhere:/bin"), Ok(()));
        assert_eq!(kind("bin/sh", ""), Ok(()), "from the folder it starts in");
        assert_eq!(kind("sh", "/nowhere"), Err(io::ErrorKind::NotFound));
        assert_eq!(kind("/etc/hosts", ""), Err(io::ErrorKind::PermissionDenied));
        let at = |program: &str, path: Option<&str>| find_program(program, path, Path::new("/"));
        assert_eq!(at("sh", Some("/nowhere:/bin")), Some("/bin/sh".into()));
        assert_eq!(at("sh", Some("bin")), Some("/bin/sh".into()), "from the folder it starts in");
        assert!(at("sh", None).is_some() && at("sh", Some("/nowhere")).is_none() && at("hosts", Some("/etc")).is_none());
    }
}
