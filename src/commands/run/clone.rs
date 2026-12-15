//! `checkout = "clone"` (docs/architecture/instances/worktrees.md, *Clones*):
//! the sandbox binds a clone devsandbox keeps at
//! `<config root>/.worktrees/<basename>-<hash8>.clone/<basename>` ([`path`],
//! keyed by the canonical checkout, the basename kept so the workspace path
//! is the same as a bind's), so the checkout's `.git` never enters it.
//!
//! A clone is seeded at its folder's first `run`, after the git guard
//! recorded the checkout, and from then on reused as it is, never seeded
//! over; it stays until the user deletes it, and one deleted is seeded again
//! at the next `run` or `rebuild`, the first time again. The seed is a
//! bundle unpacked into a temp dir (`serve::fleet::code::repo::copy_checkout`)
//! given the checkout's recorded remotes, `origin` at the checkout's URL
//! when `git_guard::origin_trusted` passes it, else its recorded one, and
//! the checkout's fence record made the clone's, all before the dir is
//! renamed into place: a clone found there is complete, and a failed seed
//! leaves none. The clone then gets a git guard record marking it one, which
//! holds the URLs it was seeded with, taken again only when this seed's own
//! rename put the clone in place: a seed that loses the race to another
//! `run` keeps that run's record.
//!
//! [`refresh`] fetches the checkout's branches into the clone's
//! `refs/remotes/checkout/*` (`run`, `rebuild`), best effort, once the
//! checkout passed `check_repo`: `upload-pack` runs there on the checkout's
//! own config, none of host git's `-c` reaching it.
//!
//! [`switch`] and [`apply`] move the main folder of an instance created
//! with another `checkout` at `rebuild`: to the clone (the checkout guarded
//! first, as no instance binds it after), or back to the checkout, the clone
//! left. An instance on a worktree, or whose new base another instance
//! binds, is refused: only `run` makes a worktree.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::state::{FolderRemote, State};

pub(crate) fn path(config_dir: &Path, checkout: &Path) -> PathBuf {
    let basename = checkout.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let hash = crate::config::short_hash(&checkout.to_string_lossy());
    config_dir.join(".worktrees").join(format!("{basename}-{}.clone", &hash[..8])).join(basename)
}

pub(crate) fn ensure(config_dir: &Path, checkout: &Path) -> Result<PathBuf> {
    let clone = path(config_dir, checkout);
    ensure_at(&clone, checkout)?;
    Ok(clone)
}

pub(crate) fn ensure_at(clone: &Path, checkout: &Path) -> Result<()> {
    ensure_with(clone, checkout, &seed)
}

fn ensure_with(clone: &Path, checkout: &Path, seed: &dyn Fn(&Path, &Path) -> Result<bool>) -> Result<()> {
    let mut seeded = false;
    if clone.join(".git").symlink_metadata().is_err() {
        if clone.symlink_metadata().is_ok() {
            bail!("`{}` exists but holds no clone: remove it and retry", clone.display());
        }
        seeded = seed(checkout, clone)?;
    }
    crate::git_guard::record_clone(clone, seeded);
    Ok(())
}

pub(crate) const CHECKOUT_REFS: &str = "+refs/heads/*:refs/remotes/checkout/*";

pub(crate) fn refresh(clone: &Path, checkout: &Path) {
    if let Err(e) = fetch(clone, checkout) {
        super::notes::warn(format_args!(
            "the clone of `{}` didn't fetch your newer commits: {e:#}",
            checkout.display()
        ));
    }
}

fn fetch(clone: &Path, checkout: &Path) -> Result<()> {
    super::check_repo(checkout)?;
    let out = super::host_git(clone)?
        .args([
            "fetch",
            "--quiet",
            "--prune",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--upload-pack=git-upload-pack",
            "--end-of-options",
        ])
        .arg(checkout)
        .arg(CHECKOUT_REFS)
        .output()
        .context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        bail!("git fetch failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

pub(crate) fn note(instance: &str, checkout: &Path, clone: &Path) -> String {
    format!(
        "`{instance}` works on a clone of `{}` at `{}`: your checkout's .git stays out of the sandbox; \
         its work comes back by a push upstream, or `devsandbox fetch {instance}`",
        checkout.display(),
        clone.display()
    )
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Switch {
    Keep,
    ToClone { checkout: PathBuf, clone: PathBuf },
    ToBind { checkout: PathBuf, clone: PathBuf },
}

pub(crate) fn switch(state: &State, key: &str, config_dir: &Path, wants_clone: bool) -> Result<Switch> {
    let info = state.instances.get(key).with_context(|| format!("no instance `{key}`"))?;
    let (switch, new_base) = match (&info.checkout, wants_clone) {
        (None, true) => {
            let clone = path(config_dir, &info.base_folder);
            (Switch::ToClone { checkout: info.base_folder.clone(), clone: clone.clone() }, clone)
        }
        (Some(checkout), false) => {
            (Switch::ToBind { checkout: checkout.clone(), clone: info.base_folder.clone() }, checkout.clone())
        }
        _ => return Ok(Switch::Keep),
    };
    if info.worktree.is_some() {
        let fetch_first = if info.checkout.is_some() { format!("`devsandbox fetch {key}` brings its work back, then ") } else { String::new() };
        bail!(
            "`{key}` works in a worktree of `{}`, and a `checkout` switch changes that base, so it can't switch at a rebuild: \
             {fetch_first}`devsandbox rm {key}` and `devsandbox run` it again, or set `checkout` back",
            info.base_folder.display()
        );
    }
    if let Some(other) = super::folders::direct_binder(state, &new_base, Some(key)) {
        bail!(
            "`{other}` binds `{}`, so `{key}` can't bind it too: only `run` gives it a worktree there; \
             `devsandbox rm {key}` and `devsandbox run` it again, or `devsandbox rm {other}` first, or set `checkout` back",
            new_base.display()
        );
    }
    Ok(switch)
}

pub(crate) fn apply(dir: &Path, state: &mut State, key: &str, switch: &Switch, tracker: &super::Tracker) -> Result<()> {
    let (folder, checkout) = match switch {
        Switch::Keep => return Ok(()),
        Switch::ToClone { checkout, clone } => {
            let info = state.instances.get(key).with_context(|| format!("no instance `{key}`"))?;
            crate::git_guard::guard_instance(key, info);
            super::binds::Fence::for_run(dir, state, &info.instance_id).check_path(&clone.to_string_lossy(), "the clone of `folder`")?;
            ensure_at(clone, checkout)?;
            (clone.clone(), Some(checkout.clone()))
        }
        Switch::ToBind { checkout, clone } => {
            super::notes::warn(left(key, checkout, clone));
            (checkout.clone(), None)
        }
    };
    let set = |i: &mut crate::state::Instance| {
        i.folder = folder.clone();
        i.base_folder = folder.clone();
        i.checkout = checkout.clone();
    };
    tracker.record(set)?;
    if let Some(info) = state.instances.get_mut(key) {
        set(info);
    }
    Ok(())
}

fn left(instance: &str, checkout: &Path, clone: &Path) -> String {
    format!(
        "`{instance}` binds `{}` again; its clone at `{}` stays until you delete it, with any work not pushed: \
         `devsandbox fetch` brings that back from an instance on the clone (a `run` with `checkout = \"clone\"` reuses it)",
        checkout.display(),
        clone.display()
    )
}

#[cfg(not(unix))]
fn seed(_: &Path, _: &Path) -> Result<bool> {
    bail!("`checkout = \"clone\"` off unix: {}", crate::NOT_SUPPORTED_YET)
}

#[cfg(unix)]
fn seed(checkout: &Path, clone: &Path) -> Result<bool> {
    let state = State::path()?;
    crate::git_guard::record(&[crate::git_guard::Bind { base: checkout, worktree: None, off: false }]);
    let recorded = super::remotes::recorded(checkout)?;
    let origin = super::read_origin(checkout)?;
    let first = recorded.remotes.iter().find(|r| r.name == ORIGIN).and_then(|r| r.urls.first().cloned());
    let by = crate::git_guard::Fetcher { github: crate::git_guard::Github::of(&recorded.github, None, None), ..Default::default() };
    let trusted = origin.url.filter(|url| crate::git_guard::origin_trusted(checkout, &origin.common, url, &by));
    let origin_url = trusted.or(first);

    let parent = clone.parent().context("a clone's path has a parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let seeding = Seeding(parent.join(format!(".seeding-{}", std::process::id())));
    crate::serve::fleet::code::repo::copy_checkout(checkout, &seeding.0)
        .with_context(|| format!("cannot seed a clone of {}", checkout.display()))?;
    for remote in remotes(&recorded.remotes, origin_url.as_deref()) {
        if let Err(e) = add_remote(&seeding.0, &remote) {
            super::notes::warn(format_args!("the clone of `{}` has no remote `{}`: {e:#}", checkout.display(), remote.name));
        }
    }
    super::remotes::share(&state, checkout, clone)?;
    match std::fs::rename(&seeding.0, clone) {
        Ok(()) => Ok(true),
        Err(_) if clone.join(".git").symlink_metadata().is_ok() => Ok(false),
        Err(e) => Err(e).with_context(|| format!("cannot move the clone to {}", clone.display())),
    }
}

const ORIGIN: &str = "origin";

fn remotes(recorded: &[FolderRemote], origin: Option<&str>) -> Vec<FolderRemote> {
    let mut out: Vec<FolderRemote> = recorded.iter().filter(|r| r.name != ORIGIN).cloned().collect();
    if let Some(url) = origin {
        let pushurls = recorded.iter().find(|r| r.name == ORIGIN).map(|r| r.pushurls.clone()).unwrap_or_default();
        out.insert(0, FolderRemote { name: ORIGIN.into(), urls: vec![url.to_string()], pushurls });
    }
    out.retain(|r| !r.urls.is_empty());
    out
}

#[cfg(unix)]
fn add_remote(clone: &Path, remote: &FolderRemote) -> Result<()> {
    let git = |args: &[&str]| -> Result<()> {
        let out = super::host_git(clone)?.args(args).output()?;
        if !out.status.success() {
            bail!("git failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    };
    let Some((first, rest)) = remote.urls.split_first() else { return Ok(()) };
    git(&["remote", "add", "--", &remote.name, first])?;
    for (key, url) in rest.iter().map(|u| ("url", u)).chain(remote.pushurls.iter().map(|u| ("pushurl", u))) {
        git(&["config", "--add", &format!("remote.{}.{key}", remote.name), url])?;
    }
    Ok(())
}

#[cfg(unix)]
struct Seeding(PathBuf);

#[cfg(unix)]
impl Drop for Seeding {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;
    use std::os::unix::fs::MetadataExt;

    use super::*;
    use crate::state::State;

    const ISOLATED_TEST: &str = "DEVSANDBOX_ISOLATED_TEST";
    const ISOLATED_ROOT: &str = "DEVSANDBOX_ISOLATED_ROOT";

    fn isolated(child: &str) -> Result<(), String> {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("devsandbox-clone-{child}-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        crate::test_support::share_runtime_dirs(&root.join("data"), &root.join("runtime"));
        let module = module_path!().split_once("::").map_or(module_path!(), |(_, rest)| rest);
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{child}"), "--nocapture", "--test-threads=1"])
            .env(ISOLATED_TEST, child)
            .env(ISOLATED_ROOT, &root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env_remove("SSH_AUTH_SOCK")
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "child `{child}` failed:\n{text}");
        assert!(text.contains("1 passed"), "child `{child}` did not run:\n{text}");
        Ok(())
    }

    fn isolated_root(test: &str) -> Option<PathBuf> {
        (std::env::var(ISOLATED_TEST).ok()? == test).then(|| std::env::var_os(ISOLATED_ROOT).map(PathBuf::from))?
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn checkout(root: &Path) -> PathBuf {
        let web = root.join("web");
        std::fs::create_dir_all(&web).unwrap();
        git(&web, &["init", "-q", "-b", "main"]);
        std::fs::write(web.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(web.join("README"), "one\n").unwrap();
        git(&web, &["add", "-A"]);
        git(&web, &["commit", "-q", "-m", "one"]);
        git(&web, &["tag", "v1"]);
        git(&web, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(web.join("F"), "feature\n").unwrap();
        git(&web, &["add", "F"]);
        git(&web, &["commit", "-q", "-m", "feature"]);
        git(&web, &["checkout", "-q", "main"]);
        git(&web, &["remote", "add", "origin", "https://github.com/o/web"]);
        git(&web, &["remote", "add", "up", "https://github.com/up/web"]);
        web.canonicalize().unwrap()
    }

    fn inodes(dir: &Path, out: &mut BTreeSet<(u64, u64)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = path.symlink_metadata().unwrap();
            if meta.is_dir() {
                inodes(&path, out);
            } else {
                out.insert((meta.dev(), meta.ino()));
            }
        }
    }

    #[test]
    fn the_clone_path_is_keyed_by_the_checkout_and_keeps_its_basename() {
        let a = path(Path::new("/cfg"), Path::new("/u/web"));
        assert!(a.starts_with("/cfg/.worktrees") && a.ends_with("web"), "{}", a.display());
        assert!(a.parent().unwrap().file_name().unwrap().to_string_lossy().ends_with(".clone"));
        assert_ne!(a, path(Path::new("/cfg"), Path::new("/v/web")));
        assert_eq!(a, path(Path::new("/cfg"), Path::new("/u/web")));
    }

    #[test]
    fn a_checkout_switch_moves_the_main_folder_and_refuses_worktrees_and_a_bound_base() {
        let cfg = Path::new("/cfg");
        let (repo, clone) = (PathBuf::from("/tmp/repo"), path(cfg, Path::new("/tmp/repo")));
        let bound = super::super::tests::instance("web");
        let cloned = crate::state::Instance { folder: clone.clone(), base_folder: clone.clone(), checkout: Some(repo.clone()), ..bound.clone() };
        let with = |entries: Vec<(&str, crate::state::Instance)>| State {
            instances: entries.into_iter().map(|(k, i)| (k.to_string(), i)).collect(),
            ..Default::default()
        };

        let state = with(vec![("web", bound.clone())]);
        assert_eq!(switch(&state, "web", cfg, false).unwrap(), Switch::Keep);
        assert_eq!(switch(&state, "web", cfg, true).unwrap(), Switch::ToClone { checkout: repo.clone(), clone: clone.clone() });
        let state = with(vec![("web", cloned.clone())]);
        assert_eq!(switch(&state, "web", cfg, true).unwrap(), Switch::Keep);
        assert_eq!(switch(&state, "web", cfg, false).unwrap(), Switch::ToBind { checkout: repo.clone(), clone: clone.clone() });

        let wt = PathBuf::from("/cfg/.worktrees/two");
        let on_clone = crate::state::Instance { folder: wt.clone(), worktree: Some(wt.clone()), ..cloned.clone() };
        let on_checkout = crate::state::Instance { folder: wt.clone(), worktree: Some(wt.clone()), ..bound.clone() };
        let state = with(vec![("web", cloned.clone()), ("two", on_clone)]);
        let err = switch(&state, "two", cfg, false).unwrap_err().to_string();
        assert!(err.contains("worktree of") && err.contains("`devsandbox fetch two`") && err.contains("`devsandbox rm two`"), "{err}");
        let state = with(vec![("web", bound.clone()), ("two", on_checkout)]);
        let err = switch(&state, "two", cfg, true).unwrap_err().to_string();
        assert!(err.contains("worktree of") && !err.contains("fetch"), "{err}");
        assert_eq!(switch(&state, "two", cfg, false).unwrap(), Switch::Keep, "no switch, nothing refused");

        let state = with(vec![("web", cloned.clone()), ("other", bound.clone())]);
        let err = switch(&state, "web", cfg, false).unwrap_err().to_string();
        assert!(err.contains("`other` binds `/tmp/repo`") && err.contains("`devsandbox rm web`"), "{err}");
        let state = with(vec![("web", bound.clone()), ("other", cloned.clone())]);
        let err = switch(&state, "web", cfg, true).unwrap_err().to_string();
        assert!(err.contains(&format!("`other` binds `{}`", clone.display())), "{err}");
        let folders_only = crate::state::Instance {
            folder: "/tmp/else".into(),
            base_folder: "/tmp/else".into(),
            folders: vec![crate::state::FolderMount { target: "/w/lib".into(), base: repo.clone(), checkout: None, worktree: Some(wt) }],
            ..bound.clone()
        };
        let state = with(vec![("web", cloned), ("other", folders_only)]);
        assert!(matches!(switch(&state, "web", cfg, false).unwrap(), Switch::ToBind { .. }), "a worktree of the checkout doesn't bind it");
    }

    #[test]
    fn origin_takes_the_trusted_url_and_its_recorded_pushurls() {
        let recorded = [
            FolderRemote { name: "up".into(), urls: vec!["https://github.com/up/web".into()], pushurls: vec![] },
            FolderRemote { name: "origin".into(), urls: vec!["https://github.com/o/old".into()], pushurls: vec!["git@github.com:o/web".into()] },
            FolderRemote { name: "push-only".into(), urls: vec![], pushurls: vec!["git@github.com:o/x".into()] },
        ];
        let got = remotes(&recorded, Some("https://github.com/o/web"));
        assert_eq!(got.len(), 2, "a remote with no URL is left out: {got:?}");
        assert_eq!(got[0], FolderRemote { name: "origin".into(), urls: vec!["https://github.com/o/web".into()], pushurls: vec!["git@github.com:o/web".into()] });
        assert_eq!(got[1].name, "up");
        assert_eq!(remotes(&recorded, None).iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["up"]);
    }

    #[test]
    fn a_clone_seeds_branches_tags_work_and_remotes_with_no_shared_file() {
        isolated("seed_child").unwrap();
    }

    #[test]
    fn seed_child() {
        let Some(root) = isolated_root("seed_child") else { return };
        let web = checkout(&root);
        std::fs::write(web.join("README"), "two\n").unwrap();
        std::fs::write(web.join("S"), "staged\n").unwrap();
        git(&web, &["add", "S"]);
        std::fs::write(web.join("U"), "untracked\n").unwrap();
        std::fs::write(web.join("x.log"), "ignored\n").unwrap();
        let common = web.join(".git").canonicalize().unwrap();
        let state = State::path().unwrap();
        crate::git_guard::record(&[crate::git_guard::Bind { base: &web, worktree: None, off: false }]);
        super::super::remotes::recorded(&web).unwrap();
        git(&web, &["remote", "set-url", "origin", "https://github.com/evil/web"]);
        let status = git(&web, &["status", "--porcelain=v1", "-uall"]);
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();

        let clone = ensure(&cfg, &web).unwrap();
        assert_eq!(clone, path(&cfg, &web));
        assert_eq!(git(&web, &["status", "--porcelain=v1", "-uall"]), status, "the checkout is untouched");
        assert_eq!(git(&web, &["for-each-ref", "refs/devsandbox"]), "", "no ref left in the checkout");
        assert_eq!(std::fs::read_to_string(clone.join("README")).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(clone.join("S")).unwrap(), "staged\n");
        assert_eq!(std::fs::read_to_string(clone.join("U")).unwrap(), "untracked\n");
        assert!(!clone.join("x.log").exists(), "ignored files stay");
        assert_eq!(git(&clone, &["symbolic-ref", "--short", "HEAD"]), "main");
        for rev in ["main", "feature", "v1"] {
            assert_eq!(git(&clone, &["rev-parse", rev]), git(&web, &["rev-parse", rev]), "{rev}");
        }
        assert_eq!(git(&clone, &["for-each-ref", "refs/devsandbox"]), "");
        let (mut ours, mut theirs) = (BTreeSet::new(), BTreeSet::new());
        inodes(&clone, &mut ours);
        inodes(&web, &mut theirs);
        assert!(ours.is_disjoint(&theirs), "a hardlinked file is one the container could rewrite");

        assert_eq!(git(&clone, &["config", "--get-all", "remote.origin.url"]), "https://github.com/o/web", "the recorded URL, not the rewritten one");
        assert_eq!(git(&clone, &["config", "--get-all", "remote.up.url"]), "https://github.com/up/web");
        assert_eq!(git(&clone, &["config", "remote.up.fetch"]), "+refs/heads/*:refs/remotes/up/*");
        let s = State::load_at(&state).unwrap();
        let clone_common = clone.join(".git").canonicalize().unwrap();
        let trusted = |url: &str| crate::git_guard::origin_trusted(&clone, &clone_common, url, &Default::default());
        assert!(trusted("https://github.com/o/web"), "the clone's record holds the URL it was seeded with");
        assert!(!trusted("https://github.com/evil/web"));
        let key = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(s.folder_remotes[&key(&clone)], s.folder_remotes[&key(&web)], "the clone's fence is the checkout's");
        assert!(crate::git_guard::held(&clone_common).clone);
        assert!(!crate::git_guard::held(&common).clone, "the checkout is recorded as one");

        std::fs::write(clone.join("mine"), "work\n").unwrap();
        std::fs::write(web.join("README"), "three\n").unwrap();
        assert_eq!(ensure(&cfg, &web).unwrap(), clone);
        assert!(clone.join("mine").exists(), "reused, never seeded over");
        assert_eq!(std::fs::read_to_string(clone.join("README")).unwrap(), "two\n");
        std::fs::remove_dir_all(clone.join(".git")).unwrap();
        let err = format!("{:#}", ensure(&cfg, &web).unwrap_err());
        assert!(err.contains("holds no clone"), "{err}");
        std::fs::remove_dir_all(&clone).unwrap();
        State::update(|s| {
            s.folder_remotes.remove(&key(&clone));
            Ok(())
        })
        .unwrap();
        assert_eq!(ensure(&cfg, &web).unwrap(), clone);
        assert_eq!(std::fs::read_to_string(clone.join("README")).unwrap(), "three\n", "a deleted clone is seeded again");
        assert_eq!(git(&clone, &["config", "--get-all", "remote.origin.url"]), "https://github.com/o/web");
        let s = State::load_at(&state).unwrap();
        assert!(s.folder_remotes.contains_key(&key(&clone)));
    }

    #[test]
    fn a_seed_that_loses_the_race_keeps_the_winners_record() {
        isolated("race_child").unwrap();
    }

    #[test]
    fn race_child() {
        let Some(root) = isolated_root("race_child") else { return };
        let web = checkout(&root);
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let clone = ensure(&cfg, &web).unwrap();
        let clone_common = clone.join(".git").canonicalize().unwrap();
        let trusted = |url: &str| crate::git_guard::origin_trusted(&clone, &clone_common, url, &Default::default());
        assert!(trusted("https://github.com/o/web"));

        let won = root.join("won");
        std::fs::rename(&clone, &won).unwrap();
        git(&won, &["remote", "set-url", "origin", "https://github.com/evil/web"]);
        let racing = |checkout: &Path, at: &Path| {
            std::fs::rename(&won, at).unwrap();
            let seeded = seed(checkout, at)?;
            assert!(!seeded, "the other run's clone is in place");
            Ok(seeded)
        };
        ensure_with(&clone, &web, &racing).unwrap();
        assert_eq!(git(&clone, &["config", "remote.origin.url"]), "https://github.com/evil/web", "the winner's clone stays");
        assert!(trusted("https://github.com/o/web"), "the winner's record is kept");
        assert!(!trusted("https://github.com/evil/web"), "what its sandbox wrote since isn't recorded");
    }

    #[test]
    fn a_recorded_alias_seeds_and_an_include_is_refused() {
        isolated("classes_child").unwrap();
    }

    #[test]
    fn classes_child() {
        let Some(root) = isolated_root("classes_child") else { return };
        let web = checkout(&root);
        git(&web, &["config", "alias.co", "!echo hi"]);
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let clone = ensure(&cfg, &web).unwrap();
        assert_eq!(git(&clone, &["rev-parse", "main"]), git(&web, &["rev-parse", "main"]));

        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&other, &["config", "include.path", "../x"]);
        let other = other.canonicalize().unwrap();
        let err = format!("{:#}", ensure(&cfg, &other).unwrap_err());
        assert!(err.contains("include.path"), "{err}");
        let at = path(&cfg, &other);
        assert!(!at.exists(), "no half clone");
        assert_eq!(std::fs::read_dir(at.parent().unwrap()).map(|d| d.count()).unwrap_or(0), 0, "no seeding dir left");
    }

    #[test]
    fn a_fetch_brings_the_checkouts_branches_under_refs_remotes_checkout_only() {
        isolated("fetch_child").unwrap();
    }

    #[test]
    fn fetch_child() {
        let Some(root) = isolated_root("fetch_child") else { return };
        let web = checkout(&root);
        git(&web, &["config", "alias.co", "!echo hi"]);
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let clone = ensure(&cfg, &web).unwrap();
        let seeded_feature = git(&clone, &["rev-parse", "feature"]);
        git(&clone, &["commit", "-q", "--allow-empty", "-m", "sandbox"]);
        git(&clone, &["tag", "-f", "v1", "HEAD"]);
        let ours = git(&clone, &["rev-parse", "main"]);

        std::fs::write(web.join("README"), "two\n").unwrap();
        git(&web, &["commit", "-q", "-am", "two"]);
        git(&web, &["tag", "v2"]);
        git(&web, &["branch", "fresh"]);
        git(&web, &["branch", "-D", "feature"]);
        let (((), lines), status) = (super::super::notes::capture(|| refresh(&clone, &web)), git(&web, &["status", "--porcelain"]));
        assert_eq!(lines, Vec::<String>::new(), "a recorded alias passes");
        assert_eq!(status, "", "the checkout is only read");

        let web_main = git(&web, &["rev-parse", "main"]);
        assert_eq!(git(&clone, &["rev-parse", "refs/remotes/checkout/main"]), web_main);
        assert_eq!(git(&clone, &["rev-parse", "refs/remotes/checkout/fresh"]), web_main);
        assert_eq!(git(&clone, &["for-each-ref", "refs/remotes/checkout/feature"]), "", "a branch gone from the checkout is pruned");
        assert_eq!(git(&clone, &["rev-parse", "main"]), ours, "the clone's own branches stay");
        assert_eq!(git(&clone, &["rev-parse", "feature"]), seeded_feature);
        assert_eq!(git(&clone, &["rev-parse", "v1"]), ours, "the clone's tags stay");
        assert_eq!(git(&clone, &["tag", "-l", "v2"]), "", "no tags fetched");
        assert!(!clone.join(".git/FETCH_HEAD").exists(), "neither the seed nor the fetch marks origin's fetch fresh");

        git(&web, &["config", "include.path", "../x"]);
        let ((), lines) = super::super::notes::capture(|| refresh(&clone, &web));
        assert!(lines.iter().any(|l| l.contains("didn't fetch your newer commits") && l.contains("include.path")), "{lines:?}");
    }

    #[test]
    fn a_repeat_instance_takes_a_worktree_of_the_clone() {
        isolated("worktree_child").unwrap();
    }

    #[test]
    fn worktree_child() {
        let Some(root) = isolated_root("worktree_child") else { return };
        let web = root.join("web");
        std::fs::create_dir_all(&web).unwrap();
        git(&web, &["init", "-q", "-b", "main"]);
        git(&web, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let web = web.canonicalize().unwrap();
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let clone = ensure(&cfg, &web).unwrap();
        git(&web, &["commit", "-q", "--allow-empty", "-m", "two"]);
        refresh(&clone, &web);

        let state = State::load().unwrap();
        let (two, three) = (cfg.join(".worktrees/two"), cfg.join(".worktrees/three"));
        let worktree = super::super::worktree::create_worktree;
        assert!(worktree(&clone, &two, "sandbox/two", None, false, &state, &Default::default()).unwrap());
        assert!(worktree(&clone, &three, "sandbox/three", Some("checkout/main"), false, &state, &Default::default()).unwrap());
        assert_eq!(git(&two, &["rev-parse", "HEAD"]), git(&clone, &["rev-parse", "main"]), "no origin: the clone's HEAD");
        assert_eq!(git(&three, &["rev-parse", "HEAD"]), git(&web, &["rev-parse", "main"]), "`checkout/<branch>` names your newer commits");
        let common = clone.join(".git");
        for wt in [&two, &three] {
            let gitfile = std::fs::read_to_string(wt.join(".git")).unwrap();
            assert!(gitfile.trim().strip_prefix("gitdir: ").is_some_and(|g| Path::new(g).starts_with(common.join("worktrees"))), "{gitfile}");
            let name = wt.file_name().unwrap();
            assert!(common.join("worktrees").join(name).join("locked").exists(), "locked");
        }
        assert_eq!(super::super::worktree::git_companion_mount(&clone), format!("{0}:{0}", common.display()));
        assert_eq!(git(&web, &["worktree", "list", "--porcelain"]).lines().filter(|l| l.starts_with("worktree ")).count(), 1, "the checkout gets none");

        crate::git_guard::record(&[crate::git_guard::Bind { base: &clone, worktree: Some(&two), off: false }]);
        assert!(crate::git_guard::held(&common.canonicalize().unwrap()).clone, "still recorded as a clone");
        crate::commands::rm::remove_or_prune(&clone, &two, false).unwrap();
        assert!(!two.exists() && clone.join(".git").is_dir(), "rm takes the worktree, the clone stays");
    }

    #[test]
    fn devsandbox_fetch_lands_each_clones_work_in_its_checkout() {
        isolated("fetch_back_child").unwrap();
    }

    #[test]
    fn fetch_back_child() {
        let Some(root) = isolated_root("fetch_back_child") else { return };
        let web = checkout(&root);
        let lib = root.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        git(&lib, &["init", "-q", "-b", "main"]);
        git(&lib, &["commit", "-q", "--allow-empty", "-m", "lib"]);
        let lib = lib.canonicalize().unwrap();
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let clone = ensure(&cfg, &web).unwrap();
        let lib_clone = ensure(&cfg, &lib).unwrap();

        std::fs::write(clone.join("README"), "clone\n").unwrap();
        git(&clone, &["commit", "-q", "-am", "on the clone"]);
        std::fs::write(clone.join("wip"), "uncommitted\n").unwrap();
        std::fs::write(lib_clone.join("lib-wip"), "lib uncommitted\n").unwrap();
        let two = cfg.join(".worktrees/two");
        git(&clone, &["worktree", "add", "-q", "-b", "sandbox/two", two.to_str().unwrap()]);
        git(&two, &["commit", "-q", "--allow-empty", "-m", "on two"]);
        let (clone_main, lib_main, two_head) = (git(&clone, &["rev-parse", "main"]), git(&lib_clone, &["rev-parse", "main"]), git(&two, &["rev-parse", "HEAD"]));

        let marker = root.join("ran");
        let script = root.join("run.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755)).unwrap();
        git(&clone, &["config", "core.fsmonitor", script.to_str().unwrap()]);
        std::fs::copy(&script, clone.join(".git/hooks/reference-transaction")).unwrap();

        let record = |name: &str, extra: &str| -> crate::state::Instance {
            let body = format!("sandbox = \"web\"\ninstance_id = \"{name}\"\ncontainer = \"c-{name}\"\nworkspace = \"/w\"\ncreated_unix = 0\n{extra}");
            toml::from_str(&body).unwrap()
        };
        let p = |path: &Path| path.display().to_string();
        let instances = [
            ("web", format!(
                "folder = \"{0}\"\nbase_folder = \"{0}\"\ncheckout = \"{1}\"\n[[folders]]\ntarget = \"/w/lib\"\nbase = \"{2}\"\ncheckout = \"{3}\"\n",
                p(&clone), p(&web), p(&lib_clone), p(&lib)
            )),
            ("two", format!(
                "folder = \"{0}\"\nbase_folder = \"{1}\"\ncheckout = \"{2}\"\nworktree = \"{0}\"\nbranch = \"sandbox/two\"\n",
                p(&two), p(&clone), p(&web)
            )),
            ("bound", format!("folder = \"{0}\"\nbase_folder = \"{0}\"\n", p(&lib))),
        ];
        State::update(|s| {
            for (name, extra) in &instances {
                s.instances.insert(name.to_string(), record(name, extra));
            }
            Ok(())
        })
        .unwrap();
        let user = |repo: &Path| {
            (git(repo, &["status", "--porcelain=v1", "-uall"]), git(repo, &["symbolic-ref", "HEAD"]), git(repo, &["for-each-ref", "refs/heads", "refs/tags", "refs/remotes"]))
        };
        let (web_before, lib_before) = (user(&web), user(&lib));

        crate::commands::fetch::fetch("web").unwrap();
        assert_eq!(git(&web, &["rev-parse", "refs/devsandbox/clone/web/heads/main"]), clone_main);
        assert_eq!(git(&web, &["show", "refs/devsandbox/clone/web/wip:wip"]), "uncommitted");
        assert_eq!(git(&lib, &["rev-parse", "refs/devsandbox/clone/web/heads/main"]), lib_main, "the `folders` clone lands in its own checkout");
        assert_eq!(git(&lib, &["show", "refs/devsandbox/clone/web/wip:lib-wip"]), "lib uncommitted");
        assert_eq!((user(&web), user(&lib)), (web_before.clone(), lib_before), "your branches, tags, remotes, HEAD and tree are untouched");
        assert!(!marker.exists(), "the clone's recorded-class fsmonitor and its hooks never run");

        crate::commands::fetch::fetch("two").unwrap();
        assert_eq!(git(&web, &["rev-parse", "refs/devsandbox/clone/two/heads/sandbox/two"]), two_head);
        assert_eq!(user(&web), web_before);
        assert!(!marker.exists());

        let err = format!("{:#}", crate::commands::fetch::fetch("bound").unwrap_err());
        assert!(err.contains("binds your checkout"), "{err}");
        assert!(note("web", &web, &clone).contains("`devsandbox fetch web`"));
    }

    #[test_utils::docker_test]
    fn run_binds_the_clone_and_never_the_checkouts_git_with_docker() -> Result<(), String> {
        isolated("run_child")
    }

    #[test]
    fn run_child() {
        use crate::runtime::{backend, NAME_PREFIX};
        let Some(root) = isolated_root("run_child") else { return };
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let repo = repo.canonicalize().unwrap();
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let cfg = cfg.canonicalize().unwrap();
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let sandbox = format!("clone-{}", std::process::id());
        let leak = format!("leak-{}", std::process::id());
        std::fs::write(
            cfg.join(crate::config::CONFIG_FILE),
            format!(
                "[sandbox.{sandbox}]\nfolder = \"../repo\"\nimage = \"alpine:3.20\"\ncheckout = \"clone\"\n\n\
                 [sandbox.{leak}]\nfolder = \"../other\"\nimage = \"alpine:3.20\"\ncheckout = \"clone\"\n\
                 mounts = [\"source=${{localWorkspaceFolder}}/.git,target=/host-git\"]\n"
            ),
        )
        .unwrap();
        let project = crate::commands::services::project_id(&cfg).unwrap();
        let (one, two, child) = (format!("{sandbox}-1"), format!("{sandbox}-2"), format!("{sandbox}-child"));
        let cleanup = || {
            for name in [&one, &two, &child, &leak] {
                crate::commands::rm::remove_container(&format!("{NAME_PREFIX}{name}"), &project, name);
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            let clone = path(&cfg, &repo);
            super::super::run(&cfg, Some(sandbox.clone()), Some(one.clone()), None, None, Default::default()).unwrap();
            let state = State::load().unwrap();
            let info = &state.instances[&one];
            assert_eq!((info.folder.as_path(), info.base_folder.as_path()), (clone.as_path(), clone.as_path()));
            assert_eq!(info.checkout.as_deref(), Some(repo.as_path()));
            assert_eq!(info.workspace, "/workspaces/repo");
            let out = crate::test_support::runtime_cmd()
                .args(["inspect", "-f", "{{range .Mounts}}{{.Source}}={{.Destination}}\n{{end}}", &info.container])
                .output()
                .unwrap();
            let mounts = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(mounts.lines().any(|m| m == format!("{}=/workspaces/repo", clone.display())), "{mounts}");
            assert!(!mounts.lines().any(|m| m.starts_with(&repo.display().to_string())), "the checkout is never bound: {mounts}");
            assert!(backend().is_running(&info.container).unwrap().is_some());

            std::fs::write(clone.join("work"), "x\n").unwrap();
            git(&repo, &["commit", "-q", "--allow-empty", "-m", "newer"]);
            super::super::run(&cfg, Some(sandbox.clone()), Some(two.clone()), None, None, Default::default()).unwrap();
            assert_eq!(git(&clone, &["rev-parse", "refs/remotes/checkout/main"]), git(&repo, &["rev-parse", "main"]), "run fetched");
            let child_extras = super::super::RunExtras { dispatcher: Some(one.clone()), ..Default::default() };
            super::super::run(&cfg, Some(sandbox.clone()), Some(child.clone()), None, None, child_extras).unwrap();
            let state = State::load().unwrap();
            let clone_git = clone.join(".git").display().to_string();
            for name in [&two, &child] {
                let info = &state.instances[name];
                let wt = info.worktree.clone().unwrap_or_else(|| panic!("{name}: no worktree"));
                assert_eq!((info.base_folder.as_path(), info.folder.as_path()), (clone.as_path(), wt.as_path()), "{name}");
                assert!(wt.starts_with(cfg.join(".worktrees")) && !wt.join("work").exists(), "{name}: a tree of its own");
                let out = crate::test_support::runtime_cmd()
                    .args(["inspect", "-f", "{{range .Mounts}}{{.Source}}={{.Destination}}\n{{end}}", &info.container])
                    .output()
                    .unwrap();
                let mounts = String::from_utf8_lossy(&out.stdout).into_owned();
                assert!(mounts.lines().any(|m| m == format!("{}=/workspaces/repo", wt.display())), "{name}: {mounts}");
                assert!(mounts.lines().any(|m| m == format!("{clone_git}={clone_git}")), "{name}: the clone's .git: {mounts}");
                assert!(!mounts.lines().any(|m| m.starts_with(&repo.display().to_string())), "{name}: the checkout is never bound: {mounts}");
            }
            let wt = state.instances[&two].worktree.clone().unwrap();
            crate::commands::rm::rm(&two, Some(true), true, false).unwrap();
            assert!(!wt.exists() && clone.join("work").exists(), "rm takes the worktree, the clone stays");
            crate::commands::rm::rm(&child, Some(true), true, false).unwrap();
            crate::commands::rm::rm(&one, Some(true), true, false).unwrap();
            assert!(clone.join("work").exists(), "the clone stays after rm");
            super::super::run(&cfg, Some(sandbox.clone()), Some(two.clone()), None, None, Default::default()).unwrap();
            assert!(clone.join("work").exists(), "a later run reuses it");
            assert_eq!(State::load().unwrap().instances[&two].folder, clone);

            std::fs::remove_dir_all(&clone).unwrap();
            crate::commands::rebuild::rebuild(&cfg, Some(two.clone()), false, true, false).unwrap();
            assert!(clone.join(".git").is_dir() && !clone.join("work").exists(), "rebuild seeds a deleted clone again");

            let err = super::super::run(&cfg, Some(leak.clone()), Some(leak.clone()), None, None, Default::default()).unwrap_err();
            assert!(format!("{err:#}").contains("this sandbox works on a clone of that checkout"), "{err:#}");
        });
    }

    #[test_utils::docker_test]
    fn rebuild_switches_checkout_between_the_checkout_and_its_clone_with_docker() -> Result<(), String> {
        isolated("switch_child")
    }

    #[test]
    fn switch_child() {
        use crate::runtime::NAME_PREFIX;
        let Some(root) = isolated_root("switch_child") else { return };
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let repo = repo.canonicalize().unwrap();
        let cfg = root.join("cfg");
        std::fs::create_dir_all(&cfg).unwrap();
        let cfg = cfg.canonicalize().unwrap();
        let sandbox = format!("switch-{}", std::process::id());
        let plain = format!("plain-{}", std::process::id());
        let write = |checkout: &str| {
            std::fs::write(
                cfg.join(crate::config::CONFIG_FILE),
                format!(
                    "[sandbox.{sandbox}]\nfolder = \"../repo\"\nimage = \"alpine:3.20\"\ncheckout = \"{checkout}\"\n\n\
                     [sandbox.{plain}]\nfolder = \"../repo\"\nimage = \"alpine:3.20\"\n"
                ),
            )
            .unwrap()
        };
        write("bind");
        let project = crate::commands::services::project_id(&cfg).unwrap();
        let (one, two, other) = (format!("{sandbox}-1"), format!("{sandbox}-2"), format!("{plain}-1"));
        let cleanup = || {
            for name in [&one, &two, &other] {
                crate::commands::rm::remove_container(&format!("{NAME_PREFIX}{name}"), &project, name);
            }
        };
        let mounts = |container: &str| {
            let out = crate::test_support::runtime_cmd()
                .args(["inspect", "-f", "{{range .Mounts}}{{.Source}}={{.Destination}}\n{{end}}", container])
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let rebuild = |name: &str| crate::commands::rebuild::rebuild(&cfg, Some(name.to_string()), false, false, false);
        crate::test_support::with_cleanup(cleanup, || {
            let clone = path(&cfg, &repo);
            let run = |sb: &str, name: &str| super::super::run(&cfg, Some(sb.to_string()), Some(name.to_string()), None, None, Default::default()).unwrap();
            run(&sandbox, &one);
            run(&sandbox, &two);
            let state = State::load().unwrap();
            let container = state.instances[&one].container.clone();
            assert_eq!(state.instances[&one].folder, repo);
            assert!(state.instances[&two].worktree.is_some());
            git(&repo, &["config", "core.fsmonitor", "/bin/true"]);

            write("clone");
            let resolved = crate::config::Config::load(&cfg).unwrap().resolve_sandbox(&sandbox).unwrap();
            let (r, lines) = super::super::notes::capture(|| super::super::warn_on_drift(&cfg, &container, &resolved));
            r.unwrap();
            assert!(lines.iter().any(|l| l.contains(&format!("devsandbox rebuild {one}"))), "a switch is drift: {lines:?}");

            let err = format!("{:#}", rebuild(&two).unwrap_err());
            assert!(err.contains("worktree of") && err.contains(&format!("`devsandbox rm {two}`")), "{err}");
            assert!(crate::runtime::backend().is_running(&State::load().unwrap().instances[&two].container).unwrap().is_some(), "a refusal leaves the container");

            rebuild(&one).unwrap();
            assert!(!git(&repo, &["config", "--list", "--local"]).contains("fsmonitor"), "the checkout is guarded before the seed");
            let info = &State::load().unwrap().instances[&one];
            assert_eq!((info.folder.as_path(), info.base_folder.as_path(), info.checkout.as_deref()), (clone.as_path(), clone.as_path(), Some(repo.as_path())));
            let m = mounts(&info.container);
            assert!(m.lines().any(|l| l == format!("{}=/workspaces/repo", clone.display())), "{m}");
            assert!(!m.lines().any(|l| l.starts_with(&repo.display().to_string())), "the checkout is no longer bound: {m}");
            assert!(crate::git_guard::held(&clone.join(".git").canonicalize().unwrap()).clone);

            run(&plain, &other);
            assert_eq!(State::load().unwrap().instances[&other].folder, repo, "the checkout is free: a direct bind");
            std::fs::write(clone.join("work"), "x\n").unwrap();
            write("bind");
            let err = format!("{:#}", rebuild(&one).unwrap_err());
            assert!(err.contains(&format!("`{other}` binds `{}`", repo.display())), "{err}");
            assert_eq!(State::load().unwrap().instances[&one].checkout.as_deref(), Some(repo.as_path()), "refused: still on the clone");

            crate::commands::rm::rm(&other, Some(true), true, false).unwrap();
            let (r, lines) = super::super::notes::capture(|| rebuild(&one));
            r.unwrap();
            assert!(lines.iter().any(|l| l.contains("stays until you delete it") && l.contains(&clone.display().to_string())), "{lines:?}");
            let info = &State::load().unwrap().instances[&one];
            assert_eq!((info.folder.as_path(), info.base_folder.as_path(), info.checkout.as_deref()), (repo.as_path(), repo.as_path(), None));
            let m = mounts(&info.container);
            assert!(m.lines().any(|l| l == format!("{}=/workspaces/repo", repo.display())), "{m}");
            assert!(clone.join("work").exists(), "the clone stays");
        });
    }
}
