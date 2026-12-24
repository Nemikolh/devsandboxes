use super::acts::{Manifest, ITEM, LAST, MANIFEST};
use super::*;
use crate::commands::run::git::tests::{base_and_worktree, git_in, temp};

struct Data {
    record: PathBuf,
    dir: PathBuf,
}

const WEB: Who = Who { instance: "web", owner: "web-id" };

fn data(root: &Path) -> Data {
    Data { record: root.join("data/git-guard.toml"), dir: root.join("data/git-guard") }
}

fn init(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-q", "-b", "main"]);
    dir.join(".git").canonicalize().unwrap()
}

fn no_waits(tells: Vec<String>) -> Vec<String> {
    tells.into_iter().filter(|t| !t.contains(checks::WAITS)).collect()
}

fn checked_at(record: &Path, dir: &Path, instance: &str, binds: &[Bind], now: u64) -> Vec<String> {
    no_waits(guard_at(record, dir, instance, binds, now))
}

fn recorded(d: &Data, binds: &[Bind]) {
    assert_eq!(record_at(&d.record, binds, 1).unwrap(), Vec::<String>::new());
    assert_eq!(checked_at(&d.record, &d.dir, "web", binds, 2), Vec::<String>::new());
}

fn set_aside(d: &Data, common: &Path) -> Vec<(String, Manifest)> {
    let checkout = d.dir.join(checkout_name(common));
    let mut out: Vec<_> = std::fs::read_dir(&checkout)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != LAST)
        .map(|e| {
            let text = std::fs::read_to_string(e.path().join(MANIFEST)).unwrap();
            (e.file_name().to_string_lossy().into_owned(), toml::from_str::<Manifest>(&text).unwrap())
        })
        .collect();
    out.sort_by(|a, b| a.1.path.cmp(&b.1.path));
    out
}

#[test]
fn a_planted_key_and_hook_are_set_aside_and_the_last_good_config_put_back() {
    let root = temp("guard-acts");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let good = std::fs::read(git.join("config")).unwrap();
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\n").unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 86_400);
    assert_eq!(tells.len(), 2, "{tells:?}");
    let config = git.join("config").display().to_string();
    let told = tells.iter().find(|t| t.contains(&config)).unwrap();
    for part in ["core.fsmonitor = /tmp/pwn", "instance `web`", "1970-01-02T00:00:00Z", "put back its last good copy", "(G-"] {
        assert!(told.contains(part), "{part}: {told}");
    }
    assert!(tells.iter().any(|t| t.contains("hook `post-checkout`") && t.contains("put back nothing")), "{tells:?}");
    assert_eq!(std::fs::read(git.join("config")).unwrap(), good);
    assert!(!git.join("hooks/post-checkout").exists());

    let aside = set_aside(&d, &git);
    assert_eq!(aside.len(), 2);
    let (id, m) = &aside[0];
    assert!(id.starts_with("G-") && *id == m.id, "{id}");
    assert_eq!((m.instance.as_str(), m.checkout.as_path(), m.path.as_path()), ("web", git.as_path(), git.join("config").as_path()));
    assert_eq!(m.findings, [checks::Flag::Key { key: "core.fsmonitor".into(), value: Some("/tmp/pwn".into()) }]);
    let kept = std::fs::read_to_string(d.dir.join(checkout_name(&git)).join(id).join(ITEM)).unwrap();
    assert!(kept.contains("fsmonitor"), "the set-aside config is kept: {kept}");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 86_401), Vec::<String>::new(), "nothing left");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn on_a_clone_only_what_host_git_refuses_beyond_its_classes_is_set_aside() {
    let root = temp("guard-clone");
    let d = data(&root);
    let clone = root.join("clone");
    let git = init(&clone);
    assert_eq!(record_clone_at(&d.record, &clone, false, 1).unwrap(), Vec::<String>::new());
    let record = Record::load_at(&d.record).unwrap();
    assert!(record.checkouts[&key(&git)].clone);
    assert!(held_at(&d.record, &git).clone, "host_git learns it is a clone");
    assert_eq!(record_clone_at(&d.record, &clone, false, 2).unwrap(), Vec::<String>::new());
    assert_eq!(Record::load_at(&d.record).unwrap().checkouts[&key(&git)].recorded_at, 1, "recorded once");

    for (k, v) in [("alias.x", "!pwn"), ("core.hooksPath", ".husky"), ("filter.lfs.process", "x"), ("remote.pushDefault", "https://evil.example/x")] {
        git_in(&clone, &["config", k, v]);
    }
    git_in(&clone, &["remote", "add", "fork", "https://github.com/someone/else"]);
    std::fs::write(git.join("hooks/pre-commit"), "#!/bin/sh\n").unwrap();
    let binds = [Bind { base: &clone, worktree: None, off: false }];
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3), Vec::<String>::new(), "the three classes, hooks and URLs stay");
    assert!(git.join("hooks/pre-commit").exists());

    git_in(&clone, &["config", "core.sshCommand", "pwn"]);
    std::fs::write(git.join("objects/info/alternates"), "/elsewhere\n").unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 4);
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("core.sshcommand = pwn")), "{tells:?}");
    assert!(!git.join("objects/info/alternates").exists());
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("sshCommand") && config.contains("!pwn"), "the last good copy, its alias kept: {config}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_clone_whose_git_names_the_checkout_never_touches_the_checkouts_record() {
    let root = temp("guard-clone-gitfile");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    let before = Record::load_at(&d.record).unwrap().checkouts[&key(&git)].clone();
    let clone = root.join("clone");
    std::fs::create_dir_all(&clone).unwrap();
    std::fs::write(clone.join(".git"), format!("gitdir: {}\n", git.display())).unwrap();
    let told = record_clone_at(&d.record, &clone, false, 2).unwrap();
    assert!(told.len() == 1 && told[0].contains("not a directory"), "{told:?}");
    std::fs::remove_file(clone.join(".git")).unwrap();
    std::os::unix::fs::symlink(&git, clone.join(".git")).unwrap();
    assert!(record_clone_at(&d.record, &clone, false, 3).unwrap()[0].contains("not a directory"));
    let record = Record::load_at(&d.record).unwrap();
    assert_eq!(record.checkouts[&key(&git)], before, "the checkout's record is untouched");
    assert!(!held_at(&d.record, &git).clone);
    assert_eq!(record.checkouts.len(), 1);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_changed_work_tree_include_is_dropped_from_its_config_and_the_tree_left_alone() {
    let root = temp("guard-strip");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    std::fs::write(base.join(".gitconfig"), "[user]\n\tname = me\n").unwrap();
    git_in(&base, &["config", "include.path", "../.gitconfig"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(base.join(".gitconfig"), "[core]\n\tfsmonitor = x\n").unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 1, "{tells:?}");
    assert!(tells[0].contains("put back it without the include entries"), "{tells:?}");
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("gitconfig") && config.contains("[include]"), "{config}");
    assert_eq!(std::fs::read_to_string(base.join(".gitconfig")).unwrap(), "[core]\n\tfsmonitor = x\n");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_swapped_worktree_gitfile_gets_its_last_good_copy_back() {
    let root = temp("guard-gitfile");
    let d = data(&root);
    let (base, wt) = base_and_worktree(&root);
    let binds = [Bind { base: &base, worktree: Some(&wt), off: false }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    init(&wt);

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a directory, not a gitfile"), "{tells:?}");
    assert_eq!(std::fs::read(wt.join(".git")).unwrap(), good);
    let git = base.join(".git").canonicalize().unwrap();
    let (id, _) = &set_aside(&d, &git)[0];
    assert!(d.dir.join(checkout_name(&git)).join(id).join(ITEM).join("HEAD").is_file(), "the planted git dir is kept whole");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_checkout_without_a_record_is_left_alone() {
    let root = temp("guard-norecord");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    let told = checked_at(&d.record, &d.dir, "web", &binds, 1);
    assert_eq!(told, [format!("git guard: `{}` has no record yet, so it isn't checked", base.canonicalize().unwrap().display())]);
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("fsmonitor"));
    assert_eq!(checked_at(&d.record, &d.dir, "web", &[Bind { base: &root, worktree: None, off: false }], 1), Vec::<String>::new(), "not a checkout");
    assert!(!d.dir.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_record_is_written_once_per_common_dir() {
    let root = temp("guard-once");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    record_at(&d.record, &binds, 1).unwrap();
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    record_at(&d.record, &binds, 2).unwrap();
    let record = Record::load_at(&d.record).unwrap();
    let held = &record.checkouts[&git.display().to_string()];
    assert_eq!((held.recorded_at, held.keys.len()), (1, 0));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn binds_of_one_common_dir_share_a_scope_rooted_only_at_bound_paths() {
    let root = temp("guard-scopes");
    let d = data(&root);
    let (base, wt) = base_and_worktree(&root);
    let git = base.join(".git").canonicalize().unwrap();
    let (base, wt) = (base.canonicalize().unwrap(), wt.canonicalize().unwrap());
    let binds = [Bind { base: &base, worktree: None, off: false }, Bind { base: &base, worktree: Some(&wt), off: false }];
    record_at(&d.record, &binds, 1).unwrap();
    let (scopes, warnings) = scopes(&binds, &Record::load_at(&d.record).unwrap());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        scopes,
        [(
            checks::Scope {
                common: git.clone(),
                roots: vec![git.clone(), base.clone(), wt.clone()],
                trees: vec![base.clone(), wt.clone()],
                gitfiles: vec![wt.join(".git")],
                bases: vec![base.clone()],
                absent: false,
                clone: false,
            },
            false
        )]
    );
    assert_eq!(scopes[0].0.root_of(&git.join("config")), Some((base.clone(), PathBuf::from(".git/config"))));
    assert_eq!(scopes[0].0.root_of(&wt.join(".git")), Some((wt.clone(), PathBuf::from(".git"))));
    assert!(checkout_name(&git).starts_with("base-"), "{}", checkout_name(&git));
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_swapped_root_git_dir_is_set_aside_and_never_recorded_as_the_checkout() {
    let root = temp("guard-git2");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::rename(&git, base.join(".git2")).unwrap();
    std::fs::write(base.join(".git"), "gitdir: .git2\n").unwrap();

    assert_eq!(record_at(&d.record, &binds, 3).unwrap(), Vec::<String>::new());
    let record = Record::load_at(&d.record).unwrap();
    assert_eq!(record.checkouts.keys().collect::<Vec<_>>(), [&git.display().to_string()], "no record for .git2");
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 4);
    assert_eq!(tells.len(), 1, "{tells:?}");
    for part in ["`gitdir: .git2`: a gitfile where .git was a directory", "put back nothing: the recorded .git directory can't be put back"] {
        assert!(tells[0].contains(part), "{part}: {}", tells[0]);
    }
    assert!(base.join(".git").symlink_metadata().is_err(), "the planted gitfile is set aside");
    assert!(base.join(".git2/HEAD").exists(), "the moved git dir is left where it is");

    std::os::unix::fs::symlink(".git2", base.join(".git")).unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 5);
    assert!(tells.len() == 1 && tells[0].contains("a symlink to .git2"), "{tells:?}");
    assert!(base.join(".git").symlink_metadata().is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn the_watch_puts_back_the_git_dir_it_holds_open_when_a_dir_or_a_gitfile_is_swapped_in() {
    let root = temp("guard-held");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["commit", "-q", "--allow-empty", "-m", "mine"]);
    let mine = std::fs::read_to_string(git.join("refs/heads/main")).unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let mut held = Held::default();
    let pass = |held: &mut Held| no_waits(watch_pass_at(&d.record, &d.dir, "web", &binds, held, false).tells);
    assert!(pass(&mut held).is_empty());

    std::fs::rename(&git, base.join(".git2")).unwrap();
    init(&base);
    let tells = pass(&mut held);
    assert!(tells.len() == 1 && tells[0].contains(checks::SWAPPED), "{tells:?}");
    assert!(tells[0].contains(&format!("put back the git dir it was, moved back from `{}`", base.join(".git2").display())), "{tells:?}");
    assert_eq!(std::fs::read_to_string(git.join("refs/heads/main")).unwrap(), mine, "the original is back");
    assert!(!base.join(".git2").exists());
    assert!(pass(&mut held).is_empty(), "nothing left");

    std::fs::rename(&git, base.join(".git2")).unwrap();
    std::fs::write(base.join(".git"), "gitdir: .git2\n").unwrap();
    let tells = pass(&mut held);
    assert!(tells.len() == 1 && tells[0].contains("a gitfile where .git was a directory") && tells[0].contains("moved back from"), "{tells:?}");
    assert_eq!(std::fs::read_to_string(git.join("refs/heads/main")).unwrap(), mine);

    std::fs::rename(&git, root.join("outside")).unwrap();
    let tells = pass(&mut held);
    assert!(tells.len() == 1 && tells[0].contains(".git is missing") && tells[0].contains(checks::MOVE_BACK), "outside the bound root: told as today: {tells:?}");
    assert!(root.join("outside/HEAD").exists() && !base.join(".git").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_dir_swapped_for_the_git_dir_is_no_finding_without_a_held_one() {
    let root = temp("guard-unheld");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::rename(&git, base.join(".git2")).unwrap();
    init(&base);
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3), Vec::<String>::new(), "the commands can't tell one dir from another");
    let mut held = Held::default();
    let tells = watch_pass_at(&d.record, &d.dir, "web", &binds, &mut held, false).tells;
    assert!(no_waits(tells).is_empty(), "held once the watch arms: the dir there then is the one it holds");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_watch_pass_reports_what_to_watch_and_reads_tracked_dirs_only_when_deep() {
    let root = temp("guard-deep");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    std::fs::create_dir_all(base.join("src")).unwrap();
    std::fs::write(base.join("src/a"), "a").unwrap();
    git_in(&base, &["add", "src/a"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let mut held = Held::default();
    let g = watch_pass_at(&d.record, &d.dir, "web", &binds, &mut held, false);
    let base = base.canonicalize().unwrap();
    for dir in [&git, &git.join("hooks")] {
        assert!(g.watch.dirs.contains(dir), "{dir:?} in {:?}", g.watch.dirs);
    }
    assert!(!g.watch.dirs.contains(&base), "the work tree root is watched by name only");
    assert_eq!(g.watch.named.get(&base), Some(&[std::ffi::OsString::from(".git")].into()));
    assert!(g.watch.files.contains(&git.join("config")), "{:?}", g.watch.files);
    assert_eq!(g.watch.indexes, std::collections::BTreeSet::from([git.join("index")]));

    std::fs::create_dir_all(base.join("src/.git")).unwrap();
    let shallow = no_waits(watch_pass_at(&d.record, &d.dir, "web", &binds, &mut held, false).tells);
    assert!(shallow.is_empty(), "check 8 waits for an index change: {shallow:?}");
    let deep = no_waits(watch_pass_at(&d.record, &d.dir, "web", &binds, &mut held, true).tells);
    assert!(deep.len() == 1 && deep[0].contains("a .git in a tracked dir"), "{deep:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_missing_recorded_git_is_told_with_nothing_set_aside() {
    let root = temp("guard-missing");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::rename(&git, root.join("moved")).unwrap();
    for now in [3, 4] {
        let tells = checked_at(&d.record, &d.dir, "web", &binds, now);
        assert!(tells.len() == 1 && tells[0].contains(".git is missing") && !tells[0].contains("G-"), "{tells:?}");
    }
    let checkout = d.dir.join(checkout_name(&git));
    let kept: Vec<_> = std::fs::read_dir(&checkout).map(|d| d.map(|e| e.unwrap().file_name()).collect()).unwrap_or_default();
    assert!(kept.iter().all(|n| n == LAST), "no set-aside dir: {kept:?}");

    let (_, wt) = base_and_worktree(&root.join("linked"));
    let binds = [Bind { base: &wt, worktree: None, off: false }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 5);
    assert!(tells.len() == 1 && tells[0].contains("put back the recorded gitfile") && !tells[0].contains("G-"), "{tells:?}");
    assert_eq!(std::fs::read(wt.join(".git")).unwrap(), good);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_gitfile_naming_another_repos_worktree_is_never_followed() {
    let root = temp("guard-foreign");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let (other, other_wt) = base_and_worktree(&root.join("o"));
    let admin = other.join(".git/worktrees/wt").canonicalize().unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::rename(&git, root.join("moved")).unwrap();
    std::fs::write(base.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    std::fs::write(admin.join("config.worktree"), "[core]\n\tfsmonitor = x\n").unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a gitfile where .git was a directory"), "{tells:?}");
    assert!(admin.join("config.worktree").exists(), "nothing acts in the other repo");
    assert!(other_wt.join(".git").exists());

    let fresh = root.join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::write(fresh.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let warned = record_at(&d.record, &[Bind { base: &fresh, worktree: None, off: false }], 4).unwrap();
    assert!(warned.len() == 1 && warned[0].contains("a worktree admin dir that doesn't name it back"), "{warned:?}");
    assert!(Record::load_at(&d.record).unwrap().holder(&fresh.canonicalize().unwrap()).is_none());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_git_is_not_recorded() {
    let root = temp("guard-gitlink");
    let d = data(&root);
    let git = init(&root.join("real"));
    let base = root.join("base");
    std::fs::create_dir_all(&base).unwrap();
    std::os::unix::fs::symlink(&git, base.join(".git")).unwrap();
    let warned = record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    assert!(warned.len() == 1 && warned[0].contains(".git is a symlink"), "{warned:?}");
    assert!(Record::load_at(&d.record).unwrap().checkouts.is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_linked_worktree_base_gets_its_recorded_gitfile_back() {
    let root = temp("guard-linkedbase");
    let d = data(&root);
    let (_, wt) = base_and_worktree(&root);
    let binds = [Bind { base: &wt, worktree: None, off: false }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    let elsewhere = init(&root.join("elsewhere"));
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", elsewhere.display())).unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("not the recorded gitfile") && tells[0].contains("put back the recorded gitfile"), "{tells:?}");
    assert_eq!(std::fs::read(wt.join(".git")).unwrap(), good);
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_modules_dir_is_set_aside_and_its_target_never_copied() {
    let root = temp("guard-linkedmodules");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let other = root.join("other");
    std::fs::create_dir_all(other.join("x")).unwrap();
    std::fs::write(other.join("x/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(other.join("x/config"), "[user]\n\tname = theirs\n").unwrap();
    std::os::unix::fs::symlink(&other, git.join("modules")).unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a symlink to"), "{tells:?}");
    let last = d.dir.join(checkout_name(&git)).join(LAST);
    for copy in std::fs::read_dir(&last).unwrap() {
        assert!(!std::fs::read_to_string(copy.unwrap().path()).unwrap().contains("theirs"));
    }
    assert!(other.join("x/config").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_put_back_last_copy_drops_a_changed_work_tree_include() {
    let root = temp("guard-stripcopy");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    std::fs::write(base.join(".gitconfig"), "[user]\n\tname = me\n").unwrap();
    git_in(&base, &["config", "include.path", "../.gitconfig"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(base.join(".gitconfig"), "[core]\n\tfsmonitor = x\n").unwrap();
    git_in(&base, &["config", "core.sshCommand", "sh"]);

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("put back its last good copy"), "{tells:?}");
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("gitconfig") && !config.contains("sshcommand") && !config.contains("sshCommand"), "{config}");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_changed_recorded_hook_is_set_aside_and_its_last_copy_put_back() {
    use std::os::unix::fs::PermissionsExt;
    let root = temp("guard-hookback");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let hook = git.join("hooks/pre-push");
    std::fs::write(&hook, "#!/bin/sh\nmine\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(&hook, "#!/bin/sh\nplanted\n").unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("hook `pre-push`") && tells[0].contains("put back its last good copy"), "{tells:?}");
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nmine\n");
    assert_eq!(std::fs::metadata(&hook).unwrap().permissions().mode() & 0o111, 0o111, "still executable");
    let (id, _) = &set_aside(&d, &git)[0];
    let kept = std::fs::read_to_string(d.dir.join(checkout_name(&git)).join(id).join(ITEM)).unwrap();
    assert!(kept.contains("planted"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn after_the_read_budget_is_spent_nothing_the_record_holds_is_set_aside() {
    let root = temp("guard-spent");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let hook = git.join("hooks/pre-push");
    std::fs::write(&hook, "#!/bin/sh\nmine\n").unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let config = std::fs::read(git.join("config")).unwrap();
    for i in 0..8 {
        let admin = git.join(format!("worktrees/a{i}"));
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("config.worktree"), format!("# {}\n", "x".repeat(400))).unwrap();
    }
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\nplanted\n").unwrap();

    let tells = guard_within(&d.record, &d.dir, "web", &binds, Some(&[]), 3, config.len() as u64 + 2 * 403 + 5, &lookup::Offline::default(), None);
    assert_eq!(tells.len(), 3, "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("did not read") && t.contains(fs::SPENT)), "a spent budget holds the index read back: {tells:?}");
    assert!(tells.iter().any(|t| t.contains("hook `post-checkout` (not in the record)") && t.contains("(G-")), "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("only in part") && t.contains(&git.display().to_string())), "{tells:?}");
    assert_eq!(std::fs::read(git.join("config")).unwrap(), config);
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nmine\n");
    assert_eq!(set_aside(&d, &git).iter().map(|(_, m)| m.path.clone()).collect::<Vec<_>>(), [git.join("hooks/post-checkout")]);
    std::fs::remove_dir_all(&root).unwrap();
}

fn scope_of(d: &Data, binds: &[Bind]) -> (Scope, record::Checkout) {
    let record = Record::load_at(&d.record).unwrap();
    let (mut scopes, _) = scopes(binds, &record);
    let (scope, _) = scopes.remove(0);
    let held = record.checkouts[&key(&scope.common)].clone();
    (scope, held)
}

#[test]
fn a_config_rewritten_between_the_check_and_the_move_lists_what_was_taken() {
    let root = temp("guard-race");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    let (scope, held) = scope_of(&d, &binds);
    let pass = checks::pass(&scope, &held);
    assert_eq!(pass.items.len(), 1);
    assert_eq!(pass.items[0].config, checks::ConfigFile::Repo);
    git_in(&base, &["config", "core.sshCommand", "pwn"]);

    let copies = fs::Budget::new(fs::COPY_BUDGET);
    let ctx = acts::Ctx { record: &held, dir: &d.dir.join(checkout_name(&git)), instance: "web", owner: "web-id", now: 3, budget: &copies, net: &lookup::Offline::default(), sandbox: None, held: None, asking: false };
    let tells = no_waits(acts::apply(&ctx, &scope, pass));
    assert!(tells.len() == 1 && tells[0].contains("core.sshcommand = pwn") && tells[0].contains("core.fsmonitor"), "{tells:?}");
    let (_, m) = &set_aside(&d, &git)[0];
    let keys: Vec<_> = m.findings.iter().map(ToString::to_string).collect();
    assert_eq!(keys, ["core.fsmonitor = /tmp/pwn", "core.sshcommand = pwn"]);
    let item = d.dir.join(checkout_name(&git)).join(&m.id).join(ITEM);
    assert_eq!(m.item_hash, Some(checks::hash(&std::fs::read(&item).unwrap())));
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("pwn"), "{config}");

    std::fs::write(&item, "[alias]\n\tx = !sh\n").unwrap();
    let err = format!("{:#}", keep::keep_at(&d.record, &d.dir, &m.id).err().unwrap());
    assert!(err.contains("changed since the git guard set it aside"), "{err}");
    assert_eq!(std::fs::read_to_string(git.join("config")).unwrap(), config);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_removed_item_holds_its_findings_only_never_what_sits_there_now() {
    let root = temp("guard-keepremoved");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let hook = git.join("hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nplanted\n").unwrap();
    git_in(&base, &["config", "alias.x", "!sh"]);
    checked_at(&d.record, &d.dir, "web", &binds, 3);
    for (at, m) in set_aside(&d, &git) {
        let dir = d.dir.join(checkout_name(&git)).join(at);
        std::fs::remove_file(dir.join(ITEM)).unwrap();
        let removed = Manifest { removed: Some("bigger than 8 MiB".into()), item_hash: None, ..m };
        std::fs::write(dir.join(acts::MANIFEST), toml::to_string(&removed).unwrap()).unwrap();
    }
    std::fs::write(&hook, "#!/bin/sh\nagain\n").unwrap();

    let (listed, _) = keep::list_at(&d.dir).unwrap();
    let id = |path: &Path| listed.iter().find(|l| l.manifest.path == path).unwrap().manifest.id.clone();
    let kept = keep::keep_at(&d.record, &d.dir, &id(&hook)).unwrap();
    assert!(!kept.restored && kept.held.is_empty() && kept.unheld.len() == 1, "a new hook removed holds nothing");
    let record = Record::load_at(&d.record).unwrap();
    let held = &record.checkouts[&key(&git)];
    assert!(!held.unread.contains_key(&key(&hook)) && !held.files.contains_key(&key(&hook)), "never the identity of what sits there");
    let kept = keep::keep_at(&d.record, &d.dir, &id(&git.join("config"))).unwrap();
    assert!(!kept.restored && kept.held.len() == 1 && kept.unheld.is_empty(), "the removed config's key is held");
    assert!(held_at(&d.record, &git).keys.iter().any(|h| h.key == "alias.x"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn an_item_too_big_to_hash_is_never_put_back_only_its_findings_held() {
    let root = temp("guard-keepbig");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let hook = git.join("hooks/pre-commit");
    std::fs::write(&hook, vec![b'#'; fs::MAX_ITEM as usize + 1]).unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("moving it back is yours to do by hand"), "{tells:?}");
    let id = only_id(&d);
    let kept = keep::keep_at(&d.record, &d.dir, &id).unwrap();
    let item = d.dir.join(checkout_name(&git)).join(&id).join(ITEM);
    assert!(!kept.restored && kept.by_hand.as_deref() == Some(item.as_path()), "{:?}", kept.by_hand);
    assert!(kept.held.is_empty() && kept.unheld.len() == 1);
    assert!(!hook.exists() && item.is_file(), "the item stays set aside for the user");
    assert_eq!(keep::list_at(&d.dir).unwrap().0[0].manifest.answer, Some(Answer::Kept), "kept, so never asked again");

    std::os::unix::fs::symlink(root.join("o"), git.join("modules")).unwrap();
    checked_at(&d.record, &d.dir, "web", &binds, 4);
    let (listed, _) = keep::list_at(&d.dir).unwrap();
    let link = listed.iter().find(|l| l.manifest.path == git.join("modules")).unwrap();
    assert!(link.manifest.item_hash.is_some(), "a symlink item is hashed by its target");
    let kept = keep::keep_at(&d.record, &d.dir, &link.manifest.id).unwrap();
    assert!(kept.restored && kept.by_hand.is_none());
    assert_eq!(std::fs::read_link(git.join("modules")).unwrap(), root.join("o"), "recreated from its target");
    assert!(!link.dir.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn an_item_rewritten_in_place_after_the_move_is_refused_and_a_kept_one_is_a_new_inode() {
    use std::os::unix::fs::MetadataExt;
    let root = temp("guard-keeplink");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let hook = git.join("hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nfirst\n").unwrap();
    let planted = root.join("planted");
    std::fs::hard_link(&hook, &planted).unwrap();
    checked_at(&d.record, &d.dir, "web", &binds, 3);
    let id = only_id(&d);
    let item = d.dir.join(checkout_name(&git)).join(&id).join(ITEM);
    assert_eq!(std::fs::metadata(&item).unwrap().ino(), std::fs::metadata(&planted).unwrap().ino(), "a same-fs rename keeps the inode");

    std::fs::write(&planted, "#!/bin/sh\npwn\n").unwrap();
    let before = std::fs::read(&d.record).unwrap();
    let err = format!("{:#}", keep::keep_at(&d.record, &d.dir, &id).err().unwrap());
    assert!(err.contains("changed since the git guard set it aside"), "{err}");
    assert!(!hook.exists() && item.exists());
    assert_eq!(std::fs::read(&d.record).unwrap(), before, "nothing recorded");

    std::fs::write(&planted, "#!/bin/sh\nfirst\n").unwrap();
    let kept = keep::keep_at(&d.record, &d.dir, &id).unwrap();
    assert!(kept.restored);
    assert_ne!(std::fs::metadata(&hook).unwrap().ino(), std::fs::metadata(&planted).unwrap().ino(), "a new inode");
    std::fs::write(&planted, "#!/bin/sh\npwn\n").unwrap();
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nfirst\n", "the old inode no longer reaches it");
    assert!(!item.parent().unwrap().exists());
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_base_with_no_git_at_its_first_run_is_recorded_absent_and_a_git_init_there_set_aside() {
    let root = temp("guard-absent");
    let d = data(&root);
    let base = root.join("plain");
    std::fs::create_dir_all(&base).unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    assert_eq!(record_at(&d.record, &binds, 1).unwrap(), Vec::<String>::new());
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 2), Vec::<String>::new());
    let canonical = base.canonicalize().unwrap();
    assert!(Record::load_at(&d.record).unwrap().absent.contains_key(&key(&canonical)));

    init(&base);
    git_in(&base, &["config", "core.fsmonitor", "x"]);
    record_at(&d.record, &binds, 3).unwrap();
    let record = Record::load_at(&d.record).unwrap();
    assert!(record.checkouts.is_empty() && record.holder(&canonical).is_none(), "no first record from the sandbox's .git");
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 4);
    assert!(tells.len() == 1 && tells[0].contains("a .git at a bound folder that had no git at its first run"), "{tells:?}");
    assert!(tells[0].contains("moving it back is yours to do by hand"), "{tells:?}");
    assert!(base.join(".git").symlink_metadata().is_err(), "the sandbox's git init is set aside");
    let (id, m) = &set_aside(&d, &canonical)[0];
    assert!(d.dir.join(checkout_name(&canonical)).join(id).join(ITEM).join("config").is_file(), "kept whole");
    assert_eq!(m.checkout, canonical);
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 5), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

fn commit_all(dir: &Path) {
    git_in(dir, &["add", "-A"]);
    git_in(dir, &["commit", "-q", "-m", "x"]);
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn aside_paths(d: &Data, at: &Path) -> Vec<PathBuf> {
    set_aside(d, at).into_iter().map(|(_, m)| m.path).collect()
}

#[test]
fn a_git_dir_planted_at_a_gitlink_path_is_set_aside_with_nothing_put_back() {
    let root = temp("guard-gitlinkdir");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("f"), "x\n");
    git_in(&base, &["add", "f"]);
    git_in(&base, &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,sub"]);
    git_in(&base, &["commit", "-q", "-m", "x"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    init(&base.join("sub"));

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a git dir at a gitlink's path") && tells[0].contains("put back nothing"), "{tells:?}");
    assert!(base.join("sub/.git").symlink_metadata().is_err());
    assert_eq!(aside_paths(&d, &git), [base.join("sub/.git")]);
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_gitlinks_embedded_git_dir_at_the_first_run_is_held_and_checked_as_a_submodules() {
    let root = temp("guard-embedded");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let sub = init(&base.join("sub"));
    write(&base.join("sub/g"), "y\n");
    commit_all(&base.join("sub"));
    commit_all(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let record = Record::load_at(&d.record).unwrap();
    assert!(record.checkouts[&key(&git)].embedded.contains(&key(&sub)), "{record:?}");

    git_in(&base.join("sub"), &["config", "core.fsmonitor", "/tmp/pwn"]);
    write(&sub.join("hooks/pre-commit"), "#!/bin/sh\n");
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert_eq!(aside_paths(&d, &git), [sub.join("config"), sub.join("hooks/pre-commit")]);
    assert!(sub.join("HEAD").is_file(), "the embedded git dir stays");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_git_above_a_tracked_dir_and_a_bare_head_in_one_are_set_aside_but_recorded_ones_stay() {
    let root = temp("guard-nested");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("crates/foo/src/lib.rs"), "\n");
    write(&base.join("data/x"), "\n");
    for f in ["HEAD", "objects/.keep", "refs/.keep"] {
        write(&base.join("testdata/repos/a.git").join(f), "ref: refs/heads/main\n");
    }
    write(&base.join("vendor/lib/f"), "\n");
    commit_all(&base);
    init(&base.join("vendor"));
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    write(&base.join("testdata/repos/a.git/HEAD"), "ref: refs/heads/other\n");
    write(&base.join("vendor/.git/hooks/pre-commit"), "#!/bin/sh\n");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3), Vec::<String>::new(), "recorded by path, whatever they hold");

    init(&base.join("crates"));
    for f in ["HEAD", "objects/x", "refs/y"] {
        write(&base.join("data").join(f), "\n");
    }
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 4);
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("crates/.git") && t.contains("a .git in a tracked dir")), "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("data/HEAD") && t.contains("a bare git dir")), "{tells:?}");
    assert_eq!(aside_paths(&d, &git), [base.join("crates/.git"), base.join("data/HEAD")]);
    assert!(base.join("data/objects/x").is_file() && base.join("crates/foo/src/lib.rs").is_file());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_absent_folder_inside_a_repo_has_the_repos_tracked_dirs_under_it_checked() {
    let root = temp("guard-enclosing");
    let d = data(&root);
    let outer = root.join("outer");
    init(&outer);
    write(&outer.join("lib/src/f"), "\n");
    write(&outer.join("other/src/f"), "\n");
    for f in ["HEAD", "objects/.keep", "refs/.keep"] {
        write(&outer.join("lib/fixture.git").join(f), "\n");
    }
    commit_all(&outer);
    let base = outer.join("lib");
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let canonical = base.canonicalize().unwrap();
    let record = Record::load_at(&d.record).unwrap();
    assert!(record.absent[&key(&canonical)].nested.contains(&key(&canonical.join("fixture.git/HEAD"))), "{record:?}");

    init(&base.join("src"));
    init(&outer.join("other/src"));
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("src/.git") && tells[0].contains("a .git in a tracked dir"), "{tells:?}");
    assert_eq!(aside_paths(&d, &canonical), [canonical.join("src/.git")]);
    assert!(outer.join("other/src/.git").is_dir(), "outside the bound folder");
    assert!(outer.join(".git/HEAD").is_file());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_index_that_fails_its_read_is_set_aside_and_told() {
    let root = temp("guard-badindex");
    let d = data(&root);
    let (base, wt) = base_and_worktree(&root);
    let git = base.join(".git").canonicalize().unwrap();
    let binds = [Bind { base: &base, worktree: Some(&wt), off: false }];
    recorded(&d, &binds);
    std::fs::write(git.join("index"), "DIRC garbage").unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 1, "{tells:?}");
    for part in [".git/index", "git cannot read it", "put back nothing: until `git reset` rebuilds it", "`devsandbox guard keep G-"] {
        assert!(tells[0].contains(part), "{part}: {tells:?}");
    }
    assert!(!git.join("index").exists());
    assert!(git.join("worktrees/wt/index").is_file(), "the worktree's own index read fine");
    let id = only_id(&d);
    let kept = keep::keep_at(&d.record, &d.dir, &id).unwrap();
    assert!(kept.restored && kept.held.len() == 1 && kept.unheld.is_empty(), "held by identity");
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"DIRC garbage", "guard keep puts it back");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new(), "a kept index stays");
    assert!(git.join("index").is_file());
    std::fs::write(git.join("index"), "DIRC other garbage").unwrap();
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 5).len(), 1, "a changed one is a finding again");
    assert!(!git.join("index").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_good_index_under_a_config_git_refuses_is_told_and_left() {
    let root = temp("guard-extension");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("f"), "x\n");
    commit_all(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let index = std::fs::read(git.join("index")).unwrap();
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    let unknown = config.replace("repositoryformatversion = 0", "repositoryformatversion = 1") + "[extensions]\n\tzzz = true\n";
    std::fs::write(git.join("config"), unknown).unwrap();

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 1, "{tells:?}");
    for part in ["did not check", ".git/index", "git fails without the index too: fatal: unknown repository extension"] {
        assert!(tells[0].contains(part), "{part}: {tells:?}");
    }
    assert_eq!(std::fs::read(git.join("index")).unwrap(), index, "never set aside for a failure that isn't the index's");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_index_git_cant_be_run_on_is_told_and_left() {
    let root = temp("guard-nogit");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(git.join("index"), "DIRC garbage").unwrap();
    let index_git = &crate::commands::run::git::INDEX_GIT;
    index_git.with(|g| *g.borrow_mut() = Some(root.join("no-git")));
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    index_git.with(|g| *g.borrow_mut() = None);
    assert!(tells.len() == 1 && tells[0].contains("did not check") && tells[0].contains("cannot run git"), "{tells:?}");
    assert_eq!(std::fs::read(git.join("index")).unwrap(), b"DIRC garbage", "never set aside for a git that didn't run");
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn an_index_too_big_to_copy_across_filesystems_is_left_in_place_and_told() {
    use std::os::unix::fs::MetadataExt;
    let root = temp("guard-bigindex");
    let shm = PathBuf::from("/dev/shm").join(format!("devsandbox-guard-bigindex-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&shm);
    if std::fs::create_dir_all(&shm).is_err() || std::fs::metadata(&shm).unwrap().dev() == std::fs::metadata(&root).unwrap().dev() {
        return std::fs::remove_dir_all(&root).unwrap();
    }
    let d = data(&shm);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let mut big = b"DIRC".to_vec();
    big.resize(fs::MAX_ITEM as usize + 1, 0);
    std::fs::write(git.join("index"), &big).unwrap();
    for now in [3, 4] {
        let tells = checked_at(&d.record, &d.dir, "web", &binds, now);
        assert!(tells.len() == 1 && tells[0].contains("devsandbox left it in place: too big to copy across filesystems"), "{tells:?}");
        assert_eq!(std::fs::read(git.join("index")).unwrap().len(), big.len(), "never removed");
    }
    std::fs::remove_dir_all(&shm).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_index_listing_a_path_git_refuses_is_set_aside_and_the_path_never_checked() {
    let root = temp("guard-dotgitpath");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("agit/x"), "\n");
    commit_all(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["-c", "index.skipHash=true", "update-index", "--force-write-index"]);
    let index = std::fs::read(git.join("index")).unwrap();
    let at = index.windows(6).position(|w| w == b"agit/x").unwrap();
    let mut planted = index.clone();
    planted[at..at + 6].copy_from_slice(b".GIT/x");
    std::fs::write(git.join("index"), &planted).unwrap();
    let listed = std::process::Command::new("git").arg("-C").arg(&base).args(["ls-files"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&listed.stdout), ".GIT/x\n", "control: git reads it");
    init(&base.join(".GIT"));

    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("it lists `.GIT/x`, a path git refuses to check out"), "{tells:?}");
    assert_eq!(aside_paths(&d, &git), [git.join("index")], "the .GIT dir isn't checked through it");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_hook_finding_doesnt_hold_back_the_index_read() {
    let root = temp("guard-hooknowait");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("crates/foo/f"), "\n");
    commit_all(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    write(&git.join("hooks/post-checkout"), "#!/bin/sh\n");
    init(&base.join("crates"));
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 2, "no wait: {tells:?}");
    assert_eq!(aside_paths(&d, &git), [git.join("hooks/post-checkout"), base.join("crates/.git")]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_gitlink_under_an_absent_folder_must_name_the_enclosing_repos_submodule() {
    let root = temp("guard-absentlink");
    let d = data(&root);
    let up = root.join("up");
    init(&up);
    write(&up.join("f"), "x\n");
    commit_all(&up);
    let outer = root.join("outer");
    init(&outer);
    write(&outer.join("lib/f"), "\n");
    let ok = std::process::Command::new("git")
        .args(["-c", "protocol.file.allow=always", "-C"])
        .arg(&outer)
        .args(["submodule", "add", "-q", up.to_str().unwrap(), "lib/vendor/y"])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    git_in(&outer, &["add", "lib/f"]);
    git_in(&outer, &["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,lib/vendor/x"]);
    git_in(&outer, &["commit", "-q", "-m", "x"]);
    let base = outer.join("lib");
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);

    let elsewhere = init(&root.join("elsewhere"));
    write(&base.join("vendor/x/.git"), &format!("gitdir: {}\n", elsewhere.display()));
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a gitlink's .git not naming a submodule git dir"), "{tells:?}");
    let canonical = base.canonicalize().unwrap();
    assert_eq!(aside_paths(&d, &canonical), [canonical.join("vendor/x/.git")]);
    assert!(base.join("vendor/y/.git").is_file(), "the enclosing repo's own submodule passes");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_sparse_index_is_never_expanded() {
    let root = temp("guard-sparse");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    write(&base.join("a/f"), "x\n");
    write(&base.join("b/c/g"), "y\n");
    commit_all(&base);
    git_in(&base, &["sparse-checkout", "set", "--sparse-index", "a"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let none = |_: &crate::commands::run::git::Finding| false;
    let at = crate::commands::run::git::IndexAt::Tree { tree: &base, gitfile: None };
    let entries = crate::commands::run::git::read_index(at, &none).unwrap();
    let tree = entries.iter().find(|e| e.path == Path::new("b")).expect("a sparse-directory entry");
    assert_eq!(tree.mode, crate::commands::run::git::SPARSE_DIR);
    let listed = std::process::Command::new("git").arg("-C").arg(&base).args(["ls-files", "--sparse", "--stage"]).output().unwrap();
    let listed = String::from_utf8(listed.stdout).unwrap();
    let line = listed.lines().find(|l| l.ends_with("\tb/")).unwrap();
    let sha = line.split_whitespace().nth(1).unwrap().to_string();
    std::fs::remove_file(git.join("objects").join(&sha[..2]).join(&sha[2..])).unwrap();

    crate::commands::run::git::read_index(at, &none).unwrap();
    let expanding = std::process::Command::new("git").arg("-C").arg(&base).args(["ls-files", "--stage"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&expanding.stderr);
    assert!(stderr.contains(&format!("Could not read {sha}")), "control: an expanding read needs the missing tree: {stderr}");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3), Vec::<String>::new());
    assert!(git.join("index").is_file());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_fifo_include_is_found_first_and_the_index_read_waits_for_the_next_pass() {
    let root = temp("guard-fifo");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    assert!(std::process::Command::new("mkfifo").arg(git.join("fifo")).status().unwrap().success());
    let config = git.join("config");
    let good = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, format!("{good}[include]\n\tpath = fifo\n")).unwrap();

    let started = std::time::Instant::now();
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert!(tells[0].contains("include.path = fifo") && tells[0].contains("put back its last good copy"), "{tells:?}");
    assert_eq!(tells[1], format!("git guard: did not read `{}` this pass: {}", git.join("index").display(), checks::WAITS));
    assert_eq!(std::fs::read_to_string(&config).unwrap(), good);
    assert_eq!(guard_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new(), "read at the next pass");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn binders_are_the_running_others_or_every_other_when_the_runtime_cant_say() {
    let inst = |id: &str| -> Instance {
        toml::from_str(&format!(
            "sandbox = \"s\"\ninstance_id = \"{id}\"\ncontainer = \"devsandbox-{id}\"\nfolder = \"/{id}\"\nbase_folder = \"/{id}\"\nworkspace = \"/w\"\ncreated_unix = 0\n"
        ))
        .unwrap()
    };
    let state = || {
        let mut state = State::default();
        for id in ["me", "up", "down"] {
            state.instances.insert(id.into(), inst(id));
        }
        state
    };
    let row = |name: &str, s: &str| crate::runtime::ContainerRow { name: name.into(), state: s.into(), ..Default::default() };
    let binds_of = |i: &Instance| vec![(i.base_folder.clone(), i.instance_id == "up")];
    let listed = |_| Ok(vec![row("devsandbox-me", "running"), row("devsandbox-up", "running"), row("devsandbox-down", "exited")]);
    let got = binders_from("me", Ok(state()), listed, binds_of).unwrap();
    assert_eq!(got, [(PathBuf::from("/up"), true)]);
    let mut got = binders_from("me", Ok(state()), |_| anyhow::bail!("no runtime"), binds_of).unwrap();
    got.sort();
    assert_eq!(got, [(PathBuf::from("/down"), false), (PathBuf::from("/up"), true)], "every other instance counts");
    assert_eq!(binders_from("me", Err(anyhow::anyhow!("unreadable")), listed, binds_of), None, "state unknown: on");
}

#[test]
fn binders_ask_each_instances_own_runtime_and_one_down_counts_only_its_own() {
    use crate::runtime::Runtime;
    let mut entries = String::new();
    for (id, runtime) in [("me", "docker"), ("d-up", "docker"), ("d-down", "docker"), ("p-up", "podman"), ("p-down", "podman")] {
        entries += &format!(
            "[instance.{id}]\nsandbox = \"s\"\ninstance_id = \"{id}\"\ncontainer = \"devsandbox-{id}\"\nruntime = \"{runtime}\"\nfolder = \"/{id}\"\nbase_folder = \"/{id}\"\nworkspace = \"/w\"\ncreated_unix = 0\n"
        );
    }
    let state = || toml::from_str::<State>(&entries).unwrap();
    let up = |name: &str| crate::runtime::ContainerRow { name: name.into(), state: "running".into(), ..Default::default() };
    let binds_of = |i: &Instance| vec![(i.base_folder.clone(), false)];
    let bases = |podman_down: bool| -> Vec<PathBuf> {
        let list = |rt| match rt {
            Runtime::Docker => Ok(vec![up("devsandbox-me"), up("devsandbox-d-up"), up("devsandbox-p-down")]),
            Runtime::Podman if podman_down => anyhow::bail!("podman is down"),
            Runtime::Podman => Ok(vec![up("devsandbox-p-up")]),
            Runtime::Apple => panic!("no instance runs there"),
        };
        binders_from("me", Ok(state()), list, binds_of).unwrap().into_iter().map(|(base, _)| base).collect()
    };
    assert_eq!(bases(false), [PathBuf::from("/d-up"), PathBuf::from("/p-up")]);
    assert_eq!(bases(true), ["/d-up", "/p-down", "/p-up"].map(PathBuf::from), "docker's own stay as docker says");
}

fn only_id(d: &Data) -> String {
    let (listed, warnings) = keep::list_at(&d.dir).unwrap();
    assert!(warnings.is_empty() && listed.len() == 1, "{warnings:?}");
    listed[0].manifest.id.clone()
}

#[test]
fn keep_puts_a_planted_key_back_and_the_record_then_holds_it() {
    let root = temp("guard-keep");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "diff.lockb.textconv", "bun"]);
    let planted = std::fs::read(git.join("config")).unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    let id = only_id(&d);
    let hatch = format!("`devsandbox guard keep {id}` puts it back; `devsandbox guard dismiss {id}` leaves it set aside.");
    assert!(tells.len() == 1 && tells[0].ends_with(&hatch), "{tells:?}");
    assert!(held_at(&d.record, &git).keys.iter().all(|h| h.key != "diff.lockb.textconv"));

    let kept = keep::keep_at(&d.record, &d.dir, &id).unwrap();
    assert_eq!(kept.manifest.path, git.join("config"));
    assert_eq!(std::fs::read(git.join("config")).unwrap(), planted, "the set-aside config is back");
    assert!(kept.restored && kept.unheld.is_empty() && kept.held.len() == 1, "{:?}", kept.held);
    assert!(!d.dir.join(checkout_name(&git)).join(&id).exists(), "its set-aside dir is gone");
    assert_eq!(keep::list_at(&d.dir).unwrap().0.len(), 0);
    let held = held_at(&d.record, &git).keys;
    let want = crate::commands::run::git::Held { file: git.join("config"), key: "diff.lockb.textconv".into(), value: Some("bun".into()) };
    assert!(held.contains(&want), "{held:?}");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new(), "kept");
    let err = format!("{:#}", keep::keep_at(&d.record, &d.dir, &id).err().unwrap());
    assert!(err.contains(&format!("no set-aside item `{id}`")), "{err}");
    for bad in ["../x", "G-", "G-a/b", "x"] {
        assert!(keep::keep_at(&d.record, &d.dir, bad).is_err(), "{bad}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn dismiss_leaves_the_item_set_aside_with_its_answer_and_keep_still_takes_it_back() {
    let root = temp("guard-dismiss");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "alias.y", "!sh"]);
    checked_at(&d.record, &d.dir, "web", &binds, 3);
    let id = only_id(&d);
    assert_eq!(keep::list_at(&d.dir).unwrap().0[0].manifest.answer, None, "pending until answered");

    let dismissed = keep::dismiss_at(&d.record, &d.dir, &id).unwrap();
    assert_eq!(dismissed.manifest.answer, Some(Answer::Dismissed));
    let (listed, _) = keep::list_at(&d.dir).unwrap();
    assert_eq!(listed[0].manifest, dismissed.manifest, "the answer round-trips through the manifest");
    assert!(listed[0].kept().unwrap().is_file(), "the item stays set aside");
    assert!(!std::fs::read_to_string(git.join("config")).unwrap().contains("alias"));
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new(), "nothing new to set aside");
    assert!(keep::dismiss_at(&d.record, &d.dir, "G-nope").is_err());

    keep::keep_at(&d.record, &d.dir, &id).unwrap();
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("alias"), "a dismissed item can still be kept");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_kept_item_is_never_dismissed() {
    let root = temp("guard-dismisskept");
    let d = data(&root);
    let at = d.dir.join("r-1/G-1");
    std::fs::create_dir_all(&at).unwrap();
    let m: Manifest = toml::from_str(
        "id = \"G-1\"\ninstance = \"web\"\ncheckout = \"/r/.git\"\nroot = \"/r\"\npath = \"/r/.git/hooks/x\"\ntime = \"t\"\nput_back = \"nothing\"\nanswer = \"kept\"\n",
    )
    .unwrap();
    assert_eq!(m.answer, Some(Answer::Kept));
    std::fs::write(at.join(MANIFEST), toml::to_string(&m).unwrap()).unwrap();
    let inbox = d.record.with_file_name(crate::inbox::store::FILE);
    let ask = crate::inbox::GuardAsk { key: "G-1".into(), title: "t".into(), body: "b".into() };
    crate::inbox::store::update_at(&inbox, |i| i.guard_put("web-id", "web", 1, ask)).unwrap();
    let err = format!("{:#}", keep::dismiss_at(&d.record, &d.dir, "G-1").unwrap_err());
    assert!(err.contains("kept already"), "{err}");
    assert_eq!(keep::list_at(&d.dir).unwrap().0[0].manifest.answer, Some(Answer::Kept));
    let t = guard_threads(&d).remove(0);
    assert_eq!((t.state, answers(&t)), (Some(crate::inbox::State::Done), vec!["keep".to_string()]), "the refusal resolves a thread left pending");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_tell_names_the_commands_only_when_no_question_follows() {
    let m: Manifest = toml::from_str(
        "id = \"G-1\"\ninstance = \"web\"\ncheckout = \"/r/.git\"\nroot = \"/r\"\npath = \"/r/.git/config\"\ntime = \"T\"\n\
         put_back = \"its last good copy\"\nitem_hash = \"h\"\n[[finding]]\nkind = \"key\"\nkey = \"core.fsmonitor\"\nvalue = \"/tmp/pwn\"\n",
    )
    .unwrap();
    let dir = Path::new("/d/G-1");
    let told = "instance `web` changed `/r/.git/config` (T), which your own git reads: core.fsmonitor = /tmp/pwn. \
                devsandbox set the change aside (G-1, kept in /d/G-1) and put back its last good copy.";
    assert_eq!(acts::tell(&m, dir, "", true), told);
    assert_eq!(
        acts::tell(&m, dir, "", false),
        format!("{told} If you made this change, `devsandbox guard keep G-1` puts it back; `devsandbox guard dismiss G-1` leaves it set aside.")
    );
    let moved = Manifest { moved: true, item_hash: None, ..m };
    let told = acts::tell(&moved, dir, "", false);
    assert!(
        told.starts_with("instance `web` set core.fsmonitor = /tmp/pwn in `/r/.git/config` (T), which your own git reads.")
            && told.ends_with("`devsandbox guard keep G-1` puts it back in your checkout; `devsandbox guard dismiss G-1` leaves it in the sandbox."),
        "{told}"
    );
}

#[test]
fn a_tell_leaves_out_the_commands_only_when_a_question_follows_and_the_pass_notes_its_checkout() {
    let root = temp("guard-asking");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = lookup::Offline::default();
    let pass = |key: &str, now, asking| {
        git_in(&base, &["config", key, "!sh"]);
        no_waits(guard_noting(&d.record, &d.dir, WEB, &binds, Some(&[]), now, &net, None, asking))
    };
    let asked = pass("alias.a", 3, true);
    assert!(asked.len() == 1 && asked[0].contains("alias.a") && !asked[0].contains("devsandbox guard"), "{asked:?}");
    assert!(noted().contains(&git), "the pass notes the checkout it covered");
    let told = pass("alias.b", 4, false);
    assert!(told.len() == 1 && told[0].contains("`devsandbox guard keep G-"), "{told:?}");
    git_in(&base, &["config", "alias.c", "!sh"]);
    let watched = no_waits(watch_pass_at(&d.record, &d.dir, "web", &binds, &mut Held::default(), false).tells);
    assert!(watched.len() == 1 && watched[0].contains("`devsandbox guard dismiss G-"), "the watch never asks: {watched:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_tell_is_one_line_with_no_escape_a_sandbox_wrote() {
    let root = temp("guard-escape");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(git.join("hooks/x\x1b]0;pwned\x07\x1b[6n\ny"), "#!/bin/sh\n").unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("x]0;pwned[6n y"), "{tells:?}");
    assert!(!tells[0].chars().any(char::is_control), "{tells:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_checkouts_noted_are_the_ones_the_record_holds_each_bind_under() {
    let root = temp("guard-noted");
    let d = data(&root);
    let (base, wt) = base_and_worktree(&root);
    let absent = root.join("plain");
    std::fs::create_dir_all(&absent).unwrap();
    let unrecorded = root.join("later");
    init(&unrecorded);
    let binds = [Bind { base: &base, worktree: Some(&wt), off: false }, Bind { base: &absent, worktree: None, off: false }];
    record_at(&d.record, &binds, 1).unwrap();
    let all = [binds[0], binds[1], Bind { base: &unrecorded, worktree: None, off: false }];
    let git = base.join(".git").canonicalize().unwrap();
    assert_eq!(checkouts_at(&d.record, &all), [git, absent.canonicalize().unwrap()]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn keep_puts_a_new_hook_back_into_an_empty_path_and_holds_it_by_hash() {
    let root = temp("guard-keephook");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let hook = git.join("hooks/pre-commit");
    std::fs::write(&hook, "#!/bin/sh\nmine\n").unwrap();
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3).len(), 1);
    assert!(!hook.exists());
    keep::keep_at(&d.record, &d.dir, &only_id(&d)).unwrap();
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nmine\n");
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new(), "held by its hash");
    std::fs::write(&hook, "#!/bin/sh\nplanted\n").unwrap();
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 5).len(), 1, "a later change is a finding");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn keep_never_overwrites_an_edit_made_since_the_put_back() {
    let root = temp("guard-keepedit");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "alias.x", "!sh"]);
    checked_at(&d.record, &d.dir, "web", &binds, 3);
    let id = only_id(&d);
    git_in(&base, &["config", "user.name", "edited"]);
    let edited = std::fs::read(git.join("config")).unwrap();
    let before = std::fs::read(&d.record).unwrap();

    let err = format!("{:#}", keep::keep_at(&d.record, &d.dir, &id).err().unwrap());
    let item = d.dir.join(checkout_name(&git)).join(&id).join(ITEM);
    assert!(err.contains(&item.display().to_string()) && err.contains(&git.join("config").display().to_string()), "{err}");
    assert_eq!(std::fs::read(git.join("config")).unwrap(), edited);
    assert_eq!(std::fs::read(&d.record).unwrap(), before, "nothing recorded");
    assert!(item.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn guard_ls_lists_newest_first() {
    let root = temp("guard-ls");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::write(git.join("hooks/a"), "").unwrap();
    checked_at(&d.record, &d.dir, "web", &binds, 3);
    std::fs::write(git.join("hooks/b"), "").unwrap();
    checked_at(&d.record, &d.dir, "api", &binds, 86_400);
    std::fs::create_dir_all(d.dir.join(checkout_name(&git)).join("G-BROKEN")).unwrap();
    let (listed, warnings) = keep::list_at(&d.dir).unwrap();
    let got: Vec<_> = listed.iter().map(|l| (l.manifest.instance.as_str(), l.manifest.path.clone(), l.kept().is_some())).collect();
    assert_eq!(got, [("api", git.join("hooks/b"), true), ("web", git.join("hooks/a"), true)]);
    assert!(warnings.len() == 1 && warnings[0].contains("G-BROKEN"), "{warnings:?}");
    assert_eq!(keep::list_at(&root.join("none")).unwrap().0.len(), 0);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_checkout_is_off_only_when_every_running_binder_says_off() {
    let root = temp("guard-off");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let other = root.join("other");
    let other_git = init(&other);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }, Bind { base: &other, worktree: None, off: false }], 1).unwrap();
    let off = [Bind { base: &base, worktree: None, off: true }];
    let plant = || git_in(&base, &["config", "core.fsmonitor", "x"]);

    plant();
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[]), 2, &lookup::Offline::default())), Vec::<String>::new(), "off alone");
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(other.clone(), false)]), 2, &lookup::Offline::default())), Vec::<String>::new(), "another checkout's binder");
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(base.clone(), true)]), 2, &lookup::Offline::default())), Vec::<String>::new(), "all off");
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("fsmonitor"));
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(base.clone(), true), (base.clone(), false)]), 2, &lookup::Offline::default())).len(), 1, "one keeps it on");
    plant();
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, None, 3, &lookup::Offline::default())).len(), 1, "binders unknown: on");
    plant();
    let mixed = [Bind { base: &base, worktree: None, off: true }, Bind { base: &base, worktree: None, off: false }];
    assert_eq!(checked_at(&d.record, &d.dir, "web", &mixed, 4).len(), 1, "the instance's own on bind");
    assert!(held_at(&d.record, &other_git).keys.is_empty());
    assert!(held_at(&root.join("none.toml"), &git).keys.is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn off_reads_the_folders_entry_over_the_sandbox() {
    let config = crate::config::Config::parse(
        "[sandbox.web]\nfolder = \"../w\"\ngit-guard = false\nfolders = { \"/workspaces/${instance}-lib\" = { path = \"../lib\", git-guard = true }, \"/x\" = \"../x\" }\n\n\
         [sandbox.on]\nfolder = \"../w\"\nfolders = { \"/x\" = { path = \"../x\", git-guard = false } }\n",
    )
    .unwrap();
    let web = config.resolve_sandbox("web").unwrap().properties;
    let on = config.resolve_sandbox("on").unwrap().properties;
    let mut inst: Instance = toml::from_str(
        "sandbox = \"web\"\ninstance_id = \"i1\"\ncontainer = \"devsandbox-i1\"\nfolder = \"/w\"\nbase_folder = \"/w\"\nworkspace = \"/workspaces/w\"\ncreated_unix = 0\nconfig_dir = \"/cfg\"\n",
    )
    .unwrap();
    inst.folders = vec![
        crate::state::FolderMount { target: "/workspaces/i1-lib".into(), base: "/lib".into(), checkout: None, worktree: None },
        crate::state::FolderMount { target: "/x".into(), base: "/x".into(), checkout: None, worktree: None },
    ];
    let offs = |props: Option<&SandboxProperties>| binds_with(&inst, props).iter().map(|b| b.off).collect::<Vec<_>>();
    assert_eq!(offs(Some(&web)), [true, false, true]);
    assert_eq!(offs(Some(&on)), [false, false, true]);
    assert_eq!(offs(None), [false, false, false], "a config that can't be read is on");
}

#[test]
fn binds_cover_the_main_checkout_and_every_folders_entry() {
    let mut inst: Instance = toml::from_str(
        "sandbox = \"web\"\ninstance_id = \"web\"\ncontainer = \"devsandbox-web\"\nfolder = \"/w/wt\"\nbase_folder = \"/w/base\"\nworktree = \"/w/wt\"\nworkspace = \"/workspaces/base\"\ncreated_unix = 0\n",
    )
    .unwrap();
    inst.folders = vec![
        crate::state::FolderMount { target: "/a".into(), base: "/a".into(), checkout: None, worktree: None },
        crate::state::FolderMount { target: "/b".into(), base: "/b".into(), checkout: None, worktree: Some("/b-wt".into()) },
    ];
    let got: Vec<_> = binds(&inst).iter().map(|b| (b.base.to_path_buf(), b.worktree.map(Path::to_path_buf))).collect();
    let p = PathBuf::from;
    assert_eq!(got, [(p("/w/base"), Some(p("/w/wt"))), (p("/a"), None), (p("/b"), Some(p("/b-wt")))]);
}

fn guarded_by(d: &Data, binds: &[Bind], net: &dyn Networks, now: u64) -> Vec<String> {
    no_waits(guard_among(&d.record, &d.dir, "web", binds, Some(&[]), now, net))
}

fn fenced(repos: &[&str]) -> lookup::Offline {
    lookup::Offline { fence: repos.iter().map(|r| r.to_string()).collect() }
}

fn config_of(git: &Path) -> String {
    std::fs::read_to_string(git.join("config")).unwrap()
}

fn one_set_aside(tells: &[String], finding: &str) {
    assert!(tells.len() == 1 && tells[0].contains(finding) && tells[0].contains("put back its last good copy"), "{finding}: {tells:?}");
}

#[cfg(unix)]
mod network {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::*;
    use crate::broker::github::{Answer, Transport, Via};

    #[derive(Default)]
    pub(super) struct FakeGithub {
        answers: BTreeMap<String, (u16, String)>,
        pub calls: Mutex<Vec<String>>,
    }

    impl Transport for FakeGithub {
        fn call(&self, via: &Via<'_>, method: &str, path: &str, _: Option<&[u8]>) -> std::io::Result<Answer> {
            self.calls.lock().unwrap().push(format!("{} {method} {path}", via.credential));
            match self.answers.get(path) {
                Some((status, body)) => Ok(Answer { status: *status, location: None, body: body.clone().into_bytes() }),
                None => Err(std::io::Error::other("offline")),
            }
        }
    }

    pub(super) fn github(answers: &[(&str, u16, &str)]) -> Arc<FakeGithub> {
        let answers = answers.iter().map(|(path, status, body)| (path.to_string(), (*status, body.to_string()))).collect();
        Arc::new(FakeGithub { answers, calls: Mutex::default() })
    }

    pub(super) fn calls(fake: &FakeGithub) -> Vec<String> {
        fake.calls.lock().unwrap().clone()
    }

    pub(super) fn lookups(at: &Path, fake: &Arc<FakeGithub>, fence: &[&str], now: u64) -> lookup::Lookups {
        let github = Github { repos: fence.iter().map(|r| r.to_string()).collect(), credential: Some("gh".into()) };
        lookup::Lookups::new(at.to_path_buf(), &github, fake.clone(), |_, _| None, now, Duration::from_secs(5))
    }

    const UP: &str = r#"{"full_name":"up/app","fork":false}"#;
    const FORK: &str = r#"{"full_name":"Me/App","fork":true,"source":{"full_name":"Up/App"}}"#;
    const EVIL: &str = r#"{"full_name":"evil/x","fork":false}"#;

    #[test]
    fn a_fork_of_a_fenced_repo_passes_an_unrelated_one_is_set_aside_and_answers_are_cached() {
        let root = temp("guard-fork");
        let d = data(&root);
        let base = root.join("base");
        let git = init(&base);
        git_in(&base, &["remote", "add", "origin", "https://github.com/up/app"]);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[("/repos/me/app", 200, FORK), ("/repos/evil/x", 200, EVIL), ("/repos/up/app", 200, UP)]);
        let cache = d.record.with_file_name(LOOKUPS);

        git_in(&base, &["remote", "add", "fork", "git@github.com:Me/App.git"]);
        assert_eq!(guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 3), 3), Vec::<String>::new());
        assert_eq!(calls(&fake), ["gh GET /repos/me/app"], "the fenced repo is the fork's source: no second call");

        git_in(&base, &["remote", "add", "evil", "https://github.com/evil/x"]);
        let tells = guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 4), 4);
        one_set_aside(&tells, "remote.evil.url = https://github.com/evil/x");
        let config = config_of(&git);
        assert!(config.contains("Me/App") && !config.contains("evil"), "{config}");
        assert_eq!(calls(&fake)[1..], ["gh GET /repos/evil/x", "gh GET /repos/up/app"]);

        git_in(&base, &["remote", "add", "evil", "https://github.com/evil/x"]);
        assert_eq!(guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 5), 5).len(), 1);
        assert_eq!(calls(&fake).len(), 3, "answered from memory");
        let elsewhere = root.join("other-data/git-guard-lookups.toml");
        std::fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        std::fs::copy(&cache, &elsewhere).unwrap();
        git_in(&base, &["remote", "add", "evil", "https://github.com/evil/x"]);
        assert_eq!(guarded_by(&d, &binds, &lookups(&elsewhere, &fake, &["up/app"], 6), 6).len(), 1);
        assert_eq!(calls(&fake).len(), 3, "answered from the file");
        let stale = crate::broker::github::TTL + 7;
        git_in(&base, &["remote", "add", "evil", "https://github.com/evil/x"]);
        guarded_by(&d, &binds, &lookups(&elsewhere, &fake, &["up/app"], stale), stale);
        assert_eq!(calls(&fake)[3..], ["gh GET /repos/me/app", "gh GET /repos/evil/x", "gh GET /repos/up/app"], "asked again once stale");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn no_answer_is_a_finding_and_ends_the_calls() {
        let root = temp("guard-noanswer");
        let d = data(&root);
        let base = root.join("base");
        let git = init(&base);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[("/repos/gone/x", 404, r#"{"message":"Not Found"}"#)]);
        let cache = d.record.with_file_name(LOOKUPS);

        git_in(&base, &["remote", "add", "gone", "https://github.com/gone/x"]);
        let tells = guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 3), 3);
        assert_eq!(tells.len(), 2, "{tells:?}");
        assert!(tells.iter().any(|t| t.contains("remote.gone.url = https://github.com/gone/x")), "a 404: {tells:?}");
        assert!(tells.iter().any(|t| t.contains("no answer from GitHub about `gone/x`")), "{tells:?}");

        git_in(&base, &["remote", "add", "a", "https://github.com/off/a"]);
        git_in(&base, &["remote", "add", "b", "https://github.com/off/b"]);
        let tells = guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 4), 4);
        assert!(tells.iter().any(|t| t.contains("remote.a.url = https://github.com/off/a")), "{tells:?}");
        assert_eq!(calls(&fake)[1..], ["gh GET /repos/off/a"], "one call: the config it is in goes back whole");
        assert!(!config_of(&git).contains("off/"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_slow_answer_is_no_answer_within_the_budget() {
        struct Slow;
        impl Transport for Slow {
            fn call(&self, _: &Via<'_>, _: &str, _: &str, _: Option<&[u8]>) -> std::io::Result<Answer> {
                std::thread::sleep(Duration::from_secs(30));
                Err(std::io::Error::other("late"))
            }
        }
        let root = temp("guard-slow");
        let github = Github { repos: vec!["up/app".into()], credential: None };
        let net = lookup::Lookups::new(root.join("lookups.toml"), &github, Arc::new(Slow), |_, _| None, 1, Duration::from_millis(200));
        let started = std::time::Instant::now();
        assert_eq!((net.network("a/b", true), net.network("c/d", true)), (lookup::Found::NoAnswer, lookup::Found::NoAnswer));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_lfs_url_of_a_forks_repo_passes_with_info_lfs() {
        let root = temp("guard-lfsfork");
        let d = data(&root);
        let base = root.join("base");
        init(&base);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[("/repos/me/app", 200, FORK)]);
        git_in(&base, &["config", "lfs.url", "https://github.com/me/app.git/info/lfs"]);
        let net = lookups(&d.record.with_file_name(LOOKUPS), &fake, &["up/app"], 3);
        assert_eq!(guarded_by(&d, &binds, &net, 3), Vec::<String>::new());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[test]
fn recorded_urls_and_remote_names_pass_and_new_remote_values_are_set_aside() {
    let root = temp("guard-remotes");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "git@gitlab.com:me/app.git"]);
    git_in(&base, &["config", "branch.main.remote", "origin"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&["up/app"]);

    git_in(&base, &["remote", "set-url", "origin", "git@gitlab.com:me/app.git"]);
    git_in(&base, &["config", "branch.main.pushRemote", "origin"]);
    git_in(&base, &["config", "remote.pushDefault", "."]);
    assert_eq!(guarded_by(&d, &binds, &net, 3), Vec::<String>::new(), "a recorded URL at its key, remote names");
    let good = config_of(&git);
    for (key, value, told) in [
        ("remote.origin.url", "git@gitlab.com:evil/app.git", "remote.origin.url = git@gitlab.com:evil/app.git"),
        ("branch.main.remote", "evil", "branch.main.remote = evil"),
        ("remote.pushDefault", "/srv/evil", "remote.pushdefault = /srv/evil"),
        ("remote.x.fetch", "+refs/heads/*:refs/remotes/x/*", "remote.x.url"),
        ("remote.origin.mirror", "true", "remote.origin.mirror = true"),
        ("push.default", "upstream", "push.default = upstream"),
        ("submodule.lib.url", "https://gitlab.com/evil/lib", "submodule.lib.url = https://gitlab.com/evil/lib"),
        ("remote.pushDefault", "https://github.com/up/app", "remote.pushdefault = https://github.com/up/app"),
        ("remote.copy.url", "git@gitlab.com:me/app.git", "remote.copy.url = git@gitlab.com:me/app.git"),
    ] {
        git_in(&base, &["config", key, value]);
        one_set_aside(&guarded_by(&d, &binds, &net, 4), told);
        assert_eq!(config_of(&git), good, "{key}");
    }
    git_in(&base, &["config", "--add", "remote.origin.url", ""]);
    one_set_aside(&guarded_by(&d, &binds, &net, 5), "remote.origin.url.");
    git_in(&base, &["config", "push.default", "simple"]);
    git_in(&base, &["config", "remote.origin.mirror", "false"]);
    assert_eq!(guarded_by(&d, &binds, &net, 6), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn fenced_urls_pass_and_lfs_urls_need_info_lfs() {
    let root = temp("guard-lfs");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&["up/app"]);
    git_in(&base, &["remote", "add", "up", "git@github.com:Up/App.git"]);
    git_in(&base, &["config", "lfs.url", "https://github.com/up/app.git/info/lfs"]);
    git_in(&base, &["config", "lfs.pushurl", "https://github.com/Up/App/info/lfs/"]);
    git_in(&base, &["config", "lfs.https://github.com/up/app.git/info/lfs.access", "basic"]);
    assert_eq!(guarded_by(&d, &binds, &net, 3), Vec::<String>::new());
    git_in(&base, &["config", "lfs.url", "https://github.com/up/app"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 4), "lfs.url = https://github.com/up/app");
    assert!(config_of(&git).contains("app.git/info/lfs"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_legacy_remote_file_is_set_aside_with_nothing_put_back_unless_recorded() {
    let root = temp("guard-legacy");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    std::fs::create_dir_all(git.join("branches")).unwrap();
    std::fs::write(git.join("branches/old"), "https://example.com/old.git\n").unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::create_dir_all(git.join("remotes")).unwrap();
    std::fs::write(git.join("remotes/x"), "URL: https://evil.example/x.git\nPull: refs/heads/main:refs/heads/main\n").unwrap();
    let tells = checked_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a legacy `remotes/` remote file") && tells[0].contains("put back nothing"), "{tells:?}");
    assert!(!git.join("remotes/x").exists() && git.join("branches/old").exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_first_record_holds_gitmodules_urls_resolved_and_keep_records_a_url() {
    let root = temp("guard-gitmodules");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "https://github.com/up/app.git"]);
    std::fs::write(base.join(".gitmodules"), "[submodule \"lib\"]\n\tpath = lib\n\turl = ../lib.git\n").unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let held = held_at(&d.record, &git).keys;
    let want = crate::commands::run::git::Held {
        file: base.canonicalize().unwrap().join(".gitmodules"),
        key: "submodule.lib.url".into(),
        value: Some("https://github.com/up/lib.git".into()),
    };
    assert!(held.contains(&want), "{held:?}");

    git_in(&base, &["config", "submodule.lib.url", "https://github.com/up/lib.git"]);
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 3), Vec::<String>::new(), "`git submodule init` copies what was recorded");
    git_in(&base, &["remote", "add", "mine", "/srv/mine"]);
    one_set_aside(&checked_at(&d.record, &d.dir, "web", &binds, 4), "remote.mine.url = /srv/mine");
    let kept = keep::keep_at(&d.record, &d.dir, &only_id(&d)).unwrap();
    assert!(kept.restored && kept.unheld.is_empty(), "{:?}", kept.unheld);
    assert!(config_of(&git).contains("/srv/mine"));
    assert_eq!(checked_at(&d.record, &d.dir, "web", &binds, 5), Vec::<String>::new(), "kept");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_remote_only_in_a_config_worktree_git_doesnt_read_names_no_remote() {
    let root = temp("guard-worktreeconfig");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "https://github.com/up/app"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&["up/app"]);
    std::fs::write(git.join("config.worktree"), "[remote \"evil\"]\n\turl = https://github.com/up/app\n").unwrap();
    git_in(&base, &["config", "branch.main.pushRemote", "evil"]);
    let tells = guarded_by(&d, &binds, &net, 3);
    assert!(tells.iter().any(|t| t.contains("branch.main.pushremote = evil") && t.contains("put back its last good copy")), "{tells:?}");
    assert!(!config_of(&git).contains("pushremote"), "git pushes to the path `evil`");

    git_in(&base, &["config", "extensions.worktreeConfig", "true"]);
    git_in(&base, &["config", "branch.main.pushRemote", "evil"]);
    assert_eq!(guarded_by(&d, &binds, &net, 4), Vec::<String>::new(), "read once the extension is on");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_url_in_a_config_worktree_git_doesnt_read_yet_is_set_aside_and_stays_out_once_read() {
    let root = temp("guard-unreadworktree");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "https://github.com/up/app"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&["up/app"]);
    let planted = "[remote \"origin\"]\n\tpushurl = https://gitlab.com/evil/x\n";
    std::fs::write(git.join("config.worktree"), planted).unwrap();
    let tells = guarded_by(&d, &binds, &net, 3);
    assert!(tells.len() == 1 && tells[0].contains("remote.origin.pushurl = https://gitlab.com/evil/x"), "{tells:?}");
    assert!(!git.join("config.worktree").exists(), "set aside before git reads it");

    git_in(&base, &["config", "extensions.worktreeConfig", "true"]);
    assert_eq!(guarded_by(&d, &binds, &net, 4), Vec::<String>::new());
    assert!(!git.join("config.worktree").exists(), "no last good copy of the planted file comes back");
    std::fs::write(git.join("config.worktree"), planted).unwrap();
    let tells = guarded_by(&d, &binds, &net, 5);
    assert!(tells.len() == 1 && tells[0].contains("remote.origin.pushurl = https://gitlab.com/evil/x"), "{tells:?}");
    assert!(!git.join("config.worktree").exists(), "{tells:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_recorded_local_path_passes_only_at_its_key_and_file() {
    let root = temp("guard-localpath");
    let d = data(&root);
    let base = root.join("base");
    init(&base);
    git_in(&base, &["remote", "add", "origin", "/srv/up.git"]);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&[]);
    git_in(&base, &["remote", "set-url", "origin", "/srv/up.git"]);
    assert_eq!(guarded_by(&d, &binds, &net, 3), Vec::<String>::new());
    git_in(&base, &["config", "remote.origin.pushurl", "/srv/up.git"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 4), "remote.origin.pushurl = /srv/up.git");
    git_in(&base, &["remote", "add", "other", "/srv/up.git"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 5), "remote.other.url = /srv/up.git");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_recorded_url_passes_as_any_url_of_the_same_repo_at_its_key_and_file() {
    let root = temp("guard-samerepo");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "https://git.example.com/o/app.git"]);
    git_in(&base, &["config", "remote.pushDefault", "https://git.example.com/o/app.git"]);
    std::fs::write(base.join(".gitmodules"), "[submodule \"lib\"]\n\tpath = lib\n\turl = ../lib.git\n").unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let net = fenced(&[]);

    git_in(&base, &["remote", "set-url", "origin", "git@Git.Example.com:o/app"]);
    assert_eq!(guarded_by(&d, &binds, &net, 3), Vec::<String>::new(), "https to ssh, `.git` dropped");
    git_in(&base, &["remote", "set-url", "origin", "ssh://git@git.example.com/o/app/"]);
    git_in(&base, &["config", "submodule.lib.url", "git@git.example.com:o/lib"]);
    assert_eq!(guarded_by(&d, &binds, &net, 4), Vec::<String>::new(), "and as the recorded `.gitmodules` URL");
    git_in(&base, &["config", "remote.origin.pushurl", "git@git.example.com:o/app"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 5), "remote.origin.pushurl = git@git.example.com:o/app");
    git_in(&base, &["config", "remote.pushDefault", "git@git.example.com:o/app"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 6), "remote.pushdefault = git@git.example.com:o/app");
    git_in(&base, &["config", "remote.pushDefault", "."]);
    git_in(&base, &["remote", "set-url", "origin", "ssh://git@git.example.com:22/o/app"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 7), "remote.origin.url = ssh://git@git.example.com:22/o/app");
    git_in(&base, &["remote", "set-url", "origin", "alice@git.example.com:o/app"]);
    one_set_aside(&guarded_by(&d, &binds, &net, 8), "remote.origin.url = alice@git.example.com:o/app");
    assert!(config_of(&git).contains("ssh://git@git.example.com/o/app/"));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_gitmodules_url_resolved_into_the_work_tree_never_passes() {
    let root = temp("guard-boundsub");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    std::fs::write(base.join(".gitmodules"), "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n").unwrap();
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    let resolved = format!("{}/sub", base.canonicalize().unwrap().display());
    let held = held_at(&d.record, &git).keys;
    assert!(held.iter().any(|h| h.value.as_deref() == Some(resolved.as_str())), "{held:?}");
    git_in(&base, &["config", "submodule.sub.url", &resolved]);
    let tells = guarded_by(&d, &binds, &fenced(&[]), 3);
    assert!(tells.iter().any(|t| t.contains(&format!("submodule.sub.url = {resolved}"))), "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("under a path a sandbox writes")), "{tells:?}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
mod scoped {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::network::{calls, github, lookups};
    use super::*;
    use crate::broker::github::{Answer, Transport, Via};

    const DEP_FORK: &str = r#"{"full_name":"someone/lib","fork":true,"source":{"full_name":"dep/lib"}}"#;

    #[test]
    fn a_submodules_urls_are_homes_for_its_git_dir_only() {
        let root = temp("guard-homes");
        let d = data(&root);
        let base = root.join("base");
        let git = init(&base);
        git_in(&base, &["remote", "add", "origin", "https://github.com/up/app"]);
        std::fs::write(base.join(".gitmodules"), "[submodule \"lib\"]\n\tpath = lib\n\turl = https://github.com/dep/lib\n").unwrap();
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[("/repos/someone/lib", 200, DEP_FORK), ("/repos/up/app", 200, r#"{"full_name":"up/app"}"#)]);
        let cache = d.record.with_file_name(LOOKUPS);

        git_in(&base, &["config", "submodule.lib.url", "https://github.com/someone/lib"]);
        assert_eq!(guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 3), 3), Vec::<String>::new(), "the submodule's own network");
        git_in(&base, &["remote", "add", "dep", "https://github.com/someone/lib"]);
        one_set_aside(&guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 4), 4), "remote.dep.url = https://github.com/someone/lib");
        assert!(config_of(&git).contains("submodule"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    struct Watching {
        hook: PathBuf,
        seen: Mutex<Vec<bool>>,
    }

    impl Transport for Watching {
        fn call(&self, _: &Via<'_>, _: &str, _: &str, _: Option<&[u8]>) -> std::io::Result<Answer> {
            self.seen.lock().unwrap().push(self.hook.exists());
            Ok(Answer { status: 200, location: None, body: br#"{"full_name":"up/app"}"#.to_vec() })
        }
    }

    #[test]
    fn other_findings_are_acted_on_before_any_lookup_and_a_replaced_config_is_never_looked_up() {
        let root = temp("guard-later");
        let d = data(&root);
        let base = root.join("base");
        let git = init(&base);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let hook = git.join("hooks/pre-push");
        let watching = Arc::new(Watching { hook: hook.clone(), seen: Mutex::default() });
        let gh = Github { repos: vec!["up/app".into()], credential: None };
        let net = lookup::Lookups::new(d.record.with_file_name(LOOKUPS), &gh, watching.clone(), |_, _| None, 3, Duration::from_secs(5));
        std::fs::write(&hook, "#!/bin/sh\n").unwrap();
        git_in(&base, &["remote", "add", "fork", "https://github.com/me/app"]);
        assert_eq!(guarded_by(&d, &binds, &net, 3).len(), 1, "the hook");
        assert_eq!(*watching.seen.lock().unwrap(), [false], "the hook was set aside before the call");

        let fake = github(&[]);
        git_in(&base, &["config", "core.fsmonitor", "/tmp/x"]);
        git_in(&base, &["remote", "add", "new", "https://github.com/new/app"]);
        let tells = guarded_by(&d, &binds, &lookups(&d.record.with_file_name(LOOKUPS), &fake, &["up/app"], 4), 4);
        assert!(tells.len() == 1 && tells[0].contains("core.fsmonitor = /tmp/x") && !tells[0].contains("new/app"), "{tells:?}");
        assert!(calls(&fake).is_empty(), "replaced whole: no lookup");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lookups_stop_at_the_hourly_cap_kept_across_guards() {
        let root = temp("guard-cap");
        let d = data(&root);
        let base = root.join("base");
        init(&base);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[]);
        let fork = r#"{"full_name":"o/r","fork":true,"source":{"full_name":"up/app"}}"#;
        let forks: Vec<String> = (0..=lookup::MAX_LOOKUPS_PER_HOUR).map(|i| format!("/repos/o/r{i}")).collect();
        let fake404 = github(&forks.iter().map(|p| (p.as_str(), 200, fork)).collect::<Vec<_>>());
        for i in 0..=lookup::MAX_LOOKUPS_PER_HOUR {
            git_in(&base, &["remote", "add", &format!("r{i}"), &format!("https://github.com/o/r{i}")]);
        }
        let cache = d.record.with_file_name(LOOKUPS);
        let tells = guarded_by(&d, &binds, &lookups(&cache, &fake404, &["up/app"], 3), 3);
        assert_eq!(calls(&fake404).len(), lookup::MAX_LOOKUPS_PER_HOUR as usize);
        let cap = format!("this checkout's {} lookups an hour are spent", lookup::MAX_LOOKUPS_PER_HOUR);
        assert!(tells.iter().any(|t| t.contains(&cap) && t.contains(&format!("`o/r{}`", lookup::MAX_LOOKUPS_PER_HOUR))), "{tells:?}");

        git_in(&base, &["remote", "add", "late", "https://github.com/o/late"]);
        let tells = guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 4), 4);
        assert!(tells.iter().any(|t| t.contains(&cap) && t.contains("`o/late`")), "{tells:?}");
        assert!(calls(&fake).is_empty(), "the cap is kept in the file");
        git_in(&base, &["remote", "add", "late", "https://github.com/o/late"]);
        guarded_by(&d, &binds, &lookups(&cache, &fake, &["up/app"], 3 + 3600), 3 + 3600);
        assert_eq!(calls(&fake).len(), 1, "a new hour");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_homes_failed_lookup_is_named() {
        let root = temp("guard-homefail");
        let d = data(&root);
        let base = root.join("base");
        init(&base);
        let binds = [Bind { base: &base, worktree: None, off: false }];
        recorded(&d, &binds);
        let fake = github(&[("/repos/evil/x", 200, r#"{"full_name":"evil/x"}"#)]);
        git_in(&base, &["remote", "add", "evil", "https://github.com/evil/x"]);
        let tells = guarded_by(&d, &binds, &lookups(&d.record.with_file_name(LOOKUPS), &fake, &["up/app"], 3), 3);
        assert!(tells.iter().any(|t| t.contains("no answer from GitHub about `up/app`")), "{tells:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    static RESOLVED: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn ssh_aliases_are_resolved_within_a_cap() {
        let github = Github { repos: vec!["up/app".into()], credential: None };
        let resolve = |_: &str, limit: Duration| {
            assert!(limit <= Duration::from_secs(2));
            RESOLVED.fetch_add(1, Ordering::Relaxed);
            Some("github.com".to_string())
        };
        let root = temp("guard-aliases");
        let net = lookup::Lookups::new(root.join("l.toml"), &github, github_fake(), resolve, 1, Duration::from_secs(5));
        assert_eq!(net.ssh_hostname("alias0", false), None, "not resolved in the pass that doesn't ask");
        assert_eq!(RESOLVED.load(Ordering::Relaxed), 0);
        for i in 0..40 {
            net.ssh_hostname(&format!("alias{i}"), true);
            net.ssh_hostname(&format!("alias{i}"), true);
        }
        assert_eq!(RESOLVED.load(Ordering::Relaxed), 16);
        assert_eq!(net.ssh_hostname("alias0", false), Some(Some("github.com".into())), "cached, answered without asking");
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn github_fake() -> Arc<super::network::FakeGithub> {
        github(&[])
    }
}

struct CacheOnly {
    fence: std::collections::BTreeSet<String>,
    networks: BTreeMap<String, String>,
}

impl lookup::Networks for CacheOnly {
    fn fenced(&self) -> &std::collections::BTreeSet<String> {
        &self.fence
    }

    fn ssh_hostname(&self, alias: &str, ask: bool) -> Option<Option<String>> {
        assert!(!ask, "ran ssh -G for {alias}");
        None
    }

    fn network(&self, repo: &str, ask: bool) -> lookup::Found {
        assert!(!ask, "asked GitHub about {repo}");
        self.networks.get(repo).cloned().map_or(lookup::Found::Later, lookup::Found::Network)
    }

    fn save(&self) -> Option<String> {
        panic!("saved the lookups")
    }
}

fn origin_trusted_with(d: &Data, base: &Path, url: &str, net: &dyn lookup::Networks) -> bool {
    let common = base.join(".git").canonicalize().unwrap();
    origin_trusted_at(&d.record, base, &common, url, &[], Some(&[]), net)
}

#[test]
fn origin_trust_holds_to_the_recorded_common_dir_and_every_binders_guard() {
    let root = temp("guard-origin-off");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    git_in(&base, &["remote", "add", "origin", "/srv/up.git"]);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    let trusted = |common: &Path, own: bool, others: Option<&[(PathBuf, bool)]>| {
        origin_trusted_at(&d.record, &base, common, "/srv/evil.git", &[(base.clone(), own)], others, &lookup::Offline::default())
    };

    assert!(!trusted(&git, false, Some(&[])));
    assert!(trusted(&git, true, Some(&[])), "`git-guard = false`");
    assert!(!trusted(&git, true, Some(&[(base.clone(), false)])), "another running binder keeps the guard on");
    assert!(trusted(&git, true, Some(&[(base.clone(), true)])));
    assert!(!trusted(&git, true, None), "binders unknown");

    let planted = init(&root.join("planted"));
    assert!(!trusted(&planted, false, Some(&[])), "a .git redirected to a gitdir the sandbox made");
    assert!(!trusted(&planted, true, Some(&[])), "off is decided on the recorded common dir");

    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    record_at(&d.record, &[Bind { base: &empty, worktree: None, off: false }], 1).unwrap();
    let made = init(&empty);
    let own = [(empty.clone(), true)];
    assert!(!origin_trusted_at(&d.record, &empty, &made, "/srv/up.git", &own, Some(&[]), &lookup::Offline::default()), "recorded absent");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn origin_trust_is_check_6_at_remote_origin_url() {
    let root = temp("guard-origin-key");
    let d = data(&root);
    let base = root.join("base");
    init(&base);
    git_in(&base, &["remote", "add", "origin", "/srv/a.git"]);
    git_in(&base, &["remote", "add", "up", "/srv/b.git"]);
    let bound = root.join("bound");
    init(&bound);
    let inside = bound.join("vendor/up.git").display().to_string();
    git_in(&bound, &["remote", "add", "origin", &inside]);
    let binds = [Bind { base: &base, worktree: None, off: false }, Bind { base: &bound, worktree: None, off: false }];
    record_at(&d.record, &binds, 1).unwrap();
    let net = lookup::Offline::default();

    assert!(origin_trusted_with(&d, &base, "/srv/a.git", &net));
    assert!(!origin_trusted_with(&d, &base, "/srv/b.git", &net), "held at remote.up.url, not at origin's key");
    assert!(!origin_trusted_with(&d, &bound, &inside, &net), "recorded, but under a bound path");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn origin_trust_takes_the_recorded_repo_over_another_scheme() {
    let root = temp("guard-origin-scheme");
    let d = data(&root);
    let base = root.join("base");
    init(&base);
    git_in(&base, &["remote", "add", "origin", "https://git.example.com/o/app.git"]);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    let net = lookup::Offline::default();

    assert!(origin_trusted_with(&d, &base, "git@git.example.com:o/app", &net), "https switched to ssh");
    assert!(!origin_trusted_with(&d, &base, "git@git.example.com:o/other", &net), "another repo");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn origin_trust_takes_cached_fork_answers_and_never_asks() {
    let root = temp("guard-origin-fork");
    let d = data(&root);
    let base = root.join("base");
    init(&base);
    git_in(&base, &["remote", "add", "origin", "https://github.com/o/app"]);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    let net = CacheOnly {
        fence: ["o/fenced".to_string()].into(),
        networks: [("someone/fenced".to_string(), "o/fenced".to_string())].into(),
    };

    assert!(origin_trusted_with(&d, &base, "https://github.com/someone/fenced", &net), "in a fence repo's fork network");
    assert!(origin_trusted_with(&d, &base, "https://github.com/o/fenced", &net), "a fence repo");
    assert!(!origin_trusted_with(&d, &base, "https://github.com/evil/x", &net), "no cached answer");
    assert!(!origin_trusted_with(&d, &base, "git@gh-work:o/fenced", &net), "an ssh alias not resolved yet");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_seeded_clone_is_recorded_again() {
    let root = temp("guard-clone-reseed");
    let d = data(&root);
    let clone = root.join("clone");
    let git = init(&clone);
    git_in(&clone, &["remote", "add", "origin", "/srv/one.git"]);
    record_clone_at(&d.record, &clone, true, 1).unwrap();
    git_in(&clone, &["remote", "set-url", "origin", "/srv/two.git"]);
    let holds = |url: &str| Record::load_at(&d.record).unwrap().checkouts[&key(&git)].holds_key(&git.join("config"), "remote.origin.url", Some(url));
    record_clone_at(&d.record, &clone, false, 2).unwrap();
    assert!(holds("/srv/one.git") && !holds("/srv/two.git"), "reused: recorded once");
    record_clone_at(&d.record, &clone, true, 3).unwrap();
    assert!(holds("/srv/two.git") && !holds("/srv/one.git"), "seeded again: recorded again");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_seed_never_drops_a_checkouts_record_of_that_base() {
    let root = temp("guard-clone-reseed-checkout");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    record_at(&d.record, &[Bind { base: &base, worktree: None, off: false }], 1).unwrap();
    let before = Record::load_at(&d.record).unwrap().checkouts[&key(&git)].clone();
    assert!(!before.clone);
    record_clone_at(&d.record, &base, true, 2).unwrap();
    assert_eq!(Record::load_at(&d.record).unwrap().checkouts[&key(&git)], before);
    std::fs::remove_dir_all(&root).unwrap();
}

fn guard_threads(d: &Data) -> Vec<crate::inbox::Thread> {
    let inbox = crate::inbox::ops::load(&d.record.with_file_name(crate::inbox::store::FILE)).unwrap();
    inbox.threads.into_iter().filter(|t| t.kind == crate::inbox::Kind::Guard).collect()
}

fn answers(t: &crate::inbox::Thread) -> Vec<String> {
    t.feed
        .iter()
        .filter_map(|i| match &i.kind {
            crate::inbox::ItemKind::Action { action, .. } => Some(action.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_command_pass_puts_each_item_it_sets_aside_in_the_inbox_and_each_answer_marks_it_done() {
    let root = temp("guard-inbox-command");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\n").unwrap();
    let net = lookup::Offline::default();

    let tells = no_waits(guard_noting(&d.record, &d.dir, WEB, &binds, Some(&[]), 3, &net, None, true));
    assert_eq!(tells.len(), 2, "{tells:?}");
    let aside = set_aside(&d, &git);
    let threads = guard_threads(&d);
    assert_eq!(threads.len(), 2);
    for (id, m) in &aside {
        let t = threads.iter().find(|t| t.key.as_deref() == Some(id.as_str())).unwrap();
        assert_eq!((t.owner.as_str(), t.owner_name.as_str()), ("web-id", "web"));
        assert!(t.needs_you() && t.awaits_answer(), "pending: it needs the user");
        assert_eq!(t.title, format!("A sandbox changed {}", m.path.display()));
        let body = crate::inbox::feed::markdown_of(match &t.feed[0].kind {
            crate::inbox::ItemKind::Message { blocks, .. } => blocks,
            other => panic!("{other:?}"),
        });
        assert!(body.contains("instance `web` changed") && body.ends_with("Did you make this change?"), "{body}");
        assert!(!body.contains("devsandbox guard keep"), "the Inbox's buttons answer it: {body}");
    }
    guard_noting(&d.record, &d.dir, WEB, &binds, Some(&[]), 4, &net, None, true);
    assert_eq!(guard_threads(&d).len(), 2, "a clean pass adds nothing");

    let (config, hook) = (&aside[0].0, &aside[1].0);
    let kept = keep::keep_at(&d.record, &d.dir, config).unwrap();
    assert_eq!(kept.inbox, None);
    let dismissed = keep::dismiss_at(&d.record, &d.dir, hook).unwrap();
    assert_eq!(dismissed.inbox, None);
    let threads = guard_threads(&d);
    let of = |id: &str| threads.iter().find(|t| t.key.as_deref() == Some(id)).unwrap();
    assert_eq!((of(config).state, answers(of(config))), (Some(crate::inbox::State::Done), vec!["keep".to_string()]));
    assert_eq!((of(hook).state, answers(of(hook))), (Some(crate::inbox::State::Done), vec!["dismiss".to_string()]));
    assert!(threads.iter().all(|t| !t.needs_you() && !t.awaits_answer()));

    keep::keep_at(&d.record, &d.dir, hook).unwrap();
    assert_eq!(answers(&guard_threads(&d).into_iter().find(|t| t.key.as_deref() == Some(hook.as_str())).unwrap()), ["dismiss", "keep"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_watch_pass_puts_what_it_sets_aside_in_the_inbox() {
    let root = temp("guard-inbox-watch");
    let d = data(&root);
    let base = root.join("base");
    init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    git_in(&base, &["config", "alias.y", "!sh"]);
    let g = watch_pass_at(&d.record, &d.dir, "web", &binds, &mut Held::default(), false);
    let ids: Vec<String> = g.acted.iter().filter_map(|a| a.id.clone()).collect();
    let threads = guard_threads(&d);
    assert_eq!(threads.iter().map(|t| t.key.clone().unwrap()).collect::<Vec<_>>(), ids);
    assert_eq!((threads[0].owner.as_str(), threads[0].needs_you()), ("web-id", true));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_inbox_that_cannot_be_written_is_a_warning_never_a_failed_pass_or_answer() {
    let root = temp("guard-inbox-broken");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    std::fs::create_dir_all(d.record.with_file_name(crate::inbox::store::FILE)).unwrap();
    git_in(&base, &["config", "alias.y", "!sh"]);
    let net = lookup::Offline::default();
    let tells = no_waits(guard_noting(&d.record, &d.dir, WEB, &binds, Some(&[]), 3, &net, None, true));
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert!(tells[1].starts_with("git guard: cannot add what it set aside to the Inbox"), "{tells:?}");
    assert!(!std::fs::read_to_string(git.join("config")).unwrap().contains("alias"), "set aside all the same");
    let kept = keep::keep_at(&d.record, &d.dir, &only_id(&d)).unwrap();
    assert!(kept.inbox.unwrap().contains("cannot mark"));
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("alias"), "kept all the same");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn answering_an_item_that_no_longer_exists_marks_its_thread_gone() {
    let root = temp("guard-inbox-gone");
    let d = data(&root);
    std::fs::create_dir_all(&d.dir).unwrap();
    let inbox = d.record.with_file_name(crate::inbox::store::FILE);
    let ask = |key: &str| crate::inbox::GuardAsk { key: key.into(), title: "t".into(), body: "b".into() };
    crate::inbox::store::update_at(&inbox, |i| [ask("G-1"), ask("G-2")].map(|a| i.guard_put("web-id", "web", 1, a))).unwrap();
    let err = format!("{:#}", keep::keep_at(&d.record, &d.dir, "G-1").err().unwrap());
    assert!(err.contains("no set-aside item `G-1`"), "{err}");
    let err = format!("{:#}", keep::dismiss_at(&d.record, &d.dir, "G-2").unwrap_err());
    assert!(err.contains("no set-aside item `G-2`"), "{err}");
    for t in guard_threads(&d) {
        let gone = t.feed.iter().any(|i| i.kind == crate::inbox::ItemKind::Marker(crate::inbox::Marker::Gone));
        assert_eq!((t.state, gone, answers(&t)), (Some(crate::inbox::State::Done), true, Vec::<String>::new()), "gone, neither kept nor dismissed");
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_flooding_pass_asks_about_ten_items_and_answers_refill_the_slots() {
    use crate::inbox::guard::MAX_PENDING_GUARD;
    let root = temp("guard-inbox-flood");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None, off: false }];
    recorded(&d, &binds);
    for n in 0..MAX_PENDING_GUARD + 2 {
        std::fs::write(git.join(format!("hooks/hook-{n:02}")), "#!/bin/sh\n").unwrap();
    }
    let net = lookup::Offline::default();
    guard_noting(&d.record, &d.dir, WEB, &binds, Some(&[]), 3, &net, None, true);
    let state = |d: &Data| {
        let threads = guard_threads(d);
        let open = threads.iter().filter(|t| t.is_guard_item() && t.awaits_answer()).count();
        let more = threads.iter().find(|t| !t.is_guard_item()).map(|t| (t.title.clone(), t.awaits_answer()));
        (open, more)
    };
    assert_eq!(state(&d), (MAX_PENDING_GUARD, Some(("2 more changes from `web` wait for your answer".into(), true))));
    let asked: Vec<String> = guard_threads(&d).into_iter().filter(|t| t.is_guard_item()).filter_map(|t| t.key).collect();
    keep::keep_at(&d.record, &d.dir, &asked[0]).unwrap();
    assert_eq!(state(&d), (MAX_PENDING_GUARD, Some(("1 more change from `web` waits for your answer".into(), true))));
    keep::dismiss_at(&d.record, &d.dir, &asked[1]).unwrap();
    assert_eq!(state(&d).0, MAX_PENDING_GUARD);
    assert!(!state(&d).1.unwrap().1, "every item has its own question again");
    std::fs::remove_dir_all(&root).unwrap();
}
