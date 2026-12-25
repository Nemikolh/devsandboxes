//! Whether the runtime can run a container under gVisor, and with which
//! `run` flags (docs/architecture/runtimes.md, *gVisor*). Pure over the
//! engine's `info`: nothing is run or written here.
//!
//! On docker only a runtime registered as [`RUNTIME`] counts, and only with
//! its root overlay off: by default runsc drops everything written outside a
//! mount when the container stops, and a sandbox must keep its files across
//! `stop` and `start`. On podman only [`PODMAN_RUNTIME`] counts, the wrapper
//! `devsandbox install gvisor` registers, which turns the overlay off
//! itself, and only on a rootless podman of this host. A `None` reason is
//! shown to the user as is, and names the fix where there is one.

use serde::Deserialize;

use super::Runtime;

pub const RUNTIME: &str = "runsc";

pub const PODMAN_RUNTIME: &str = "devsandbox-gvisor";

pub fn is_runtime(name: &str) -> bool {
    [RUNTIME, PODMAN_RUNTIME].contains(&name)
}

fn install_command(runtime: Runtime) -> String {
    format!("`devsandbox install gvisor --runtime {}`", runtime.key())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GvisorSupport {
    Runsc,
    Podman,
    None(String),
}

impl GvisorSupport {
    pub fn run_args(&self) -> Vec<String> {
        let args: &[&str] = match self {
            GvisorSupport::Runsc => &["--runtime", RUNTIME],
            GvisorSupport::Podman => &["--runtime", PODMAN_RUNTIME],
            GvisorSupport::None(_) => &[],
        };
        args.iter().map(|a| a.to_string()).collect()
    }
}

pub fn never_on(runtime: Runtime) -> Option<String> {
    match runtime {
        Runtime::Docker | Runtime::Podman => None,
        Runtime::Apple => Some("Apple `container` runs each container in a VM of its own, not under gVisor".into()),
    }
}

#[derive(Debug, Deserialize)]
struct DockerRuntimesInfo {
    #[serde(rename = "Runtimes", default)]
    runtimes: Option<Runtimes>,
    #[serde(rename = "DefaultRuntime", default)]
    default_runtime: Option<String>,
    #[serde(rename = "ServerErrors", default)]
    server_errors: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
struct Runtimes {
    #[serde(default)]
    runsc: Option<Registration>,
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only `devsandbox install` reads it, which is unix-only"))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct Registration {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(rename = "runtimeArgs", default)]
    pub runtime_args: Option<Vec<String>>,
}

impl Registration {
    pub fn keeps_files(&self) -> bool {
        root_overlay_off(self.runtime_args.as_deref().unwrap_or_default())
    }
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only `devsandbox install` reads it, which is unix-only"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DockerRuntimes {
    pub runsc: Option<Registration>,
    pub runsc_is_default: bool,
}

pub fn docker_runtimes(info_json: &str) -> anyhow::Result<DockerRuntimes> {
    let info: DockerRuntimesInfo = serde_json::from_str(info_json.trim())
        .map_err(|e| anyhow::anyhow!("unexpected `docker info` output: {e}"))?;
    if let Some(error) = info.server_errors.unwrap_or_default().first() {
        anyhow::bail!("docker info: {error}");
    }
    Ok(DockerRuntimes {
        runsc: info.runtimes.unwrap_or_default().runsc,
        runsc_is_default: info.default_runtime.as_deref() == Some(RUNTIME),
    })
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
    let install = install_command(Runtime::Docker);
    Ok(match docker_runtimes(info_json)?.runsc {
        None => GvisorSupport::None(format!("docker has no `runsc` runtime: {install} sets it up")),
        Some(runsc) if !runsc.keeps_files() => GvisorSupport::None(format!(
            "docker's `runsc` runtime drops what a sandbox writes outside its mounts at each stop: {install} replaces it"
        )),
        Some(_) => GvisorSupport::Runsc,
    })
}

#[derive(Debug, Deserialize)]
struct PodmanInfo {
    host: PodmanHost,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PodmanHost {
    #[serde(default)]
    service_is_remote: bool,
    #[serde(default)]
    security: PodmanSecurity,
    #[serde(default)]
    oci_runtime: Option<OciRuntime>,
}

#[derive(Debug, Default, Deserialize)]
struct PodmanSecurity {
    #[serde(default)]
    rootless: bool,
}

#[derive(Debug, Default, Deserialize)]
struct OciRuntime {
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
}

impl PodmanHost {
    fn parse(info_json: &str) -> anyhow::Result<PodmanHost> {
        let info: PodmanInfo = serde_json::from_str(info_json.trim())
            .map_err(|e| anyhow::anyhow!("unexpected `podman info` output: {e}"))?;
        Ok(info.host)
    }

    fn refusal(&self) -> Option<String> {
        if self.service_is_remote {
            Some("podman is a client of an engine elsewhere here (a podman machine, or CONTAINER_HOST), which can't be given a runtime".into())
        } else if !self.security.rootless {
            Some("podman runs as root here, and gVisor is set up for rootless podman only".into())
        } else {
            None
        }
    }
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only `devsandbox install` reads it, which is unix-only"))]
pub fn podman_refusal(info_json: &str) -> anyhow::Result<Option<String>> {
    Ok(PodmanHost::parse(info_json)?.refusal())
}

pub fn podman(
    under_gvisor: anyhow::Result<String>,
    plain: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<GvisorSupport> {
    let install = install_command(Runtime::Podman);
    let (host, failed) = match under_gvisor {
        Ok(info) => (PodmanHost::parse(&info)?, None),
        Err(e) => (PodmanHost::parse(&plain()?)?, Some(e)),
    };
    if let Some(why) = host.refusal() {
        return Ok(GvisorSupport::None(why));
    }
    if let Some(e) = failed {
        return Ok(GvisorSupport::None(format!("podman has no usable `{PODMAN_RUNTIME}` runtime ({e:#}): {install} sets it up")));
    }
    let oci = host.oci_runtime.unwrap_or_default();
    if oci.name != PODMAN_RUNTIME || !oci.version.contains("runsc") {
        return Ok(GvisorSupport::None(format!("podman's `{PODMAN_RUNTIME}` runtime isn't gVisor: {install} sets it up")));
    }
    Ok(GvisorSupport::Podman)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{AppleContainer, Backend};

    const FIX: &str = "`devsandbox install gvisor --runtime docker`";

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
        assert_eq!(GvisorSupport::Podman.run_args(), ["--runtime", "devsandbox-gvisor"]);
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
    fn docker_says_where_runsc_is_and_whether_it_is_the_default() {
        let info = r#"{"DefaultRuntime":"runsc","Runtimes":{"runsc":{"path":"/opt/runsc","runtimeArgs":["--overlay2=none"]}}}"#;
        let found = docker_runtimes(info).unwrap();
        assert!(found.runsc_is_default);
        let runsc = found.runsc.unwrap();
        assert!(runsc.path.as_deref() == Some("/opt/runsc") && runsc.keeps_files());
        let shim = docker_runtimes(r#"{"DefaultRuntime":"runc","Runtimes":{"runsc":{"runtimeType":"io.containerd.runsc.v1"}}}"#).unwrap();
        assert_eq!(shim, DockerRuntimes { runsc: Some(Registration::default()), runsc_is_default: false });
    }

    fn podman_info(remote: bool, rootless: bool, name: &str, version: &str) -> String {
        serde_json::json!({ "host": {
            "serviceIsRemote": remote,
            "security": { "rootless": rootless },
            "ociRuntime": { "name": name, "package": "Unknown", "path": "/d/devsandbox-gvisor", "version": version },
        } })
        .to_string()
    }

    fn unasked() -> anyhow::Result<String> {
        panic!("podman asked again though the first answer will do")
    }

    #[test]
    fn podman_is_usable_when_its_wrapper_answers_as_runsc() {
        let info = podman_info(false, true, PODMAN_RUNTIME, "runsc version release-20261221.0\nspec: 1.1.0-rc.1");
        assert_eq!(podman(Ok(info), unasked).unwrap(), GvisorSupport::Podman);
        for (name, version) in [("crun", "crun version 1.14.1"), (PODMAN_RUNTIME, "crun version 1.14.1"), ("runsc", "runsc version x")] {
            let why = reason(podman(Ok(podman_info(false, true, name, version)), unasked).unwrap());
            assert!(why.contains("isn't gVisor") && why.contains("`devsandbox install gvisor --runtime podman`"), "{why}");
        }
    }

    #[test]
    fn podman_without_the_runtime_says_how_to_get_it_and_one_that_is_down_is_an_error() {
        let missing = || Err(anyhow::anyhow!("podman info: Error: default OCI runtime \"devsandbox-gvisor\" not found: invalid argument"));
        let why = reason(podman(missing(), || Ok(podman_info(false, true, "crun", "crun version 1"))).unwrap());
        assert!(why.contains("not found") && why.contains("`devsandbox install gvisor --runtime podman`"), "{why}");
        let e = podman(missing(), || anyhow::bail!("podman info: cannot connect")).unwrap_err().to_string();
        assert!(e.contains("cannot connect"), "{e}");
        assert!(podman(Ok("Error".into()), unasked).is_err());
    }

    #[test]
    fn podman_elsewhere_or_as_root_is_refused_without_naming_an_install_that_would_refuse_too() {
        let unknown_flag = || Err(anyhow::anyhow!("podman info: Error: unknown flag: --runtime"));
        let remote = reason(podman(unknown_flag(), || Ok(podman_info(true, true, "crun", ""))).unwrap());
        let rootful = reason(podman(Ok(podman_info(false, false, PODMAN_RUNTIME, "runsc version x")), unasked).unwrap());
        assert!(remote.contains("elsewhere") && rootful.contains("rootless podman only"), "{remote} / {rootful}");
        assert!(!remote.contains("devsandbox install") && !rootful.contains("devsandbox install"));
        assert_eq!(podman_refusal(&podman_info(true, true, "crun", "")).unwrap(), Some(remote));
        assert_eq!(podman_refusal(&podman_info(false, true, "crun", "")).unwrap(), None);
    }

    #[test]
    fn only_the_two_names_devsandbox_runs_under_are_gvisor() {
        assert!(is_runtime("runsc") && is_runtime("devsandbox-gvisor"));
        for other in ["", "runc", "runsc-debug", "devsandbox-gvisor2", "Runsc"] {
            assert!(!is_runtime(other), "{other}");
        }
    }

    #[test]
    fn apple_refuses_without_a_runtime() {
        let why = reason(AppleContainer.gvisor_support().unwrap());
        assert!(why.contains("VM of its own"), "{why}");
        assert!(never_on(Runtime::Podman).is_none() && never_on(Runtime::Docker).is_none());
    }
}
