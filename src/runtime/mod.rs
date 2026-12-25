//! Container-runtime backends (docs/architecture/runtimes.md). Every
//! runtime invocation in devsandbox goes through [`Backend`], so the rest
//! of the code never spells a binary name, and callers branch on its
//! capability methods (`supports_*`), never on the runtime name.
//!
//! Scripts devsandbox execs in containers run with [`SH`] by absolute path
//! and [`fixed_path`]'s `PATH`: a container's env is untrusted and these
//! execs often run as root. Runners that may run while the TUI owns the
//! screen capture stderr and fold its first line into the error, as stray
//! output would corrupt the alternate screen. Image facts come from the
//! local image, never pulled. `events` is unix-only: only the daemon
//! follows events.

mod apple;
pub mod bounded;
mod dockerlike;
pub mod gpu;
pub mod gvisor;
#[cfg(unix)]
pub mod events;
pub mod identity;
pub mod installed;
mod names;
#[cfg_attr(not(unix), allow(dead_code, reason = "only the unix daemon and dashboard list processes; `exec --attach` parses sessions everywhere"))]
pub mod procs;
pub mod seccomp;

#[cfg(test)]
pub use apple::AppleContainer;
#[cfg(test)]
pub use dockerlike::Dockerlike;

use std::collections::BTreeMap;
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};

pub const NAME_PREFIX: &str = "devsandbox-";

pub const SH: &str = "/bin/sh";

pub const EXEC_UMASK: [&str; 4] = [SH, "-c", "umask 022 && exec \"$@\"", "sh"];

pub const FIXED_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

pub fn fixed_path(script: &str) -> String {
    format!("PATH={FIXED_PATH}; export PATH; {script}")
}

pub(crate) fn every_network(networks: &[String]) -> Vec<String> {
    networks.iter().flat_map(|n| ["--network".to_string(), n.clone()]).collect()
}

fn split_env(entries: Vec<String>) -> Vec<(String, String)> {
    entries
        .into_iter()
        .filter_map(|e| e.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

const INFO_CAP: usize = 4 * 1024 * 1024;

pub const INFO_TIMEOUT: Duration = Duration::from_secs(10);

pub const RUNTIME_ENV: &str = "DEVSANDBOX_RUNTIME";

#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct ContainerRow {
    pub name: String,
    pub image: String,
    pub status: String,
    pub state: String,
    pub labels: BTreeMap<String, String>,
    pub host_ports: Vec<String>,
}

impl ContainerRow {
    pub fn is_running(&self) -> bool {
        self.state == "running"
    }

    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels.get(key).map(String::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StatsRow {
    pub name: String,
    pub cpu: String,
    pub mem: String,
}

pub struct ServiceEndpoint {
    pub alias: String,
    pub container: String,
}

pub struct ProcList {
    pub text: String,
    pub container_pids: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Docker,
    Podman,
    Apple,
}

impl Runtime {
    pub const ALL: [Runtime; 3] = [Runtime::Docker, Runtime::Podman, Runtime::Apple];

    pub fn key(self) -> &'static str {
        match self {
            Runtime::Docker => "docker",
            Runtime::Podman => "podman",
            Runtime::Apple => "apple",
        }
    }

    pub fn from_key(name: &str) -> Result<Runtime, String> {
        Runtime::ALL.into_iter().find(|rt| rt.key() == name).ok_or_else(|| "expected `docker` or `podman`".into())
    }

    fn parse(name: &str) -> Option<Runtime> {
        Some(match name {
            "docker" => Runtime::Docker,
            "podman" => Runtime::Podman,
            "container" | "apple" => Runtime::Apple,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContainerRef {
    pub runtime: Runtime,
    pub name: String,
}

impl ContainerRef {
    pub fn new(runtime: Runtime, name: impl Into<String>) -> ContainerRef {
        ContainerRef { runtime, name: name.into() }
    }

    pub fn backend(&self) -> &'static dyn Backend {
        of(self.runtime)
    }
}

impl std::fmt::Display for ContainerRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.name)
    }
}

pub trait Backend: Send + Sync {
    fn runtime(&self) -> Runtime;
    fn name(&self) -> &'static str;
    fn bin(&self) -> &'static str;

    fn engine(&self) -> (String, Vec<String>) {
        (self.bin().to_string(), Vec::new())
    }

    fn command(&self) -> Command {
        let (program, leading) = self.engine();
        let mut cmd = Command::new(program);
        cmd.args(leading);
        cmd
    }

    fn run_inherit(&self, args: &[&str]) -> Result<i32> {
        let status = self.command()
            .args(args)
            .status()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        Ok(status.code().unwrap_or(1))
    }

    fn output(&self, args: &[&str]) -> Result<String> {
        let out = self.command()
            .args(args)
            .stderr(std::process::Stdio::inherit())
            .output()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        if !out.status.success() {
            bail!(
                "{} {} exited with status {}",
                self.bin(),
                args.first().unwrap_or(&""),
                out.status.code().unwrap_or(1)
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn output_quiet(&self, args: &[&str]) -> Result<String> {
        let out = self.command()
            .args(args)
            .output()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "{} {}: {}",
                self.bin(),
                args.first().unwrap_or(&""),
                stderr.lines().next().unwrap_or("non-zero exit").trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn output_merged(&self, args: &[&str]) -> Result<String> {
        let out = self.command()
            .args(args)
            .output()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "{} {}: {}",
                self.bin(),
                args.first().unwrap_or(&""),
                stderr.lines().next().unwrap_or("non-zero exit").trim()
            );
        }
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let mut merged = String::new();
        merged.push_str(stdout.trim_end());
        let stderr = stderr.trim_end();
        if !stderr.is_empty() {
            if !merged.is_empty() {
                merged.push('\n');
            }
            merged.push_str(stderr);
        }
        Ok(merged.trim().to_string())
    }

    fn run_checked(&self, args: &[&str]) -> Result<()> {
        #[cfg(test)]
        let _images = crate::test_support::no_rmi_during(args);
        let code = self.run_inherit(args)?;
        if code != 0 {
            bail!("{} {} exited with status {code}", self.bin(), args.first().unwrap_or(&""));
        }
        Ok(())
    }

    fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> Result<()> {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = self.command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        let mut stdin = child.stdin.take().expect("stdin was piped");
        let written = stdin.write_all(input);
        drop(stdin);
        let out = child.wait_with_output()?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "{} {}: {}",
                self.bin(),
                args.first().unwrap_or(&""),
                stderr.lines().next().unwrap_or("non-zero exit").trim()
            );
        }
        written.with_context(|| format!("writing stdin of {} {}", self.bin(), args.first().unwrap_or(&"")))
    }

    fn is_running(&self, container: &str) -> Result<Option<bool>>;

    fn label(&self, container: &str, key: &str) -> Result<Option<String>>;

    fn network_exists(&self, network: &str) -> Result<bool>;

    fn network_names(&self) -> Result<Vec<String>> {
        let out = self.output_quiet(&["network", "ls", "-q"])?;
        Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
    }

    fn network_subnets(&self, _networks: &[&str]) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn network_in_use(&self, network: &str) -> Result<bool>;

    fn inspect_json(&self, container: &str) -> Result<String>;

    fn list(&self, all: bool, name_prefix: &str) -> Result<Vec<ContainerRow>>;

    fn events_argv(&self) -> Option<Vec<&'static str>> {
        None
    }

    fn stats(&self) -> Result<Vec<StatsRow>>;

    fn server_version(&self) -> Result<String>;

    fn logs_tail(&self, container: &str, n: usize) -> Result<String>;

    fn proc_list(&self, container: &str) -> Result<ProcList>;

    fn signal_proc(&self, container: &str, pid: &str, sig: i32) -> Result<()> {
        self.output_quiet(&["exec", container, "kill", &format!("-{sig}"), pid])?;
        Ok(())
    }

    fn remove_force(&self, container: &str) -> Result<i32>;

    fn network_run_args(&self, networks: &[String]) -> Vec<String>;

    fn connect_networks(&self, container: &str, networks: &[String]) -> Result<()>;

    fn service_alias_args(&self, alias: &str) -> Vec<String>;

    fn wire_service_dns(&self, container: &str, endpoints: &[ServiceEndpoint]) -> Result<()>;

    fn supports_cache_from(&self) -> bool;

    fn supports_file_binds(&self) -> bool;

    fn supports_nested_binds(&self) -> bool;

    fn supports_privileged(&self) -> bool;

    fn supports_restart_policy(&self) -> bool;

    fn restart_policy(&self, container: &str) -> Result<Option<String>>;

    fn set_restart_policy(&self, container: &str, policy: &str) -> Result<()>;

    fn image_entrypoint(&self, image: &str) -> Result<Vec<String>>;

    fn image_user(&self, image: &str) -> Result<Option<String>>;

    fn image_env(&self, image: &str) -> Result<Vec<(String, String)>>;

    fn image_id(&self, image: &str) -> Result<Option<String>>;

    fn image_created(&self, image: &str) -> Result<Option<u64>>;

    fn image_labels(&self, image: &str) -> Result<Option<BTreeMap<String, String>>>;

    fn image_passwd(&self, image: &str, isolation_args: &[String]) -> Result<Option<String>>;

    fn remove_volume(&self, name: &str) -> Result<bool>;

    fn identity_fast_path(&self) -> Result<identity::FastPath>;

    fn engine_info(&self, within: Duration) -> Result<identity::EngineInfo>;

    fn gpu_support(&self, within: Option<Duration>) -> Result<gpu::GpuSupport>;

    fn gvisor_support(&self) -> Result<gvisor::GvisorSupport>;

    fn under_gvisor(&self, container: &str) -> Result<bool>;

    #[cfg(unix)]
    fn gvisor_containers(&self) -> Result<Vec<(String, bool)>>;

    fn identity_canary(
        &self,
        image: &str,
        dir: &std::path::Path,
        relabel: bool,
        isolation_args: &[String],
    ) -> Result<identity::Canary>;
}

pub(crate) fn is_missing_volume(err: &str) -> bool {
    let err = err.to_ascii_lowercase();
    err.contains("no such volume") || err.contains("not found")
}

fn docker_on_path() -> bool {
    Command::new("docker")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn pick_default(env: Option<&str>, macos: bool, docker_on_path: bool) -> Runtime {
    match env.and_then(Runtime::parse) {
        Some(runtime) => runtime,
        None if macos && !docker_on_path => Runtime::Apple,
        None => Runtime::Docker,
    }
}

pub fn default_runtime() -> Runtime {
    static DEFAULT: OnceLock<Runtime> = OnceLock::new();
    *DEFAULT.get_or_init(|| {
        let env = std::env::var(RUNTIME_ENV).ok();
        let explicit = env.as_deref().and_then(Runtime::parse).is_some();
        if let Some(value) = &env
            && !explicit
        {
            eprintln!(
                "warning: unknown {RUNTIME_ENV}=`{value}` (expected docker, podman or container); using the default"
            );
        }
        let macos = cfg!(target_os = "macos");
        pick_default(env.as_deref(), macos, macos && !explicit && docker_on_path())
    })
}

pub fn of(runtime: Runtime) -> &'static dyn Backend {
    static DOCKER: dockerlike::Dockerlike = dockerlike::Dockerlike::DOCKER;
    static PODMAN: dockerlike::Dockerlike = dockerlike::Dockerlike::PODMAN;
    static APPLE: apple::AppleContainer = apple::AppleContainer;
    match runtime {
        Runtime::Docker => &DOCKER,
        Runtime::Podman => &PODMAN,
        Runtime::Apple => &APPLE,
    }
}

pub fn backend() -> &'static dyn Backend {
    of(default_runtime())
}

pub(crate) const PROC_PS_ARGS: [&str; 3] = ["ps", "-eo", "pid,ppid,args"];

pub(crate) fn without_self_ps(text: &str) -> String {
    let ps_cmd = PROC_PS_ARGS.join(" ");
    text.lines()
        .filter(|line| {
            let cmd = line.split_whitespace().skip(2).collect::<Vec<_>>().join(" ");
            cmd != ps_cmd
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn output_within(cmd: &mut Command, limit: Duration) -> Result<String> {
    let bin = cmd.get_program().to_string_lossy().into_owned();
    let first = cmd.get_args().next().map(|a| a.to_string_lossy().into_owned()).unwrap_or_default();
    let out = match bounded::run(cmd.stdin(std::process::Stdio::null()), INFO_CAP, limit) {
        Ok(out) => out,
        Err(bounded::Error::Io(e)) => bail!("failed to run {bin} (is it installed?): {e}"),
        Err(e) => bail!("{bin} {first}: {e}"),
    };
    if !out.status.success() || out.truncated {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("{bin} {first}: {}", stderr.lines().next().unwrap_or("non-zero exit").trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(crate) fn split_kv(pair: &str) -> (String, String) {
    match pair.split_once('=') {
        Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
        None => (pair.trim().to_string(), String::new()),
    }
}

pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else if value >= 100.0 {
        format!("{value:.0}{}", UNITS[unit])
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_umask_resets_a_zero_umask_and_keeps_the_argv() {
        let out = Command::new(SH)
            .args(["-c", "umask 000; exec \"$@\"", "sh"])
            .args(EXEC_UMASK)
            .args(["sh", "-c", "umask; printf '%s\\n' \"$@\"", "x", "a b", "$HOME"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "0022\na b\n$HOME\n");
    }

    #[test]
    fn the_default_runtime_prefers_env_then_os() {
        use Runtime::{Apple, Docker, Podman};
        assert_eq!(pick_default(None, true, true), Docker);
        assert_eq!(pick_default(None, true, false), Apple);
        assert_eq!(pick_default(None, false, false), Docker);
        assert_eq!(pick_default(Some("docker"), true, false), Docker);
        assert_eq!(pick_default(Some("podman"), true, true), Podman);
        assert_eq!(pick_default(Some("podman"), false, false), Podman);
        assert_eq!(pick_default(Some("container"), false, true), Apple);
        assert_eq!(pick_default(Some("apple"), false, true), Apple);
        assert_eq!(pick_default(Some("nope"), true, true), Docker);
        assert_eq!(pick_default(Some("nope"), true, false), Apple);
        assert_eq!(pick_default(Some("nope"), false, false), Docker);
    }

    #[test]
    fn each_runtime_has_its_backend_and_its_command_reaches_the_engine() {
        for (runtime, bin) in [(Runtime::Docker, "docker"), (Runtime::Podman, "podman"), (Runtime::Apple, "container")] {
            let rt = of(runtime);
            assert_eq!((rt.runtime(), rt.name(), rt.bin()), (runtime, bin, bin));
            assert_eq!(rt.engine(), (bin.to_string(), Vec::new()));
            assert_eq!(rt.command().get_program(), bin);
            assert_eq!(rt.command().get_args().count(), 0);
            assert_eq!(Runtime::parse(rt.name()), Some(runtime), "`{RUNTIME_ENV}` takes the backend's name");
            assert_eq!(Runtime::parse(runtime.key()), Some(runtime), "and the config key's value");
            assert_eq!(serde_json::to_value(runtime).unwrap(), runtime.key());
        }
        assert_eq!(Runtime::parse("lxc"), None);
        assert_eq!(backend().runtime(), default_runtime());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_within_a_limit_answers_fails_or_is_given_up_on() {
        let ask = |script: &str, limit| output_within(Command::new(SH).args(["-c", script]), limit);
        assert_eq!(ask("echo ' 8 '", INFO_TIMEOUT).unwrap(), "8");
        assert_eq!(ask("echo down >&2; exit 3", INFO_TIMEOUT).unwrap_err().to_string(), "/bin/sh -c: down");
        let e = ask("sleep 30", Duration::from_millis(50)).unwrap_err().to_string();
        assert!(e.contains("timed out"), "{e}");
    }

    #[test]
    fn human_bytes_scales() {
        assert_eq!(human_bytes(512), "512B");
        assert_eq!(human_bytes(50 * 1024 * 1024), "50.0MiB");
        assert_eq!(human_bytes(2 * 1024 * 1024 * 1024), "2.0GiB");
        assert_eq!(human_bytes(150 * 1024 * 1024), "150MiB");
    }

    #[test]
    fn without_self_ps_drops_only_the_ps_row() {
        let input = "\
    PID    PPID COMMAND
      1       0 /sbin/init
   1409       1 claude --resume
   1500    1409 ps -eo pid,ppid,args";
        let out = without_self_ps(input);
        assert_eq!(
            out,
            "\
    PID    PPID COMMAND
      1       0 /sbin/init
   1409       1 claude --resume"
        );
    }

    #[test]
    fn without_self_ps_keeps_unrelated_lines() {
        let input = "PID PPID COMMAND\n1 0 bash\n2 1 node server.js";
        assert_eq!(without_self_ps(input), input);
    }
}
