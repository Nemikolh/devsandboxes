//! End to end: the real `devsandbox` binary with `isolation = "none"`, on a
//! host with no container runtime: `PATH` holds `git` and `sh` only, so
//! anything that asked an engine would fail or say so.
//!
//! Every command runs `--in-process` with a cleared env, and its own `HOME`
//! and `XDG_*` dirs under a temp root, so no daemon starts and nothing of
//! the user's is read or written. The root isn't in the system's temp dir,
//! which is another one, or writable, inside the OS's sandbox.
//!
//! What a shell can't try, this binary does when started inside by
//! [`Host::probe`], as [`in_the_sandbox`].
#![cfg(unix)]

use std::fmt::Display;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

#[path = "../src/test_support/portable.rs"]
#[allow(dead_code, reason = "shared with tests that need more of it")]
mod portable;

mod test_support {
    use std::fmt::Display;

    use super::portable::skip;

    pub enum Need {}

    pub fn gated<E: Display>(test: &str, _: &[Need], body: impl FnOnce() -> Result<(), E>) {
        if let Err(why) = os_sandbox().and_then(|()| body().map_err(|e| e.to_string())) {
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
            assert!(!self.stderr.contains(engine), "asked about {engine}: {self}");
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
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn found(program: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path).map(|dir| dir.join(program)).find(|p| p.is_file()).unwrap_or_else(|| panic!("no {program} on PATH"))
}

impl Host {
    fn new(test: &str, sandbox: &str) -> Host {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("host-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["bin", "home", "tmp", "cfg/repo"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let host = Host { root: root.canonicalize().unwrap() };
        for program in ["git", "sh"] {
            let wrapper = host.root.join("bin").join(program);
            std::fs::write(&wrapper, format!("#!/bin/sh\nexec '{}' \"$@\"\n", found(program).display())).unwrap();
            std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let config = format!("[sandbox.app]\nfolder = \"repo\"\nisolation = \"none\"\n{sandbox}\n");
        std::fs::write(host.root.join("cfg/devsandboxes.toml"), config).unwrap();
        std::fs::write(host.repo().join("README"), "hi\n").unwrap();
        host.git(&["init", "-q", "-b", "main"]);
        host.git(&["add", "README"]);
        host.git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "first"]);
        host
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

    fn asked(&self, probe: &str, stdin: &str, args: &[&str]) -> Ran {
        let mut cmd = self.within(Path::new(env!("CARGO_BIN_EXE_devsandbox")));
        if !probe.is_empty() {
            cmd.env(PROBE, probe);
        }
        cmd.arg("--in-process").arg("-C").arg(self.root.join("cfg")).args(args);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
        let out = child.wait_with_output().unwrap();
        Ran {
            what: format!("devsandbox {args:?}"),
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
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
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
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

const PROBE: &str = "HOST_INSTANCE_PROBE";

const ANSWER: &str = "the answer is ";

#[test]
fn in_the_sandbox() {
    let Ok(probe) = std::env::var(PROBE) else { return };
    let (what, arg) = probe.split_once(' ').unwrap();
    let done = |code: libc::c_int| if code == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    let result = match what {
        "connect" => UnixStream::connect(arg).map(|_| ()),
        "kill" => done(unsafe { libc::kill(arg.parse().unwrap(), libc::SIGKILL) }),
        "type" => done(unsafe { libc::ioctl(0, libc::TIOCSTI as _, c"x".as_ptr()) }),
        "resize" => done(unsafe { libc::ioctl(0, libc::TIOCGWINSZ as _, [0u16; 4].as_mut_ptr()) }),
        other => panic!("unknown probe {other}"),
    };
    println!("\n{ANSWER}{}", result.map_or_else(|e| e.raw_os_error().unwrap_or(-1), |()| 0));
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
        "CLAUDE_CONFIG_DIR", "DEVSANDBOX_INSIDE", "GIT_CONFIG_NOSYSTEM", "HOME", "HOST_SAYS", "PATH", "SHELL", "TMPDIR",
        "TMUX_TMPDIR", "WHO", "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME",
        "npm_config_userconfig",
    ];
    assert_eq!(got, callers_and_the_sandboxs, "{ran}");
    Ok(())
}

#[test_utils::host_test]
fn what_needs_a_container_is_refused_and_rm_keeps_uncommitted_work() -> Result<(), String> {
    let host = Host::new("rm", "");
    host.run();
    host.run();
    for args in [
        &["stop", "app"][..],
        &["start", "app"],
        &["rebuild", "app"],
        &["logs", "app"],
        &["inspect", "app"],
        &["port", "app", "3000"],
        &["exec", "--sessions", "app"],
        &["exec", "--session", "1700000000-ab12", "app", "sh"],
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
    let ran = host.sh("app", "echo \"$TMPDIR|$DEVSANDBOX_INSIDE|$CLAUDE_CONFIG_DIR\"; echo x > \"$HOME/f\"").ok();
    assert_eq!(ran, format!("{}||\n", host.root.join("tmp").display()));
    assert!(host.root.join("home/f").is_file() && !host.root.join("data/devsandbox/on-host").exists());
}

#[test_utils::host_test]
fn an_instances_own_dir_lasts_from_one_exec_to_the_next_until_rm() -> Result<(), String> {
    let host = Host::new("own", "");
    host.run();
    let own = host.root.join("data/devsandbox/on-host/app");
    host.sh("app", "true").ok();
    std::fs::write(own.join("ca/member.pem"), "PEM\n").unwrap();
    host.sh("app", "echo kept > \"$TMPDIR/x\" && echo kept > \"$CLAUDE_CONFIG_DIR/x\"").ok();
    host.devsandbox(&["rename", "app", "web"]).ok();
    assert_eq!(host.sh("web", "/bin/cat \"$TMPDIR/x\" \"$CLAUDE_CONFIG_DIR/x\"").ok(), "kept\nkept\n");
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
