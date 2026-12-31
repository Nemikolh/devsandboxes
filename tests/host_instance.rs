//! End to end: the real `devsandbox` binary with `isolation = "none"`, on a
//! host with no container runtime: `PATH` holds `git` and `sh` only, so
//! anything that asked an engine would fail or say so. Only
//! [`Host::with_services`] has one, the caller's own.
//!
//! Every command runs `--in-process` with a cleared env, and its own `HOME`
//! and `XDG_*` dirs under a temp root, so no daemon starts and nothing of
//! the user's is read or written. The root isn't in the system's temp dir,
//! which is another one, or writable, inside the OS's sandbox. Only
//! [`Install`]s have the caller's `PATH` and toolchains, and use the network.
//!
//! What a shell can't try, this binary does when started inside by
//! [`Host::probe`], as [`in_the_sandbox`].
//!
//! A [`Terminal`] is a real one with the command on it. What a test leaves
//! running ends with its [`Host`], and by itself within a minute. Only a
//! [`Served`] host has a daemon and a web server, its own.
#![cfg(unix)]

use std::fmt::Display;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

#[path = "../src/test_support/portable.rs"]
#[allow(dead_code, reason = "shared with tests that need more of it")]
mod portable;

#[path = "support/browser.rs"]
mod browser;

mod test_support {
    use std::fmt::Display;

    use super::portable::{on_ci, skip};

    pub enum Need {
        Runtime,
    }

    impl Need {
        fn missing(&self) -> Option<String> {
            let Need::Runtime = self;
            let engine = super::engine();
            let up = std::process::Command::new(&engine).arg("info").output().is_ok_and(|o| o.status.success());
            (!up).then(|| format!("{engine} unavailable"))
        }
    }

    pub fn gated<E: Display>(test: &str, needs: &[Need], body: impl FnOnce() -> Result<(), E>) {
        if !needs.is_empty() && on_ci() && !cfg!(target_os = "linux") {
            return eprintln!("{test}: not applicable here, CI's Linux jobs have the container runtime");
        }
        let met = needs.iter().find_map(Need::missing).map_or(Ok(()), Err);
        if let Err(why) = met.and_then(|()| os_sandbox()).and_then(|()| body().map_err(|e| e.to_string())) {
            skip(test, &why);
        }
    }

    fn os_sandbox() -> Result<(), String> {
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        let probe = ["--ro-bind", "/", "/", "--unshare-pid", "--proc", "/proc", "true"];
        let out = std::process::Command::new("bwrap").args(probe).output().map_err(|e| format!("no bwrap: {e}"))?;
        out.status.success().then_some(()).ok_or_else(|| format!("bwrap: {}", String::from_utf8_lossy(&out.stderr)))
    }
}

struct Ran {
    what: String,
    code: Option<i32>,
    stdout: String,
    stderr: String,
    has_engine: bool,
}

impl Display for Ran {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({:?})\n--- stdout\n{}\n--- stderr\n{}", self.what, self.code, self.stdout, self.stderr)
    }
}

impl Ran {
    #[track_caller]
    fn ok(self) -> String {
        assert_eq!(self.code, Some(0), "failed: {self}");
        for engine in ["docker", "podman"] {
            assert!(self.has_engine || !self.stderr.contains(engine), "asked about {engine}: {self}");
        }
        self.stdout
    }

    #[track_caller]
    fn refused(self, why: &str) {
        assert_eq!(self.code, Some(1), "not refused: {self}");
        assert!(self.stderr.contains(why), "refused without {why:?}: {self}");
    }
}

struct Host {
    root: PathBuf,
    engine: Option<String>,
    project: OnceLock<String>,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.devsandbox(&["stop", "--all"]);
        for pid in self.supervisors() {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        self.remove_containers();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn soon(what: &str, mut happened: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !happened() {
        assert!(Instant::now() < deadline, "not within 20 s: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Terminal {
    child: Child,
    master: File,
    shown: Arc<Mutex<Vec<u8>>>,
    read: usize,
}

impl Terminal {
    fn new(mut cmd: Command) -> Terminal {
        let (mut master, mut slave) = (-1, -1);
        let none = std::ptr::null_mut();
        let mut size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::openpty(&mut master, &mut slave, none, none.cast(), &mut size) }, 0);
        let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        cmd.stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                libc::setsid();
                libc::ioctl(0, libc::TIOCSCTTY as _, 0);
                Ok(())
            })
        };
        let child = cmd.env("TERM", "xterm-test").spawn().unwrap();
        drop(cmd);
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (mut from, to) = (master.try_clone().unwrap(), shown.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                to.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        });
        Terminal { child, master, shown, read: 0 }
    }

    fn types(&mut self, keys: &str) {
        self.master.write_all(keys.as_bytes()).unwrap();
    }

    #[track_caller]
    fn shows(&mut self, text: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let shown = String::from_utf8_lossy(&self.shown.lock().unwrap()[self.read..]).into_owned();
            if let Some(at) = shown.find(text) {
                self.read += at + text.len();
                return;
            }
            assert!(Instant::now() < deadline, "no {text:?} in:\n{shown}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn resized(&self, rows: u16, cols: u16) {
        let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
        assert_eq!(unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &size) }, 0);
    }

    #[track_caller]
    fn code(mut self) -> Option<i32> {
        let mut code = None;
        soon("the command on the terminal ends", || {
            code = self.child.try_wait().unwrap();
            code.is_some()
        });
        code.unwrap().code()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn found(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path).map(|dir| dir.join(program)).find(|p| p.is_file()).unwrap_or_else(|| panic!("no {program} on PATH"))
}

fn written_by_another_process(program: &Path, script: &str) {
    let write = "printf %s \"$2\" > \"$1\" && chmod 755 \"$1\"";
    let done = Command::new("/bin/sh").args(["-c", write, "sh"]).arg(program).arg(script).status().unwrap();
    assert!(done.success(), "cannot write {}", program.display());
}

impl Host {
    fn new(test: &str, sandbox: &str) -> Host {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("host-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["bin", "home", "tmp", "cfg/repo"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let host = Host { root: root.canonicalize().unwrap(), engine: None, project: OnceLock::new() };
        for program in ["git", "sh"] {
            let wrapper = host.root.join("bin").join(program);
            written_by_another_process(&wrapper, &format!("#!/bin/sh\nexec '{}' \"$@\"\n", found(program).display()));
        }
        let config = format!("[sandbox.app]\nfolder = \"repo\"\nisolation = \"none\"\n{sandbox}\n");
        std::fs::write(host.root.join("cfg/devsandboxes.toml"), config).unwrap();
        std::fs::write(host.repo().join("README"), "hi\n").unwrap();
        host.git(&["init", "-q", "-b", "main"]);
        host.git(&["add", "README"]);
        host.git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "first"]);
        host
    }

    fn with_services(test: &str, sandbox: &str) -> Result<Host, String> {
        let engine = engine();
        let has_image = Command::new(&engine).args(["image", "inspect", IMAGE]).output().is_ok_and(|o| o.status.success());
        if !has_image {
            let pulled = Command::new(&engine).args(["pull", "-q", IMAGE]).output().map_err(|e| e.to_string())?;
            if !pulled.status.success() {
                return Err(format!("cannot pull {IMAGE}: {}", String::from_utf8_lossy(&pulled.stderr)));
            }
        }
        let mut host = Host::new(test, sandbox);
        let callers = ENGINE_ENV.map(|var| match std::env::var(var) {
            Ok(value) => format!("export {var}='{value}'\n"),
            Err(_) => format!("unset {var}\n"),
        });
        let script = format!("#!/bin/sh\n{}exec '{}' \"$@\"\n", callers.concat(), found(&engine).display());
        written_by_another_process(&host.root.join("bin").join(&engine), &script);
        host.engine = Some(engine);
        Ok(host)
    }

    fn on_engine(&self, args: &[&str]) -> String {
        let engine = self.engine.as_ref().expect("a host with services");
        let out = Command::new(engine).args(args).output().unwrap();
        assert!(out.status.success(), "{engine} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn project(&self) -> Option<&String> {
        if let Some(recorded) = self.recorded_project() {
            let _ = self.project.set(recorded);
        }
        self.project.get()
    }

    fn recorded_project(&self) -> Option<String> {
        let state: toml::Table = std::fs::read_to_string(self.root.join("data/devsandbox/state.toml")).ok()?.parse().ok()?;
        let (_, instance) = state.get("instance")?.as_table()?.iter().next()?;
        Some(instance.get("project")?.as_str()?.to_string())
    }

    fn containers(&self, project: &str) -> Vec<String> {
        self.named(project, &["ps", "--all", "--format", "{{.Names}}"])
    }

    fn networks(&self, project: &str) -> Vec<String> {
        self.named(project, &["network", "ls", "--format", "{{.Name}}"])
    }

    fn named(&self, project: &str, listing: &[&str]) -> Vec<String> {
        let mut names: Vec<String> = self.on_engine(listing).lines().map(str::trim).filter(|n| n.contains(project)).map(String::from).collect();
        names.sort();
        names
    }

    fn remove_containers(&self) {
        let (Some(engine), Some(project)) = (&self.engine, self.project()) else { return };
        let list = |args: &[&str]| Command::new(engine).args(args).output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
        for (listing, remove) in [(&["ps", "--all", "--format", "{{.Names}}"][..], &["rm", "-f"][..]), (&["network", "ls", "--format", "{{.Name}}"], &["network", "rm"])] {
            for name in list(listing).lines().map(str::trim).filter(|n| n.contains(project.as_str())) {
                let _ = Command::new(engine).args(remove).arg(name).output();
            }
        }
    }

    fn repo(&self) -> PathBuf {
        self.root.join("cfg/repo")
    }

    fn worktree(&self, instance: &str) -> PathBuf {
        self.root.join("cfg/.worktrees").join(instance)
    }

    fn within(&self, program: &Path) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", self.root.join("bin"))
            .env("HOME", self.root.join("home"))
            .env("TMPDIR", self.root.join("tmp"))
            .env("SHELL", "/bin/sh")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOST_SAYS", "hello")
            .current_dir(&self.root);
        if let Some(engine) = &self.engine {
            cmd.env("DEVSANDBOX_RUNTIME", engine);
        }
        for (var, dir) in [("XDG_DATA_HOME", "data"), ("XDG_STATE_HOME", "state"), ("XDG_CONFIG_HOME", "config"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "run")] {
            cmd.env(var, self.root.join(dir));
        }
        cmd
    }

    #[track_caller]
    fn git(&self, args: &[&str]) -> String {
        let out = self.within(&self.root.join("bin/git")).arg("-C").arg(self.repo()).args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn fed(&self, stdin: &str, args: &[&str]) -> Ran {
        self.asked("", stdin, args)
    }

    fn command(&self, probe: &str, args: &[&str]) -> Command {
        let mut cmd = self.within(Path::new(env!("CARGO_BIN_EXE_devsandbox")));
        if !probe.is_empty() {
            cmd.env(PROBE, probe);
        }
        cmd.arg("--in-process").arg("-C").arg(self.root.join("cfg")).args(args);
        cmd
    }

    fn terminal(&self, args: &[&str]) -> Terminal {
        Terminal::new(self.command("", args))
    }

    fn supervisors(&self) -> Vec<libc::pid_t> {
        let dirs = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
        let sessions = dirs(self.root.join("data/devsandbox/on-host")).flat_map(|own| dirs(own.join("sessions")));
        let metas = sessions.filter_map(|session| std::fs::read_to_string(session.join("meta")).ok());
        let live = metas.filter(|meta| !meta.contains("\nended "));
        live.filter_map(|meta| meta.lines().find_map(|l| l.strip_prefix("supervisor "))?.parse().ok()).collect()
    }

    fn sessions(&self, instance: &str) -> String {
        self.devsandbox(&["exec", "--sessions", instance]).ok()
    }

    fn activity(&self, instance: &str) -> Value {
        self.listed().into_iter().find(|r| r["name"] == instance).unwrap()["activity"].clone()
    }

    fn asked(&self, probe: &str, stdin: &str, args: &[&str]) -> Ran {
        let mut cmd = self.command(probe, args);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        Ran {
            what: format!("devsandbox {args:?}"),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            has_engine: self.engine.is_some(),
        }
    }

    fn devsandbox(&self, args: &[&str]) -> Ran {
        self.fed("", args)
    }

    fn with_a_docker_that_has_no_gvisor(&self) -> PathBuf {
        let (docker, calls) = (self.root.join("bin/docker"), self.root.join("docker-calls"));
        let script = format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1\" in info) echo '{{\"Runtimes\":{{}},\"OSType\":\"linux\"}}' ;; ps) ;; *) exit 1 ;; esac\n",
            calls.display()
        );
        written_by_another_process(&docker, &script);
        calls
    }

    fn sh(&self, instance: &str, script: &str) -> Ran {
        self.devsandbox(&["exec", instance, "--", "/bin/sh", "-c", script])
    }

    fn probe(&self, instance: &str, probe: &str) -> String {
        let me = std::env::current_exe().unwrap();
        let me = me.to_str().unwrap();
        let out = self.asked(probe, "", &["exec", instance, "--", me, "--exact", "in_the_sandbox", "--nocapture"]).ok();
        let said = out.split_once(ANSWER).unwrap_or_else(|| panic!("no answer to {probe}: {out}")).1;
        said.lines().next().unwrap().to_string()
    }

    #[track_caller]
    fn run(&self) -> Value {
        let out = self.devsandbox(&["run", "app", "--json"]).ok();
        let run: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("run --json: {e}: {out}"));
        run["data"].clone()
    }

    #[track_caller]
    fn listed(&self) -> Vec<Value> {
        let out = self.devsandbox(&["ps", "--all", "--json"]).ok();
        let ps: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("ps --json: {e}: {out}"));
        ps["data"]["instances"].as_array().unwrap().clone()
    }
}

const IMAGE: &str = "alpine:3.20";

const ENGINE_ENV: [&str; 11] = [
    "PATH", "HOME", "TMPDIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "DOCKER_HOST",
    "DOCKER_CONFIG", "DOCKER_CONTEXT", "CONTAINER_HOST",
];

fn engine() -> String {
    std::env::var("DEVSANDBOX_RUNTIME").ok().filter(|e| !e.is_empty()).unwrap_or_else(|| "docker".into())
}

const PROBE: &str = "HOST_INSTANCE_PROBE";

const ANSWER: &str = "the answer is ";

#[test]
fn in_the_sandbox() {
    let Ok(probe) = std::env::var(PROBE) else { return };
    let (what, arg) = probe.split_once(' ').unwrap();
    if what == "said-by" {
        return println!("\n{ANSWER}{}", said_by(arg));
    }
    let done = |code: libc::c_int| if code == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    let result = match what {
        "connect" => UnixStream::connect(arg).map(|_| ()),
        "kill" => done(unsafe { libc::kill(arg.parse().unwrap(), libc::SIGKILL) }),
        "type" => done(unsafe { libc::ioctl(0, libc::TIOCSTI as _, c"x".as_ptr()) }),
        "resize" => done(unsafe { libc::ioctl(0, libc::TIOCGWINSZ as _, [0u16; 4].as_mut_ptr()) }),
        "connect-in" => reach_in(Path::new(arg)),
        other => panic!("unknown probe {other}"),
    };
    println!("\n{ANSWER}{}", result.map_or_else(|e| e.raw_os_error().unwrap_or(-1), |()| 0));
}

fn said_by(var: &str) -> String {
    let port: u16 = std::env::var(var).unwrap_or_else(|_| panic!("no {var}")).parse().unwrap();
    let mut said = String::new();
    soon("the service answers", || {
        said.clear();
        let asked = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).and_then(|mut service| {
            service.set_read_timeout(Some(Duration::from_secs(2)))?;
            service.read_to_string(&mut said)
        });
        asked.is_ok() && !said.trim().is_empty()
    });
    said.trim().to_string()
}

fn reach_in(dir: &Path) -> std::io::Result<()> {
    std::env::set_current_dir(dir)?;
    UnixStream::connect("sock").map(drop)
}

#[test_utils::host_test]
fn two_instances_of_a_repo_run_on_the_host_each_in_its_own_folder() -> Result<(), String> {
    let hook = |name: &str| format!("{name}Command = '''echo \"{name} $PWD $WHO\" >> \"$LOG\"'''\n");
    let host = Host::new(
        "two",
        &(["postStart", "onCreate", "postCreate", "updateContent"].map(hook).concat()
            + "initializeCommand = '''echo \"initialize $PWD\" >> logs/log'''\n\
               os-sandbox-write = [\"logs\"]\n\
               containerEnv = { WHO = \"me\", LOG = \"${localWorkspaceFolder}/../logs/log\" }\n\
               remoteEnv = { AT = \"${containerWorkspaceFolder}\", SAID = \"${containerEnv:HOST_SAYS}\" }\n"),
    );

    let (first, second) = (host.run(), host.run());
    let (repo, worktree) = (host.repo(), host.worktree("app-2"));
    assert_eq!((&first["name"], &first["folder"], &first["worktree"]), (&json!("app"), &json!(repo), &json!(null)));
    assert_eq!((&second["name"], &second["folder"], &second["worktree"]), (&json!("app-2"), &json!(worktree), &json!(worktree)));
    for run in [&first, &second] {
        assert_eq!((&run["container"], &run["workspace"]), (&json!(null), &run["folder"]));
    }
    assert!(worktree.join("README").is_file());

    let ran = |folder: &Path| {
        let steps = ["onCreate", "updateContent", "postCreate", "postStart"];
        let steps = steps.map(|step| format!("{step} {} me\n", folder.display())).concat();
        format!("initialize {}\n{steps}", host.root.join("cfg").display())
    };
    let log = std::fs::read_to_string(host.root.join("cfg/logs/log")).unwrap();
    assert_eq!(log, ran(&repo) + &ran(&worktree));

    let said = host.devsandbox(&["exec", "app-2", "--", "sh", "-c", "echo \"$PWD|$WHO|$AT|$SAID|$HOST_SAYS\""]).ok();
    assert_eq!(said, format!("{0}|me|{0}|hello|hello\n", worktree.display()));
    let ran = host.fed("over stdin\n", &["exec", "app", "--", "sh", "-c", "read -r line; echo \"got $line\"; exit 7"]);
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(7), "got over stdin\n"), "{ran}");
    let ran = host.fed("echo in \"$PWD\"; exit 3\n", &["exec", "app"]);
    assert_eq!((ran.code, ran.stdout.as_str()), (Some(3), format!("in {}\n", repo.display()).as_str()), "the login shell: {ran}");
    let ran = host.devsandbox(&["exec", "app", "--", "no-such-program"]);
    assert_eq!(ran.code, Some(127), "{ran}");

    let rows = host.listed();
    assert_eq!(rows.iter().map(|r| r["name"].as_str().unwrap()).collect::<Vec<_>>(), ["app", "app-2"]);
    for row in &rows {
        assert_eq!((&row["status"], &row["container"], &row["runtime"], &row["drift"]), (&json!({"state": "host"}), &json!(null), &json!(null), &json!(null)));
    }
    Ok(())
}

#[test_utils::host_test]
fn with_no_credential_an_exec_has_the_callers_env_and_says_nothing() -> Result<(), String> {
    let host = Host::new("env", "containerEnv = { WHO = \"me\" }\naccess.anthropic.enabled = false");
    host.run();
    let ran = host.devsandbox(&["exec", "app", "--", "/usr/bin/env"]);
    assert!(ran.code == Some(0) && !ran.stderr.contains("warning") && !ran.stderr.contains("login"), "{ran}");
    let mut got: Vec<&str> = ran.stdout.lines().map(|l| l.split_once('=').unwrap().0).collect();
    got.retain(|k| !["PWD", "SHLVL", "_", "OLDPWD", "__CF_USER_TEXT_ENCODING"].contains(k));
    got.sort();
    let callers_and_the_sandboxs = [
        "BUN_INSTALL_CACHE_DIR", "CARGO_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "DENO_DIR", "DEVSANDBOX_INSIDE",
        "GH_CONFIG_DIR", "GIT_CONFIG_NOSYSTEM",
        "GOCACHE", "GOMODCACHE", "GOPATH", "HOME", "HOST_SAYS", "PATH", "PIP_CACHE_DIR", "SHELL", "TMPDIR", "TMUX_TMPDIR",
        "UV_CACHE_DIR", "WHO", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME",
        "YARN_GLOBAL_FOLDER", "npm_config_cache", "npm_config_store_dir", "npm_config_userconfig", "pnpm_config_store_dir",
    ];
    assert_eq!(got, callers_and_the_sandboxs, "{ran}");
    Ok(())
}

fn free_ports_from(start: u16) -> u16 {
    let free = |port: u16| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).is_ok() && TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok();
    let mut bases = (start..start + 3000).step_by(10);
    bases.find(|base| (*base..base + 10).all(free)).expect("ten free ports in a row")
}

#[test_utils::host_test]
fn each_instance_keeps_ports_of_its_own_until_rm() -> Result<(), String> {
    let base = free_ports_from(20000);
    let host = Host::new(
        "ports",
        &format!(
            "port-env = {{ API_PORT = {base}, PORT = {base} }}\n\
             os-sandbox-write = [\"logs\"]\n\
             containerEnv = {{ URL = \"http://localhost:${{containerEnv:PORT}}\" }}\n\
             remoteEnv = {{ API = \"at ${{containerEnv:API_PORT}}\" }}\n\
             initializeCommand = '''echo \"$API_PORT $PORT\" >> logs/ports'''\n\
             postCreateCommand = '''echo \"$API_PORT $PORT\" > ports'''\n"
        ),
    );
    let given = |api: u16, port: u16| json!({"API_PORT": api, "PORT": port});

    let first = host.run();
    assert_eq!(first["ports"], given(base, base + 1));
    let second = host.run();
    assert_eq!(second["ports"], given(base + 2, base + 3), "nothing listens on the first one's");
    let _firsts_server = TcpListener::bind((Ipv4Addr::LOCALHOST, base + 1)).unwrap();
    let _a_strangers = TcpListener::bind((Ipv4Addr::LOCALHOST, base + 4)).unwrap();
    let third = host.run();
    assert_eq!(third["ports"], given(base + 5, base + 6));

    let hooks = std::fs::read_to_string(host.root.join("cfg/logs/ports")).unwrap();
    assert_eq!(hooks, format!("{base} {}\n{} {}\n{} {}\n", base + 1, base + 2, base + 3, base + 5, base + 6));
    assert_eq!(std::fs::read_to_string(host.worktree("app-2").join("ports")).unwrap(), format!("{} {}\n", base + 2, base + 3));

    let seen = |instance: &str| {
        let mut exec = host.command("", &["exec", instance, "--", "sh", "-c", "echo \"$API_PORT $PORT $URL $API\""]);
        let out = exec.env("PORT", "1").stdin(Stdio::null()).output().unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let (api, port) = (base + 2, base + 3);
    let want = format!("{api} {port} http://localhost:{port} at {api}\n");
    assert_eq!([seen("app-2"), seen("app-2")], [want.clone(), want.clone()], "over the caller's own PORT, each time");
    let mut session = host.terminal(&["exec", "app-2"]);
    session.types("echo \"in $PORT\"; exit\n");
    session.shows(&format!("in {port}"));
    assert_eq!(session.code(), Some(0));

    host.devsandbox(&["rename", "app-2", "web"]).ok();
    assert_eq!(seen("web"), want);
    let web = host.listed().into_iter().find(|r| r["name"] == "web").unwrap();
    assert_eq!(web["ports"], second["ports"]);
    host.devsandbox(&["port", "web", "3000"]).refused(&format!("Its ports: API_PORT={api}, PORT={port}"));

    host.devsandbox(&["rm", "web", "--delete-branch", "--force"]).ok();
    let next = host.devsandbox(&["run", "app", "--name", "again"]);
    assert!(next.stderr.contains(&format!("port: API_PORT={api} ({base} is taken)\n")), "{next}");
    next.ok();
    assert_eq!(seen("again"), want, "free again once removed");
    Ok(())
}

const SAYS_ITS_ID: &str = "command = [\"sh\", \"-c\", \"trap exit TERM; nc -lk -p 5432 -e hostname & wait\"]";

#[test_utils::docker_test]
fn each_instance_has_services_of_its_own_on_ports_it_keeps() -> Result<(), String> {
    let (base, shared) = (free_ports_from(27000), free_ports_from(30000));
    let me = std::env::current_exe().unwrap();
    let host = Host::with_services(
        "services",
        &format!(
            "services = [\"db\", \"cache\"]\n\
             port-env = {{ CACHE_PORT = \"cache:5432\", DB_PORT = \"db:5432\", PORT = {base} }}\n\
             containerEnv = {{ URL = \"db://127.0.0.1:${{containerEnv:DB_PORT}}\", {PROBE} = \"said-by DB_PORT\" }}\n\
             postCreateCommand = '''\"{}\" --exact in_the_sandbox --nocapture > said'''\n\
             [services.db]\nimage = \"{IMAGE}\"\nports = [\"5432\"]\n{SAYS_ITS_ID}\n\
             [services.cache]\nimage = \"{IMAGE}\"\nscope = \"global\"\nports = [\"127.0.0.1:{shared}:5432\"]\n{SAYS_ITS_ID}\n",
            me.display()
        ),
    )?;
    let ran = |what: &str| host.devsandbox(&[what, "app"]).ok();
    let db_port = |run: &Value| run["ports"]["DB_PORT"].as_u64().unwrap();
    let env = |instance: &str| host.sh(instance, "echo \"$DB_PORT $CACHE_PORT $URL\"").ok();
    let says = |instance: &str| host.probe(instance, "said-by DB_PORT");

    let (first, second) = (host.run(), host.run());
    assert_eq!((&first["container"], &first["runtime"]), (&json!(null), &json!(null)));
    let (one, two) = (db_port(&first), db_port(&second));
    assert_ne!(one, two);
    for (instance, port) in [("app", one), ("app-2", two)] {
        assert_eq!(env(instance), format!("{port} {shared} db://127.0.0.1:{port}\n"));
    }
    let project = host.project().unwrap().clone();
    let container = |own: &str| format!("devsandbox-svc-{project}-{own}");
    let id = |name: &str| host.on_engine(&["inspect", "--format", "{{.Config.Hostname}}", name]).trim().to_string();
    let all = [container("app-2-db"), container("app-db"), container("cache")];
    assert_eq!(host.containers(&project), all);
    for (instance, folder) in [("app", host.repo()), ("app-2", host.worktree("app-2"))] {
        let own = id(&container(&format!("{instance}-db")));
        assert_eq!(says(instance), own, "through $DB_PORT, inside the OS's sandbox");
        let hook = std::fs::read_to_string(folder.join("said")).unwrap();
        assert!(hook.contains(&format!("{ANSWER}{own}")), "in a lifecycle command: {hook}");
    }
    let published = host.on_engine(&["port", &container("app-db")]);
    assert_eq!(published.trim(), format!("5432/tcp -> 127.0.0.1:{one}"), "on loopback only, once");

    let listed: Value = serde_json::from_str(&host.devsandbox(&["service", "ls", "--json"]).ok()).unwrap();
    for service in listed["data"].as_array().unwrap() {
        assert_eq!(service["used_by"], json!(["app", "app-2"]), "{service}");
    }
    host.devsandbox(&["gc", "--force"]).ok();
    assert_eq!(host.containers(&project), all);

    let up = |name: &str| host.on_engine(&["inspect", "--format", "{{.State.Running}}", name]).trim() == "true";
    let before = id(&container("app-db"));
    assert!(ran("stop").contains("stopped the services of app: db"));
    assert_eq!([up(&container("app-db")), up(&container("app-2-db")), up(&container("cache"))], [false, true, true]);
    host.devsandbox(&["gc", "--force"]).ok();
    assert_eq!(host.containers(&project), all, "stopped, not unused");
    assert!(ran("start").contains("started the services of app: db"));
    assert_eq!((says("app"), db_port(&host.listed()[0])), (before.clone(), one));
    assert!(ran("start").contains("nothing to start"));

    host.on_engine(&["rm", "-f", &container("app-db")]);
    ran("start");
    host.devsandbox(&["service", "rebuild", "db"]).ok();
    let after = id(&container("app-db"));
    assert_ne!(after, before);
    assert_eq!(says("app"), after, "a new one, on the port recorded");

    host.devsandbox(&["rename", "app", "web"]).ok();
    assert_eq!(says("web"), after);
    for instance in ["web", "app-2"] {
        host.devsandbox(&["rm", instance, "--force", "--delete-branch"]).ok();
    }
    assert_eq!(host.containers(&project), [container("cache")], "shared, so `gc`'s to remove");
    host.devsandbox(&["gc", "--force"]).ok();
    assert_eq!((host.containers(&project), host.networks(&project)), (Vec::new(), Vec::new()));
    Ok(())
}

#[test_utils::docker_test]
fn a_failed_run_keeps_its_services_until_rm() -> Result<(), String> {
    let host = Host::with_services(
        "services-failed",
        &format!("services = [\"db\"]\npostCreateCommand = \"exit 4\"\n[services.db]\nimage = \"{IMAGE}\"\n{SAYS_ITS_ID}\n"),
    )?;
    host.devsandbox(&["run", "app"]).refused("postCreateCommand failed");
    let project = host.project().unwrap().clone();
    assert_eq!(host.containers(&project), [format!("devsandbox-svc-{project}-app-db")]);
    host.devsandbox(&["rm", "app"]).ok();
    assert_eq!((host.containers(&project), host.networks(&project)), (Vec::new(), Vec::new()));
    Ok(())
}

#[test_utils::host_test]
fn services_with_no_runtime_make_nothing_and_say_which() -> Result<(), String> {
    let host = Host::new("services-none", "runtime = \"docker\"\nservices = [\"db\"]\n[services.db]\nimage = \"i\"");
    host.devsandbox(&["run", "app"]).refused("its services (`db`) run in containers on docker, which can't be used here: `docker` isn't on PATH");
    assert!(!host.root.join("data/devsandbox/state.toml").exists() || host.listed().is_empty());
    Ok(())
}

#[test_utils::host_test]
fn without_the_oss_sandbox_the_ports_are_there_too_and_env_cant_move_them() -> Result<(), String> {
    let base = free_ports_from(24000);
    let host = Host::new("ports-bare", &format!("os-sandbox = false\nport-env = {{ PORT = {base} }}\ninitializeCommand = \"echo $PORT > given\""));
    host.devsandbox(&["run", "app", "--env", "PORT=1"]).refused("--env `PORT`: the sandbox's `port-env` sets it");
    assert!(host.listed().is_empty());
    assert_eq!(host.run()["ports"], json!({"PORT": base}));
    assert_eq!(std::fs::read_to_string(host.root.join("cfg/given")).unwrap(), format!("{base}\n"));
    let mut exec = host.command("", &["exec", "app", "--", "sh", "-c", "echo $PORT"]);
    let out = exec.env("PORT", "1").stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{base}\n"));
    Ok(())
}

#[test_utils::host_test]
fn what_needs_a_container_is_refused_and_rm_keeps_uncommitted_work() -> Result<(), String> {
    let host = Host::new("rm", "");
    host.run();
    host.run();
    for args in [
        &["start", "app"][..],
        &["rebuild", "app"],
        &["logs", "app"],
        &["inspect", "app"],
        &["port", "app", "3000"],
        &["exec", "--service", "db", "app"],
    ] {
        host.devsandbox(args).refused("`app` runs on this host, without a container");
    }
    for verb in ["stop", "start", "rebuild"] {
        let ran = host.devsandbox(&[verb, "--all"]);
        assert!(!ran.stderr.contains("`app"), "skipped without a word: {ran}");
    }

    let worktree = host.worktree("app-2");
    std::fs::write(worktree.join("draft"), "unsaved").unwrap();
    host.devsandbox(&["rm", "app-2", "--delete-branch"]).refused("uncommitted or untracked changes");
    assert!(worktree.join("draft").is_file());
    assert_eq!(host.listed().len(), 2);

    std::fs::remove_file(worktree.join("draft")).unwrap();
    assert!(host.git(&["branch", "--list"]).contains("sandbox/app-2"));
    host.devsandbox(&["rm", "app-2", "--delete-branch"]).ok();
    assert!(!worktree.exists());
    assert!(!host.git(&["branch", "--list"]).contains("sandbox/app-2"));
    host.devsandbox(&["rm", "app"]).ok();
    assert!(host.repo().join("README").is_file(), "its folder is the user's own");
    assert!(host.listed().is_empty());
    Ok(())
}

#[test_utils::host_test]
fn a_failed_hook_keeps_the_instance_to_look_into() -> Result<(), String> {
    let host = Host::new("failed", "postCreateCommand = \"exit 4\"");
    host.devsandbox(&["run", "app"]).refused("postCreateCommand failed");
    let rows = host.listed();
    assert_eq!((&rows[0]["phase"]["state"], &rows[0]["phase"]["step"]), (&json!("failed"), &json!("postCreateCommand")));
    assert_eq!(host.devsandbox(&["exec", "app", "--", "sh", "-c", "echo still here"]).ok(), "still here\n");
    host.devsandbox(&["rm", "app"]).ok();
    assert!(host.listed().is_empty());
    Ok(())
}

#[test]
fn a_run_not_typed_here_makes_nothing() {
    let host = Host::new("asked", "initializeCommand = \"echo ran > ran\"");
    for flag in ["--no-host", "--place", "--dispatcher=d"] {
        host.devsandbox(&["run", flag, "app"]).refused("can't start it");
    }
    assert!(!host.root.join("cfg/ran").exists());
    assert!(host.listed().is_empty());
}

#[test_utils::host_test]
fn what_is_outside_is_not_written_and_your_logins_are_not_read() -> Result<(), String> {
    let host = Host::new("files", "containerEnv = { TOKEN = \"in-the-env\" }");
    let home = host.root.join("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let secrets = [home.join(".ssh/id"), home.join(".netrc"), host.root.join("config/gh/hosts.yml")];
    std::fs::create_dir_all(host.root.join("config/gh")).unwrap();
    for secret in &secrets {
        std::fs::write(secret, "SECRET").unwrap();
    }
    std::fs::write(home.join("notes"), "plain\n").unwrap();
    host.run();

    for path in secrets.iter().chain([&host.root.join("data/devsandbox/state.toml")]) {
        let ran = host.sh("app", &format!("/bin/cat '{0}'; echo mine > '{0}'", path.display()));
        assert_eq!(ran.stdout, "", "{ran}");
        assert!(!std::fs::read_to_string(path).unwrap().contains("mine"), "{ran}");
    }
    let names = host.sh("app", &format!("/bin/ls '{0}/.ssh' '{0}/../data/devsandbox'", home.display()));
    assert!(!names.stdout.lines().any(|name| ["id", "state.toml"].contains(&name)), "{names}");

    assert_eq!(host.sh("app", "/bin/cat \"$HOME/notes\"").ok(), "plain\n");
    for outside in ["$HOME/notes", "$HOME/new", "../new"] {
        let ran = host.sh("app", &format!("echo mine >> \"{outside}\""));
        assert_ne!(ran.code, Some(0), "{ran}");
    }
    assert_eq!(std::fs::read_to_string(home.join("notes")).unwrap(), "plain\n");
    assert!(!home.join("new").exists() && !host.root.join("cfg/new").exists());
    host.sh("app", "echo mine > new").ok();
    assert_eq!(std::fs::read_to_string(host.repo().join("new")).unwrap(), "mine\n");

    if cfg!(target_os = "linux") {
        let ran = host.sh("app", "/bin/cat /proc/1/cmdline; echo; echo \"$TOKEN\"");
        let (bwrap, token) = ran.stdout.split_once('\n').unwrap();
        assert!(bwrap.contains("--args") && !bwrap.contains("in-the-env"), "{ran}");
        assert_eq!(token, "in-the-env\n");
    }
    Ok(())
}

#[test_utils::host_test]
fn a_commit_works_and_what_your_own_git_acts_on_stays() -> Result<(), String> {
    let host = Host::new("git", "os-sandbox-write = [\".\"]");
    host.run();
    host.run();
    let worktree = host.worktree("app-2");
    let git = host.repo().join(".git");
    let config = host.root.join("cfg/devsandboxes.toml");
    let kept = || {
        let files = [git.join("config"), worktree.join(".git"), git.join("worktrees/app-2/commondir"), git.join("worktrees/app-2/gitdir"), config.clone()];
        files.map(|f| std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("{}: {e}", f.display())))
    };
    let before = kept();

    let commit = "git -c user.name=t -c user.email=t@example.com commit -q";
    host.sh("app-2", &format!("echo more > more && git add more && {commit} -m second && git branch topic && git pack-refs --all")).ok();
    host.sh("app-2", &format!("git fetch -q '{}' main", host.repo().display())).ok();
    host.sh("app", &format!("echo base > base && git add base && {commit} -m base")).ok();
    assert!(host.git(&["log", "--format=%s", "sandbox/app-2"]).starts_with("second\n"));
    assert!(host.git(&["log", "--format=%s", "main"]).starts_with("base\n"));

    let (g, w, c) = (git.display(), worktree.display(), host.root.join("cfg"));
    let c = c.display();
    for attempt in [
        format!("echo x >> '{g}/config'"),
        format!("git -C '{w}' config core.fsmonitor ./x"),
        format!("echo x > '{g}/config.new' && /bin/mv -f '{g}/config.new' '{g}/config'"),
        format!("/bin/mv '{g}/config' '{g}/config.old'"),
        format!("/bin/rm -f '{g}/config'"),
        format!("echo x > '{g}/hooks/post-commit'"),
        format!("/bin/mv '{g}/hooks' '{g}/hooks.old'"),
        format!("/bin/mv '{g}' '{g}.old'"),
        format!("/bin/mv '{g}/worktrees' '{g}/worktrees.old'"),
        format!("/bin/mv '{g}/worktrees/app-2' '{g}/worktrees/app-3'"),
        format!("echo x > '{g}/worktrees/app-2/commondir'"),
        format!("echo x > '{w}/.git'"),
        format!("/bin/mv '{w}/.git' '{w}/.git.old'"),
        format!("/bin/mv '{w}' '{w}.old'"),
        format!("echo x >> '{c}/devsandboxes.toml'"),
        format!("/bin/mv '{c}/devsandboxes.toml' '{c}/old.toml'"),
        format!("/bin/mv '{c}' '{c}.old'"),
    ] {
        for instance in ["app", "app-2"] {
            let ran = host.sh(instance, &attempt);
            assert_ne!(ran.code, Some(0), "{attempt}: {ran}");
        }
    }
    assert_eq!(kept(), before);
    assert!(!git.join("hooks/post-commit").exists());

    let planted = host.sh("app", &format!("echo /elsewhere > '{g}/commondir'"));
    assert!(!git.join("commondir").exists(), "{planted}");
    assert_eq!(planted.stderr.contains("left a `commondir`"), cfg!(target_os = "linux"), "{planted}");
    host.git(&["status"]);
    Ok(())
}

#[test_utils::host_test]
fn sockets_and_processes_outside_are_out_of_reach() -> Result<(), String> {
    let host = Host::new("reach", "");
    host.run();
    let (outside, inside) = (host.root.join("home/o.sock"), host.repo().join("i.sock"));
    let _listening = [&outside, &inside].map(|path| UnixListener::bind(path).unwrap());
    assert_ne!(host.probe("app", &format!("connect {}", outside.display())), "0");
    assert_eq!(host.probe("app", &format!("connect {}", inside.display())), "0");

    let mut other = Command::new("/bin/sleep").arg("60").spawn().unwrap();
    let answer = host.probe("app", &format!("kill {}", other.id()));
    let alive = other.try_wait().unwrap().is_none();
    let _ = other.kill();
    let _ = other.wait();
    assert!(alive && answer != "0", "{answer}");
    host.sh("app", "/bin/sleep 60 & kill $!").ok();
    Ok(())
}

#[cfg(target_os = "linux")]
#[test_utils::host_test]
fn nothing_inside_types_into_the_terminal_and_no_file_of_ours_is_left_open() -> Result<(), String> {
    let host = Host::new("tty", "");
    host.run();
    assert_eq!(host.probe("app", "type x"), libc::EPERM.to_string());
    assert_eq!(host.probe("app", "resize x"), libc::ENOTTY.to_string(), "stdin is a pipe, so only the filter says EPERM");
    let open = host.sh("app", "/bin/ls -l /proc/self/fd").ok();
    assert!(open.contains("0 -> ") && !open.contains("memfd"), "{open}");
    Ok(())
}

#[test_utils::host_test]
fn what_the_lifecycle_runs_is_sandboxed_too() -> Result<(), String> {
    let host = Host::new(
        "hooks",
        "initializeCommand = '''(echo x > \"$HOME/init\") || true'''\n\
         postCreateCommand = '''(echo x > \"$HOME/hook\") || echo refused > said'''",
    );
    host.run();
    assert_eq!(std::fs::read_to_string(host.repo().join("said")).unwrap(), "refused\n");
    for file in ["init", "hook"] {
        assert!(!host.root.join("home").join(file).exists(), "{file}");
    }
    Ok(())
}

#[test_utils::host_test]
fn os_sandbox_write_opens_one_more_path_and_never_what_is_hidden() -> Result<(), String> {
    let host = Host::new("write", "os-sandbox-write = [\"~/cache/x\"]");
    host.run();
    host.sh("app", "echo kept > \"$HOME/cache/x/f\"").ok();
    assert_eq!(std::fs::read_to_string(host.root.join("home/cache/x/f")).unwrap(), "kept\n");
    assert_ne!(host.sh("app", "echo x > \"$HOME/cache/f\"").code, Some(0));

    let config = host.root.join("cfg/devsandboxes.toml");
    for (path, why) in [("~", "it is your home directory"), ("/", "it holds your home directory"), ("~/.ssh", "which a sandbox never sees")] {
        std::fs::write(&config, format!("[sandbox.app]\nfolder = \"repo\"\nisolation = \"none\"\nos-sandbox-write = [\"{path}\"]\n")).unwrap();
        host.devsandbox(&["run", "app"]).refused(why);
    }
    assert_eq!(host.listed().len(), 1);
    std::fs::write(&config, "[sandbox.app]\nfolder = \"repo\"\nisolation = \"none\"\nos-sandbox = false\n").unwrap();
    assert_ne!(host.sh("app", "echo x > \"$HOME/cache/f\"").code, Some(0), "decided when it was made");
    Ok(())
}

#[test]
fn without_the_oss_sandbox_an_instance_has_all_you_have() {
    let host = Host::new("bare", "os-sandbox = false\npostCreateCommand = '''echo hook > \"$HOME/hook\"'''");
    host.run();
    assert_eq!(std::fs::read_to_string(host.root.join("home/hook")).unwrap(), "hook\n");
    let ran = host.sh("app", "echo \"$TMPDIR|$DEVSANDBOX_INSIDE|$CLAUDE_CONFIG_DIR$CODEX_HOME$GH_CONFIG_DIR$CARGO_HOME$npm_config_cache\"; echo x > \"$HOME/f\"").ok();
    assert_eq!(ran, format!("{}||\n", host.root.join("tmp").display()));
    assert!(host.root.join("home/f").is_file() && !host.root.join("data/devsandbox/on-host/app/tmp").exists());
}

const ID: &str = "1700000000-ab12";

const BEATS: &str = "i=0; while [ $i -lt 500 ]; do i=$((i+1)); echo x >> \"$PWD/beats\"; /bin/sleep 0.1; done";

fn beating(folder: &Path) -> bool {
    let beats = || std::fs::metadata(folder.join("beats")).map_or(0, |m| m.len());
    let before = beats();
    std::thread::sleep(Duration::from_millis(600));
    beats() > before
}

#[track_caller]
fn starts_beating(folder: &Path) {
    soon("what was started writes", || beating(folder));
}

fn a_session_lasts(host: &Host) {
    host.run();
    let script = "n=0; while read -r line; do n=$((n+1)); echo \"got $n $line $TERM\"; [ \"$line\" = bye ] && exit 7; done";
    let mut first = host.terminal(&["exec", "app", "--", "/bin/sh", "-c", script]);
    first.types("one\r");
    first.shows("got 1 one xterm-test");
    let listed = host.sessions("app");
    assert!(listed.contains(" running attached ") && listed.lines().count() == 1, "{listed}");
    assert_eq!(host.activity("app"), json!({"sessions": 1, "runs": 0}));

    first.child.kill().unwrap();
    drop(first);
    soon("the session is let go", || host.sessions("app").contains(" running detached "));
    let mut second = host.terminal(&["exec", "app", "--attach"]);
    second.types("two\r");
    second.shows("got 2 two");
    let id = host.sessions("app").split(' ').next().unwrap().to_string();
    let mut third = host.terminal(&["exec", "app", &format!("--attach={id}")]);
    second.shows("was attached elsewhere");
    assert_eq!(second.code(), Some(251));
    third.types("bye\r");
    third.shows("got 3 bye");
    assert_eq!(third.code(), Some(7));
    let listed = host.sessions("app");
    assert!(listed.starts_with(&format!("{id} exited 7 ")), "{listed}");
    assert_eq!(host.activity("app"), json!(null));
    let gone = host.terminal(&["exec", "app", &format!("--attach={ID}")]);
    assert_eq!(gone.code(), Some(250));
}

#[test_utils::host_test]
fn a_session_outlives_its_client_and_the_next_one_finds_the_same_program() -> Result<(), String> {
    a_session_lasts(&Host::new("session", ""));
    Ok(())
}

#[test]
fn a_session_lasts_without_the_oss_sandbox_too() {
    a_session_lasts(&Host::new("session-bare", "os-sandbox = false"));
}

#[test_utils::host_test]
fn a_plain_shell_and_its_exit_code_survive_the_oss_sandbox() -> Result<(), String> {
    let host = Host::new("plain-shell", "");
    host.run();
    for (typed, code) in [("exit\r", 0), ("exit 7\r", 7)] {
        let mut shell = host.terminal(&["exec", "app", "--", "/bin/sh"]);
        shell.types("echo in$((1+1))\r");
        shell.shows("in2");
        shell.types(typed);
        assert_eq!(shell.code(), Some(code), "{typed:?}");
    }
    let mut alone = host.terminal(&["exec", "app", "--", "/bin/sh", "-c", "echo ready; read -r line; echo got-$line; exit 3"]);
    alone.shows("ready");
    alone.types("\x1a");
    alone.types("more\r");
    alone.shows("got-more");
    assert_eq!(alone.code(), Some(3), "Ctrl-Z stops nothing that nobody could resume");
    Ok(())
}

#[test_utils::host_test]
fn the_keyboard_and_the_size_reach_the_program_of_a_session() -> Result<(), String> {
    let host = Host::new("keys", "");
    host.run();
    let mut shell = host.terminal(&["exec", "app", "--", "/bin/bash", "--norc", "-i"]);
    let sleeping = |shell: &mut Terminal| {
        shell.types("echo go$((1+1)); /bin/sleep 50\r");
        shell.shows("go2");
        std::thread::sleep(Duration::from_millis(400));
    };
    for key in ["\x03", "\x1c"] {
        sleeping(&mut shell);
        shell.types(key);
        shell.types("echo back$((1+1))\r");
        shell.shows("back2");
    }
    sleeping(&mut shell);
    shell.types("\x1a");
    shell.types("jobs; echo then$((1+1))\r");
    shell.shows("topped");
    shell.shows("then2");
    shell.types("fg\r");
    std::thread::sleep(Duration::from_millis(400));
    shell.types("\x03");
    shell.types("jobs; echo none$((1+1))\r");
    shell.shows("none2");
    shell.resized(41, 123);
    std::thread::sleep(Duration::from_millis(600));
    shell.types("/bin/stty size\r");
    shell.shows("41 123");
    shell.types("exit 5\r");
    assert_eq!(shell.code(), Some(5));

    let script = "trap 'exit 9' INT; echo ready; i=0; while [ $i -lt 500 ]; do i=$((i+1)); /bin/sleep 0.1; done";
    let mut trap = host.terminal(&["exec", "app", "--", "/bin/sh", "-c", script]);
    trap.shows("ready");
    trap.types("\x03");
    assert_eq!(trap.code(), Some(9));
    let missing = host.terminal(&["exec", "app", "--", "no-such-program"]);
    assert_eq!(missing.code(), Some(127));
    Ok(())
}

#[test_utils::host_test]
fn a_session_ends_when_told_to() -> Result<(), String> {
    let host = Host::new("end", "");
    host.run();
    let stubborn = format!("trap '' HUP; {BEATS}");
    for script in [BEATS, &stubborn] {
        let client = host.terminal(&["exec", "--session", ID, "app", "--", "/bin/sh", "-c", script]);
        starts_beating(&host.repo());
        let said = host.devsandbox(&["exec", "app", "--end", ID]).ok();
        assert!(said.contains(&format!("ended session {ID} in app")), "{said}");
        assert!(!beating(&host.repo()));
        assert!(client.code().is_some());
        assert_eq!(host.sessions("app"), "");
    }
    host.devsandbox(&["exec", "app", "--end", ID]).refused("no session 1700000000-ab12 in app");
    Ok(())
}

fn left_behind_and_stopped(host: &Host, detached: bool) {
    host.run();
    let quiet = "</dev/null >/dev/null 2>&1 &";
    let repo = host.repo();
    host.sh("app", &format!("({BEATS}) {quiet}")).ok();
    starts_beating(&repo);
    assert_eq!(host.activity("app"), json!({"sessions": 0, "runs": 1}));
    let said = host.devsandbox(&["stop", "app"]).ok();
    assert!(said.contains("stopped app: ended 1 run"), "{said}");
    assert!(!beating(&repo));
    assert_eq!(host.activity("app"), json!(null));
    let said = host.devsandbox(&["stop", "app"]).ok();
    assert!(said.contains("nothing runs in app"), "{said}");

    if detached {
        let script = format!("/usr/bin/perl -MPOSIX -e 'setsid(); exec @ARGV' /bin/sh -c '{BEATS}' {quiet}");
        host.sh("app", &script).ok();
        starts_beating(&repo);
    }
    let _client = host.terminal(&["exec", "app", "--", "/bin/sh", "-c", BEATS]);
    starts_beating(&repo);
    let said = host.devsandbox(&["stop", "--all"]).ok();
    let ended = if detached { "1 session, 1 run" } else { "1 session" };
    assert!(said.contains(&format!("stopped app: ended {ended}")), "{said}");
    assert!(!beating(&repo));
}

#[test_utils::host_test]
fn stop_ends_the_sessions_and_all_that_was_left_running_detached_or_not() -> Result<(), String> {
    left_behind_and_stopped(&Host::new("stop", ""), true);
    Ok(())
}

#[test]
fn stop_ends_what_was_left_running_without_the_oss_sandbox() {
    left_behind_and_stopped(&Host::new("stop-bare", "os-sandbox = false"), false);
}

#[test_utils::host_test]
fn rm_ends_what_runs_and_keeps_uncommitted_work_as_ever() -> Result<(), String> {
    let host = Host::new("rm-ends", "postStartCommand = '''(i=0; while [ $i -lt 500 ]; do i=$((i+1)); echo x >> beats; /bin/sleep 0.1; done) </dev/null >/dev/null 2>&1 &'''");
    host.run();
    host.run();
    let (repo, worktree) = (host.repo(), host.worktree("app-2"));
    assert_eq!(host.activity("app"), json!({"sessions": 0, "runs": 1}), "what a lifecycle command left");
    host.devsandbox(&["rm", "app-2", "--delete-branch"]).refused("uncommitted or untracked changes");
    assert!(beating(&worktree), "a refused rm ends nothing");
    host.devsandbox(&["rename", "app-2", "web"]).ok();
    assert_eq!(host.activity("web"), json!({"sessions": 0, "runs": 1}));
    host.devsandbox(&["rm", "web", "--delete-branch", "--force"]).ok();
    assert!(!worktree.exists() && !beating(&worktree));
    assert!(beating(&repo), "the other one's");
    let client = host.terminal(&["exec", "app", "--", "/bin/sh", "-i"]);
    soon("the session is there", || host.sessions("app").contains("running"));
    host.devsandbox(&["rm", "app"]).ok();
    assert!(!beating(&repo));
    assert!(client.code().is_some());
    assert!(!host.root.join("data/devsandbox/on-host/app").exists());
    Ok(())
}

#[test_utils::host_test]
fn a_sessions_socket_is_out_of_reach_from_inside() -> Result<(), String> {
    let host = Host::new("socket", "");
    host.run();
    let dir = host.root.join("data/devsandbox/on-host/app/sessions").join(ID);
    let me = std::env::current_exe().unwrap();
    let wait = "read -r go; exec \"$@\"";
    let args = ["exec", "--session", ID, "app", "--", "/bin/sh", "-c", wait, "sh", me.to_str().unwrap(), "--exact", "in_the_sandbox", "--nocapture"];
    let mut own = Terminal::new(host.command(&format!("connect-in {}", dir.display()), &args));
    soon("the session is there", || host.sessions("app").contains("running attached"));
    let outside = Command::new(&me).args(["--exact", "in_the_sandbox", "--nocapture"]).env(PROBE, format!("connect-in {}", dir.display())).output().unwrap();
    let outside = String::from_utf8_lossy(&outside.stdout).into_owned();
    assert!(outside.contains(&format!("{ANSWER}0\n")), "from outside it is reached: {outside}");
    assert_ne!(host.probe("app", &format!("connect-in {}", dir.display())), "0", "from another exec");
    for hidden in [&*dir, dir.parent().unwrap()] {
        let listed = host.sh("app", &format!("/bin/ls '{}'", hidden.display()));
        assert!(listed.code != Some(0) && listed.stdout.is_empty(), "{listed}");
    }
    own.types("go\r");
    own.shows(ANSWER);
    std::thread::sleep(Duration::from_millis(200));
    let shown = String::from_utf8_lossy(&own.shown.lock().unwrap()[own.read..]).into_owned();
    let answer = shown.lines().next().unwrap().trim().to_string();
    assert!(!answer.is_empty() && answer != "0", "from the session itself: {answer:?}");
    Ok(())
}

#[test_utils::host_test]
fn an_instances_own_dir_lasts_from_one_exec_to_the_next_until_rm() -> Result<(), String> {
    let host = Host::new("own", "");
    host.run();
    let own = host.root.join("data/devsandbox/on-host/app");
    host.sh("app", "true").ok();
    std::fs::write(own.join("ca/member.pem"), "PEM\n").unwrap();
    let own_dirs = "\"$TMPDIR\" \"$CLAUDE_CONFIG_DIR\" \"$CODEX_HOME\" \"$GH_CONFIG_DIR\"";
    host.sh("app", &format!("for dir in {own_dirs}; do echo kept > \"$dir/x\" || exit 1; done")).ok();
    host.devsandbox(&["rename", "app", "web"]).ok();
    assert_eq!(host.sh("web", &format!("for dir in {own_dirs}; do /bin/cat \"$dir/x\"; done")).ok(), "kept\n".repeat(4));
    assert!(own.join("codex/x").is_file() && own.join("gh/x").is_file());
    assert!(own.join("tmp/x").is_file(), "not the system's temp dir");

    let ca = own.join("ca/member.pem");
    let ran = host.sh("web", &format!("/bin/cat '{0}'; echo mine > '{0}'", ca.display()));
    assert!(ran.stdout == "PEM\n" && ran.code != Some(0), "{ran}");
    let moved = host.sh("web", &format!("/bin/mv '{0}/tmp' '{0}/tmp2'", own.display()));
    assert_ne!(moved.code, Some(0), "{moved}");

    host.devsandbox(&["exec", "web", "--", env!("CARGO_BIN_EXE_devsandbox"), "ps"]).refused("inside the sandbox of `web`");
    host.devsandbox(&["rm", "web"]).ok();
    assert!(!own.exists());
    Ok(())
}

struct Install {
    tool: &'static str,
    registry: &'static str,
    files: &'static [(&'static str, &'static str)],
    script: &'static str,
    made: &'static str,
    cache: &'static str,
}

const INSTALLS: [Install; 9] = [
    Install {
        tool: "cargo",
        registry: "index.crates.io",
        files: &[
            ("Cargo.toml", "[package]\nname = \"probe\"\nedition = \"2021\"\n[dependencies]\ncfg-if = \"=1.0.0\"\n[workspace]\n"),
            ("src/main.rs", "extern crate cfg_if;\n\nfn main() {}\n"),
        ],
        script: "cargo build",
        made: "target/debug/probe",
        cache: "cargo/registry",
    },
    Install {
        tool: "go",
        registry: "proxy.golang.org",
        files: &[
            ("go.mod", "module probe\n\ngo 1.18\n\nrequire github.com/pkg/errors v0.9.1\n"),
            ("main.go", "package main\n\nimport \"github.com/pkg/errors\"\n\nfunc main() { println(errors.New(\"x\") != nil) }\n"),
        ],
        script: "go mod tidy && go build -o probe .",
        made: "probe",
        cache: "go/pkg/mod/github.com/pkg/errors@v0.9.1",
    },
    Install {
        tool: "npm",
        registry: "registry.npmjs.org",
        files: &[("package.json", "{}")],
        script: "npm install --no-audit --no-fund is-number@7.0.0",
        made: "node_modules/is-number/index.js",
        cache: "npm/_cacache",
    },
    Install {
        tool: "pnpm",
        registry: "registry.npmjs.org",
        files: &[("package.json", "{}")],
        script: "pnpm add is-number@7.0.0",
        made: "node_modules/is-number/index.js",
        cache: "pnpm-store",
    },
    Install {
        tool: "yarn",
        registry: "registry.yarnpkg.com",
        files: &[("package.json", "{}")],
        script: "yarn add is-number@7.0.0",
        made: "node_modules/is-number/index.js",
        cache: "",
    },
    Install {
        tool: "pip3",
        registry: "pypi.org",
        files: &[],
        script: "pip3 install --disable-pip-version-check --target out six==1.17.0",
        made: "out/six.py",
        cache: "pip",
    },
    Install {
        tool: "uv",
        registry: "pypi.org",
        files: &[],
        script: "uv pip install --target out six==1.17.0",
        made: "out/six.py",
        cache: "uv",
    },
    Install {
        tool: "bun",
        registry: "registry.npmjs.org",
        files: &[("package.json", "{}")],
        script: "bun add is-number@7.0.0",
        made: "node_modules/is-number/index.js",
        cache: "bun",
    },
    Install {
        tool: "deno",
        registry: "registry.npmjs.org",
        files: &[("main.ts", "import \"npm:is-number@7.0.0\";\n")],
        script: "deno cache main.ts && echo > cached",
        made: "cached",
        cache: "deno",
    },
];

fn answers(registry: &str) -> Result<(), String> {
    let no = |why: String| format!("no network: {registry} can't be reached from outside the sandbox: {why}");
    let mut addresses = std::net::ToSocketAddrs::to_socket_addrs(&(registry, 443)).map_err(|e| no(e.to_string()))?;
    let connected = addresses.any(|at| std::net::TcpStream::connect_timeout(&at, Duration::from_secs(5)).is_ok());
    connected.then_some(()).ok_or_else(|| no("no answer".into()))
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        out.push(entry.path());
        if entry.file_type().unwrap().is_dir() {
            out.extend(files_in(&entry.path()));
        }
    }
    out.sort();
    out
}

impl Install {
    fn is_here(&self) -> bool {
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).any(|dir| dir.join(self.tool).is_file())
    }

    fn within(&self, host: &Host) -> Result<(), String> {
        answers(self.registry)?;
        let project = host.repo().join(self.tool);
        std::fs::create_dir_all(project.join("src")).unwrap();
        for (name, text) in self.files {
            std::fs::write(project.join(name), text).unwrap();
        }
        let script = format!("cd {} && {{ {}; }}", self.tool, self.script);
        let mut cmd = host.command("", &["exec", "app", "--", "/bin/sh", "-c", &script]);
        let real_home = PathBuf::from(std::env::var_os("HOME").unwrap());
        cmd.env("PATH", std::env::var_os("PATH").unwrap());
        cmd.env("RUSTUP_HOME", std::env::var_os("RUSTUP_HOME").unwrap_or_else(|| real_home.join(".rustup").into()));
        cmd.envs(std::env::var_os("RUSTUP_TOOLCHAIN").map(|toolchain| ("RUSTUP_TOOLCHAIN", toolchain)));
        let said = host.root.join(format!("{}.log", self.tool));
        let log = File::create(&said).unwrap();
        let mut child = cmd.stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(180);
        let ended = loop {
            match child.try_wait().unwrap() {
                Some(status) => break Some(status),
                None if Instant::now() > deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                None => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        let said = String::from_utf8_lossy(&std::fs::read(&said).unwrap()).into_owned();
        let how = ended.map_or("not done within 180 s".into(), |status| status.to_string());
        let about = format!("{}: {how}, and {} answered just before:\n{said}", self.script, self.registry);
        assert!(ended.is_some_and(|status| status.success()), "{about}");
        assert!(project.join(self.made).exists(), "no {}: {about}", self.made);
        let cache = host.root.join("data/devsandbox/on-host/app/cache").join(self.cache);
        assert!(cache.is_dir(), "no {}: {about}", cache.display());
        assert!(!host.repo().join(".pnpm-store").exists() && !project.join(".pnpm-store").exists(), "{about}");
        Ok(())
    }
}

#[test_utils::host_test]
fn installs_work_with_no_configuration_and_leave_nothing_in_the_home_nor_after_rm() -> Result<(), String> {
    let (here, missing): (Vec<Install>, Vec<Install>) = INSTALLS.into_iter().partition(Install::is_here);
    for install in missing {
        assert_ne!(install.tool, "cargo", "what runs this test is on its PATH");
        eprintln!("{} isn't installed here, so it isn't tried", install.tool);
    }
    let host = Host::new("installs", "");
    host.run();
    host.sh("app", "true").ok();
    let outside = || ["home", "cache"].map(|dir| files_in(&host.root.join(dir)));
    let before = outside();
    std::thread::scope(|scope| {
        let running: Vec<_> = here.iter().map(|install| (install.tool, scope.spawn(|| install.within(&host)))).collect();
        let ended: Vec<_> = running.into_iter().map(|(tool, thread)| (tool, thread.join())).collect();
        let failed: Vec<&str> = ended.iter().filter(|(_, result)| result.is_err()).map(|(tool, _)| *tool).collect();
        assert!(failed.is_empty(), "failed, each as said above: {failed:?}");
        ended.into_iter().try_for_each(|(_, result)| result.unwrap())
    })?;
    assert_eq!(outside(), before);
    host.devsandbox(&["rm", "app"]).ok();
    assert_eq!(files_in(&host.root.join("data/devsandbox/on-host")), Vec::<PathBuf>::new());
    Ok(())
}

#[test_utils::host_test]
fn a_cache_opened_in_the_home_is_the_one_used() -> Result<(), String> {
    let host = Host::new("opened", "os-sandbox-write = [\"~/.npm\"]\ncontainerEnv = { UV_CACHE_DIR = \"/mine\" }");
    host.run();
    let said = host.sh("app", "echo x > \"$npm_config_cache/f\"; echo x > \"$XDG_CACHE_HOME/f\"; echo \"$UV_CACHE_DIR\"").ok();
    assert_eq!(said, "/mine\n");
    assert!(host.root.join("home/.npm/f").is_file());
    assert!(host.root.join("data/devsandbox/on-host/app/cache/f").is_file());
    Ok(())
}

#[test_utils::host_test]
fn a_folder_swapped_for_a_link_is_not_entered() -> Result<(), String> {
    let host = Host::new("swap", "");
    host.run();
    std::fs::rename(host.repo(), host.root.join("cfg/repo.old")).unwrap();
    std::os::unix::fs::symlink(host.root.join("home"), host.repo()).unwrap();
    let ran = host.sh("app", "echo entered");
    assert!(ran.code == Some(1) && ran.stdout.is_empty() && ran.stderr.contains("replaced it with a link"), "{ran}");
    Ok(())
}

#[test]
fn install_deps_installs_nothing_where_nothing_is_needed_and_takes_no_name_from_outside_its_list() {
    let host = Host::new("deps", "os-sandbox = false");
    assert!(host.devsandbox(&["install", "deps"]).ok().contains("no sandbox of this config needs anything installed"));
    let forged = host.devsandbox(&["install", "deps", "--only=curl", "--yes"]);
    assert_eq!(forged.code, Some(2), "{forged}");
}

#[test]
fn a_run_refused_for_want_of_gvisor_has_made_nothing_so_it_can_be_run_again() {
    let host = Host::new("no-gvisor", "os-sandbox = false\n[sandbox.safe]\nfolder = \"repo\"\nimage = \"i\"\nisolation = \"gvisor\"\nruntime = \"docker\"");
    let calls = host.with_a_docker_that_has_no_gvisor();
    let before = host.git(&["for-each-ref"]);
    host.devsandbox(&["run", "safe"]).refused("`isolation = \"gvisor\"` can't be had here");
    let asked = std::fs::read_to_string(calls).unwrap();
    let changes = ["run", "rm", "build", "pull", "create", "start", "network"];
    assert!(!asked.lines().any(|l| changes.iter().any(|verb| l.split(' ').next() == Some(verb))), "{asked}");
    assert_eq!(host.git(&["for-each-ref"]), before);
    assert!(!host.root.join("cfg/.worktrees").exists());
    let state = std::fs::read_to_string(host.root.join("data/devsandbox/state.toml")).unwrap_or_default();
    assert!(!state.contains("safe"), "{state}");
}

struct Served {
    daemon: Child,
    run: PathBuf,
    host: Host,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.devsandbox(&["web", "stop"]);
        unsafe { libc::kill(self.daemon.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while matches!(self.daemon.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        let _ = std::fs::remove_dir_all(&self.run);
    }
}

const NOT_FOR_PROGRAMS: &str = "tskey-not-for-programs";

impl Served {
    fn new(host: Host) -> Served {
        let run = PathBuf::from(format!("/tmp/dsv-{}", host.root.file_name().unwrap().display()));
        let _ = std::fs::remove_dir_all(&run);
        std::fs::DirBuilder::new().create(&run).unwrap();
        std::fs::set_permissions(&run, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        std::fs::write(host.root.join("home/.zshrc"), "").unwrap();
        let daemon = Served::on(&host, &run)
            .arg("serve")
            .env_remove("SHELL")
            .env("TS_AUTHKEY", NOT_FOR_PROGRAMS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(host.root.join("serve.log")).unwrap())
            .spawn()
            .unwrap();
        let served = Served { daemon, run, host };
        soon("the daemon listens", || UnixStream::connect(served.run.join("devsandbox/serve.sock")).is_ok());
        served
    }

    fn on(host: &Host, run: &Path) -> Command {
        let mut cmd = host.within(Path::new(env!("CARGO_BIN_EXE_devsandbox")));
        cmd.env("XDG_RUNTIME_DIR", run);
        cmd
    }

    fn devsandbox(&self, args: &[&str]) -> Ran {
        let out = Served::on(&self.host, &self.run).args(args).stdin(Stdio::null()).output().unwrap();
        Ran {
            what: format!("devsandbox {args:?}"),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            has_engine: self.host.engine.is_some(),
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.host.root.join("serve.log")).unwrap()
    }

    fn browser(&self) -> browser::Browser {
        browser::Browser::new(&|args| self.devsandbox(args).ok())
    }

    fn host_terminals(&self, page: &browser::Browser, on: &str) -> String {
        self.devsandbox(&["web", "set", &page.id, "--host-terminals", on]).ok()
    }
}

#[test_utils::host_test]
fn a_paired_browser_opens_a_shell_in_the_sandbox_while_it_is_allowed_to() -> Result<(), String> {
    let host = Host::new("web", "");
    host.run();
    let served = Served::new(host);
    let page = served.browser();
    let refused = |status: u16| page.terminal("app", ID).err() == Some(status);
    soon("the page knows the instance and may not enter it", || refused(403));
    assert_eq!(page.ends("app", ID).0, 403);
    assert_eq!(served.host.sessions("app"), "", "nothing was started");
    let devices: Value = serde_json::from_str(&served.devsandbox(&["web", "devices", "--json"]).ok()).unwrap();
    assert_eq!(devices["data"]["devices"][0]["host_terminals"], json!(false));

    let said = served.host_terminals(&page, "on");
    assert!(said.contains("a shell on this host as you, inside the OS's sandbox"), "{said}");
    let mut tab = None;
    soon("the page may enter it", || {
        tab = page.terminal("app", ID).ok();
        tab.is_some()
    });
    let mut tab = tab.unwrap();
    tab.types("x=kept; echo in-$DEVSANDBOX_INSIDE-$TERM-$COLORTERM\r");
    tab.shows("in-app-xterm-256color-truecolor");
    tab.types("echo key-${TS_AUTHKEY:-none}; pwd\r");
    tab.shows("key-none");
    tab.shows(served.host.repo().to_str().unwrap());
    drop(tab);
    soon("the session is let go", || served.host.sessions("app").contains(" running detached "));

    let mut again = page.terminal("app", ID).ok().expect("the same session");
    again.types("echo still-$x\r");
    again.shows("still-kept");
    served.host_terminals(&page, "off");
    assert_eq!(again.closed(), (1008, "host terminals off".into()));
    assert!(refused(403));
    soon("its program goes on without it", || served.host.sessions("app").contains(" running detached "));
    served.devsandbox(&["exec", "app", "--end", ID]).ok();

    let log = served.log();
    assert!(log.contains(&format!("device {} opened a terminal in `app`, on this host", page.id)), "{log}");
    for secret in [page.token.as_str(), NOT_FOR_PROGRAMS, "still-"] {
        assert!(!log.contains(secret), "{secret} is in the log:\n{log}");
    }
    Ok(())
}

#[test]
fn without_the_oss_sandbox_no_permission_opens_an_instance_from_elsewhere() {
    let host = Host::new("web-bare", "os-sandbox = false");
    host.run();
    let served = Served::new(host);
    let page = served.browser();
    soon("the page knows the instance", || page.terminal("app", ID).err() == Some(403));
    served.host_terminals(&page, "on");
    soon("the page's permission changes nothing here", || page.terminal("app", ID).err() == Some(409));
    let ended = page.ends("app", ID);
    assert!(ended.0 == 500 && ended.1.to_string().contains("`os-sandbox = false`"), "{ended:?}");
    for from in ["containers", "sandboxed"] {
        for how in [&["--session", ID][..], &[]] {
            let args = [&["exec", "--from-elsewhere", from][..], how, &["app", "--", "/bin/sh", "-c", "echo in > entered"]].concat();
            served.host.devsandbox(&args).refused("`os-sandbox = false`");
        }
    }
    assert!(!served.host.repo().join("entered").exists());
}

#[test_utils::host_test]
fn an_exec_for_somebody_elsewhere_refuses_by_the_instances_own_record() -> Result<(), String> {
    let host = Host::new("elsewhere", "");
    host.run();
    let enter = |from: &str| host.devsandbox(&["exec", "--from-elsewhere", from, "app", "--", "/bin/sh", "-c", "echo $DEVSANDBOX_INSIDE"]);
    enter("containers").refused("terminals from elsewhere are off");
    for list in [&["--sessions"][..], &["--end", ID], &["--attach=1700000000-ab12"]] {
        host.devsandbox(&[&["exec", "--from-elsewhere", "containers", "app"][..], list].concat()).refused("terminals from elsewhere are off");
    }
    assert_eq!(enter("sandboxed").ok(), "app\n");
    Ok(())
}
