//! An instance's `progress` while `run`/`rebuild` materialize it, and what a
//! failure leaves behind (docs/architecture/instances/lifecycle.md): a failed
//! instance is kept as `failed`, its build log with it, so a run nobody
//! watched (the dashboard's) still leaves a trace; only a cancelled `run`
//! rolls back whatever it made (`cancel`).
//!
//! A phase boundary and `Tracker::finish` check for a cancel: a Ctrl-C'd
//! `docker exec` may still exit 0, so the last step's success proves nothing.
//! Recording a failure is best effort, since the error being returned must
//! win. A rolled-back run's worktrees go with `--force` (nothing ran in them;
//! copied `.worktreeinclude` files would block a plain remove).

use std::path::Path;

use anyhow::Result;

use crate::state::{Instance, Phase, Progress, State};

use super::host_git;

pub(crate) struct Tracker {
    instance_id: String,
    phase: Phase,
    boot: Option<String>,
}

impl Tracker {
    pub(crate) fn new(instance_id: &str, phase: Phase) -> Self {
        Tracker {
            instance_id: instance_id.to_string(),
            phase,
            boot: crate::commands::autostart::boot_id(),
        }
    }

    pub(crate) fn progress(&self) -> Progress {
        Progress { phase: self.phase.clone(), pid: std::process::id(), boot: self.boot.clone(), error: None }
    }

    pub(crate) fn enter(&mut self, phase: Phase) -> Result<()> {
        super::cancel::check()?;
        self.phase = phase;
        let progress = self.progress();
        self.record(|i| i.progress = Some(progress))
    }

    pub(crate) fn finish(&self) -> Result<()> {
        super::cancel::check()?;
        let notes = super::notes::collected();
        self.record(|i| {
            i.progress = None;
            i.build_notes = notes;
        })
    }

    pub(crate) fn fail(&self, error: &anyhow::Error) {
        let progress = Progress {
            phase: Phase::Failed { at: self.phase.label().to_string() },
            error: Some(format!("{error:#}")),
            ..self.progress()
        };
        let notes = super::notes::collected();
        let recorded = self.record(|i| {
            i.progress = Some(progress);
            i.build_notes = notes;
        });
        if let Err(e) = recorded {
            crate::warning!("cannot record the failure in state: {e:#}");
        }
    }

    pub(crate) fn record(&self, f: impl FnOnce(&mut Instance)) -> Result<()> {
        State::update(|fresh| {
            if let Some(i) = fresh.instances.values_mut().find(|i| i.instance_id == self.instance_id) {
                f(i);
            }
            Ok(())
        })
    }

    pub(crate) fn on_failure(&self, fresh: bool, error: &anyhow::Error) -> OnFailure {
        on_failure(fresh, super::cancel::requested(), super::claims::unapproved_stop(error))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnFailure {
    RollBack,
    KeepFailed,
}

pub(crate) fn on_failure(fresh: bool, cancelled: bool, unapproved: bool) -> OnFailure {
    if fresh && (cancelled || unapproved) { OnFailure::RollBack } else { OnFailure::KeepFailed }
}

pub(crate) fn delete_rolled_back_branch(created: bool, start: Option<&str>, tip: Option<&str>) -> bool {
    created && start.is_some() && start == tip
}

pub(super) fn commit_of(dir: &Path, rev: &str) -> Option<String> {
    let out = host_git(dir).ok()?.args(["rev-parse", "--verify", "--quiet", rev]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

pub(crate) fn rollback(instance_id: &str, branch_start: Option<&str>) {
    let Ok(state) = State::load() else {
        crate::warning!("rollback: cannot read state; `{instance_id}`'s resources are left");
        return;
    };
    let Some((key, info)) = state.instances.iter().find(|(_, i)| i.instance_id == instance_id).map(|(k, i)| (k.clone(), i.clone())) else {
        return;
    };
    let warn = |what: &str, e: anyhow::Error| crate::warning!("rollback: {what}: {e:#}");
    if let Some(container) = info.container_ref() {
        crate::commands::rm::remove_container(container.backend(), &container.name, &info.project, &info.instance_id);
        crate::git_guard::guard_instance(&key, &info);
        for volume in &info.volumes {
            if let Err(e) = container.backend().remove_volume(volume) {
                warn(&format!("volume `{volume}`"), e);
            }
        }
    }
    #[cfg(unix)]
    if info.on_host() {
        if let Err(e) = crate::on_host::end_for(&key, instance_id) {
            warn("what runs in it", e);
        }
        crate::commands::rm::forget_own_dir(&key, instance_id);
    }
    if let Some(rt) = info.services_on.map(crate::runtime::of) {
        match rt.list(false, crate::runtime::NAME_PREFIX) {
            Ok(_) => crate::commands::rm::remove_services(rt, &info.project, instance_id),
            Err(e) => warn(&format!("{} is not reachable, any service of `{key}` and its network stay there", rt.name()), e),
        }
    }
    crate::commands::rm::remove_bind_dirs(&info.bind_dirs, info.config_dir.as_deref(), &info.instance_id, |_| {});
    if let Err(e) = crate::commands::rm::remove_folder_worktrees(&info.folders, true) {
        warn("`folders` worktrees", e);
    }
    if let Some(wt) = &info.worktree {
        match crate::commands::rm::remove_or_prune(&info.base_folder, wt, true) {
            Ok(()) => {
                if let Some(branch) = &info.branch {
                    let tip = commit_of(&info.base_folder, &format!("refs/heads/{branch}"));
                    if delete_rolled_back_branch(info.branch_created, branch_start, tip.as_deref()) {
                        crate::commands::rm::delete_branch_ref(&info.base_folder, branch);
                    }
                }
            }
            Err(e) => warn(&format!("worktree `{}`", wt.display()), e),
        }
    }
    let removed = State::update(|fresh| {
        fresh.instances.retain(|_, i| i.instance_id != instance_id);
        Ok(())
    });
    match removed {
        Ok(()) => crate::build_log::remove(instance_id),
        Err(e) => warn("state record", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_cancelled_or_unapproved_run_rolls_back() {
        assert_eq!(on_failure(true, true, false), OnFailure::RollBack);
        assert_eq!(on_failure(true, false, true), OnFailure::RollBack);
        assert_eq!(on_failure(true, false, false), OnFailure::KeepFailed);
    }

    #[test]
    fn a_rebuild_of_an_instance_that_existed_before_is_never_rolled_back() {
        assert_eq!(on_failure(false, true, false), OnFailure::KeepFailed);
        assert_eq!(on_failure(false, false, true), OnFailure::KeepFailed);
        assert_eq!(on_failure(false, false, false), OnFailure::KeepFailed);
    }

    #[test]
    fn rollback_deletes_only_an_untouched_branch_it_created() {
        assert!(delete_rolled_back_branch(true, Some("abc"), Some("abc")));
        assert!(!delete_rolled_back_branch(true, Some("abc"), Some("def")), "it has commits of its own");
        assert!(!delete_rolled_back_branch(false, Some("abc"), Some("abc")), "a reused branch is never ours");
        assert!(!delete_rolled_back_branch(true, None, Some("abc")));
        assert!(!delete_rolled_back_branch(true, Some("abc"), None));
        assert!(!delete_rolled_back_branch(true, None, None));
    }
}
