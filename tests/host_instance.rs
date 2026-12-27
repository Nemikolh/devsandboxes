//! End to end: the real `devsandbox` binary with `isolation = "none"`, on a
//! host with no container runtime: `PATH` holds `git` and `sh` only, so
//! anything that asked an engine would fail or say so.
//!
//! Every command runs `--in-process` with a cleared env, and its own `HOME`
//! and `XDG_*` dirs under a temp root, so no daemon starts and nothing of
//! the user's is read or written.
#![cfg(unix)]

use std::fmt::Display;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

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
        let root = std::env::temp_dir().join(format!("devsandbox-host-{test}-{}", std::process::id()));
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
        let mut cmd = self.within(Path::new(env!("CARGO_BIN_EXE_devsandbox")));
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

#[test]
fn two_instances_of_a_repo_run_on_the_host_each_in_its_own_folder() {
    let hook = |name: &str| format!("{name}Command = '''echo \"{name} $PWD $WHO\" >> \"$LOG\"'''\n");
    let host = Host::new(
        "two",
        &(["postStart", "onCreate", "postCreate", "updateContent"].map(hook).concat()
            + "initializeCommand = '''echo \"initialize $PWD\" >> log'''\n\
               containerEnv = { WHO = \"me\", LOG = \"${localWorkspaceFolder}/../log\" }\n\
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
    let log = std::fs::read_to_string(host.root.join("cfg/log")).unwrap();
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
}

#[test]
fn with_no_credential_an_exec_has_the_callers_env_and_says_nothing() {
    let host = Host::new("env", "containerEnv = { WHO = \"me\" }\naccess.anthropic.enabled = false");
    host.run();
    let ran = host.devsandbox(&["exec", "app", "--", "/usr/bin/env"]);
    assert!(ran.code == Some(0) && !ran.stderr.contains("warning") && !ran.stderr.contains("login"), "{ran}");
    let mut got: Vec<&str> = ran.stdout.lines().map(|l| l.split_once('=').unwrap().0).collect();
    got.retain(|k| !["PWD", "SHLVL", "_", "OLDPWD", "__CF_USER_TEXT_ENCODING"].contains(k));
    got.sort();
    let caller = [
        "GIT_CONFIG_NOSYSTEM", "HOME", "HOST_SAYS", "PATH", "SHELL", "TMPDIR", "WHO",
        "XDG_CACHE_HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR", "XDG_STATE_HOME",
    ];
    assert_eq!(got, caller, "{ran}");
}

#[test]
fn what_needs_a_container_is_refused_and_rm_keeps_uncommitted_work() {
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
}

#[test]
fn a_failed_hook_keeps_the_instance_to_look_into() {
    let host = Host::new("failed", "postCreateCommand = \"exit 4\"");
    host.devsandbox(&["run", "app"]).refused("postCreateCommand failed");
    let rows = host.listed();
    assert_eq!((&rows[0]["phase"]["state"], &rows[0]["phase"]["step"]), (&json!("failed"), &json!("postCreateCommand")));
    assert_eq!(host.devsandbox(&["exec", "app", "--", "sh", "-c", "echo still here"]).ok(), "still here\n");
    host.devsandbox(&["rm", "app"]).ok();
    assert!(host.listed().is_empty());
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
