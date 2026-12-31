//! `devsandbox rm` (docs/architecture/instances/lifecycle.md, *rm*).
//! `delete_branch` is `Some` from `--delete-branch` / `--keep-branch`, `None`
//! to decide from the remote and ask only when that can't. `force` skips the
//! dirty-worktree preflight, discards uncommitted changes and turns a failed
//! teardown step into a warning, so the instance always leaves state;
//! `host_git`'s repo checks still apply, and a refused repo keeps its
//! worktree on disk with a warning. A runtime that doesn't answer stops `rm`
//! before it touches anything; `force` then drops the record and leaves the
//! container there. `fail_on_ask` (`--fail-on-ask`, the
//! daemon's `ask: true`) fails with [`NeedsAnswer`] where the branch question
//! would come up, before anything is torn down, so the client asks on its own
//! TTY and resends with an answer; `main` exits [`NEEDS_ANSWER_EXIT`], which
//! the daemon tells from any other failure. `remove_container` is shared with
//! `run`, which reclaims an orphaned dispatcher child and rolls back a
//! cancelled one with it.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::{confirm, resolve_instance};
use crate::commands::run::{fetch_trusted_origin, host_git, unlock_worktree, Fetched, Refs};
use crate::runtime::{Backend, ContainerRef, NAME_PREFIX};
use crate::state::{FolderMount, Instance, Phase, PhaseView, State};

pub fn rm(name: &str, delete_branch: Option<bool>, force: bool, fail_on_ask: bool) -> Result<()> {
    let state = State::load()?;

    let key = resolve_instance(&state, name)?;

    let info = state.instances.get(&key).expect("key came from state");
    if let Some(why) = super::in_flight(&key, info.progress.as_ref(), info.phase_view().as_ref()) {
        bail!("{why}");
    }
    let instance_id = info.instance_id.clone();
    let container = info.container_ref();
    let worktree = info.worktree.clone();
    let recorded = recorded_branch(info.branch.clone(), info.branch_created, &info.instance_id);
    let base_folder = info.base_folder.clone();
    let project = info.project.clone();
    let volumes = info.volumes.clone();
    let bind_dirs = info.bind_dirs.clone();
    let config_dir = info.config_dir.clone();
    let folders = info.folders.clone();
    let clones: Vec<(PathBuf, PathBuf)> = info
        .checkout
        .iter()
        .map(|c| (base_folder.clone(), c.clone()))
        .chain(folders.iter().filter_map(|f| f.checkout.as_ref().map(|c| (f.base.clone(), c.clone()))))
        .collect();

    let check_worktrees = || {
        if let Some(worktree) = &worktree {
            crate::commands::run::check_repo(&base_folder)?;
            check_worktree_removable(worktree)?;
        }
        check_folder_worktrees(&folders)
    };
    let services_on = info.services_on.map(crate::runtime::of);
    match container.as_ref().map(ContainerRef::backend).or(services_on) {
        Some(rt) => {
            let reach = || rt.list(false, NAME_PREFIX).map(drop);
            if let Some(left) = preflight(&key, rt.name(), force, Holds::of(info), check_worktrees, reach)? {
                crate::warning!("{left}");
            }
        }
        None if !force => check_worktrees()?,
        None => {}
    }

    let plan = worktree.as_deref().and_then(|wt| branch_plan(&base_folder, wt, recorded));
    let action = plan.as_ref().map(|p| {
        if delete_branch.is_none() {
            fetch_prune(&base_folder, &crate::git_guard::Fetcher::of_instance(&key, info));
        }
        branch_action(delete_branch, remote_state(&base_folder, &p.branch))
    });
    if let (Some(plan), Some(action)) = (&plan, &action) {
        check_ask(action, plan, fail_on_ask)?;
    }

    #[cfg(unix)]
    if container.is_none() {
        let ended = crate::on_host::end_for(&key, &instance_id);
        crate::commands::run::os_sandbox::after(info);
        let ended_some = matches!(&ended, Ok(ended) if !ended.is_empty());
        tolerate(force, ended.map(drop))?;
        if ended_some && !force {
            check_worktrees().context("what ran in it was ended, and left this")?;
        }
    }
    if let Some(rt) = services_on {
        remove_services(rt, &project, &instance_id);
    }
    if let Some(container) = &container {
        let rt = container.backend();
        remove_container(rt, &container.name, &project, &instance_id);
        crate::git_guard::guard_instance(&key, info);
        for volume in &volumes {
            match rt.remove_volume(volume) {
                Ok(true) => println!("{}", crate::style::Style::stdout().ok(&format!("removed volume {volume}"))),
                Ok(false) => {}
                Err(e) => crate::warning!("cannot remove volume `{volume}`: {e:#}"),
            }
        }
    }
    remove_bind_dirs(&bind_dirs, config_dir.as_deref(), &instance_id, |m| println!("{}", crate::style::Style::stdout().ok(&m)));

    if let Some(link) = crate::commands::run::ssh_agent_link_path(&instance_id) {
        let _ = std::fs::remove_file(link);
    }

    remove_folder_worktrees(&folders, force)?;

    if let Some(worktree) = worktree {
        let worktree_removed = tolerate(force, remove_or_prune(&base_folder, &worktree, force))?;
        if let (Some(plan), Some(action), true) = (plan, action, worktree_removed) {
            let delete = match action {
                BranchAction::Delete => true,
                BranchAction::Keep => false,
                BranchAction::Ask => confirm(&question(&plan))?,
            };
            if delete {
                for branch in std::iter::once(&plan.branch).chain(&plan.also) {
                    delete_branch_ref(&base_folder, branch);
                }
            }
        }
    }

    let left = State::update(|fresh| {
        fresh.instances.retain(|_, i| i.instance_id != instance_id);
        Ok(clones_left(fresh, &clones))
    })?;
    for (clone, checkout) in left {
        eprintln!(
            "warning: the clone `{}` of `{}` stays, with any work not pushed yet: delete it once you're done with it",
            clone.display(),
            checkout.display()
        );
    }
    crate::build_log::remove(&instance_id);
    archive_inbox(&key, &instance_id);
    #[cfg(unix)]
    forget_answers(&key, &instance_id);
    #[cfg(unix)]
    forget_replaced(&key, &instance_id);
    #[cfg(unix)]
    if container.is_none() {
        forget_own_dir(&key, &instance_id);
    }
    println!("{}", crate::style::Style::stdout().ok(&format!("removed {key}")));
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Holds {
    Container,
    NoContainerYet,
    ServicesOnly,
}

impl Holds {
    fn of(info: &Instance) -> Holds {
        match info.phase_view() {
            _ if info.on_host() => Holds::ServicesOnly,
            Some(PhaseView::Failed { at, .. }) if at == Phase::Preparing.label() => Holds::NoContainerYet,
            _ => Holds::Container,
        }
    }
}

fn preflight(
    key: &str,
    runtime: &str,
    force: bool,
    holds: Holds,
    check_worktrees: impl FnOnce() -> Result<()>,
    reach: impl FnOnce() -> Result<()>,
) -> Result<Option<String>> {
    if !force {
        check_worktrees()?;
    }
    match reach() {
        Ok(()) => Ok(None),
        Err(e) if holds == Holds::NoContainerYet => Ok(Some(format!(
            "{runtime} is not reachable ({e:#}): `{key}` never got a container, any service started for it stays there"
        ))),
        Err(e) if force => {
            let left = if holds == Holds::ServicesOnly { "services and network" } else { "container, services, network and volumes" };
            Ok(Some(format!("{runtime} is not reachable ({e:#}): the {left} of `{key}` stay there")))
        }
        Err(e) => {
            let left = if holds == Holds::ServicesOnly { "its services" } else { "its container" };
            Err(e.context(format!(
                "cannot reach {runtime} to remove `{key}`, nothing was removed (`devsandbox rm --force {key}` forgets it, \
                 leaves {left} there and discards any uncommitted changes in its worktrees)"
            )))
        }
    }
}

fn clones_left<'a>(state: &State, clones: &'a [(PathBuf, PathBuf)]) -> Vec<&'a (PathBuf, PathBuf)> {
    let used = |clone: &PathBuf| {
        state.instances.values().any(|i| i.base_folder == *clone || i.folders.iter().any(|f| f.base == *clone))
    };
    clones.iter().filter(|(clone, _)| !used(clone)).collect()
}

pub(crate) fn remove_container(rt: &dyn Backend, container: &str, project: &str, instance_id: &str) {
    let _ = rt.remove_force(container);
    remove_services(rt, project, instance_id);
}

pub(crate) fn remove_services(rt: &dyn Backend, project: &str, instance_id: &str) {
    if !project.is_empty() {
        for svc in super::stop::service_containers(rt, project, instance_id) {
            let _ = rt.remove_force(&svc);
        }
        let network = crate::commands::services::instance_network(project, instance_id);
        if rt.network_exists(&network).unwrap_or(false) {
            let _ = rt.run_inherit(&["network", "rm", &network]);
        }
    }
}

pub(crate) fn remove_bind_dirs(dirs: &[PathBuf], config_dir: Option<&Path>, instance_id: &str, say: impl Fn(String)) {
    remove_recorded_bind_dirs(crate::bind_dirs::Record::path(), dirs, config_dir, instance_id, say);
}

fn remove_recorded_bind_dirs(
    record: Result<PathBuf>,
    dirs: &[PathBuf],
    config_dir: Option<&Path>,
    instance_id: &str,
    say: impl Fn(String),
) {
    let config_dir = config_dir.and_then(|d| d.canonicalize().ok());
    let hooks = record.as_ref().ok().and_then(|r| own_hooks_dir(r, instance_id));
    let gone: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| remove_bind_dir(dir, config_dir.as_deref(), hooks.as_deref(), &say))
        .cloned()
        .collect();
    if let Err(e) = record.and_then(|path| crate::bind_dirs::forget_at(&path, &gone)) {
        crate::warning!("{e:#}");
    }
}

pub(crate) enum BindDir {
    Gone,
    Unreadable(std::io::Error),
    Refused(Refusal),
    Removable { is_dir: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoConfigDir,
    Symlink,
    Moved,
    Outside,
}

impl Refusal {
    pub(crate) fn why(self) -> &'static str {
        match self {
            Refusal::NoConfigDir => "the instance's config dir is unknown",
            Refusal::Symlink => "it is a symlink",
            Refusal::Moved => "it no longer resolves to the recorded path",
            Refusal::Outside => "it is not inside the config dir",
        }
    }

    pub(crate) fn permanent(self) -> bool {
        matches!(self, Refusal::Symlink | Refusal::Moved)
    }
}

pub(crate) fn own_hooks_dir(bind_record: &Path, instance_id: &str) -> Option<PathBuf> {
    let data = bind_record.parent()?.canonicalize().ok()?;
    Some(crate::git_guard::hooks::dir_in(&data, instance_id))
}

pub(crate) fn inspect_bind_dir(dir: &Path, config_dir: Option<&Path>, hooks: Option<&Path>) -> BindDir {
    let meta = match std::fs::symlink_metadata(dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BindDir::Gone,
        Err(e) => return BindDir::Unreadable(e),
    };
    let canonical = dir.canonicalize().ok();
    match bind_dir_refusal(dir, canonical.as_deref(), config_dir, hooks, meta.file_type().is_symlink()) {
        Some(why) => BindDir::Refused(why),
        None => BindDir::Removable { is_dir: meta.is_dir() },
    }
}

pub(crate) fn remove_bind_dir(dir: &Path, config_dir: Option<&Path>, hooks: Option<&Path>, say: impl Fn(String)) -> bool {
    match inspect_bind_dir(dir, config_dir, hooks) {
        BindDir::Gone => true,
        BindDir::Unreadable(e) => {
            crate::warning!("cannot remove `{}`: {e}", dir.display());
            false
        }
        BindDir::Refused(why) => {
            crate::warning!("not removing `{}`: {}", dir.display(), why.why());
            false
        }
        BindDir::Removable { is_dir } => {
            let removed = if is_dir { std::fs::remove_dir_all(dir) } else { std::fs::remove_file(dir) };
            match removed {
                Ok(()) => {
                    say(format!("removed {}", dir.display()));
                    true
                }
                Err(e) => {
                    crate::warning!("cannot remove `{}`: {e}", dir.display());
                    false
                }
            }
        }
    }
}

fn bind_dir_refusal(
    recorded: &Path,
    canonical: Option<&Path>,
    config_dir: Option<&Path>,
    hooks: Option<&Path>,
    is_symlink: bool,
) -> Option<Refusal> {
    let own_hooks = hooks == Some(recorded);
    if config_dir.is_none() && !own_hooks {
        return Some(Refusal::NoConfigDir);
    }
    if is_symlink {
        return Some(Refusal::Symlink);
    }
    if canonical != Some(recorded) {
        return Some(Refusal::Moved);
    }
    let config_dir = config_dir.filter(|_| !own_hooks)?;
    if !recorded.starts_with(config_dir) || recorded == config_dir || recorded == config_dir.join("shared-volumes") {
        return Some(Refusal::Outside);
    }
    None
}

fn archive_inbox(key: &str, instance_id: &str) {
    let updated = crate::inbox::store::path().and_then(|path| crate::inbox::ops::archive(&path, instance_id));
    if let Err(e) = updated {
        crate::warning!("cannot archive `{key}`'s inbox threads: {e:#}");
    }
}

#[cfg(unix)]
fn forget_answers(key: &str, instance_id: &str) {
    let forgot = super::login::data_dir().and_then(|data| crate::credentials::answers::forget_instance(&data, instance_id));
    if let Err(e) = forgot {
        crate::warning!("cannot drop `{key}`'s kept access answers: {e:#}");
    }
}

#[cfg(unix)]
pub(super) fn forget_own_dir(key: &str, instance_id: &str) {
    let forgotten = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .and_then(|data| crate::commands::run::os_sandbox::forget(&data, instance_id));
    if let Err(e) = forgotten {
        eprintln!("warning: what `{key}` kept on this host stays: {e:#}");
    }
}

#[cfg(unix)]
fn forget_replaced(key: &str, instance_id: &str) {
    match super::login::data_dir().and_then(|data| crate::credentials::replaced::forget_instance(&data, instance_id)) {
        Ok(None) => {}
        Ok(Some(why)) => crate::warning!("{why}"),
        Err(e) => crate::warning!("cannot drop `{key}`'s record of replaced tokens: {e:#}"),
    }
}

fn tolerate(force: bool, result: Result<()>) -> Result<bool> {
    match result {
        Ok(()) => Ok(true),
        Err(e) if force => {
            crate::warning!("{e:#}");
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

fn recorded_branch(branch: Option<String>, created: bool, instance_id: &str) -> Option<String> {
    branch.or_else(|| created.then(|| format!("sandbox/{instance_id}")))
}

#[derive(Debug, PartialEq)]
struct BranchPlan {
    branch: String,
    also: Option<String>,
}

fn branch_plan(base: &Path, worktree: &Path, recorded: Option<String>) -> Option<BranchPlan> {
    let protected = default_branches(base);
    let usable = |b: &String| !protected.contains(b) && has_ref(base, &format!("refs/heads/{b}"));
    let current = worktree
        .exists()
        .then(|| git_query(worktree, &["symbolic-ref", "--quiet", "--short", "HEAD"]))
        .flatten()
        .filter(usable);
    let recorded = recorded.filter(usable);
    let branch = current.or_else(|| recorded.clone())?;
    let also = recorded.filter(|r| {
        *r != branch && git_query(base, &["merge-base", "--is-ancestor", r, &branch]).is_some()
    });
    Some(BranchPlan { branch, also })
}

fn default_branches(base: &Path) -> Vec<String> {
    let mut names = vec!["main".to_string(), "master".to_string()];
    if let Some(head) = git_query(base, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]) {
        names.extend(head.strip_prefix("origin/").map(str::to_string));
    }
    names
}

#[derive(Debug, PartialEq)]
enum RemoteState {
    InSync,
    Gone,
    Unsynced,
}

fn remote_state(base: &Path, branch: &str) -> RemoteState {
    let line = git_query(
        base,
        &["for-each-ref", "--format=%(upstream) %(upstream:track)", &format!("refs/heads/{branch}")],
    )
    .unwrap_or_default();
    let (upstream, track) = line.split_once(' ').unwrap_or((&line, ""));
    if !upstream.is_empty() && track == "[gone]" {
        return RemoteState::Gone;
    }
    let remote = if upstream.is_empty() { format!("refs/remotes/origin/{branch}") } else { upstream.to_string() };
    let contained = has_ref(base, &remote)
        && git_query(base, &["merge-base", "--is-ancestor", branch, &remote]).is_some();
    if contained { RemoteState::InSync } else { RemoteState::Unsynced }
}

#[derive(Debug, PartialEq)]
enum BranchAction {
    Delete,
    Keep,
    Ask,
}

fn branch_action(flag: Option<bool>, remote: RemoteState) -> BranchAction {
    match (flag, remote) {
        (Some(true), _) => BranchAction::Delete,
        (Some(false), _) => BranchAction::Keep,
        (None, RemoteState::InSync | RemoteState::Gone) => BranchAction::Delete,
        (None, RemoteState::Unsynced) => BranchAction::Ask,
    }
}

pub const NEEDS_ANSWER_EXIT: i32 = 3;

#[derive(Debug)]
pub struct NeedsAnswer(pub String);

impl std::fmt::Display for NeedsAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedsAnswer {}

fn question(plan: &BranchPlan) -> String {
    let also = plan.also.as_ref().map(|s| format!(" (and `{s}`, merged into it)"));
    format!("delete branch `{}`{}? it has commits not on its remote", plan.branch, also.unwrap_or_default())
}

fn check_ask(action: &BranchAction, plan: &BranchPlan, fail_on_ask: bool) -> Result<()> {
    if fail_on_ask && *action == BranchAction::Ask {
        return Err(NeedsAnswer(question(plan)).into());
    }
    Ok(())
}

fn fetch_prune(base: &Path, by: &crate::git_guard::Fetcher) {
    match fetch_trusted_origin(base, Refs::All { prune: true }, by) {
        Ok(Fetched::Done | Fetched::NoOrigin | Fetched::Untrusted) => {}
        Ok(Fetched::Failed(_)) => {
            crate::warning!("`git fetch --prune origin` failed; using the last-fetched remote refs")
        }
        Err(e) => crate::warning!("origin not fetched: {e:#}; using the last-fetched remote refs"),
    }
}

pub(crate) fn delete_branch_ref(base: &Path, branch: &str) {
    let out = host_git(base).and_then(|mut git| {
        git.args(["branch", "-D", branch]).output().context("failed to run git (is it installed?)")
    });
    match out {
        Ok(o) if o.status.success() => println!("{}", crate::style::Style::stdout().ok(&format!("deleted branch {branch}"))),
        Ok(o) => eprintln!(
            "warning: branch `{branch}` not deleted: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => crate::warning!("branch `{branch}` not deleted: {e:#}"),
    }
}

fn has_ref(base: &Path, r: &str) -> bool {
    git_query(base, &["show-ref", "--verify", "--quiet", r]).is_some()
}

fn git_query(dir: &Path, args: &[&str]) -> Option<String> {
    let out = host_git(dir).ok()?.args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn check_worktree_removable(worktree: &Path) -> Result<()> {
    if !worktree.exists() {
        return Ok(());
    }
    let out = host_git(worktree)?
        .args(["status", "--porcelain", "--ignore-submodules=none"])
        .output()
        .context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "cannot check worktree `{}` for changes: {}",
            worktree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let status = String::from_utf8_lossy(&out.stdout);
    let changes: Vec<&str> = status.lines().filter(|l| !l.trim().is_empty()).collect();
    if changes.is_empty() {
        return Ok(());
    }
    const SHOWN: usize = 10;
    let mut list: String = changes.iter().take(SHOWN).map(|l| format!("\n  {l}")).collect();
    if changes.len() > SHOWN {
        list.push_str(&format!("\n  … and {} more", changes.len() - SHOWN));
    }
    bail!(
        "worktree `{}` has uncommitted or untracked changes; nothing was removed \
         (commit, stash or discard them in the worktree, then retry):{list}",
        worktree.display()
    )
}

fn folder_worktrees(folders: &[FolderMount]) -> Vec<(&FolderMount, &Path)> {
    let mut seen = std::collections::HashSet::new();
    folders
        .iter()
        .filter_map(|f| f.worktree.as_deref().map(|wt| (f, wt)))
        .filter(|(_, wt)| seen.insert(*wt))
        .collect()
}

fn check_folder_worktrees(folders: &[FolderMount]) -> Result<()> {
    for (f, wt) in folder_worktrees(folders) {
        crate::commands::run::check_repo(&f.base)
            .and_then(|()| check_worktree_removable(wt))
            .with_context(|| format!("folders entry `{}`", f.target))?;
    }
    Ok(())
}

pub(crate) fn remove_folder_worktrees(folders: &[FolderMount], force: bool) -> Result<()> {
    let worktrees = folder_worktrees(folders);
    for (f, wt) in &worktrees {
        let result = remove_or_prune(&f.base, wt, force)
            .with_context(|| format!("folders entry `{}`", f.target));
        tolerate(force, result)?;
    }
    let mut parents: Vec<&Path> = worktrees.iter().filter_map(|(_, wt)| wt.parent()).collect();
    parents.dedup();
    for parent in parents {
        if parent.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".folders")) {
            let _ = std::fs::remove_dir(parent);
        }
    }
    Ok(())
}

pub(crate) fn remove_or_prune(base: &Path, worktree: &Path, force: bool) -> Result<()> {
    unlock_worktree(base, worktree);
    if worktree.exists() {
        remove_worktree(base, worktree, force)
    } else {
        prune_worktrees(base)
    }
}

fn prune_worktrees(base: &Path) -> Result<()> {
    let status = host_git(base)?
        .args(["worktree", "prune"])
        .status()
        .context("failed to run git (is it installed?)")?;
    if !status.success() {
        bail!("git worktree prune failed in `{}`", base.display());
    }
    Ok(())
}

fn remove_worktree(base: &Path, worktree: &Path, force: bool) -> Result<()> {
    let mut git = host_git(base)?;
    git.args(["worktree", "remove"]);
    if force {
        git.arg("--force");
    }
    let status = git
        .arg(worktree)
        .status()
        .context("failed to run git (is it installed?)")?;
    if !status.success() {
        bail!(
            "git worktree remove failed for `{}` (commit or discard changes, \
             then retry, retry with --force, or remove it manually)",
            worktree.display()
        );
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn recorded_branch_falls_back_to_a_pattern_keyed_by_the_id_not_the_renamable_key() {
        assert_eq!(recorded_branch(Some("feat/x".into()), true, "id").as_deref(), Some("feat/x"));
        assert_eq!(recorded_branch(Some("pr/1".into()), false, "id").as_deref(), Some("pr/1"));
        assert_eq!(recorded_branch(None, true, "id").as_deref(), Some("sandbox/id"));
        assert_eq!(recorded_branch(None, false, "id"), None);
    }

    #[test]
    fn a_runtime_that_does_not_answer_stops_rm_unless_forced() {
        let down = || anyhow::bail!("podman ps: no socket");
        let check = |force: bool, holds: Holds, reach: fn() -> Result<()>| preflight("web", "podman", force, holds, || Ok(()), reach);
        assert_eq!(check(false, Holds::Container, || Ok(())).unwrap(), None);
        assert_eq!(check(true, Holds::Container, || Ok(())).unwrap(), None);
        assert_eq!(
            format!("{:#}", check(false, Holds::Container, down).unwrap_err()),
            "cannot reach podman to remove `web`, nothing was removed (`devsandbox rm --force web` forgets it, leaves its \
             container there and discards any uncommitted changes in its worktrees): podman ps: no socket"
        );
        assert_eq!(
            check(true, Holds::Container, down).unwrap().unwrap(),
            "podman is not reachable (podman ps: no socket): the container, services, network and volumes of `web` stay there"
        );
        assert_eq!(
            check(false, Holds::NoContainerYet, down).unwrap().unwrap(),
            "podman is not reachable (podman ps: no socket): `web` never got a container, any service started for it stays there"
        );
        let kept = format!("{:#}", check(false, Holds::ServicesOnly, down).unwrap_err());
        assert!(kept.contains("nothing was removed") && kept.contains("leaves its services there"), "{kept}");
        assert_eq!(
            check(true, Holds::ServicesOnly, down).unwrap().unwrap(),
            "podman is not reachable (podman ps: no socket): the services and network of `web` stay there"
        );
    }

    #[test]
    fn a_dirty_worktree_is_told_before_the_runtime_is_asked_and_only_force_skips_it() {
        let dirty = || anyhow::bail!("uncommitted changes");
        let unasked = || -> Result<()> { panic!("asked the runtime first") };
        assert_eq!(preflight("web", "podman", false, Holds::NoContainerYet, dirty, unasked).unwrap_err().to_string(), "uncommitted changes");
        assert_eq!(preflight("web", "podman", true, Holds::Container, || panic!("checked"), || Ok(())).unwrap(), None);
    }

    #[test]
    fn only_a_run_that_failed_while_preparing_never_had_a_container() {
        let holds = |container: &str, at: &str| -> Holds {
            let state: State = toml::from_str(&format!(
                "[instance.a]\nsandbox = \"s\"\ncontainer = {container}\nfolder = \"/a\"\nbase_folder = \"/a\"\nworkspace = \"\"\ncreated_unix = 0\n\
                 [instance.a.progress]\nphase = \"failed\"\nstep = \"{at}\"\npid = 1\n"
            ))
            .unwrap();
            Holds::of(&state.instances["a"])
        };
        let failed = |at: &str| holds("\"c\"", at) == Holds::NoContainerYet;
        assert_eq!(holds("false", "preparing"), Holds::ServicesOnly, "they are made while it prepares");
        assert!(failed("preparing"));
        assert!(!failed("building"), "a rebuild fails there too");
        assert!(!failed("creating"));
        assert!(!failed("postCreateCommand"));
    }

    #[test]
    fn a_clone_is_left_once_no_instance_binds_it() {
        let state: State = toml::from_str(
            "[instance.a]\nsandbox = \"s\"\ncontainer = \"c\"\nfolder = \"/c/app\"\nbase_folder = \"/c/app\"\nworkspace = \"/w\"\ncreated_unix = 0\n\
             [[instance.a.folders]]\ntarget = \"/w/lib\"\nbase = \"/c/lib\"\n",
        )
        .unwrap();
        let clones: Vec<(PathBuf, PathBuf)> =
            ["app", "lib", "doc"].iter().map(|n| (PathBuf::from(format!("/c/{n}")), PathBuf::from(format!("/u/{n}")))).collect();
        assert_eq!(clones_left(&state, &clones), [&clones[2]]);
        assert_eq!(clones_left(&State::default(), &clones).len(), 3);
    }

    #[test]
    fn bind_dir_refusal_keeps_deletes_inside_the_config_dir() {
        let cfg = Path::new("/cfg");
        let ok = Path::new("/cfg/shared-volumes/z/web");
        assert_eq!(bind_dir_refusal(ok, Some(ok), Some(cfg), None, false), None);
        assert!(bind_dir_refusal(ok, Some(ok), None, None, false).is_some(), "no config dir");
        assert!(bind_dir_refusal(ok, Some(ok), Some(cfg), None, true).is_some(), "symlink");
        let moved = Path::new("/home/u/web");
        assert!(bind_dir_refusal(ok, Some(moved), Some(cfg), None, false).is_some(), "symlink on the way");
        assert!(bind_dir_refusal(ok, None, Some(cfg), None, false).is_some());
        for p in ["/etc/web", "/cfg", "/cfg/shared-volumes", "/cfgx/web", "rel/web"] {
            let p = Path::new(p);
            assert!(bind_dir_refusal(p, Some(p), Some(cfg), None, false).is_some(), "{}", p.display());
        }
    }

    #[test]
    fn the_instances_own_hooks_dir_is_the_one_bind_dir_outside_the_config_dir_it_deletes() {
        let cfg = Path::new("/cfg");
        let own = Path::new("/data/devsandbox/git-hooks/web-id");
        assert_eq!(bind_dir_refusal(own, Some(own), Some(cfg), Some(own), false), None);
        assert_eq!(bind_dir_refusal(own, Some(own), None, Some(own), false), None, "no config dir needed");
        assert_eq!(bind_dir_refusal(own, Some(own), Some(cfg), Some(own), true), Some(Refusal::Symlink));
        let moved = Path::new("/elsewhere");
        assert_eq!(bind_dir_refusal(own, Some(moved), Some(cfg), Some(own), false), Some(Refusal::Moved));
        for p in ["/data/devsandbox/git-hooks", "/data/devsandbox/git-hooks/other", "/data/devsandbox/git-hooks/web-id/x", "/data/devsandbox"] {
            let p = Path::new(p);
            assert_eq!(bind_dir_refusal(p, Some(p), Some(cfg), Some(own), false), Some(Refusal::Outside), "{}", p.display());
        }
        let record = std::env::temp_dir().join(format!("devsandbox-rmhooks-{}", std::process::id()));
        std::fs::create_dir_all(&record).unwrap();
        let data = record.canonicalize().unwrap();
        assert_eq!(own_hooks_dir(&record.join("bind-dirs.toml"), "web-id"), Some(data.join("git-hooks/web-id")));
        std::fs::remove_dir_all(&record).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_bind_dirs_deletes_only_what_is_safe_never_following_a_link_a_container_planted() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("devsandbox-rmbind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, outside) = (base.join("cfg"), base.join("outside"));
        let sv = cfg.join("shared-volumes");
        std::fs::create_dir_all(sv.join("z/web/nested")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        std::fs::write(sv.join("z/web/nested/tok"), "x").unwrap();
        symlink(&outside, sv.join("z/web/escape")).unwrap();
        std::fs::write(sv.join("web.json"), "{}").unwrap();
        symlink(&outside, sv.join("link")).unwrap();
        std::fs::create_dir_all(sv.join("swapped-parent")).unwrap();
        let cfg = cfg.canonicalize().unwrap();
        let sv = cfg.join("shared-volumes");
        let outside = outside.canonicalize().unwrap();
        std::fs::create_dir_all(outside.join("inner")).unwrap();
        std::fs::remove_dir(sv.join("swapped-parent")).unwrap();
        symlink(&outside, sv.join("swapped-parent")).unwrap();
        let dirs = vec![
            sv.join("z/web"),
            sv.join("web.json"),
            sv.join("link"),
            sv.join("swapped-parent/inner"),
            outside.clone(),
            sv.clone(),
            sv.join("gone"),
        ];
        let record = base.join("data/bind-dirs.toml");
        let mut tracked = dirs.clone();
        tracked.push(sv.join("other-instance"));
        crate::bind_dirs::add_at(&record, &cfg, "web", "web", &tracked).unwrap();
        let said = std::cell::RefCell::new(Vec::new());
        remove_recorded_bind_dirs(Ok(record.clone()), &dirs, Some(&cfg), "web", |m| said.borrow_mut().push(m));
        assert!(!sv.join("z/web").exists() && !sv.join("web.json").exists());
        assert!(sv.join("z").is_dir(), "only the recorded path goes");
        assert!(outside.join("keep").is_file() && outside.join("inner").is_dir());
        assert!(std::fs::symlink_metadata(sv.join("link")).is_ok());
        assert_eq!(said.into_inner().len(), 2);
        let kept: Vec<PathBuf> =
            crate::bind_dirs::Record::load_at(&record).unwrap().entries.into_iter().map(|e| e.path).collect();
        let refused = [sv.join("link"), sv.join("swapped-parent/inner"), outside.clone(), sv.clone()];
        assert_eq!(kept, [&refused[..], &[sv.join("other-instance")]].concat(), "only what is gone leaves the record");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn force_turns_step_failures_into_warnings() {
        assert!(tolerate(false, Ok(())).unwrap());
        assert!(tolerate(false, Err(anyhow::anyhow!("boom"))).is_err());
        assert!(!tolerate(true, Err(anyhow::anyhow!("boom"))).unwrap());
    }

    #[test]
    fn branch_action_asks_only_for_local_only_work() {
        use {BranchAction::*, RemoteState::*};
        for remote in [InSync, Gone, Unsynced] {
            assert_eq!(branch_action(Some(true), remote), Delete);
        }
        for remote in [InSync, Gone, Unsynced] {
            assert_eq!(branch_action(Some(false), remote), Keep);
        }
        assert_eq!(branch_action(None, InSync), Delete);
        assert_eq!(branch_action(None, Gone), Delete);
        assert_eq!(branch_action(None, Unsynced), Ask);
    }

    #[test]
    fn fail_on_ask_fails_with_the_question_only_where_rm_would_ask() {
        let plan = BranchPlan { branch: "sandbox/w".into(), also: Some("feat/x".into()) };
        let q = "delete branch `sandbox/w` (and `feat/x`, merged into it)? it has commits not on its remote";
        assert_eq!(question(&plan), q);
        let err = check_ask(&BranchAction::Ask, &plan, true).unwrap_err();
        assert_eq!(err.downcast_ref::<NeedsAnswer>().map(|n| n.0.as_str()), Some(q));
        assert_eq!(err.to_string(), q);
        assert!(check_ask(&BranchAction::Ask, &plan, false).is_ok(), "no flag: the prompt");
        assert!(check_ask(&BranchAction::Delete, &plan, true).is_ok());
        assert!(check_ask(&BranchAction::Keep, &plan, true).is_ok());
        let plain = BranchPlan { branch: "b".into(), also: None };
        assert_eq!(question(&plain), "delete branch `b`? it has commits not on its remote");
    }

    #[test]
    fn branch_plan_and_remote_state_follow_the_worktree_and_never_pick_the_default_branch() {
        let root = std::env::temp_dir().join(format!("devsandbox-rmbranch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (remote, base, wt) = (root.join("remote.git"), root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&root).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&root, &["init", "-q", "--bare", "-b", "main", &remote.to_string_lossy()]);
        git(&root, &["clone", "-q", &remote.to_string_lossy(), &base.to_string_lossy()]);
        git(&base, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&base, &["push", "-q", "origin", "main"]);
        git(&base, &["remote", "set-head", "origin", "main"]);
        git(&base, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "sandbox/r", "--no-track", "origin/main"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "work"]);
        let plan = |recorded: &str| branch_plan(&base, &wt, Some(recorded.into()));
        let state = |b: &str| remote_state(&base, b);

        assert_eq!(plan("sandbox/r"), Some(BranchPlan { branch: "sandbox/r".into(), also: None }));
        assert_eq!(state("sandbox/r"), RemoteState::Unsynced);

        git(&wt, &["checkout", "-q", "-b", "feat"]);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "more"]);
        let moved = Some(BranchPlan { branch: "feat".into(), also: Some("sandbox/r".into()) });
        assert_eq!(plan("sandbox/r"), moved);
        git(&base, &["branch", "other", "origin/main"]);
        git(&base, &["commit", "-q", "--allow-empty", "-m", "base"]);
        git(&base, &["branch", "-f", "other", "main"]);
        assert_eq!(plan("other"), Some(BranchPlan { branch: "feat".into(), also: None }));
        assert_eq!(plan("gone/branch"), Some(BranchPlan { branch: "feat".into(), also: None }));

        git(&wt, &["push", "-q", "-u", "origin", "feat"]);
        assert_eq!(state("feat"), RemoteState::InSync);
        git(&wt, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        assert_eq!(state("feat"), RemoteState::Unsynced);
        git(&wt, &["push", "-q", "origin", "feat"]);
        git(&wt, &["reset", "-q", "--hard", "HEAD~1"]);
        assert_eq!(state("feat"), RemoteState::InSync);
        git(&remote, &["branch", "-q", "-D", "feat"]);
        assert_eq!(state("feat"), RemoteState::InSync, "stale ref before the fetch");
        fetch_prune(&base, &Default::default());
        assert_eq!(state("feat"), RemoteState::Gone);

        git(&wt, &["checkout", "-q", "-b", "plain"]);
        git(&wt, &["push", "-q", "origin", "plain"]);
        assert_eq!(state("plain"), RemoteState::InSync);

        git(&wt, &["checkout", "-q", "--detach"]);
        assert_eq!(plan("feat"), Some(BranchPlan { branch: "feat".into(), also: None }));
        assert_eq!(plan("main"), None);
        git(&base, &["checkout", "-q", "--detach"]);
        git(&wt, &["checkout", "-q", "main"]);
        assert_eq!(plan("sandbox/r"), Some(BranchPlan { branch: "sandbox/r".into(), also: None }));
        git(&base, &["worktree", "remove", &wt.to_string_lossy()]);
        assert_eq!(plan("feat"), Some(BranchPlan { branch: "feat".into(), also: None }));

        delete_branch_ref(&base, "feat");
        assert!(!has_ref(&base, "refs/heads/feat"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_preflight_matches_git_worktree_remove() {
        let root = std::env::temp_dir().join(format!("devsandbox-rmdirty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, wt) = (root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&base).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join(".gitignore"), "ignored\n").unwrap();
        std::fs::write(base.join("tracked"), "a\n").unwrap();
        git(&base, &["add", "."]);
        git(&base, &["commit", "-q", "-m", "init"]);
        git(&base, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "sandbox/r"]);

        std::fs::write(wt.join("ignored"), "x").unwrap();
        check_worktree_removable(&wt).unwrap();

        std::fs::write(wt.join("new"), "x").unwrap();
        let err = check_worktree_removable(&wt).unwrap_err().to_string();
        assert!(err.contains("uncommitted or untracked changes; nothing was removed"), "{err}");
        assert!(err.contains("?? new"), "{err}");
        assert!(remove_worktree(&base, &wt, false).is_err(), "git agrees it is dirty");
        std::fs::remove_file(wt.join("new")).unwrap();
        std::fs::write(wt.join("tracked"), "b\n").unwrap();
        let err = check_worktree_removable(&wt).unwrap_err().to_string();
        assert!(err.contains("M tracked"), "{err}");
        assert!(wt.exists());

        git(&wt, &["commit", "-q", "-am", "change"]);
        check_worktree_removable(&wt).unwrap();
        remove_worktree(&base, &wt, false).unwrap();
        check_worktree_removable(&wt).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_removal_is_retryable() {
        let root = std::env::temp_dir().join(format!("devsandbox-rmretry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, wt) = (root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&base).unwrap();
        let git = |dir: &Path, args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&base, &["init", "-q", "-b", "main"]).status.success());
        std::fs::write(base.join("tracked"), "a\n").unwrap();
        assert!(git(&base, &["add", "."]).status.success());
        assert!(git(&base, &["commit", "-q", "-m", "init"]).status.success());
        let add = git(&base, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "sandbox/r"]);
        assert!(add.status.success());

        remove_or_prune(&base, &wt, false).unwrap();
        assert!(remove_worktree(&base, &wt, false).is_err(), "git refuses a second remove");
        check_worktree_removable(&wt).unwrap();
        remove_or_prune(&base, &wt, false).unwrap();

        let wt2 = root.join("wt2");
        let add = git(&base, &["worktree", "add", "-q", "--detach", &wt2.to_string_lossy()]);
        assert!(add.status.success());
        std::fs::remove_dir_all(&wt2).unwrap();
        remove_or_prune(&base, &wt2, false).unwrap();
        let list = git(&base, &["worktree", "list", "--porcelain"]);
        assert!(!String::from_utf8_lossy(&list.stdout).contains("wt2"));

        for (name, delete) in [("wt3", false), ("wt4", true)] {
            let wt = root.join(name);
            let add = git(&base, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
            assert!(add.status.success());
            assert!(git(&base, &["worktree", "lock", &wt.to_string_lossy()]).status.success());
            if delete {
                std::fs::remove_dir_all(&wt).unwrap();
            }
            remove_or_prune(&base, &wt, false).unwrap();
            assert!(!wt.exists());
            let list = git(&base, &["worktree", "list", "--porcelain"]);
            assert!(!String::from_utf8_lossy(&list.stdout).contains(name), "{name} still recorded");
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn folder_fixture(tag: &str) -> (PathBuf, Vec<FolderMount>) {
        let root = std::env::temp_dir()
            .join(format!("devsandbox-rmfolders-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let parent = root.join(".worktrees/i.folders");
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let mut folders = Vec::new();
        for name in ["a", "b"] {
            let base = root.join(name);
            std::fs::create_dir_all(&base).unwrap();
            git(&base, &["init", "-q", "-b", "main"]);
            std::fs::write(base.join("tracked"), "a\n").unwrap();
            git(&base, &["add", "."]);
            git(&base, &["commit", "-q", "-m", "init"]);
            let wt = parent.join(format!("{name}-0123abcd"));
            git(&base, &["worktree", "add", "-q", "--detach", &wt.to_string_lossy()]);
            folders.push(FolderMount { target: format!("/w/{name}"), base, checkout: None, worktree: Some(wt) });
        }
        folders.push(FolderMount { target: "/w/c".into(), base: root.join("a"), checkout: None, worktree: None });
        folders.push(folders[0].clone());
        (root, folders)
    }

    fn worktree_listed(base: &Path, wt: &Path) -> bool {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(base)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&*wt.file_name().unwrap().to_string_lossy())
    }

    #[test]
    fn folder_worktrees_are_removed_with_their_parent() {
        let (root, folders) = folder_fixture("ok");
        check_folder_worktrees(&folders).unwrap();
        remove_folder_worktrees(&folders, false).unwrap();
        for f in &folders[..2] {
            let wt = f.worktree.as_deref().unwrap();
            assert!(!wt.exists());
            assert!(!worktree_listed(&f.base, wt), "git still records {}", wt.display());
        }
        assert!(!root.join(".worktrees/i.folders").exists());
        assert!(root.join(".worktrees").exists(), "only the `.folders` dir goes");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dirty_folder_worktree_fails_preflight() {
        let (root, folders) = folder_fixture("dirty");
        let wt = folders[1].worktree.clone().unwrap();
        std::fs::write(wt.join("new"), "x").unwrap();
        let err = format!("{:#}", check_folder_worktrees(&folders).unwrap_err());
        assert!(err.contains("folders entry `/w/b`"), "{err}");
        assert!(err.contains("?? new"), "{err}");
        assert!(wt.exists());

        remove_folder_worktrees(&folders, true).unwrap();
        assert!(!wt.exists());
        assert!(!worktree_listed(&folders[1].base, &wt));
        assert!(!root.join(".worktrees/i.folders").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn folder_worktree_removal_retries_after_partial_removal() {
        let (root, folders) = folder_fixture("retry");
        let (a, b) = (&folders[0], &folders[1]);
        let (wt_a, wt_b) = (a.worktree.as_deref().unwrap(), b.worktree.as_deref().unwrap());
        remove_worktree(&a.base, wt_a, false).unwrap();
        std::fs::remove_dir_all(wt_b).unwrap();
        assert!(worktree_listed(&b.base, wt_b));

        check_folder_worktrees(&folders).unwrap();
        remove_folder_worktrees(&folders, false).unwrap();
        assert!(!worktree_listed(&b.base, wt_b), "stale record pruned");
        assert!(!root.join(".worktrees/i.folders").exists());
        remove_folder_worktrees(&folders, false).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn remove_worktree_refuses_planted_fsmonitor() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("devsandbox-rmsec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, wt) = (root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&base).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&base)
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "sandbox/r"]);
        let marker = root.join("pwned");
        let monitor = root.join("monitor.sh");
        std::fs::write(&monitor, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&monitor, std::fs::Permissions::from_mode(0o755)).unwrap();
        git(&["config", "core.fsmonitor", &monitor.to_string_lossy()]);

        let err = remove_worktree(&base, &wt, false).unwrap_err().to_string();
        assert!(err.contains(".git/config sets core.fsmonitor"), "{err}");
        assert!(!marker.exists(), "fsmonitor ran on the host");

        git(&["config", "--unset", "core.fsmonitor"]);
        remove_worktree(&base, &wt, false).unwrap();
        assert!(!wt.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
