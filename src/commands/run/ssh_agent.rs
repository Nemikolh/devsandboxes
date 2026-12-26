//! ssh-agent forwarding: the per-instance stable socket symlink the container
//! mounts, and its refresh on start (see
//! docs/architecture/helper/ssh-agent.md).
//!
//! A symlink, not the raw path, because bind sources re-resolve at every
//! container start: `start` re-points it after the host agent rotates. On
//! macOS with docker the mount binds Docker Desktop / OrbStack's synthesized
//! socket directly; it exists only inside the runtime VM, so there is no
//! existence probe and no link. Forwarding is best-effort: a link error warns
//! and skips, a refresh is silent. A git-host claim drops the mount: a bind
//! hands over the whole agent, and only the relay filters keys.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::runtime::Backend;
use crate::state::{Instance, State};

pub(crate) const SSH_AGENT_TARGET: &str = "/run/devsandbox/ssh-agent.sock";

const MAGIC_SSH_AUTH_SOCK: &str = "/run/host-services/ssh-auth.sock";

fn magic_socket(macos: bool, backend: &str) -> bool {
    macos && backend == "docker"
}

fn host_magic_socket(rt: &dyn Backend) -> bool {
    magic_socket(cfg!(target_os = "macos"), rt.name())
}

pub(crate) fn ssh_agent_dir() -> Option<PathBuf> {
    Some(State::path().ok()?.parent()?.join("agent"))
}

pub(crate) fn ssh_agent_link_path(instance_id: &str) -> Option<PathBuf> {
    Some(ssh_agent_dir()?.join(format!("{instance_id}.sock")))
}

pub(crate) fn ssh_agent_link(agent_dir: &Path, instance_id: &str, sock: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(agent_dir)
        .with_context(|| format!("cannot create {}", agent_dir.display()))?;
    let link = agent_dir.join(format!("{instance_id}.sock"));
    match std::fs::remove_file(&link) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("cannot replace {}", link.display())),
    }
    symlink(sock, &link)
        .with_context(|| format!("cannot link {} -> {}", link.display(), sock.display()))?;
    Ok(link)
}

#[cfg(unix)]
fn symlink(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(src, dst)
}

#[cfg(not(unix))]
fn symlink(_src: &Path, _dst: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "ssh-agent forwarding is unix-only",
    ))
}

pub(super) fn ssh_agent_forward(rt: &dyn Backend, instance_id: &str) -> Result<Option<(String, String)>> {
    if !cfg!(unix) || !rt.supports_file_binds() {
        return Ok(None);
    }
    let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") else {
        return Ok(None);
    };
    if host_magic_socket(rt) {
        return Ok(Some((
            format!("{MAGIC_SSH_AUTH_SOCK}:{SSH_AGENT_TARGET}"),
            SSH_AGENT_TARGET.to_string(),
        )));
    }
    let sock = PathBuf::from(sock);
    if std::fs::metadata(&sock).is_err() {
        return Ok(None);
    }
    let agent_dir = ssh_agent_dir().context("state path has no parent")?;
    match ssh_agent_link(&agent_dir, instance_id, &sock) {
        Ok(link) => Ok(Some((
            format!("{}:{SSH_AGENT_TARGET}", link.display()),
            SSH_AGENT_TARGET.to_string(),
        ))),
        Err(e) => {
            super::notes::noted!("warning: ssh-agent forwarding disabled: {e:#}");
            Ok(None)
        }
    }
}

pub(super) fn mount_refusal(git_hosts: &[String]) -> Option<String> {
    (!git_hosts.is_empty()).then(|| {
        format!(
            "ssh-agent forwarding off: a git-host claim ({}) applies, and a mounted agent can't filter keys (a build with the embedded helper relays it filtered)",
            git_hosts.join(", ")
        )
    })
}

pub(crate) fn ssh_agent_refresh(info: &Instance) {
    let magic = info.container_ref().is_none_or(|c| host_magic_socket(c.backend()));
    if !cfg!(unix) || info.ssh_auth_sock.is_none() || magic {
        return;
    }
    let Some(sock) = std::env::var_os("SSH_AUTH_SOCK") else {
        return;
    };
    let sock = PathBuf::from(sock);
    if std::fs::metadata(&sock).is_err() {
        return;
    }
    let Some(agent_dir) = ssh_agent_dir() else {
        return;
    };
    let _ = ssh_agent_link(&agent_dir, &info.instance_id, &sock);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::run::tests::instance;

    #[test]
    #[cfg(unix)]
    fn ssh_agent_link_creates_and_repoints() {
        let dir = std::env::temp_dir().join(format!("devsandbox-agent-{}", std::process::id()));
        let first = dir.join("agent-a.sock");
        let second = dir.join("agent-b.sock");

        let link = ssh_agent_link(&dir, "repo-abc1", &first).unwrap();
        assert_eq!(link, dir.join("repo-abc1.sock"));
        assert_eq!(std::fs::read_link(&link).unwrap(), first);

        let link2 = ssh_agent_link(&dir, "repo-abc1", &second).unwrap();
        assert_eq!(link2, link);
        assert_eq!(std::fs::read_link(&link).unwrap(), second);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mount_is_refused_only_under_a_git_host_claim() {
        assert_eq!(mount_refusal(&[]), None);
        let why = mount_refusal(&["github.com".into()]).unwrap();
        assert!(why.contains("github.com") && why.contains("can't filter"), "{why}");
    }

    #[test]
    fn magic_socket_only_on_macos_docker() {
        assert!(magic_socket(true, "docker"));
        assert!(!magic_socket(true, "podman"));
        assert!(!magic_socket(true, "container"));
        assert!(!magic_socket(false, "docker"));
    }

    #[test]
    fn ssh_agent_refresh_noop_without_forwarding() {
        let id = format!("refresh-gate-{}", std::process::id());
        let mut info = instance("repo");
        info.instance_id = id.clone();
        assert!(info.ssh_auth_sock.is_none());
        ssh_agent_refresh(&info);
        if let Ok(path) = State::path() {
            if let Some(parent) = path.parent() {
                let link = parent.join("agent").join(format!("{id}.sock"));
                assert!(!link.exists(), "gate should not create {}", link.display());
            }
        }
    }
}
