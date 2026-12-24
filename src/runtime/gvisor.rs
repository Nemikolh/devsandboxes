//! Whether the runtime can run a container under gVisor, and with which
//! `run` flags (docs/architecture/runtimes.md, *gVisor*). Pure over
//! docker's `info`: nothing is run or written here.
//!
//! Only a runtime registered as `runsc` counts, and only with its root
//! overlay off: by default runsc drops everything written outside a mount
//! when the container stops, and a sandbox must keep its files across `stop`
//! and `start`. A `None` reason is shown to the user as is; docker's names the
//! fix.

use serde::Deserialize;

use super::Runtime;

pub const RUNTIME: &str = "runsc";

const REGISTER: &str = "`sudo runsc install -- --overlay2=none`, then restart docker";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GvisorSupport {
    Runsc,
    None(String),
}

impl GvisorSupport {
    pub fn run_args(&self) -> Vec<String> {
        let args: &[&str] = match self {
            GvisorSupport::Runsc => &["--runtime", RUNTIME],
            GvisorSupport::None(_) => &[],
        };
        args.iter().map(|a| a.to_string()).collect()
    }
}

pub fn never_on(runtime: Runtime) -> Option<String> {
    match runtime {
        Runtime::Docker => None,
        Runtime::Podman => Some(format!("gVisor on podman: {}", crate::NOT_SUPPORTED_YET)),
        Runtime::Apple => Some("Apple `container` runs each container in a VM of its own, not under gVisor".into()),
    }
}

#[derive(Debug, Deserialize)]
struct DockerRuntimesInfo {
    #[serde(rename = "Runtimes", default)]
    runtimes: Option<Runtimes>,
    #[serde(rename = "ServerErrors", default)]
    server_errors: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct Runtimes {
    #[serde(default)]
    runsc: Option<Registration>,
}

#[derive(Debug, Deserialize)]
struct Registration {
    #[serde(rename = "runtimeArgs", default)]
    runtime_args: Option<Vec<String>>,
}

fn root_overlay_off(runtime_args: &[String]) -> bool {
    let mut words = runtime_args.iter().flat_map(|a| a.split_whitespace());
    let (mut off, mut may_take_next) = (false, false);
    while let Some(word) = words.next() {
        let flag = match word.strip_prefix("--").or_else(|| word.strip_prefix('-')) {
            Some(flag) if !flag.is_empty() => flag,
            None if may_take_next => {
                may_take_next = false;
                continue;
            }
            _ => return false,
        };
        let (name, value) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag, None),
        };
        match name {
            "overlay" => return false,
            "overlay2" => {
                off = value.or_else(|| words.next()) == Some("none") && !may_take_next;
                may_take_next = false;
            }
            _ => may_take_next = value.is_none(),
        }
    }
    off
}

pub fn docker(info_json: &str) -> anyhow::Result<GvisorSupport> {
    let info: DockerRuntimesInfo = serde_json::from_str(info_json.trim())
        .map_err(|e| anyhow::anyhow!("unexpected `docker info` output: {e}"))?;
    if let Some(error) = info.server_errors.unwrap_or_default().first() {
        anyhow::bail!("docker info: {error}");
    }
    let Some(runsc) = info.runtimes.unwrap_or_default().runsc else {
        return Ok(GvisorSupport::None(format!(
            "docker has no `runsc` runtime: install gVisor, run {REGISTER}"
        )));
    };
    if !root_overlay_off(&runsc.runtime_args.unwrap_or_default()) {
        return Ok(GvisorSupport::None(format!(
            "docker's `runsc` runtime drops what a sandbox writes outside its mounts at each stop: run {REGISTER}"
        )));
    }
    Ok(GvisorSupport::Runsc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AppleContainer, Backend, Dockerlike};

    const FIX: &str = "`sudo runsc install -- --overlay2=none`";

    fn registered(runsc: &str) -> String {
        format!(r#"{{"Runtimes":{{"runc":{{"path":"runc","status":{{}}}},"runsc":{runsc}}},"NCPU":4}}"#)
    }

    fn with_args(args: &[&str]) -> GvisorSupport {
        let args = serde_json::to_string(args).unwrap();
        docker(&registered(&format!(r#"{{"path":"/usr/local/bin/runsc","runtimeArgs":{args},"status":{{}}}}"#))).unwrap()
    }

    fn reason(s: GvisorSupport) -> String {
        match s {
            GvisorSupport::None(why) => why,
            other => panic!("expected None, got {other:?}"),
        }
    }

    fn assert_drops_files(s: GvisorSupport) {
        let why = reason(s);
        assert!(why.contains("outside its mounts") && why.contains(FIX), "{why}");
    }

    #[test]
    fn run_args_per_support() {
        assert_eq!(GvisorSupport::Runsc.run_args(), ["--runtime", "runsc"]);
        assert!(GvisorSupport::None("x".into()).run_args().is_empty());
    }

    #[test]
    fn docker_runsc_with_the_root_overlay_off_is_usable() {
        for args in [
            &["--overlay2=none"][..],
            &["-overlay2=none"],
            &["--overlay2", "none"],
            &["-overlay2", "none"],
            &["--platform=systrap", "--overlay2=none", "--debug"],
            &["--overlay2 none"],
            &["--debug-log", "/tmp/runsc", "--overlay2=none"],
        ] {
            assert_eq!(with_args(args), GvisorSupport::Runsc, "{args:?}");
        }
    }

    #[test]
    fn the_last_overlay_flag_wins() {
        assert_eq!(with_args(&["--overlay2=root:self", "--overlay2=none"]), GvisorSupport::Runsc);
        assert_eq!(with_args(&["--overlay2=all:memory", "--overlay2", "none"]), GvisorSupport::Runsc);
        assert_drops_files(with_args(&["--overlay2=none", "--overlay2=root:self"]));
        assert_drops_files(with_args(&["--overlay2=none", "--overlay2", "root:self"]));
    }

    #[test]
    fn docker_runsc_that_would_lose_files_is_refused() {
        for args in [
            &[][..],
            &["--platform=kvm"],
            &["--overlay2=root:self"],
            &["--overlay2"],
            &["--overlay2="],
            &["--overlay2-other=none"],
            &["overlay2=none"],
            &["--overlay", "--overlay2=none"],
            &["--overlay2=none", "--overlay=true"],
            &["--overlay2=none", "--debug --overlay2=root:self"],
        ] {
            assert_drops_files(with_args(args));
        }
        for registration in [
            r#"{"path":"/usr/local/bin/runsc"}"#,
            r#"{"path":"/usr/local/bin/runsc","runtimeArgs":null}"#,
            r#"{"runtimeType":"io.containerd.runsc.v1","options":{"TypeUrl":"io.containerd.runsc.v1.options"}}"#,
        ] {
            assert_drops_files(docker(&registered(registration)).unwrap());
        }
    }

    #[test]
    fn an_overlay_flag_runsc_may_read_as_something_else_does_not_count() {
        for args in [
            &["--debug-log", "--overlay2=none"][..],
            &["--debug-log", "--overlay2", "none"],
            &["--", "--overlay2=none"],
            &["-", "--overlay2=none"],
            &["foo", "--overlay2=none"],
        ] {
            assert_drops_files(with_args(args));
        }
    }

    #[test]
    fn an_unreachable_docker_is_an_error_not_a_missing_runsc() {
        let info = r#"{"Runtimes":null,"ServerErrors":["Cannot connect to the Docker daemon"]}"#;
        assert!(docker(info).unwrap_err().to_string().contains("Cannot connect"));
        assert!(docker(r#"{"Runtimes":null,"ServerErrors":[]}"#).is_ok());
    }

    #[test]
    fn docker_without_a_runtime_named_runsc() {
        for info in [
            r#"{"Runtimes":{"runc":{"path":"runc"}}}"#,
            r#"{"Runtimes":{"gvisor":{"path":"/usr/local/bin/runsc","runtimeArgs":["--overlay2=none"]}}}"#,
            r#"{"Runtimes":{}}"#,
            r#"{"Runtimes":null}"#,
            "{}",
        ] {
            let why = reason(docker(info).unwrap());
            assert!(why.contains("no `runsc` runtime") && why.contains(FIX), "{why}");
        }
    }

    #[test]
    fn docker_malformed_info_is_an_error() {
        assert!(docker("Cannot connect to the Docker daemon").is_err());
        assert!(docker(r#"{"Runtimes":["runc"]}"#).is_err());
        assert!(docker(&registered(r#"{"runtimeArgs":"--overlay2=none"}"#)).is_err());
    }

    #[test]
    fn podman_and_apple_refuse_without_a_runtime() {
        let why = reason(Dockerlike::PODMAN.gvisor_support().unwrap());
        assert!(why.contains("podman") && why.contains(crate::NOT_SUPPORTED_YET), "{why}");
        let why = reason(AppleContainer.gvisor_support().unwrap());
        assert!(why.contains("VM of its own"), "{why}");
    }
}
