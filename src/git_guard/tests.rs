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

    let tells = guard_within(&d.record, &d.dir, "web", &binds, Some(&[]), 3, config.len() as u64 + 2 * 403 + 5);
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
    let ctx = acts::Ctx { record: &held, dir: &d.dir.join(checkout_name(&git)), instance: "web", now: 3, budget: &copies };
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
    assert!(held_at(&d.record, &git).iter().any(|h| h.key == "alias.x"));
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
        assert!(tells.len() == 1 && tells[0].contains("left in place: too big to copy across filesystems"), "{tells:?}");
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
    let listed = || Ok(vec![row("devsandbox-me", "running"), row("devsandbox-up", "running"), row("devsandbox-down", "exited")]);
    let got = binders_from("me", Ok(state()), listed, binds_of).unwrap();
    assert_eq!(got, [(PathBuf::from("/up"), true)]);
    let mut got = binders_from("me", Ok(state()), || anyhow::bail!("no runtime"), binds_of).unwrap();
    got.sort();
    assert_eq!(got, [(PathBuf::from("/down"), false), (PathBuf::from("/up"), true)], "every other instance counts");
    assert_eq!(binders_from("me", Err(anyhow::anyhow!("unreadable")), listed, binds_of), None, "state unknown: on");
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
    assert!(tells.len() == 1 && tells[0].ends_with(&format!("`devsandbox guard keep {id}` puts it back")), "{tells:?}");
    assert!(held_at(&d.record, &git).iter().all(|h| h.key != "diff.lockb.textconv"));

    let kept = keep::keep_at(&d.record, &d.dir, &id).unwrap();
    assert_eq!(kept.manifest.path, git.join("config"));
    assert_eq!(std::fs::read(git.join("config")).unwrap(), planted, "the set-aside config is back");
    assert!(kept.restored && kept.unheld.is_empty() && kept.held.len() == 1, "{:?}", kept.held);
    assert!(!d.dir.join(checkout_name(&git)).join(&id).exists(), "its set-aside dir is gone");
    assert_eq!(keep::list_at(&d.dir).unwrap().0.len(), 0);
    let held = held_at(&d.record, &git);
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
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[]), 2)), Vec::<String>::new(), "off alone");
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(other.clone(), false)]), 2)), Vec::<String>::new(), "another checkout's binder");
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(base.clone(), true)]), 2)), Vec::<String>::new(), "all off");
    assert!(std::fs::read_to_string(git.join("config")).unwrap().contains("fsmonitor"));
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, Some(&[(base.clone(), true), (base.clone(), false)]), 2)).len(), 1, "one keeps it on");
    plant();
    assert_eq!(no_waits(guard_among(&d.record, &d.dir, "web", &off, None, 3)).len(), 1, "binders unknown: on");
    plant();
    let mixed = [Bind { base: &base, worktree: None, off: true }, Bind { base: &base, worktree: None, off: false }];
    assert_eq!(checked_at(&d.record, &d.dir, "web", &mixed, 4).len(), 1, "the instance's own on bind");
    assert!(held_at(&d.record, &other_git).is_empty());
    assert!(held_at(&root.join("none.toml"), &git).is_empty());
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
        crate::state::FolderMount { target: "/workspaces/i1-lib".into(), base: "/lib".into(), worktree: None },
        crate::state::FolderMount { target: "/x".into(), base: "/x".into(), worktree: None },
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
        crate::state::FolderMount { target: "/a".into(), base: "/a".into(), worktree: None },
        crate::state::FolderMount { target: "/b".into(), base: "/b".into(), worktree: Some("/b-wt".into()) },
    ];
    let got: Vec<_> = binds(&inst).iter().map(|b| (b.base.to_path_buf(), b.worktree.map(Path::to_path_buf))).collect();
    let p = PathBuf::from;
    assert_eq!(got, [(p("/w/base"), Some(p("/w/wt"))), (p("/a"), None), (p("/b"), Some(p("/b-wt")))]);
}
