//! Whether a `folders` entry gets its own detached worktree or the live host
//! dir (docs/architecture/instances/worktrees.md). Each host folder has one
//! owner of its direct checkout; everyone else gets a worktree so no two
//! instances write to one working tree.
//!
//! A prior record with the same target and base is reused as is, so a
//! rebuild keeps the working tree and the decision isn't re-made against a
//! state that now holds this instance's own holds. A reused worktree gone from
//! disk is recreated: the record is ours, and mounting a missing dir fails (or
//! creates an empty one) less clearly than git does. A worktree path that
//! already exists is a leftover of a failed run (`materialize` doesn't clean
//! up) and is reused only while it is still a live worktree of its base. A
//! prior direct record that isn't current is dropped: keeping it would keep
//! the checkout reserved.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config::{short_hash, Config, FolderWorktree};
use crate::state::{FolderMount, State};

use super::mounts::ResolvedFolder;
use super::worktree::{create_detached_worktree, unlock_worktree};

#[allow(clippy::too_many_arguments, reason = "mounting reads the config, the dirs, the state, the instance and its prior and resolved folders")]
pub(super) fn mount_folders(
    config: &Config,
    dir: &Path,
    config_dir: &Path,
    state: &State,
    instance: &str,
    instance_id: &str,
    dispatched: bool,
    prior: &[FolderMount],
    resolved: &[ResolvedFolder],
) -> Result<Vec<FolderMount>> {
    let mut out = Vec::with_capacity(resolved.len());
    for entry in resolved {
        let host = &entry.host;
        let context = || format!("`folders` entry `{}` ({})", entry.target, host.display());
        if let Some(fm) = reusable(prior, &entry.target, host, entry.mode) {
            if let Some(wt) = fm.worktree.as_deref().filter(|wt| !wt.exists()) {
                super::notes::noted!("warning: worktree `{}` is missing; recreating it", wt.display());
                super::check_repo(host).with_context(context)?;
                unlock_worktree(host, wt);
                create_detached_worktree(host, wt).with_context(context)?;
            }
            out.push(fm.clone());
            continue;
        }
        let repo = is_repo_root(host);
        let contested = entry.mode == FolderWorktree::Auto && repo && !dispatched;
        let owned = contested && folder_owned(config, dir, state, host);
        let direct = contested && !owned && folder_directly_mounted(state, host, Some(instance));
        let worktree = if needs_worktree(entry.mode, repo, dispatched, owned, direct)
            .with_context(context)?
        {
            let wt = folder_worktree_path(config_dir, instance_id, host);
            super::check_repo(host).with_context(context)?;
            if wt.exists() {
                if !is_worktree_of(&wt, host) {
                    bail!(
                        "{}: `{}` already exists and is not a worktree of it; remove it and retry",
                        context(),
                        wt.display()
                    );
                }
            } else {
                create_detached_worktree(host, &wt).with_context(context)?;
            }
            Some(wt)
        } else {
            None
        };
        out.push(FolderMount { target: entry.target.clone(), base: host.clone(), checkout: entry.checkout.clone(), worktree });
    }
    Ok(out)
}

fn reusable<'a>(
    prior: &'a [FolderMount],
    target: &str,
    base: &Path,
    mode: FolderWorktree,
) -> Option<&'a FolderMount> {
    prior.iter().find(|f| {
        f.target == target
            && f.base == base
            && match mode {
                FolderWorktree::Auto => true,
                FolderWorktree::Always => f.worktree.is_some(),
                FolderWorktree::Never => f.worktree.is_none(),
            }
    })
}

fn folder_worktree_path(config_dir: &Path, instance_id: &str, base: &Path) -> PathBuf {
    let basename = base.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let hash = short_hash(&base.to_string_lossy());
    config_dir
        .join(".worktrees")
        .join(format!("{instance_id}.folders"))
        .join(format!("{basename}-{}", &hash[..8]))
}

fn is_worktree_of(wt: &Path, base: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(wt.join(".git")) else {
        return false;
    };
    let Some(gitdir) = text.trim().strip_prefix("gitdir:").map(|g| PathBuf::from(g.trim())) else {
        return false;
    };
    gitdir.starts_with(base.join(".git").join("worktrees")) && gitdir.is_dir()
}

pub(super) fn merge_folder_mounts(prior: &[FolderMount], current: Vec<FolderMount>) -> Vec<FolderMount> {
    let kept: Vec<FolderMount> = prior
        .iter()
        .filter(|p| p.worktree.is_some() && !current.iter().any(|c| c.worktree == p.worktree))
        .cloned()
        .collect();
    let mut out = current;
    out.extend(kept);
    out
}

pub(super) fn needs_worktree(
    mode: FolderWorktree,
    is_repo_root: bool,
    dispatched: bool,
    owned: bool,
    direct_in_use: bool,
) -> Result<bool> {
    Ok(match mode {
        FolderWorktree::Never => false,
        FolderWorktree::Always if !is_repo_root => {
            bail!("`worktree = \"always\"` needs a git repo root (no `.git` directory)")
        }
        FolderWorktree::Always => true,
        FolderWorktree::Auto => is_repo_root && (dispatched || owned || direct_in_use),
    })
}

pub(super) fn is_repo_root(path: &Path) -> bool {
    path.join(".git").is_dir()
}

pub(super) fn folder_owned(config: &Config, dir: &Path, state: &State, path: &Path) -> bool {
    let by_config = config.sandboxes.keys().any(|name| {
        let Ok(sandbox) = config.resolve_sandbox(name) else {
            return false;
        };
        sandbox.properties.checkout.unwrap_or_default() == crate::config::Checkout::Bind
            && sandbox
            .folder()
            .and_then(|f| dir.join(f).canonicalize().ok())
            .is_some_and(|f| f == path)
    });
    by_config
        || state.instances.values().any(|i| {
            i.base_folder.canonicalize().unwrap_or_else(|_| i.base_folder.clone()) == path
        })
}

pub(super) fn folder_directly_mounted(state: &State, path: &Path, except_instance: Option<&str>) -> bool {
    direct_binder(state, path, except_instance).is_some()
}

pub(crate) fn direct_binder<'a>(state: &'a State, path: &Path, except_instance: Option<&str>) -> Option<&'a str> {
    state
        .instances
        .iter()
        .filter(|(key, _)| Some(key.as_str()) != except_instance)
        .find(|(_, i)| i.folder == path || i.folders.iter().any(|f| f.base == path && f.worktree.is_none()))
        .map(|(key, _)| key.as_str())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::tests::instance;
    use super::*;

    use FolderWorktree::{Always, Auto, Never};

    #[test]
    fn never_is_always_direct() {
        for flags in 0..16u8 {
            let b = |i: u8| flags & (1 << i) != 0;
            assert!(!needs_worktree(Never, b(0), b(1), b(2), b(3)).unwrap());
        }
    }

    #[test]
    fn always_needs_a_repo_root() {
        assert!(needs_worktree(Always, true, false, false, false).unwrap());
        let err = needs_worktree(Always, false, true, true, true).unwrap_err().to_string();
        assert!(err.contains("git repo root"), "{err}");
    }

    #[test]
    fn auto_follows_the_table() {
        assert!(!needs_worktree(Auto, false, true, true, true).unwrap(), "a non-repo is direct whatever else holds");
        assert!(!needs_worktree(Auto, true, false, false, false).unwrap(), "nobody else on it: this instance holds it");
        assert!(needs_worktree(Auto, true, true, false, false).unwrap());
        assert!(needs_worktree(Auto, true, false, true, false).unwrap());
        assert!(needs_worktree(Auto, true, false, false, true).unwrap());
    }

    fn temp_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("devsandbox-folders-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root.canonicalize().unwrap()
    }

    #[test]
    fn repo_root_needs_a_git_dir_not_a_git_file() {
        let root = temp_root("root");
        assert!(!is_repo_root(&root));
        std::fs::write(root.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert!(!is_repo_root(&root));
        std::fs::remove_file(root.join(".git")).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        assert!(is_repo_root(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn owned_by_a_config_sandbox() {
        let root = temp_root("owned");
        let cfg = root.join("cfg");
        for d in ["cfg", "lib", "docs", "app"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let config = Config::parse(
            r#"
[sandbox.lib]
folder = "../lib"
image = "x"

[sandbox.app]
folder = "../app"
image = "x"
checkout = "clone"

[sandbox.gone]
folder = "../missing"
image = "x"

[sandbox.broken]
folder = "../docs"
image = "x"
extends = "nope"
"#,
        )
        .unwrap();
        let state = State::default();
        assert!(folder_owned(&config, &cfg, &state, &root.join("lib")));
        assert!(!folder_owned(&config, &cfg, &state, &root.join("docs")), "a sandbox that fails to resolve owns nothing");
        assert!(!folder_owned(&config, &cfg, &state, &root.join("app")), "a sandbox on a clone owns no checkout");
        assert!(!folder_owned(&config, &cfg, &state, &root.join("missing")), "a missing folder is owned by nobody");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn owned_by_a_state_instance_of_another_root() {
        let root = temp_root("owned-state");
        std::fs::create_dir_all(root.join("lib")).unwrap();
        let config = Config::default();
        let mut state = State::default();
        let path = root.join("lib");
        assert!(!folder_owned(&config, &root, &state, &path));

        let mut i = instance("lib");
        i.base_folder = root.join("lib/../lib");
        state.instances.insert("lib".into(), i);
        assert!(folder_owned(&config, &root, &state, &path));

        let mut i = instance("lib");
        i.base_folder = "/gone/lib".into();
        state.instances.insert("lib".into(), i);
        assert!(folder_owned(&config, &root, &state, Path::new("/gone/lib")));
        assert!(!folder_owned(&config, &root, &state, &path));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn fm(target: &str, base: &str, worktree: Option<&str>) -> FolderMount {
        FolderMount { target: target.into(), base: base.into(), checkout: None, worktree: worktree.map(Into::into) }
    }

    #[test]
    fn merge_keeps_orphaned_worktrees_for_rm_and_drops_orphaned_direct_records() {
        let prior = vec![
            fm("/w/reused", "/r", Some("/wt/r")),
            fm("/w/gone-wt", "/g", Some("/wt/g")),
            fm("/w/gone-direct", "/d", None),
            fm("/w/rebased", "/old", Some("/wt/old")),
        ];
        let current = vec![
            fm("/w/reused", "/r", Some("/wt/r")),
            fm("/w/rebased", "/new", None),
            fm("/w/new", "/n", Some("/wt/n")),
        ];
        assert_eq!(
            merge_folder_mounts(&prior, current),
            vec![
                fm("/w/reused", "/r", Some("/wt/r")),
                fm("/w/rebased", "/new", None),
                fm("/w/new", "/n", Some("/wt/n")),
                fm("/w/gone-wt", "/g", Some("/wt/g")),
                fm("/w/rebased", "/old", Some("/wt/old")),
            ]
        );
    }

    #[test]
    fn a_mode_switch_takes_effect_on_rebuild_and_auto_keeps_the_last_mount() {
        let prior = vec![fm("/w/a", "/a", None), fm("/w/a", "/a", Some("/wt/a"))];
        let base = Path::new("/a");
        let pick = |mode| reusable(&prior, "/w/a", base, mode).cloned();
        assert_eq!(pick(FolderWorktree::Auto), Some(fm("/w/a", "/a", None)));
        assert_eq!(pick(FolderWorktree::Never), Some(fm("/w/a", "/a", None)));
        assert_eq!(pick(FolderWorktree::Always), Some(fm("/w/a", "/a", Some("/wt/a"))));
        let direct_only = vec![fm("/w/a", "/a", None)];
        assert_eq!(reusable(&direct_only, "/w/a", base, FolderWorktree::Always), None);
    }

    #[test]
    fn mount_folders_reuses_prior_and_mounts_non_repos_directly() {
        let root = temp_root("mount");
        for d in ["plain", "repo/.git", "wt"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let (plain, repo) = (root.join("plain"), root.join("repo"));
        let wt = root.join("wt");
        let resolved = |target: &str, host: &Path, mode| ResolvedFolder {
            target: target.into(),
            host: host.to_path_buf(),
            mode,
            checkout: None,
        };
        let mut state = State::default();
        let mut owner = instance("owner");
        owner.base_folder = repo.clone();
        state.instances.insert("owner".into(), owner);
        let prior = vec![FolderMount {
            target: "/w/repo".into(),
            base: repo.clone(),
            checkout: None,
            worktree: Some(wt.clone()),
        }];
        let out = mount_folders(
            &Config::default(),
            &root,
            &root,
            &state,
            "me",
            "me",
            true,
            &prior,
            &[resolved("/w/repo", &repo, Auto), resolved("/w/plain", &plain, Auto)],
        )
        .unwrap();
        assert_eq!(
            out,
            vec![
                prior[0].clone(),
                FolderMount { target: "/w/plain".into(), base: plain.clone(), checkout: None, worktree: None },
            ]
        );
        let err = mount_folders(
            &Config::default(),
            &root,
            &root,
            &state,
            "me",
            "me",
            false,
            &[],
            &[resolved("/w/plain", &plain, Always)],
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("`folders` entry `/w/plain`") && msg.contains("git repo root"), "{msg}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_folders_clone_takes_a_detached_worktree_of_the_clone_as_a_checkout_would() {
        use super::super::git::tests::git_in;
        let root = temp_root("mount-clone");
        let clone = root.join("clone");
        std::fs::create_dir_all(&clone).unwrap();
        git_in(&clone, &["init", "-q", "-b", "main"]);
        git_in(&clone, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let checkout = root.join("lib");
        let entry = |mode| ResolvedFolder { target: "/w/lib".into(), host: clone.clone(), mode, checkout: Some(checkout.clone()) };
        let mount = |state: &State, id: &str, dispatched: bool, mode| {
            mount_folders(&Config::default(), &root, &root, state, id, id, dispatched, &[], &[entry(mode)]).unwrap().remove(0)
        };
        let first = mount(&State::default(), "me", false, Auto);
        assert_eq!((first.checkout.as_deref(), first.worktree.as_deref()), (Some(checkout.as_path()), None));
        let mut state = State::default();
        let mut other = instance("other");
        other.folders.push(first);
        state.instances.insert("other".into(), other);
        assert!(mount(&state, "never", false, Never).worktree.is_none(), "`never` shares the clone's tree, as a checkout's");
        for (state, id, dispatched, mode) in [(&state, "second", false, Auto), (&State::default(), "child", true, Auto), (&State::default(), "always", false, Always)] {
            let got = mount(state, id, dispatched, mode);
            let wt = got.worktree.unwrap_or_else(|| panic!("{id}: no worktree"));
            assert_eq!(wt, folder_worktree_path(&root, id, &clone));
            assert!(is_worktree_of(&wt, &clone), "{id}: a worktree of the clone");
            assert_eq!((got.base, got.checkout), (clone.clone(), Some(checkout.clone())));
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn folder_worktree_path_is_per_instance_and_per_base() {
        let a = folder_worktree_path(Path::new("/cfg"), "b-2", Path::new("/src/lib"));
        let b = folder_worktree_path(Path::new("/cfg"), "b-2", Path::new("/other/lib"));
        assert!(a.starts_with("/cfg/.worktrees/b-2.folders"), "{}", a.display());
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("lib-") && name.len() == "lib-".len() + 8, "{name}");
        assert_ne!(a, b);
    }

    #[test]
    fn worktree_of_checks_the_gitdir_pointer() {
        let root = temp_root("wt-of");
        let base = root.join("base");
        let admin = base.join(".git/worktrees/x");
        std::fs::create_dir_all(&admin).unwrap();
        let wt = root.join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        assert!(!is_worktree_of(&wt, &base));
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert!(is_worktree_of(&wt, &base));
        assert!(!is_worktree_of(&wt, &root.join("elsewhere")));
        std::fs::remove_dir_all(&admin).unwrap();
        assert!(!is_worktree_of(&wt, &base), "a pruned admin dir is stale");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn directly_mounted_sees_primary_and_direct_extras() {
        let lib = Path::new("/tmp/lib");
        let mut state = State::default();
        let mut other = instance("other");
        other.folders.push(FolderMount {
            target: "/workspaces/lib".into(),
            base: lib.into(),
            checkout: None,
            worktree: Some("/cfg/.worktrees/other.folders/lib-12345678".into()),
        });
        state.instances.insert("other".into(), other);
        assert!(!folder_directly_mounted(&state, lib, None), "through a worktree is not a direct mount");

        state.instances.get_mut("other").unwrap().folders[0].worktree = None;
        assert!(folder_directly_mounted(&state, lib, None));
        assert!(!folder_directly_mounted(&state, lib, Some("other")), "the instance being built doesn't count against itself");

        let mut owner = instance("lib");
        owner.folder = lib.into();
        state.instances.insert("lib".into(), owner);
        assert!(folder_directly_mounted(&state, lib, Some("other")));
        assert!(!folder_directly_mounted(&state, Path::new("/tmp/elsewhere"), None));
    }
}
