use std::process::Command;

use super::*;
use crate::commands::run::git::tests::{base_and_worktree, git_in, temp};

fn scope_of(base: &Path, worktree: Option<&Path>) -> Scope {
    let base = base.canonicalize().unwrap();
    let (common, _) = crate::git_guard::first_root(&base).unwrap().unwrap();
    let mut scope = crate::git_guard::new_scope(&common);
    crate::git_guard::add_bind(&mut scope, &base, worktree);
    scope
}

fn first(scope: &Scope) -> Checkout {
    let bases = scope.bases.iter().map(|b| (key(b), crate::git_guard::first_root(b).unwrap().unwrap().1)).collect();
    first_record(scope, bases, 1)
}

fn init(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-q", "-b", "main"]);
    dir.join(".git").canonicalize().unwrap()
}

fn flags_at(pass: &Pass, path: &Path) -> Vec<String> {
    pass.items.iter().filter(|i| i.path == path).flat_map(|i| i.flags.iter().map(ToString::to_string)).collect()
}

fn back_of(pass: &Pass, path: &Path) -> Option<Back> {
    pass.items.iter().find(|i| i.path == path).map(|i| i.back.clone())
}

fn item_paths(pass: &Pass) -> Vec<&Path> {
    pass.items.iter().map(|i| i.path.as_path()).collect()
}

fn is_clean(pass: &Pass, path: &Path) -> bool {
    pass.clean.iter().any(|(p, ..)| p == path)
}

#[test]
fn the_first_record_holds_what_was_there_and_later_hooks_and_keys_are_found() {
    let root = temp("guard-hooks");
    let git = init(&root.join("base"));
    std::fs::write(git.join("hooks/pre-push"), "#!/bin/sh\n").unwrap();
    git_in(&root.join("base"), &["config", "core.hooksPath", ".husky"]);
    let scope = scope_of(&root.join("base"), None);
    let record = first(&scope);
    assert_eq!(record.files.get(&git.join("hooks/pre-push").display().to_string()), Some(&hash(b"#!/bin/sh\n")));
    let hooks_path = crate::git_guard::record::Key { file: git.join("config"), key: "core.hookspath".into(), value: Some(".husky".into()) };
    assert_eq!(record.keys, [hooks_path]);
    let clean = pass(&scope, &record);
    assert!(clean.items.is_empty(), "{:?}", clean.items);
    assert!(is_clean(&clean, &git.join("config")));

    std::fs::write(git.join("hooks/pre-push"), "#!/bin/sh\nevil\n").unwrap();
    std::fs::write(git.join("hooks/post-checkout"), "x").unwrap();
    std::fs::write(git.join("hooks/pre-rebase.sample"), "x").unwrap();
    git_in(&root.join("base"), &["config", "core.hooksPath", "/tmp/elsewhere"]);
    git_in(&root.join("base"), &["config", "core.fsmonitor", "/tmp/x"]);
    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [git.join("config"), git.join("hooks/post-checkout"), git.join("hooks/pre-push")]);
    assert_eq!(flags_at(&found, &git.join("config")), ["core.hookspath = /tmp/elsewhere", "core.fsmonitor = /tmp/x"]);
    assert_eq!(flags_at(&found, &git.join("hooks/pre-push")), ["hook `pre-push`"]);
    assert_eq!(back_of(&found, &git.join("config")), Some(Back::LastCopy));
    assert_eq!(back_of(&found, &git.join("hooks/post-checkout")), Some(Back::Nothing));
    assert_eq!(back_of(&found, &git.join("hooks/pre-push")), Some(Back::LastCopy), "a recorded hook goes back");
    assert!(!is_clean(&found, &git.join("config")));
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_recorded_hooks_symlink_is_not_followed_and_a_planted_one_is_found() {
    use std::os::unix::fs::symlink;
    let root = temp("guard-hooklink");
    let git = init(&root.join("base"));
    let shared = root.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::remove_dir_all(git.join("hooks")).unwrap();
    symlink(&shared, git.join("hooks")).unwrap();
    let scope = scope_of(&root.join("base"), None);
    let record = first(&scope);
    assert_eq!(record.links.get(&git.join("hooks").display().to_string()), Some(&shared.display().to_string()));
    std::fs::write(shared.join("pre-commit"), "x").unwrap();
    assert!(pass(&scope, &record).items.is_empty(), "a shared hooks dir is yours");

    std::fs::remove_file(git.join("hooks")).unwrap();
    symlink(&root, git.join("hooks")).unwrap();
    let found = pass(&scope, &record);
    assert_eq!(flags_at(&found, &git.join("hooks")), [format!("a symlink to {}", root.display())]);
    assert_eq!(back_of(&found, &git.join("hooks")), Some(Back::Nothing));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn worktree_pointers_must_name_back_and_container_made_worktrees_are_skipped() {
    let root = temp("guard-worktrees");
    let (base, wt) = base_and_worktree(&root);
    let git = base.join(".git").canonicalize().unwrap();
    let wt = wt.canonicalize().unwrap();
    let admin = git.join("worktrees/wt");
    let scope = scope_of(&base, Some(&wt));
    assert_eq!((scope.trees.as_slice(), scope.gitfiles.as_slice()), (&[wt.clone()][..], &[wt.join(".git")][..]));
    let record = first(&scope);
    let bases = BTreeMap::from([(key(&base.canonicalize().unwrap()), Base::default())]);
    assert_eq!(record, Checkout { recorded_at: 1, bases, ..Checkout::default() });
    let clean = pass(&scope, &record);
    assert!(clean.items.is_empty(), "{:?}", clean.items);
    for file in [admin.join("commondir"), admin.join("gitdir"), wt.join(".git"), admin.join("config.worktree")] {
        assert_eq!(is_clean(&clean, &file), file.exists(), "{}", file.display());
    }

    let made = git.join("worktrees/agent");
    std::fs::create_dir_all(&made).unwrap();
    std::fs::write(made.join("commondir"), "../..\n").unwrap();
    std::fs::write(made.join("gitdir"), "/workspaces/nowhere/.claude/worktrees/agent/.git\n").unwrap();
    std::fs::write(made.join("HEAD"), "ref: refs/heads/agent\n").unwrap();
    assert!(pass(&scope, &record).items.is_empty(), "a worktree made in the container is skipped");

    let other = init(&root.join("other"));
    let planted = init(&base.join("sub"));
    std::fs::write(admin.join("commondir"), format!("{}\n", other.display())).unwrap();
    std::fs::write(admin.join("gitdir"), format!("{}\n", planted.display())).unwrap();
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", other.display())).unwrap();
    let found = pass(&scope, &record);
    assert_eq!(flags_at(&found, &admin.join("commondir")), [format!("a commondir not naming {}", git.display())]);
    assert_eq!(
        flags_at(&found, &admin.join("gitdir")),
        [format!("gitdir names {}, which doesn't name this worktree back", planted.display())]
    );
    let told = flags_at(&found, &wt.join(".git"));
    assert!(told.len() == 1 && told[0].contains("not a worktree admin dir under"), "{told:?}");
    for path in [admin.join("commondir"), admin.join("gitdir"), wt.join(".git")] {
        assert_eq!(back_of(&found, &path), Some(Back::LastCopy), "{}", path.display());
    }
    std::fs::remove_dir_all(&root).unwrap();
}

fn git_files(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "protocol.file.allow=always"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn submodule_git_dirs_are_walked_and_their_worktree_key_must_name_back() {
    let root = temp("guard-modules");
    let up = root.join("up");
    init(&up);
    std::fs::write(up.join("f"), "x\n").unwrap();
    git_in(&up, &["add", "f"]);
    git_in(&up, &["commit", "-q", "-m", "x"]);
    let base = root.join("base");
    let git = init(&base);
    git_files(&base, &["submodule", "add", "-q", up.to_str().unwrap(), "a/b"]);
    let sub = git.join("modules/a/b");
    assert!(sub.join("HEAD").exists());
    let scope = scope_of(&base, None);
    let record = first(&scope);
    assert!(record.keys.iter().all(|k| k.key != "core.worktree"), "core.worktree names the submodule back: {:?}", record.keys);
    assert!(pass(&scope, &record).items.is_empty());

    std::fs::write(sub.join("hooks/pre-commit"), "x").unwrap();
    git_files(&base, &["config", "--file", sub.join("config").to_str().unwrap(), "core.fsmonitor", "x"]);
    git_files(&base, &["config", "--file", sub.join("config").to_str().unwrap(), "core.worktree", "/tmp"]);
    let found = pass(&scope, &record);
    assert_eq!(flags_at(&found, &sub.join("config")), ["core.worktree = /tmp", "core.fsmonitor = x"]);
    assert_eq!(flags_at(&found, &sub.join("hooks/pre-commit")), ["hook `pre-commit` (not in the record)"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_gitlinks_gitfile_must_name_its_submodule_git_dir_whose_worktree_names_it_back() {
    let root = temp("guard-gitlinkfile");
    let up = root.join("up");
    init(&up);
    std::fs::write(up.join("f"), "x\n").unwrap();
    git_in(&up, &["add", "f"]);
    git_in(&up, &["commit", "-q", "-m", "x"]);
    let base = root.join("base");
    let git = init(&base);
    git_files(&base, &["submodule", "add", "-q", up.to_str().unwrap(), "a/b"]);
    git_in(&base, &["commit", "-q", "-m", "s"]);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    assert!(record.embedded.is_empty() && record.nested.is_empty() && record.gitfiles.is_empty(), "{record:?}");
    let clean = pass(&scope, &record);
    assert!(clean.items.is_empty() && clean.warnings.is_empty(), "{clean:?}");

    let dotgit = base.join("a/b/.git").canonicalize().unwrap();
    let other = init(&root.join("other"));
    std::fs::write(&dotgit, format!("gitdir: {}\n", other.display())).unwrap();
    let found = pass(&scope, &record);
    let config = git.join("modules/a/b/config");
    assert_eq!(item_paths(&found), [config.as_path(), dotgit.as_path()], "check 4 no longer finds it named back either");
    assert!(flags_at(&found, &dotgit)[0].contains("a gitlink's .git not naming a submodule git dir"), "{:?}", found.items);
    assert_eq!(back_of(&found, &dotgit), Some(Back::Nothing));

    std::fs::write(&dotgit, "gitdir: ../../.git/modules/a/b\n").unwrap();
    git_files(&base, &["config", "--file", git.join("modules/a/b/config").to_str().unwrap(), "core.worktree", "../../../../other"]);
    let found = pass(&scope, &record);
    assert!(item_paths(&found).contains(&dotgit.as_path()), "core.worktree no longer names it back: {:?}", found.items);
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn the_index_read_passes_a_held_pointer_by_its_flag_not_by_its_path() {
    use std::os::unix::fs::symlink;
    let root = temp("guard-heldflag");
    let git = init(&root.join("base"));
    let shared = root.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::remove_dir_all(git.join("hooks")).unwrap();
    symlink(&shared, git.join("hooks")).unwrap();
    let scope = scope_of(&root.join("base"), None);
    let record = first(&scope);
    let budget = Budget::new(PASS_BUDGET);
    let offline = Offline::default();
    let c = Collect::new(&scope, &record, &budget, false, &offline);
    let hooks = Finding::Symlink(git.join("hooks"));
    assert!(c.passes(&hooks), "the recorded link");
    std::fs::remove_file(git.join("hooks")).unwrap();
    symlink(&root, git.join("hooks")).unwrap();
    assert!(!c.passes(&hooks), "the same path, another target");
    assert!(!c.passes(&Finding::Alternates(git.join("objects/info/alternates"))));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn index_paths_git_refuses_to_check_out_are_dropped() {
    for path in [".git/x", "a/.GIT/x", "a/.Git", "a/../b", "./a", "a//b", "/a"] {
        assert!(index::refused_path(Path::new(path)), "{path}");
    }
    for path in ["a/.gitx", ".github/x", "a/b.git/HEAD", "..a/b", ".gitignore"] {
        assert!(!index::refused_path(Path::new(path)), "{path}");
    }
}

#[test]
fn tracked_dirs_are_every_ancestor_and_each_sparse_directory() {
    use crate::commands::run::git::{IndexEntry, GITLINK, SPARSE_DIR};
    let e = |mode, path: &str| IndexEntry { mode, path: path.into() };
    let entries = [e(0o100644, "top"), e(0o100644, "a/b/c/f"), e(0o100644, "a/b/g"), e(GITLINK, "s/sub"), e(SPARSE_DIR, "x/y")];
    let dirs: Vec<_> = index::tracked_dirs(&entries).into_iter().collect();
    let want = ["a", "a/b", "a/b/c", "s", "x", "x/y"].map(PathBuf::from);
    assert_eq!(dirs, want);
}

#[test]
fn includes_under_bound_paths_are_checked_by_hash_and_others_left_alone() {
    let root = temp("guard-includes");
    let base = root.join("base");
    let git = init(&base);
    let outside = root.join("outside.inc");
    std::fs::write(base.join(".gitconfig"), "[user]\n\tname = me\n").unwrap();
    std::fs::write(git.join("extra.inc"), "[user]\n\temail = e\n").unwrap();
    std::fs::write(&outside, "[user]\n\temail = o\n").unwrap();
    for path in ["../.gitconfig", "extra.inc", outside.to_str().unwrap()] {
        git_in(&base, &["config", "--add", "include.path", path]);
    }
    let base = base.canonicalize().unwrap();
    let scope = scope_of(&base, None);
    let record = first(&scope);
    assert_eq!(record.keys.len(), 3);
    let hashed: Vec<_> = record.files.keys().cloned().collect();
    assert_eq!(hashed, [base.join(".git/extra.inc").display().to_string(), base.join(".gitconfig").display().to_string()]);
    let clean = pass(&scope, &record);
    assert!(clean.items.is_empty(), "{:?}", clean.items);
    assert!(is_clean(&clean, &git.join("extra.inc")) && !is_clean(&clean, &base.join(".gitconfig")));

    for file in [base.join(".gitconfig"), git.join("extra.inc"), outside.clone()] {
        std::fs::write(&file, "[core]\n\tfsmonitor = x\n").unwrap();
    }
    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [git.join("config"), git.join("extra.inc")]);
    assert_eq!(flags_at(&found, &git.join("config")), ["include.path = ../.gitconfig: the included file changed since it was recorded"]);
    assert_eq!(back_of(&found, &git.join("config")), Some(Back::Taken));
    assert_eq!(flags_at(&found, &git.join("extra.inc")), ["an included file not as recorded", "core.fsmonitor = x"]);
    assert_eq!(back_of(&found, &git.join("extra.inc")), Some(Back::LastCopy));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_new_include_is_a_key_finding_and_not_followed() {
    let root = temp("guard-newinclude");
    let base = root.join("base");
    let git = init(&base);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    std::fs::write(git.join("evil.inc"), "[core]\n\tfsmonitor = x\n").unwrap();
    git_in(&base, &["config", "include.path", "evil.inc"]);
    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [git.join("config")]);
    assert_eq!(flags_at(&found, &git.join("config")), ["include.path = evil.inc"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_modules_or_worktrees_dir_is_found_and_never_read_through() {
    use std::os::unix::fs::symlink;
    let root = temp("guard-linkeddirs");
    let base = root.join("base");
    let git = init(&base);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    let other = root.join("other");
    std::fs::create_dir_all(other.join("modules/x")).unwrap();
    std::fs::write(other.join("modules/x/HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(other.join("modules/x/config"), "[core]\n\tbare = false\n").unwrap();
    std::fs::create_dir_all(other.join("worktrees/w")).unwrap();
    std::fs::write(other.join("worktrees/w/commondir"), "../..\n").unwrap();
    std::fs::write(other.join("worktrees/w/config.worktree"), "[core]\n\tbare = false\n").unwrap();
    symlink(other.join("modules"), git.join("modules")).unwrap();
    symlink(other.join("worktrees"), git.join("worktrees")).unwrap();

    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [git.join("modules"), git.join("worktrees")]);
    for (path, ..) in &found.clean {
        assert!(!path.starts_with(git.join("modules")) && !path.starts_with(git.join("worktrees")), "{}", path.display());
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn what_the_first_pass_cant_read_is_held_by_identity_and_a_swap_is_found() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let root = temp("guard-heldall");
    let base = root.join("base");
    let git = init(&base);
    let hook = git.join("hooks/pre-commit");
    let big = |path: &Path, mode: u32| {
        std::fs::File::create(path).unwrap().set_len(MAX_ITEM + 1).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    big(&hook, 0o755);
    let fifo = |path: &Path| assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
    fifo(&git.join("config.worktree"));
    std::fs::write(root.join("dotfile"), "[user]\n\tname = me\n").unwrap();
    symlink(root.join("dotfile"), base.join(".gitconfig")).unwrap();
    git_in(&base, &["config", "include.path", "../.gitconfig"]);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    let base = base.canonicalize().unwrap();
    assert_eq!(record.links.get(&key(&base.join(".gitconfig"))), Some(&root.join("dotfile").display().to_string()));
    let held: Vec<_> = record.unread.keys().cloned().collect();
    assert_eq!(held, [key(&git.join("config.worktree")), key(&hook)]);
    assert!(record.unread.values().all(|v| !v.contains(' ')), "held by lstat identity, not by why: {:?}", record.unread);
    let clean = pass(&scope, &record);
    assert!(clean.items.is_empty(), "the user's own stay put: {:?}", clean.items);

    big(&git.join("hooks/new"), 0o111);
    std::fs::rename(git.join("hooks/new"), &hook).unwrap();
    fifo(&git.join("new.worktree"));
    std::fs::rename(git.join("new.worktree"), git.join("config.worktree")).unwrap();
    std::fs::write(base.join(".evil"), "[core]\n\tfsmonitor = x\n").unwrap();
    std::fs::remove_file(base.join(".gitconfig")).unwrap();
    symlink(".evil", base.join(".gitconfig")).unwrap();
    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [git.join("config"), git.join("config.worktree"), hook.clone()]);
    assert_eq!(
        flags_at(&found, &git.join("config")),
        ["include.path = ../.gitconfig: reached through a symlink the record doesn't hold (.evil)"]
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_file_held_by_identity_and_rewritten_in_place_with_its_mtime_reset_is_found() {
    use std::io::{Seek, Write};
    let root = temp("guard-ctime");
    let base = root.join("base");
    let git = init(&base);
    let hook = git.join("hooks/pre-commit");
    std::fs::File::create(&hook).unwrap().set_len(MAX_ITEM + 1).unwrap();
    let scope = scope_of(&base, None);
    let record = first(&scope);
    assert!(record.unread.contains_key(&key(&hook)), "too big to hash, held by identity");
    assert!(pass(&scope, &record).items.is_empty());

    let modified = std::fs::metadata(&hook).unwrap().modified().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut file = std::fs::OpenOptions::new().write(true).open(&hook).unwrap();
    file.write_all(b"#!/bin/sh\nplanted\n").unwrap();
    file.seek(std::io::SeekFrom::Start(0)).unwrap();
    file.set_modified(modified).unwrap();
    drop(file);
    let meta = std::fs::metadata(&hook).unwrap();
    assert_eq!((meta.len(), meta.modified().unwrap()), (MAX_ITEM + 1, modified), "same size, mtime reset");
    let found = pass(&scope, &record);
    assert_eq!(flags_at(&found, &hook), ["hook `pre-commit` changed since it was recorded"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_recorded_include_behind_a_swapped_symlinked_dir_is_found() {
    use std::os::unix::fs::symlink;
    let root = temp("guard-blocked");
    let base = root.join("base");
    let git = init(&base);
    std::fs::create_dir_all(base.join(".config/git")).unwrap();
    std::fs::write(base.join(".config/git/proj"), "[user]\n\tname = me\n").unwrap();
    git_in(&base, &["config", "include.path", "../.config/git/proj"]);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    assert!(pass(&scope, &record).items.is_empty());

    let elsewhere = root.join("elsewhere");
    std::fs::create_dir_all(elsewhere.join("git")).unwrap();
    std::fs::write(elsewhere.join("git/proj"), "[user]\n\tname = me\n").unwrap();
    std::fs::remove_dir_all(base.join(".config")).unwrap();
    symlink(&elsewhere, base.join(".config")).unwrap();
    let found = pass(&scope, &record);
    let base = base.canonicalize().unwrap();
    let want = format!(
        "include.path = ../.config/git/proj: reached through a symlink the record doesn't hold ({} -> {})",
        base.join(".config").display(),
        elsewhere.display()
    );
    assert_eq!(flags_at(&found, &git.join("config")), [want]);
    assert_eq!(back_of(&found, &git.join("config")), Some(Back::Taken));
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_include_into_the_work_tree_is_held_by_its_target_s_hash_too() {
    use std::os::unix::fs::symlink;
    let root = temp("guard-linkhash");
    let base = root.join("base");
    let git = init(&base);
    std::fs::create_dir_all(base.join("tools")).unwrap();
    std::fs::write(base.join("tools/gitconfig"), "[user]\n\tname = me\n").unwrap();
    symlink("tools/gitconfig", base.join(".gitconfig")).unwrap();
    git_in(&base, &["config", "include.path", "../.gitconfig"]);
    let scope = scope_of(&base, None);
    let record = first(&scope);
    let base = base.canonicalize().unwrap();
    let at = key(&base.join(".gitconfig"));
    assert_eq!(record.links.get(&at).map(String::as_str), Some("tools/gitconfig"));
    assert_eq!(record.files.get(&at), Some(&hash(b"[user]\n\tname = me\n")));
    assert!(pass(&scope, &record).items.is_empty());

    std::fs::write(base.join("tools/gitconfig"), "[core]\n\tfsmonitor = x\n").unwrap();
    let found = pass(&scope, &record);
    assert_eq!(flags_at(&found, &git.join("config")), ["include.path = ../.gitconfig: the included file changed since it was recorded"]);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn past_the_read_budget_nothing_recorded_is_a_finding_and_the_pass_says_so() {
    let root = temp("guard-budget");
    let base = root.join("base");
    let git = init(&base);
    std::fs::write(git.join("hooks/pre-push"), "#!/bin/sh\nmine\n").unwrap();
    let scope = scope_of(&base, None);
    let record = first(&scope);
    for i in 0..4 {
        let admin = git.join(format!("worktrees/a{i}"));
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("config.worktree"), format!("# {}\n", "x".repeat(400))).unwrap();
    }
    std::fs::write(git.join("hooks/post-checkout"), "#!/bin/sh\nplanted\n").unwrap();
    let config = std::fs::metadata(git.join("config")).unwrap().len();
    let found = pass_within(&scope, &record, &Budget::new(config + 2 * 403 + 5), &Offline::default(), true);
    assert_eq!(item_paths(&found), [git.join("hooks/post-checkout")], "a new hook needs no read");
    assert_eq!(flags_at(&found, &git.join("hooks/post-checkout")), ["hook `post-checkout` (not in the record)"]);
    assert_eq!(found.warnings.len(), 2, "{:?}", found.warnings);
    let waits = format!("did not read `{}` this pass: {SPENT}, so its config may be unread", git.join("index").display());
    assert_eq!(found.warnings[0], waits);
    assert!(found.warnings[1].contains(&format!("checked `{}` only in part", git.display())), "{:?}", found.warnings);
    assert!(!is_clean(&found, &git.join("hooks/pre-push")), "unread, so no fresh last copy");
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_gitdir_that_cant_be_read_is_found_and_its_modules_still_walked() {
    let root = temp("guard-oddgitdir");
    let (base, _) = base_and_worktree(&root);
    let git = base.join(".git").canonicalize().unwrap();
    let admin = git.join("worktrees/wt");
    let scope = scope_of(&base, None);
    let record = first(&scope);
    std::fs::remove_file(admin.join("gitdir")).unwrap();
    assert!(Command::new("mkfifo").arg(admin.join("gitdir")).status().unwrap().success());
    let sub = admin.join("modules/s");
    std::fs::create_dir_all(sub.join("hooks")).unwrap();
    std::fs::write(sub.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    std::fs::write(sub.join("hooks/pre-commit"), "x").unwrap();
    let found = pass(&scope, &record);
    assert_eq!(item_paths(&found), [admin.join("gitdir"), sub.join("hooks/pre-commit")]);
    assert!(flags_at(&found, &admin.join("gitdir"))[0].starts_with("a gitdir that can't be read"), "{:?}", found.items);
    std::fs::remove_dir_all(&root).unwrap();
}
