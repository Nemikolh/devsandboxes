//! Shared helpers for tests that need a real container runtime or the
//! embedded devsbd helper. Tests opt in with `#[test_utils::docker_test]` /
//! `#[test_utils::helper_test]` / `#[test_utils::host_test]`, which expand
//! to a call to [`gated`].
//!
//! "Docker" tests run against the runtime `DEVSANDBOX_RUNTIME` selects, so
//! CI runs the same tests under podman too; they drive it through
//! [`runtime_cmd`], never a hardcoded `docker`. A docker-only mechanism is
//! out of scope elsewhere, so under another runtime it passes instead of
//! being skipped or failing.
//!
//! An unmet need skips the test locally but fails it on CI (keyed on the
//! `CI` env var, which runners set by themselves): a skip there would hide
//! the only end-to-end coverage, and no workflow edit can make it a no-op.
//!
//! [`share_runtime_dirs`] links a child's own `XDG_*` dirs, and the user
//! bus when present (podman's systemd cgroup manager talks to it), to the
//! runtime's state: rootless podman keeps its storage and pause process
//! there, and a fresh pair is an empty store owned by subuids the test's
//! cleanup can't delete. Removing the child's dirs removes only the links.

use std::fmt::Display;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::process::Command;

use crate::runtime::gvisor::GvisorSupport;

pub enum Need {
    Runtime,
    DockerOnly,
    Gvisor,
    Helper,
}

impl Need {
    fn missing(&self) -> Option<String> {
        match self {
            Need::Runtime => {
                let up = matches!(runtime_cmd().arg("info").output(), Ok(o) if o.status.success());
                (!up).then(|| "container runtime unavailable".into())
            }
            Need::DockerOnly => None,
            Need::Gvisor => match crate::runtime::backend().gvisor_support() {
                Ok(GvisorSupport::Runsc) => None,
                Ok(GvisorSupport::None(why)) => Some(why),
                Err(e) => Some(format!("{e:#}")),
            },
            Need::Helper => {
                use crate::devsbd::{Arch, hash};
                hash(Arch::host()).is_none().then(|| "no devsbd helper embedded".into())
            }
        }
    }
}

pub fn gated<E: Display>(test: &str, needs: &[Need], body: impl FnOnce() -> Result<(), E>) {
    let runtime = crate::runtime::backend().name();
    if needs.iter().any(|n| matches!(n, Need::DockerOnly | Need::Gvisor)) && runtime != "docker" {
        return eprintln!("{test}: docker only, not applicable under {runtime}");
    }
    if let Some(why) = needs.iter().find_map(Need::missing) {
        return skip(test, &why);
    }
    if let Err(why) = body() {
        skip(test, &why.to_string());
    }
}

pub fn runtime_cmd() -> Command {
    Command::new(crate::runtime::backend().bin())
}

#[cfg(unix)]
pub fn share_runtime_dirs(data: &std::path::Path, runtime: &std::path::Path) {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    std::fs::create_dir_all(data).unwrap();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(runtime).unwrap();
    if crate::runtime::backend().name() != "podman" {
        return;
    }
    let out = runtime_cmd().args(["info", "--format", "{{.Store.GraphRoot}}\n{{.Store.RunRoot}}"]).output().unwrap();
    assert!(out.status.success(), "podman info: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = text.lines().map(std::path::Path::new);
    let (Some(graph), Some(run)) = (lines.next(), lines.next()) else { panic!("podman info: {text}") };
    let (Some(store), Some(run_dir)) = (graph.parent(), run.parent()) else { panic!("podman info: {text}") };
    symlink(store, data.join("containers")).unwrap();
    for name in ["containers", "libpod"] {
        symlink(run_dir.join(name), runtime.join(name)).unwrap();
    }
    if let Some(bus) = std::env::var_os("XDG_RUNTIME_DIR").map(|d| std::path::PathBuf::from(d).join("bus")).filter(|b| b.exists()) {
        symlink(bus, runtime.join("bus")).unwrap();
    }
}

pub fn with_cleanup<T>(cleanup: impl FnOnce(), body: impl FnOnce() -> T) -> T {
    let result = catch_unwind(AssertUnwindSafe(body));
    cleanup();
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

fn skip(test: &str, why: &str) {
    if on_ci() {
        panic!("{test}: {why}; environment-gated tests must never skip on CI (`CI` is set)");
    }
    eprintln!("skipping {test}: {why}");
}

fn on_ci() -> bool {
    ci_flag(std::env::var("CI").ok().as_deref())
}

fn ci_flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_flag_treats_unset_empty_zero_and_false_as_not_ci() {
        for off in [None, Some(""), Some("0"), Some("false"), Some("FALSE")] {
            assert!(!ci_flag(off), "{off:?}");
        }
        for on in ["1", "true", "yes"] {
            assert!(ci_flag(Some(on)), "{on}");
        }
    }

    #[test]
    fn with_cleanup_runs_cleanup_when_body_panics() {
        let ran = std::cell::Cell::new(false);
        let outcome = catch_unwind(AssertUnwindSafe(|| with_cleanup(|| ran.set(true), || panic!("body"))));
        assert!(outcome.is_err());
        assert!(ran.get());
    }
}
