//! `devsandbox install`: a pinned gVisor, and its registration with docker
//! or rootless podman (docs/architecture/runtimes.md, *Installing gVisor*),
//! and all that a config needs ([`config`]), bubblewrap included
//! ([`bubblewrap`]).
//!
//! Nothing on the host changes before a yes, on a terminal or by `--yes`:
//! without either it says what it would do and fails. What is downloaded is
//! checked against the release's hash before a byte of it is unpacked
//! ([`archive`]). podman is set up with this user's files only
//! ([`podman`]); docker needs root, for one script that is shown before it
//! runs ([`docker`]). Set up already is a success that changes nothing, and
//! `--remove` only takes away what this put there, once no container needs it.

mod archive;
mod bubblewrap;
mod config;
mod docker;
mod podman;
mod root;

use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Result};

use crate::deps::Dep;
use crate::runtime::gvisor::never_on;
use crate::runtime::installed::{installed_on, missing_note};
use crate::runtime::{default_runtime, Backend, Runtime};

use archive::{Release, SENTRY, VERSION};

#[cfg_attr(target_os = "macos", allow(unused_imports, reason = "macOS has no bwrap to install"))]
pub(crate) use bubblewrap::{package_installable, profile_obstacle};
pub(crate) use config::{deps, install_argv, offer};

pub(crate) fn gvisor_installable(rt: Runtime) -> Option<Dep> {
    supported(rt, std::env::consts::OS, std::env::consts::ARCH).ok()?;
    match rt {
        Runtime::Docker => docker::installable().then_some(Dep::GvisorDocker),
        Runtime::Podman => podman::installable().then_some(Dep::GvisorPodman),
        Runtime::Apple => None,
    }
}

pub fn gvisor(runtime: Option<Runtime>, remove: bool, yes: bool) -> Result<()> {
    let rt = runtime.unwrap_or_else(default_runtime);
    let release = supported(rt, std::env::consts::OS, std::env::consts::ARCH)?;
    let other = if rt == Runtime::Docker { Runtime::Podman } else { Runtime::Docker };
    if !installed_on(rt) {
        let hint = if installed_on(other) { format!("; for {}: `{}`", other.key(), command(other)) } else { String::new() };
        bail!("{}{hint}", missing_note(rt));
    }
    match (rt, remove) {
        (Runtime::Podman, false) => podman::install(release, yes)?,
        (Runtime::Podman, true) => podman::remove(yes)?,
        (_, false) => docker::install(release, yes)?,
        (_, true) => docker::remove(yes)?,
    }
    if runtime.is_none() && !remove && installed_on(other) {
        println!("{} is installed too: `{}` sets it up there", other.key(), command(other));
    }
    Ok(())
}

fn command(rt: Runtime) -> String {
    format!("devsandbox install gvisor --runtime {}", rt.key())
}

fn supported(rt: Runtime, os: &str, arch: &str) -> Result<&'static Release> {
    if let Some(why) = never_on(rt) {
        bail!("no gVisor to install for {}: {why}", rt.key());
    }
    if os != "linux" {
        bail!("gVisor runs on Linux only, and this host is {os}");
    }
    match Release::of(arch) {
        Some(release) => Ok(release),
        None => bail!("gVisor has no release for {arch}, only for x86_64 and aarch64"),
    }
}

fn can_agree(yes: bool) -> bool {
    yes || std::io::stdin().is_terminal()
}

fn agreed(plan: &str, question: &str, yes: bool) -> Result<()> {
    eprintln!("{plan}");
    if yes {
        return Ok(());
    }
    if !can_agree(yes) {
        bail!("nothing changed: pass --yes to do this without a terminal to ask on");
    }
    if !super::confirm(question)? {
        bail!("nothing changed");
    }
    Ok(())
}

fn installed_version(dir: &Path) -> Option<String> {
    if !dir.join(SENTRY).is_file() {
        return None;
    }
    let out = Command::new(dir.join("runsc")).arg("--version").output().ok()?;
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

fn parse_version(out: &str) -> Option<String> {
    let label = out.lines().next()?.strip_prefix("runsc version ")?.trim();
    Some(label.strip_prefix("release-").unwrap_or(label).to_string())
}

fn is_pinned(version: Option<&str>) -> bool {
    version == Some(VERSION)
}

fn running(rt: &dyn Backend) -> Result<Vec<String>> {
    Ok(rt.gvisor_containers()?.into_iter().filter(|(_, running)| *running).map(|(name, _)| name).collect())
}

fn restart_note(running: &[String]) -> Option<String> {
    (!running.is_empty()).then(|| {
        format!("started under the gVisor this replaced, so `devsandbox stop` then `devsandbox start` their sandboxes: {}", running.join(", "))
    })
}

fn still_used(rt: Runtime, containers: &[(String, bool)]) -> Result<()> {
    if containers.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = containers.iter().map(|(name, _)| name.as_str()).collect();
    bail!(
        "nothing removed: {} containers still need gVisor, running or not: {}. Remove their sandboxes first (`devsandbox rm`), \
         or take `isolation` out of their config and `devsandbox rebuild` them",
        rt.key(),
        names.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_docker_and_podman_on_linux_have_a_gvisor_to_install() {
        for rt in [Runtime::Docker, Runtime::Podman] {
            for arch in ["x86_64", "aarch64"] {
                assert_eq!(supported(rt, "linux", arch).unwrap().arch, arch);
            }
            let e = supported(rt, "linux", "riscv64").unwrap_err().to_string();
            assert!(e.contains("riscv64"), "{e}");
            let e = supported(rt, "macos", "aarch64").unwrap_err().to_string();
            assert!(e.contains("Linux only") && e.contains("macos"), "{e}");
        }
        let e = supported(Runtime::Apple, "macos", "aarch64").unwrap_err().to_string();
        assert!(e.contains("VM of its own"), "{e}");
    }

    #[test]
    fn the_version_is_read_from_what_runsc_prints() {
        assert_eq!(parse_version("runsc version release-20261221.0\nspec: 1.1.0-rc.1\n").as_deref(), Some(VERSION));
        assert_eq!(parse_version("runsc version 0.0.0\n").as_deref(), Some("0.0.0"));
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("crun version 1.14\n"), None);
        assert!(!is_pinned(None) && !is_pinned(Some("20250101.0")) && is_pinned(Some(VERSION)));
    }

    #[test]
    fn a_directory_without_its_sentry_is_not_an_install() {
        let dir = std::env::temp_dir().join(format!("devsandbox-gvisor-none-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("runsc"), "#!/bin/sh\necho runsc version release-20261221.0\n").unwrap();
        assert_eq!(installed_version(&dir), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_is_refused_while_a_container_stopped_or_not_needs_it() {
        assert!(still_used(Runtime::Podman, &[]).is_ok());
        let e = still_used(Runtime::Podman, &[("devsandbox-a".into(), true), ("devsandbox-b".into(), false)]).unwrap_err().to_string();
        assert!(e.contains("nothing removed") && e.contains("podman") && e.contains("devsandbox-a, devsandbox-b"), "{e}");
    }

    #[test]
    fn a_replaced_gvisor_names_what_still_runs_on_it() {
        assert_eq!(restart_note(&[]), None);
        assert!(restart_note(&["devsandbox-a".into(), "devsandbox-b".into()]).unwrap().contains("devsandbox-a, devsandbox-b"));
    }
}
