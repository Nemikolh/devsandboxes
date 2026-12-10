//! Container-runtime backends. Every runtime invocation in devsandbox goes
//! through [`Backend`], so the rest of the code never spells a binary name.
//!
//! Two shapes exist: docker-CLI-compatible runtimes (`docker`, `podman`), which
//! share [`dockerlike::Dockerlike`] and differ only in binary name, and Apple's
//! `container`, whose `inspect`/`ls` are JSON-only (no Go templates, no
//! `--filter`) and which lacks `network connect`, `--network-alias` and `top`.
//!
//! Scripts devsandbox execs in containers run with [`SH`] by absolute path and
//! [`fixed_path`]'s `PATH`: a container's env is untrusted and these execs
//! often run as root. Runners that may run while the TUI owns the screen
//! capture stderr (stray output would corrupt the alternate screen) and fold
//! its first line into the error. A [`ProcList`]'s `container_pids` is true
//! only for a listing taken inside the container, whose pids
//! [`Backend::signal_proc`] (`exec kill -<n>`, portable across busybox and
//! coreutils) can reach; a host-side `top` has host pids it can't. Image facts
//! (`ENTRYPOINT`, `USER`, `ENV`, `/etc/passwd`) come from the local image,
//! never pulled, and `/etc/passwd` from a throwaway container with no network.
//! Capability methods (`supports_*`) are what callers branch on, never the
//! runtime name. `events` is unix-only (only the daemon follows events) and
//! `procs` is read by the daemon and dashboard, but `exec --attach` parses
//! sessions everywhere.

mod apple;
pub mod bounded;
mod dockerlike;
pub mod gpu;
#[cfg(unix)]
pub mod events;
pub mod identity;
pub mod installed;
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

use anyhow::{bail, Context, Result};

pub const NAME_PREFIX: &str = "devsandbox-";

pub const SH: &str = "/bin/sh";

pub const EXEC_UMASK: [&str; 4] = [SH, "-c", "umask 022 && exec \"$@\"", "sh"];

pub const FIXED_PATH: &str = "/usr/sbin:/usr/bin:/sbin:/bin";

pub fn fixed_path(script: &str) -> String {
    format!("PATH={FIXED_PATH}; export PATH; {script}")
}

fn split_env(entries: Vec<String>) -> Vec<(String, String)> {
    entries
        .into_iter()
        .filter_map(|e| e.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect()
}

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

pub trait Backend: Send + Sync {
    fn name(&self) -> &'static str;
    fn bin(&self) -> &'static str;

    fn run_inherit(&self, args: &[&str]) -> Result<i32> {
        let status = Command::new(self.bin())
            .args(args)
            .status()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin()))?;
        Ok(status.code().unwrap_or(1))
    }

    fn output(&self, args: &[&str]) -> Result<String> {
        let out = Command::new(self.bin())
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
        let out = Command::new(self.bin())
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
        let out = Command::new(self.bin())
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
        let code = self.run_inherit(args)?;
        if code != 0 {
            bail!("{} {} exited with status {code}", self.bin(), args.first().unwrap_or(&""));
        }
        Ok(())
    }

    fn run_with_stdin(&self, args: &[&str], input: &[u8]) -> Result<()> {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new(self.bin())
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

    fn image_passwd(&self, image: &str) -> Result<Option<String>>;

    fn remove_volume(&self, name: &str) -> Result<bool>;

    fn identity_fast_path(&self) -> Result<identity::FastPath>;

    fn engine_info(&self) -> Result<identity::EngineInfo>;

    fn gpu_support(&self) -> Result<gpu::GpuSupport>;

    fn identity_canary(&self, image: &str, dir: &std::path::Path, relabel: bool) -> Result<identity::Canary>;
}

pub(crate) fn is_missing_volume(err: &str) -> bool {
    let err = err.to_ascii_lowercase();
    err.contains("no such volume") || err.contains("not found")
}

pub fn backend_named(name: &str) -> Option<Box<dyn Backend>> {
    Some(match name {
        "docker" => Box::new(dockerlike::Dockerlike::DOCKER),
        "podman" => Box::new(dockerlike::Dockerlike::PODMAN),
        "container" | "apple" => Box::new(apple::AppleContainer),
        _ => return None,
    })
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

pub fn default_backend_name(env: Option<&str>, macos: bool, docker_on_path: bool) -> &'static str {
    match env {
        Some("docker") => "docker",
        Some("podman") => "podman",
        Some("container") | Some("apple") => "container",
        Some(_) | None if macos => {
            if docker_on_path {
                "docker"
            } else {
                "container"
            }
        }
        _ => "docker",
    }
}

pub fn backend() -> &'static dyn Backend {
    static BACKEND: OnceLock<Box<dyn Backend>> = OnceLock::new();
    BACKEND
        .get_or_init(|| {
            let env = std::env::var(RUNTIME_ENV).ok();
            if let Some(value) = &env
                && backend_named(value).is_none()
            {
                eprintln!(
                    "warning: unknown {RUNTIME_ENV}=`{value}` (expected docker, podman or container); using the default"
                );
            }
            let macos = cfg!(target_os = "macos");
            let explicit = matches!(env.as_deref(), Some("docker" | "podman" | "container" | "apple"));
            let docker = macos && !explicit && docker_on_path();
            let name = default_backend_name(env.as_deref(), macos, docker);
            backend_named(name).expect("default backend name is valid")
        })
        .as_ref()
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
    fn default_backend_prefers_env_then_os() {
        assert_eq!(default_backend_name(None, true, true), "docker");
        assert_eq!(default_backend_name(None, true, false), "container");
        assert_eq!(default_backend_name(None, false, false), "docker");
        assert_eq!(default_backend_name(Some("docker"), true, false), "docker");
        assert_eq!(default_backend_name(Some("podman"), true, true), "podman");
        assert_eq!(default_backend_name(Some("podman"), false, false), "podman");
        assert_eq!(default_backend_name(Some("container"), false, true), "container");
        assert_eq!(default_backend_name(Some("nope"), true, true), "docker");
        assert_eq!(default_backend_name(Some("nope"), true, false), "container");
        assert_eq!(default_backend_name(Some("nope"), false, false), "docker");
    }

    #[test]
    fn backend_named_maps_binaries() {
        assert_eq!(backend_named("docker").unwrap().bin(), "docker");
        assert_eq!(backend_named("podman").unwrap().bin(), "podman");
        assert_eq!(backend_named("container").unwrap().bin(), "container");
        assert!(backend_named("lxc").is_none());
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
