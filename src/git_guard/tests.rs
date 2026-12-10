use super::acts::{Manifest, ITEM, LAST, MANIFEST};
use super::*;
use crate::commands::run::git::tests::{base_and_worktree, git_in, temp};

struct Data {
    record: PathBuf,
    dir: PathBuf,
}

fn data(root: &Path) -> Data {
    Data { record: root.join("data/git-guard.toml"), dir: root.join("data/git-guard") }
}

fn init(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-q", "-b", "main"]);
    dir.join(".git").canonicalize().unwrap()
}

fn recorded(d: &Data, binds: &[Bind]) {
    assert_eq!(record_at(&d.record, binds, 1).unwrap(), Vec::<String>::new());
    assert_eq!(guard_at(&d.record, &d.dir, "web", binds, 2), Vec::<String>::new());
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    let good = std::fs::read(git.join("config")).unwrap();
    git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\n").unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 86_400);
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
    assert_eq!(guard_at(&d.record, &d.dir, "web", &binds, 86_401), Vec::<String>::new(), "nothing left");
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::write(base.join(".gitconfig"), "[core]\n\tfsmonitor = x\n").unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    assert_eq!(tells.len(), 1, "{tells:?}");
    assert!(tells[0].contains("put back it without the include entries"), "{tells:?}");
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("gitconfig") && config.contains("[include]"), "{config}");
    assert_eq!(std::fs::read_to_string(base.join(".gitconfig")).unwrap(), "[core]\n\tfsmonitor = x\n");
    assert_eq!(guard_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_swapped_worktree_gitfile_gets_its_last_good_copy_back() {
    let root = temp("guard-gitfile");
    let d = data(&root);
    let (base, wt) = base_and_worktree(&root);
    let binds = [Bind { base: &base, worktree: Some(&wt) }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    init(&wt);

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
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
    let binds = [Bind { base: &base, worktree: None }];
    let told = guard_at(&d.record, &d.dir, "web", &binds, 1);
    assert_eq!(told, [format!("git guard: `{}` has no record yet, so it isn't checked", base.canonicalize().unwrap().display())]);
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("fsmonitor"));
    assert_eq!(guard_at(&d.record, &d.dir, "web", &[Bind { base: &root, worktree: None }], 1), Vec::<String>::new(), "not a checkout");
    assert!(!d.dir.exists());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_record_is_written_once_per_common_dir() {
    let root = temp("guard-once");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None }];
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
    let binds = [Bind { base: &base, worktree: None }, Bind { base: &base, worktree: Some(&wt) }];
    record_at(&d.record, &binds, 1).unwrap();
    let (scopes, warnings) = scopes(&binds, &Record::load_at(&d.record).unwrap());
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(
        scopes,
        [checks::Scope {
            common: git.clone(),
            roots: vec![git.clone(), base.clone(), wt.clone()],
            trees: vec![base.clone(), wt.clone()],
            gitfiles: vec![wt.join(".git")],
            bases: vec![base.clone()],
        }]
    );
    assert_eq!(scopes[0].root_of(&git.join("config")), Some((base.clone(), PathBuf::from(".git/config"))));
    assert_eq!(scopes[0].root_of(&wt.join(".git")), Some((wt.clone(), PathBuf::from(".git"))));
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::rename(&git, base.join(".git2")).unwrap();
    std::fs::write(base.join(".git"), "gitdir: .git2\n").unwrap();

    assert_eq!(record_at(&d.record, &binds, 3).unwrap(), Vec::<String>::new());
    let record = Record::load_at(&d.record).unwrap();
    assert_eq!(record.checkouts.keys().collect::<Vec<_>>(), [&git.display().to_string()], "no record for .git2");
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 4);
    assert_eq!(tells.len(), 1, "{tells:?}");
    for part in ["`gitdir: .git2`: a gitfile where .git was a directory", "put back nothing: the recorded .git directory can't be put back"] {
        assert!(tells[0].contains(part), "{part}: {}", tells[0]);
    }
    assert!(base.join(".git").symlink_metadata().is_err(), "the planted gitfile is set aside");
    assert!(base.join(".git2/HEAD").exists(), "the moved git dir is left where it is");

    std::os::unix::fs::symlink(".git2", base.join(".git")).unwrap();
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 5);
    assert!(tells.len() == 1 && tells[0].contains("a symlink to .git2"), "{tells:?}");
    assert!(base.join(".git").symlink_metadata().is_err());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_missing_recorded_git_is_told_with_nothing_set_aside() {
    let root = temp("guard-missing");
    let d = data(&root);
    let base = root.join("base");
    let git = init(&base);
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::rename(&git, root.join("moved")).unwrap();
    for now in [3, 4] {
        let tells = guard_at(&d.record, &d.dir, "web", &binds, now);
        assert!(tells.len() == 1 && tells[0].contains(".git is missing") && !tells[0].contains("G-"), "{tells:?}");
    }
    let checkout = d.dir.join(checkout_name(&git));
    let kept: Vec<_> = std::fs::read_dir(&checkout).map(|d| d.map(|e| e.unwrap().file_name()).collect()).unwrap_or_default();
    assert!(kept.iter().all(|n| n == LAST), "no set-aside dir: {kept:?}");

    let (_, wt) = base_and_worktree(&root.join("linked"));
    let binds = [Bind { base: &wt, worktree: None }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    std::fs::remove_file(wt.join(".git")).unwrap();
    let tells = guard_at(&d.record, &d.dir, "web", &binds, 5);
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::rename(&git, root.join("moved")).unwrap();
    std::fs::write(base.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    std::fs::write(admin.join("config.worktree"), "[core]\n\tfsmonitor = x\n").unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("a gitfile where .git was a directory"), "{tells:?}");
    assert!(admin.join("config.worktree").exists(), "nothing acts in the other repo");
    assert!(other_wt.join(".git").exists());

    let fresh = root.join("fresh");
    std::fs::create_dir_all(&fresh).unwrap();
    std::fs::write(fresh.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let warned = record_at(&d.record, &[Bind { base: &fresh, worktree: None }], 4).unwrap();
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
    let warned = record_at(&d.record, &[Bind { base: &base, worktree: None }], 1).unwrap();
    assert!(warned.len() == 1 && warned[0].contains(".git is a symlink"), "{warned:?}");
    assert!(Record::load_at(&d.record).unwrap().checkouts.is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_linked_worktree_base_gets_its_recorded_gitfile_back() {
    let root = temp("guard-linkedbase");
    let d = data(&root);
    let (_, wt) = base_and_worktree(&root);
    let binds = [Bind { base: &wt, worktree: None }];
    recorded(&d, &binds);
    let good = std::fs::read(wt.join(".git")).unwrap();
    let elsewhere = init(&root.join("elsewhere"));
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", elsewhere.display())).unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    let other = root.join("other");
    std::fs::create_dir_all(other.join("x")).unwrap();
    std::fs::write(other.join("x/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(other.join("x/config"), "[user]\n\tname = theirs\n").unwrap();
    std::os::unix::fs::symlink(&other, git.join("modules")).unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::write(base.join(".gitconfig"), "[core]\n\tfsmonitor = x\n").unwrap();
    git_in(&base, &["config", "core.sshCommand", "sh"]);

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
    assert!(tells.len() == 1 && tells[0].contains("put back its last good copy"), "{tells:?}");
    let config = std::fs::read_to_string(git.join("config")).unwrap();
    assert!(!config.contains("gitconfig") && !config.contains("sshcommand") && !config.contains("sshCommand"), "{config}");
    assert_eq!(guard_at(&d.record, &d.dir, "web", &binds, 4), Vec::<String>::new());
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    std::fs::write(&hook, "#!/bin/sh\nplanted\n").unwrap();

    let tells = guard_at(&d.record, &d.dir, "web", &binds, 3);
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
    let binds = [Bind { base: &base, worktree: None }];
    recorded(&d, &binds);
    let config = std::fs::read(git.join("config")).unwrap();
    for i in 0..8 {
        let admin = git.join(format!("worktrees/a{i}"));
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("config.worktree"), format!("# {}\n", "x".repeat(400))).unwrap();
    }
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\nplanted\n").unwrap();

    let tells = guard_within(&d.record, &d.dir, "web", &binds, 3, config.len() as u64 + 2 * 403 + 5);
    assert_eq!(tells.len(), 2, "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("hook `post-checkout` (not in the record)") && t.contains("(G-")), "{tells:?}");
    assert!(tells.iter().any(|t| t.contains("only in part") && t.contains(&git.display().to_string())), "{tells:?}");
    assert_eq!(std::fs::read(git.join("config")).unwrap(), config);
    assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nmine\n");
    assert_eq!(set_aside(&d, &git).iter().map(|(_, m)| m.path.clone()).collect::<Vec<_>>(), [git.join("hooks/post-checkout")]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn binds_cover_the_main_checkout_and_every_folders_entry() {
    let mut inst: Instance = toml::from_str(
        "sandbox = \"web\"\ninstance_id = \"web\"\ncontainer = \"devsandbox-web\"\nfolder = \"/w/wt\"\nbase_folder = \"/w/base\"\nworktree = \"/w/wt\"\nworkspace = \"/workspaces/base\"\ncreated_unix = 0\n",
    )
    .unwrap();
    inst.folders = vec![
        crate::state::FolderMount { target: "/a".into(), base: "/a".into(), worktree: None },
        crate::state::FolderMount { target: "/b".into(), base: "/b".into(), worktree: Some("/b-wt".into()) },
    ];
    let got: Vec<_> = binds(&inst).iter().map(|b| (b.base.to_path_buf(), b.worktree.map(Path::to_path_buf))).collect();
    let p = PathBuf::from;
    assert_eq!(got, [(p("/w/base"), Some(p("/w/wt"))), (p("/a"), None), (p("/b"), Some(p("/b-wt")))]);
}
