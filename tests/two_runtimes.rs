//! End to end: the real `devsandbox` binary with docker and rootless podman
//! side by side on one host, docker the default: each instance and each copy
//! of a global service stays on its own engine, a move between them, and one
//! engine down. What the engines themselves list is the proof, never what
//! `devsandbox` says of them.
//!
//! On CI only the `test-podman` job runs these (`DEVSANDBOX_RUNTIME=podman`),
//! where a missing engine fails; the other jobs count them as not applicable.
//! Elsewhere they run wherever both engines answer.
//!
//! Every command runs `--in-process`, so no daemon is left behind. docker is
//! "down" for one command only, whose `DOCKER_HOST` names no socket. The
//! instance state is the test's own (`XDG_DATA_HOME`, podman's store linked
//! into it), but `XDG_RUNTIME_DIR` stays the user's: rootless podman hides
//! the rest of `/run` from its bridge networks, so links into it break them.
#![cfg(unix)]

use std::cell::OnceCell;
use std::fmt::Display;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

#[path = "../src/test_support/portable.rs"]
mod portable;

use portable::with_cleanup;

const DOCKER: &str = "docker";
const PODMAN: &str = "podman";
const IMAGE: &str = "alpine:3.20";
const DOCKER_DOWN: (&str, &str) = ("DOCKER_HOST", "unix:///nonexistent/docker.sock");

mod test_support {
    use super::*;

    pub enum Need {
        TwoRuntimes,
    }

    impl Need {
        fn missing(&self) -> Option<String> {
            let Need::TwoRuntimes = self;
            [DOCKER, PODMAN].into_iter().find_map(|engine| {
                let up = Command::new(engine).args(["ps", "-q"]).output().is_ok_and(|o| o.status.success());
                (!up).then(|| format!("{engine} unavailable, both docker and podman are needed"))
            })
        }
    }

    pub fn gated<E: Display>(test: &str, needs: &[Need], body: impl FnOnce() -> Result<(), E>) {
        let podman_job = std::env::var("DEVSANDBOX_RUNTIME").is_ok_and(|v| v == PODMAN);
        if portable::on_ci() && !podman_job {
            return eprintln!("{test}: not applicable here, CI's podman job runs it");
        }
        if let Some(why) = needs.iter().find_map(Need::missing) {
            return portable::skip(test, &why);
        }
        if let Err(why) = body() {
            portable::skip(test, &why.to_string());
        }
    }
}

#[test]
fn ci_has_the_job_these_tests_apply_to() {
    let ci = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(".github/workflows/ci.yml")).unwrap();
    assert!(ci.lines().any(|l| l.trim() == "DEVSANDBOX_RUNTIME: podman"), "no job sets it, so none runs these tests");
}

struct Ran {
    what: String,
    success: bool,
    stdout: String,
    stderr: String,
}

impl Ran {
    fn new(cmd: &mut Command) -> Ran {
        let out = cmd.stdin(Stdio::null()).output().unwrap_or_else(|e| panic!("{cmd:?}: {e}"));
        Ran {
            what: format!("{cmd:?} ({})", out.status),
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    #[track_caller]
    fn ok(self) -> String {
        assert!(self.success, "failed: {self}");
        self.stdout
    }

    #[track_caller]
    fn refused(self, why: &[&str]) {
        assert!(!self.success, "not refused: {self}");
        for part in why {
            assert!(self.stderr.contains(part), "refused without {part:?}: {self}");
        }
    }
}

impl Display for Ran {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}\n--- stdout\n{}\n--- stderr\n{}", self.what, self.stdout, self.stderr)
    }
}

struct Host {
    root: PathBuf,
    cfg: PathBuf,
    tag: String,
    project: OnceCell<String>,
}

impl Host {
    fn new(test: &str) -> Result<Host, String> {
        for engine in [DOCKER, PODMAN] {
            if !Ran::new(Command::new(engine).args(["image", "inspect", IMAGE])).success {
                let pull = Ran::new(Command::new(engine).args(["pull", "-q", IMAGE]));
                if !pull.success {
                    return Err(format!("cannot pull {IMAGE}: {pull}"));
                }
            }
        }
        let tag = format!("two-{test}-{}", std::process::id());
        let root = std::env::temp_dir().join(format!("devsandbox-{tag}"));
        let _ = std::fs::remove_dir_all(&root);
        let host = Host { cfg: root.join("cfg"), root, tag, project: OnceCell::new() };
        std::fs::create_dir_all(&host.cfg).unwrap();
        std::fs::create_dir_all(host.root.join("data")).unwrap();
        let (podman_store, _) = portable::podman_dirs(Command::new(PODMAN));
        std::os::unix::fs::symlink(podman_store, host.root.join("data/containers")).unwrap();
        Ok(host)
    }

    fn within(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env("XDG_DATA_HOME", self.root.join("data"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("DEVSANDBOX_RUNTIME", DOCKER)
            .env_remove("SSH_AUTH_SOCK");
        cmd
    }

    fn engine(&self, engine: &str, args: &[&str]) -> Ran {
        Ran::new(self.within(engine).args(args))
    }

    fn devsandbox_with(&self, env: &[(&str, &str)], args: &[&str]) -> Ran {
        let mut cmd = self.within(env!("CARGO_BIN_EXE_devsandbox"));
        cmd.arg("--in-process").arg("-C").arg(&self.cfg).args(args).envs(env.iter().copied());
        Ran::new(&mut cmd)
    }

    fn devsandbox(&self, args: &[&str]) -> Ran {
        self.devsandbox_with(&[], args)
    }

    fn write_config(&self, config: &str) {
        std::fs::write(self.cfg.join("devsandboxes.toml"), config).unwrap();
    }

    fn name(&self, short: &str) -> String {
        format!("{}-{short}", self.tag)
    }

    fn container(&self, short: &str) -> String {
        format!("devsandbox-{}-{short}", self.tag)
    }

    fn service(&self, service: &str) -> String {
        format!("devsandbox-svc-{}-{service}", self.project.get().expect("known once an instance ran"))
    }

    #[track_caller]
    fn run(&self, sandbox: &str) -> Value {
        let ran = self.devsandbox(&["run", sandbox, "--name", &self.name(sandbox), "--json"]);
        if let Some(project) = self.recorded_project() {
            let _ = self.project.set(project);
        }
        let out = ran.ok();
        let run: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("run --json: {e}: {out}"));
        run["data"].clone()
    }

    fn recorded_project(&self) -> Option<String> {
        let state = std::fs::read_to_string(self.root.join("data/devsandbox/state.toml")).ok()?;
        let state: toml::Table = state.parse().ok()?;
        let (_, instance) = state.get("instance")?.as_table()?.iter().next()?;
        Some(instance.get("project")?.as_str()?.to_string())
    }

    #[track_caller]
    fn ps(&self, env: &[(&str, &str)]) -> Value {
        let out = self.devsandbox_with(env, &["ps", "--all", "--json"]).ok();
        let ps: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("ps --json: {e}: {out}"));
        ps["data"].clone()
    }

    fn ours(&self, listing: &str) -> Vec<String> {
        let ours = |line: &&str| line.contains(&format!("{}-", self.tag)) || self.project.get().is_some_and(|p| line.contains(p.as_str()));
        let mut lines: Vec<String> = listing.lines().map(str::trim).filter(ours).map(str::to_string).collect();
        lines.sort();
        lines
    }

    #[track_caller]
    fn containers(&self, engine: &str) -> Vec<String> {
        self.ours(&self.engine(engine, &["ps", "--all", "--format", "{{.Names}}"]).ok())
    }

    #[track_caller]
    fn ids(&self, engine: &str) -> Vec<String> {
        self.ours(&self.engine(engine, &["ps", "--all", "--format", "{{.Names}} {{.ID}}"]).ok())
    }

    #[track_caller]
    fn inspect(&self, engine: &str, container: &str, template: &str) -> String {
        self.engine(engine, &["inspect", "--format", template, container]).ok().trim().to_string()
    }

    #[track_caller]
    fn running(&self, engine: &str, container: &str) -> bool {
        self.inspect(engine, container, "{{.State.Running}}") == "true"
    }

    #[track_caller]
    fn stop_now(&self, engine: &str, container: &str) {
        self.engine(engine, &["stop", "-t", "0", container]).ok();
    }

    #[track_caller]
    fn answers(&self, engine: &str, short: &str, service: &str) {
        let ask = format!("nc -w 5 {service} 8080 </dev/null");
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let ran = self.devsandbox(&["exec", &self.name(short), "sh", "-c", &ask]);
            if ran.stdout.contains(&format!("from-{service}")) {
                return;
            }
            if Instant::now() > deadline {
                let resolv = self.engine(engine, &["exec", &self.container(short), "cat", "/etc/resolv.conf"]);
                let logs = self.engine(engine, &["logs", &self.service(service)]);
                let info = self.engine(engine, &["info"]);
                panic!("`{service}` never answered on {engine}: {ran}\n{resolv}\n{logs}\n{info}");
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }

    #[track_caller]
    fn registered_address(&self, service: &str) -> String {
        let networks = self.inspect(PODMAN, &self.service(service), "{{json .NetworkSettings.Networks}}");
        let networks: Value = serde_json::from_str(&networks).unwrap_or_else(|e| panic!("{e}: {networks}"));
        let named = |n: &&Value| n["Aliases"].as_array().is_some_and(|all| all.iter().any(|alias| alias == service));
        let on = networks.as_object().into_iter().flat_map(|n| n.values()).find(named);
        let address = on.and_then(|n| n["IPAddress"].as_str()).filter(|ip| !ip.is_empty());
        address.unwrap_or_else(|| panic!("`{service}` has no address under its name: {networks:#}")).to_string()
    }

    #[track_caller]
    fn addresses_in_hosts(&self, short: &str, service: &str) -> Vec<String> {
        let hosts = self.engine(PODMAN, &["exec", &self.container(short), "cat", "/etc/hosts"]).ok();
        let named = |line: &&str| line.split_whitespace().skip(1).any(|name| name == service);
        hosts.lines().filter(named).filter_map(|line| line.split_whitespace().next()).map(String::from).collect()
    }

    fn left(&self) -> Vec<String> {
        let mut left = Vec::new();
        for engine in [DOCKER, PODMAN] {
            for listing in [&["ps", "--all", "--format", "{{.Names}}"][..], &["network", "ls", "--format", "{{.Name}}"], &["volume", "ls", "-q"]] {
                let names = self.ours(&self.engine(engine, listing).ok());
                left.extend(names.iter().map(|name| format!("{engine} {}: {name}", listing[0])));
            }
        }
        left
    }

    fn cleanup(&self) {
        for engine in [DOCKER, PODMAN] {
            let remove: &[&str] = if engine == PODMAN { &["rm", "-f", "-t", "0"] } else { &["rm", "-f"] };
            let kinds = [
                (&["ps", "--all", "--format", "{{.Names}}"][..], remove),
                (&["network", "ls", "--format", "{{.Name}}"], &["network", "rm"]),
                (&["volume", "ls", "-q"], &["volume", "rm"]),
            ];
            for (listing, remove) in kinds {
                for name in self.ours(&self.engine(engine, listing).stdout) {
                    self.engine(engine, &[remove, &[name.as_str()]].concat());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn row<'a>(ps: &'a Value, name: &str) -> &'a Value {
    let rows = ps["instances"].as_array().into_iter().flatten();
    rows.into_iter().find(|row| row["name"] == name).unwrap_or_else(|| panic!("`{name}` isn't listed: {ps:#}"))
}

#[track_caller]
fn assert_listed(ps: &Value, name: &str, runtime: &str, state: &str) {
    let row = row(ps, name);
    assert_eq!((row["runtime"].as_str(), row["status"]["state"].as_str()), (Some(runtime), Some(state)), "`{name}`: {ps:#}");
}

fn answering(service: &str) -> String {
    format!("image = \"{IMAGE}\"\ncommand = [\"sh\", \"-c\", \"trap exit TERM; nc -lk -p 8080 -e echo from-{service} & wait\"]\n")
}

#[test_utils::docker_test(two_runtimes)]
fn each_instance_stays_on_its_engine_even_with_the_other_down() -> Result<(), String> {
    let host = Host::new("side")?;
    let pinned = [("d", "runtime = \"docker\"\n"), ("p", "runtime = \"podman\"\n"), ("u", "")];
    let mut config = String::new();
    for (sandbox, pin) in pinned {
        std::fs::create_dir_all(host.root.join(sandbox)).unwrap();
        config += &format!("[sandbox.{sandbox}]\nfolder = \"../{sandbox}\"\nimage = \"{IMAGE}\"\n{pin}");
    }
    host.write_config(&config);
    let (d, p, u) = (host.name("d"), host.name("p"), host.name("u"));
    let (on_docker, on_podman) = ([host.container("d"), host.container("u")], [host.container("p")]);

    with_cleanup(|| host.cleanup(), || {
        for (sandbox, _) in pinned {
            host.run(sandbox);
        }
        assert_eq!(host.containers(DOCKER), on_docker);
        assert_eq!(host.containers(PODMAN), on_podman);

        let ps = host.ps(&[]);
        for (name, runtime) in [(&d, DOCKER), (&p, PODMAN), (&u, DOCKER)] {
            assert_listed(&ps, name, runtime, "running");
        }
        let runtimes: Vec<_> = ps["runtimes"].as_array().unwrap().iter().map(|r| (r["name"].as_str(), r["error"].as_str())).collect();
        assert_eq!(runtimes, [(Some(DOCKER), None), (Some(PODMAN), None)], "{ps:#}");

        for (short, engine) in [("d", DOCKER), ("p", PODMAN), ("u", DOCKER)] {
            let hostname = host.devsandbox(&["exec", &host.name(short), "hostname"]).ok();
            let id = host.inspect(engine, &host.container(short), "{{.Id}}");
            assert!(hostname.trim().len() == 12 && id.starts_with(hostname.trim()), "{short}: {hostname} is not {id}");
        }

        host.devsandbox(&["stop", &d]).ok();
        assert!(!host.running(DOCKER, &on_docker[0]));
        assert!(host.running(DOCKER, &on_docker[1]) && host.running(PODMAN, &on_podman[0]), "only `{d}` stops");
        host.devsandbox(&["start", &d]).ok();
        assert!(host.running(DOCKER, &on_docker[0]));

        let before = host.ids(DOCKER);
        let ps = host.ps(&[DOCKER_DOWN]);
        assert_listed(&ps, &p, PODMAN, "running");
        assert_listed(&ps, &d, DOCKER, "unknown");
        assert_listed(&ps, &u, DOCKER, "unknown");
        assert!(ps["runtimes"][0]["error"].is_string() && ps["runtimes"][1]["error"].is_null(), "{ps:#}");
        assert_eq!(host.devsandbox_with(&[DOCKER_DOWN], &["exec", &p, "echo", "here"]).ok().trim(), "here");
        host.devsandbox_with(&[DOCKER_DOWN], &["stop", &p]).ok();
        assert!(!host.running(PODMAN, &on_podman[0]));
        assert_listed(&host.ps(&[DOCKER_DOWN]), &p, PODMAN, "exited");
        host.devsandbox_with(&[DOCKER_DOWN], &["rm", &d]).refused(&["cannot reach docker", "nothing was removed"]);
        assert_eq!(host.ids(DOCKER), before);
        assert_listed(&host.ps(&[]), &d, DOCKER, "running");
        host.devsandbox(&["start", &p]).ok();
        assert!(host.running(PODMAN, &on_podman[0]));

        host.devsandbox(&["rm", &p]).ok();
        assert_eq!(host.containers(PODMAN), [""; 0]);
        assert_eq!(host.ids(DOCKER), before);
        host.devsandbox(&["rm", &d]).ok();
        host.devsandbox(&["rm", &u]).ok();
        assert_eq!(host.left(), [""; 0]);
        assert_eq!(host.ps(&[])["instances"], serde_json::json!([]));
    });
    Ok(())
}

#[test_utils::docker_test(two_runtimes)]
fn a_global_service_has_a_copy_per_engine_kept_while_used_there() -> Result<(), String> {
    let host = Host::new("global")?;
    let mut config = format!("[services.shared]\nscope = \"global\"\n{}", answering("shared"));
    for (sandbox, runtime) in [("d", DOCKER), ("p", PODMAN)] {
        std::fs::create_dir_all(host.root.join(sandbox)).unwrap();
        config += &format!(
            "[sandbox.{sandbox}]\nfolder = \"../{sandbox}\"\nimage = \"{IMAGE}\"\nruntime = \"{runtime}\"\nservices = [\"shared\"]\n"
        );
    }
    host.write_config(&config);

    with_cleanup(|| host.cleanup(), || {
        host.run("d");
        host.run("p");
        let copy = host.service("shared");
        let both = |short: &str| [copy.clone(), host.container(short)];
        let copy_id = |engine: &str| host.inspect(engine, &copy, "{{.Id}}");
        assert_eq!(host.containers(DOCKER), both("d"));
        assert_eq!(host.containers(PODMAN), both("p"));
        host.answers(DOCKER, "d", "shared");
        host.answers(PODMAN, "p", "shared");

        let before = (host.ids(DOCKER), host.ids(PODMAN));
        host.devsandbox(&["gc"]).ok();
        assert_eq!((host.ids(DOCKER), host.ids(PODMAN)), before, "both copies are used");

        let old = (copy_id(DOCKER), copy_id(PODMAN));
        host.devsandbox(&["service", "rebuild", "shared"]).ok();
        assert!(copy_id(DOCKER) != old.0 && copy_id(PODMAN) != old.1, "both copies are recreated");
        host.answers(DOCKER, "d", "shared");
        host.answers(PODMAN, "p", "shared");
        assert_eq!(host.addresses_in_hosts("p", "shared"), [host.registered_address("shared")], "podman's DNS isn't needed");

        host.engine(PODMAN, &["restart", "-t", "0", &host.container("p")]).ok();
        assert_eq!(host.addresses_in_hosts("p", "shared"), [""; 0], "podman's own restart leaves the name to its DNS");
        host.stop_now(PODMAN, &copy);
        host.devsandbox(&["start", &host.name("p")]).ok();
        assert_eq!(host.addresses_in_hosts("p", "shared"), [host.registered_address("shared")], "back at its new address");
        host.answers(PODMAN, "p", "shared");

        host.stop_now(DOCKER, &host.container("d"));
        let before = (host.ids(DOCKER), host.ids(PODMAN));
        host.devsandbox_with(&[DOCKER_DOWN], &["gc"]).refused(&["skipping docker", "skipped docker"]);
        assert_eq!((host.ids(DOCKER), host.ids(PODMAN)), before, "docker's unused copy can't be told while it is down");

        host.devsandbox(&["gc"]).ok();
        assert_eq!(host.containers(DOCKER), [host.container("d")]);
        assert_eq!(host.ids(PODMAN), before.1);
        host.answers(PODMAN, "p", "shared");

        host.stop_now(PODMAN, &host.container("p"));
        host.devsandbox(&["rm", &host.name("d")]).ok();
        host.devsandbox(&["rm", &host.name("p")]).ok();
        host.devsandbox(&["gc"]).ok();
        assert_eq!(host.left(), [""; 0]);
    });
    Ok(())
}

#[test_utils::docker_test(two_runtimes)]
fn a_changed_pin_moves_an_instance_unless_it_would_lose_data_or_a_port() -> Result<(), String> {
    let host = Host::new("move")?;
    let repo = host.root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    for args in [&["init", "-q", "-b", "main"][..], &["commit", "-q", "--allow-empty", "-m", "init"]] {
        let identity = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
        Ran::new(Command::new("git").arg("-C").arg(&repo).args(identity).args(args)).ok();
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let published = format!("ports = [\"127.0.0.1:{port}:8080\"]\n");
    let config = |runtime: &str, ports: &str| {
        let sandbox = |name: &str, more: &str| {
            format!("[sandbox.{name}]\nfolder = \"../repo\"\nimage = \"{IMAGE}\"\nruntime = \"{runtime}\"\n{more}")
        };
        [
            sandbox("serviced", "services = [\"own\", \"fixed\"]\n"),
            sandbox("mover", ""),
            sandbox("volumed", "mounts = [\"type=volume,source=${instance}-vol,target=/data\"]\n"),
            format!("[services.own]\n{}", answering("own")),
            format!("[services.fixed]\nscope = \"global\"\n{ports}{}", answering("fixed")),
        ]
        .concat()
    };
    host.write_config(&config(DOCKER, &published));
    let (serviced, mover, volumed) = (host.name("serviced"), host.name("mover"), host.name("volumed"));

    with_cleanup(|| host.cleanup(), || {
        host.run("serviced");
        let worktree = PathBuf::from(host.run("mover")["worktree"].as_str().expect("a second instance of one repo gets a worktree"));
        host.run("volumed");
        std::fs::write(worktree.join("kept.txt"), "not committed\n").unwrap();
        let own = host.service(&format!("{serviced}-own"));
        host.engine(DOCKER, &["exec", &own, "sh", "-c", "echo kept > /data.txt"]).ok();
        let before = host.ids(DOCKER);
        assert_eq!(before.len(), 5, "three instances and two services: {before:?}");

        host.write_config(&config(PODMAN, &published));
        let volume = format!("{volumed}-vol");
        host.devsandbox(&["rebuild", &volumed]).refused(&["nothing was changed", "named volumes stay on docker", &volume]);
        host.devsandbox(&["rebuild", &serviced]).refused(&["nothing was changed", &format!("host port {port}"), &host.service("fixed")]);
        host.write_config(&config(PODMAN, ""));
        host.devsandbox(&["rebuild", &serviced]).refused(&["nothing was changed", "deletes the data of its services (own)"]);

        assert_eq!(host.ids(DOCKER), before, "a refusal removes nothing");
        assert_eq!(host.containers(PODMAN), [""; 0]);
        assert_eq!(host.engine(DOCKER, &["exec", &own, "cat", "/data.txt"]).ok(), "kept\n");
        host.engine(DOCKER, &["volume", "inspect", &volume]).ok();
        let ps = host.ps(&[]);
        for name in [&serviced, &mover, &volumed] {
            assert_listed(&ps, name, DOCKER, "running");
        }

        host.devsandbox(&["rebuild", &mover]).ok();
        let moved = host.container("mover");
        let stayed: Vec<String> = before.iter().filter(|line| !line.starts_with(&moved)).cloned().collect();
        assert_eq!(host.ids(DOCKER), stayed);
        assert_eq!(host.containers(PODMAN), [moved.as_str()]);
        assert_listed(&host.ps(&[]), &mover, PODMAN, "running");
        assert_eq!(host.devsandbox(&["exec", &mover, "cat", "kept.txt"]).ok(), "not committed\n");
        assert_eq!(std::fs::read_to_string(worktree.join("kept.txt")).unwrap(), "not committed\n");

        let on_podman = host.ids(PODMAN);
        let again = host.devsandbox(&["rebuild", &mover]).ok();
        assert!(again.contains("nothing to do"), "{again}");
        assert_eq!(host.ids(PODMAN), on_podman);
    });
    Ok(())
}
