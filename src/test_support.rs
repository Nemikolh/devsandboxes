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
use std::fs::File;
use std::process::Command;

use crate::runtime::gvisor::{GvisorSupport, never_on};

mod portable;

use portable::skip;
pub use portable::with_cleanup;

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
                Ok(GvisorSupport::None(why)) => Some(why),
                Ok(_) => None,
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
    let backend = crate::runtime::backend();
    let runtime = backend.name();
    if needs.iter().any(|n| matches!(n, Need::DockerOnly)) && runtime != "docker" {
        return eprintln!("{test}: docker only, not applicable under {runtime}");
    }
    if needs.iter().any(|n| matches!(n, Need::Gvisor)) && let Some(why) = never_on(backend.runtime()) {
        return eprintln!("{test}: not applicable under {runtime}: {why}");
    }
    if let Some(why) = needs.iter().find_map(Need::missing) {
        return skip(test, &why);
    }
    if let Err(why) = body() {
        skip(test, &why.to_string());
    }
}

pub fn gvisor_args() -> Vec<String> {
    crate::runtime::backend().gvisor_support().unwrap().run_args()
}

pub fn runtime_cmd() -> Command {
    crate::runtime::backend().command()
}

fn podman_image_store(lock: impl FnOnce(&File) -> std::io::Result<()>) -> Option<File> {
    if crate::runtime::backend().name() != "podman" {
        return None;
    }
    let shared_with_isolated_children = File::open(std::env::current_exe().unwrap()).unwrap();
    lock(&shared_with_isolated_children).unwrap();
    Some(shared_with_isolated_children)
}

pub fn no_rmi_during(args: &[&str]) -> Option<File> {
    (args.first() == Some(&"build")).then(|| podman_image_store(File::lock_shared)).flatten()
}

pub fn rmi_between_builds(args: &[&str]) {
    let _no_build = podman_image_store(File::lock);
    let _ = runtime_cmd().arg("rmi").args(args).output();
}

#[cfg(unix)]
pub fn share_runtime_dirs(data: &std::path::Path, runtime: &std::path::Path) {
    use std::os::unix::fs::{DirBuilderExt, symlink};
    std::fs::create_dir_all(data).unwrap();
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(runtime).unwrap();
    if crate::runtime::backend().name() != "podman" {
        return;
    }
    let (store, run_dir) = portable::podman_dirs(runtime_cmd());
    symlink(store, data.join("containers")).unwrap();
    for name in ["containers", "libpod"] {
        symlink(run_dir.join(name), runtime.join(name)).unwrap();
    }
    if let Some(bus) = std::env::var_os("XDG_RUNTIME_DIR").map(|d| std::path::PathBuf::from(d).join("bus")).filter(|b| b.exists()) {
        symlink(bus, runtime.join("bus")).unwrap();
    }
}
