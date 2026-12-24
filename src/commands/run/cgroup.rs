//! The exec cgroup check (docs/architecture/instances/lifecycle.md): whether
//! a process exec'd into a container lands in the container's own cgroup, as
//! `devsbd cgroup check` finds it. Run after create, on every `start` and by
//! `inspect`, never recorded: runc runs afresh for each exec, so a host
//! runtime upgrade fixes existing containers at once. Only a process outside
//! is reported, with what to do about it. The check execs as the container's
//! own user: any exec is placed the same way.

use std::process::Stdio;

use crate::runtime::Backend;

fn check_argv(container: &str) -> Vec<String> {
    ["exec", container, crate::devsbd::BIN, "cgroup", "check"].map(String::from).to_vec()
}

pub(crate) fn outside(rt: &dyn Backend, container: &str) -> Option<String> {
    let out = rt.command().args(check_argv(container)).stdin(Stdio::null()).output().ok()?;
    verdict(out.status.code(), &String::from_utf8_lossy(&out.stderr))
}

fn verdict(code: Option<i32>, stderr: &str) -> Option<String> {
    if code != Some(1) {
        return None;
    }
    stderr.lines().find_map(|l| l.trim().strip_prefix("devsbd: cgroup: outside: ")).map(String::from)
}

pub(crate) fn warning(container: &str, path: &str) -> String {
    format!(
        "warning: processes exec'd into `{container}` run outside its cgroup ({path}), so a container \
         runtime started from a shell or hook there (docker-in-docker's dockerd) can't start containers. \
         The host's OCI runtime does this (runc before 1.4.1 on a rootless engine): upgrade it, or until \
         then restart the container so its entrypoint starts that daemon"
    )
}

pub(crate) fn warn_if_outside(rt: &dyn Backend, container: &str) {
    if let Some(path) = outside(rt, container) {
        super::notes::noted!("{}", warning(container, &path));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_needs_the_outside_line() {
        let path = "/../../app.slice/docker.service";
        assert_eq!(verdict(Some(1), &format!("devsbd: cgroup: outside: {path}\n")), Some(path.into()));
        assert_eq!(verdict(Some(0), ""), None);
        assert_eq!(verdict(Some(1), "Error response from daemon: container x is not running\n"), None);
        assert_eq!(verdict(Some(1), "devsbd: cgroup: /proc/self/cgroup: denied\n"), None);
        assert_eq!(verdict(Some(2), "usage: devsbd version|…\n"), None, "a helper too old for the check");
        assert_eq!(verdict(None, ""), None, "killed by a signal");
    }

    #[test]
    fn check_argv_execs_the_helper() {
        assert_eq!(check_argv("c"), ["exec", "c", crate::devsbd::BIN, "cgroup", "check"]);
    }
}
