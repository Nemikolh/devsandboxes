use super::*;
use crate::commands::run::git::tests::{git_in, temp};
use crate::git_guard::{checkout_name, guard_within, keep, lookup, record_at, Bind, RECORD};

fn init(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    git_in(dir, &["init", "-q", "-b", "main"]);
    dir.join(".git").canonicalize().unwrap()
}

fn git_dir(at: &Path) {
    std::fs::create_dir_all(at.join("refs")).unwrap();
    std::fs::write(at.join("HEAD"), "ref: refs/heads/main\n").unwrap();
}

struct Fixture {
    root: PathBuf,
    base: PathBuf,
    git: PathBuf,
    sandbox: Sandbox,
}

impl Fixture {
    fn new(tag: &str) -> Fixture {
        let root = temp(tag);
        let base = root.join("base");
        let git = init(&base);
        let dir = root.join("data").join(DIR).join("web-id");
        std::fs::create_dir_all(&dir).unwrap();
        let sandbox = Sandbox::existing(dir, &[Site { base: &base, worktree: None, target: "/workspaces/base/" }], true).unwrap();
        Fixture { root, base, git, sandbox }
    }

    fn record(&self) -> PathBuf {
        self.root.join("data").join(RECORD)
    }

    fn guard_dir(&self) -> PathBuf {
        self.root.join("data/git-guard")
    }

    fn binds(&self) -> [Bind<'_>; 1] {
        [Bind { base: &self.base, worktree: None, off: false }]
    }

    fn first_run(&self) -> Record {
        assert_eq!(record_at(&self.record(), &self.binds(), 1).unwrap(), Vec::<String>::new());
        Record::load_at(&self.record()).unwrap()
    }

    fn guard(&self, now: u64) -> Vec<String> {
        let tells = guard_within(
            &self.record(),
            &self.guard_dir(),
            "web",
            &self.binds(),
            Some(&[]),
            now,
            crate::git_guard::fs::PASS_BUDGET,
            &lookup::Offline::default(),
            Some(&self.sandbox),
        );
        tells.into_iter().filter(|t| !t.contains(crate::git_guard::checks::WAITS)).collect()
    }

    fn held(&self) -> Checkout {
        Record::load_at(&self.record()).unwrap().checkouts[&key(&self.git)].clone()
    }

    fn include(&self, file: &str) -> PathBuf {
        self.sandbox.dir.join(INCLUDES).join(file)
    }

    fn host_hooks_path(&self) -> Vec<String> {
        let text = std::fs::read_to_string(self.git.join("config")).unwrap();
        git::parse_config(&text).unwrap().into_iter().filter(is_hooks_path).filter_map(|e| e.value).collect()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn targets(mounts: &[String]) -> Vec<&str> {
    mounts.iter().map(|m| m.split(",target=").nth(1).unwrap().trim_end_matches(",readonly")).collect()
}

#[test]
fn the_include_lists_a_common_dir_twice_first_and_a_worktrees_own_last_with_no_trailing_slash() {
    let common = patterns("/workspaces/x/.git/", true);
    assert_eq!(common, ["gitdir:/workspaces/x/.git", "gitdir:/workspaces/x/.git/worktrees/"]);
    let text = included("", "x.config", &common, false).unwrap();
    assert_eq!(
        text,
        "[includeIf \"gitdir:/workspaces/x/.git\"]\n\tpath = \"x.config\"\n\
         [includeIf \"gitdir:/workspaces/x/.git/worktrees/\"]\n\tpath = \"x.config\"\n"
    );
    assert_eq!(included(&text, "x.config", &common, false), None, "a listed file stays where it is");
    let own = patterns("/workspaces/x/.git/worktrees/a", false);
    let text = included(&text, "a-worktree.config", &own, true).unwrap();
    let text = included(&text, "sub.config", &patterns("/workspaces/x/.git/modules/s*b", true), false).unwrap();
    let order: Vec<(String, String)> = listed(&text);
    assert_eq!(
        order,
        [
            ("gitdir:/workspaces/x/.git/modules/s\\*b".to_string(), "sub.config".to_string()),
            ("gitdir:/workspaces/x/.git/modules/s\\*b/worktrees/".into(), "sub.config".into()),
            ("gitdir:/workspaces/x/.git".into(), "x.config".into()),
            ("gitdir:/workspaces/x/.git/worktrees/".into(), "x.config".into()),
            ("gitdir:/workspaces/x/.git/worktrees/a".into(), "a-worktree.config".into()),
        ]
    );
    assert!(text.contains("[includeIf \"gitdir:/workspaces/x/.git/modules/s\\\\*b\"]"), "{text}");
    assert_eq!(hooks_path_config("a \"b\"\\c"), "[core]\n\thooksPath = \"a \\\"b\\\"\\\\c\"\n");

    let moved = included(&text, "x.config", &patterns("/workspaces/y/.git", true), false).unwrap();
    let files: Vec<(String, String)> = listed(&moved);
    assert_eq!(files[2], ("gitdir:/workspaces/y/.git".into(), "x.config".into()), "rewritten in place: {files:?}");
    assert_eq!(files[3], ("gitdir:/workspaces/y/.git/worktrees/".into(), "x.config".into()));
    assert_eq!(files.len(), 5, "the stale patterns are gone: {files:?}");
    assert_eq!(files[4].1, "a-worktree.config", "a worktree's own still comes last");
}

#[test]
fn seen_maps_every_bind_and_commons_are_the_git_dirs_bound() {
    let root = temp("hooks-seen");
    let (a, b, wt, c) = (root.join("a"), root.join("b"), root.join("wt"), root.join("c"));
    let a_git = init(&a);
    let b_git = init(&b);
    std::fs::create_dir_all(&wt).unwrap();
    std::fs::create_dir_all(&c).unwrap();
    std::fs::write(c.join(".git"), "gitdir: elsewhere\n").unwrap();
    let sites = [
        Site { base: &a, worktree: None, target: "/workspaces/a" },
        Site { base: &b, worktree: Some(&wt), target: "/workspaces/wt" },
        Site { base: &c, worktree: None, target: "/workspaces/c" },
    ];
    let dir = root.join("d");
    std::fs::create_dir_all(&dir).unwrap();
    let sandbox = Sandbox::existing(dir, &sites, true).unwrap();
    assert_eq!(sandbox.commons, [a_git.clone(), b_git.clone()]);
    let canon = |p: &Path| p.canonicalize().unwrap();
    assert_eq!(
        sandbox.seen,
        [
            Seen { host: canon(&a), at: "/workspaces/a".into() },
            Seen { host: canon(&wt), at: "/workspaces/wt".into() },
            Seen { host: b_git.clone(), at: b.join(".git").display().to_string() },
            Seen { host: canon(&c), at: "/workspaces/c".into() },
        ]
    );
    assert_eq!(sandbox.at(&a_git.join("modules/x/y")), ["/workspaces/a/.git/modules/x/y"]);
    assert_eq!(sandbox.at(&canon(&a).join("sub/.git")), ["/workspaces/a/sub/.git"], "an embedded git dir by its work-tree path");
    assert!(sandbox.at(&root.join("elsewhere")).is_empty());
    assert!(sandbox.at(&a_git.join("modules/a,source=/etc,target=/x")).is_empty(), "no path a mount spec can't carry");
    assert!(sandbox.at(&a_git.join("modules/a\nb")).is_empty());
    std::fs::remove_dir_all(&root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_hooks_dir_is_seeded_with_the_recorded_hooks_by_hash_and_the_binds_follow_the_runtime() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let f = Fixture::new("hooks-seed");
    let hooks = f.git.join("hooks");
    std::fs::write(hooks.join("pre-push"), "#!/bin/sh\nmine\n").unwrap();
    std::fs::set_permissions(hooks.join("pre-push"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\nmine too\n").unwrap();
    symlink("../../tools/hook", hooks.join("post-merge")).unwrap();
    let sub = f.git.join("modules/lib");
    git_dir(&sub);
    let record = f.first_run();
    std::fs::write(hooks.join("pre-commit"), "#!/bin/sh\nrewritten\n").unwrap();
    std::fs::write(hooks.join("post-checkout"), "x").unwrap();

    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert!(warnings.is_empty(), "{warnings:?}");
    let (n, s) = (name(&f.git), name(&sub));
    let ours = f.sandbox.dir.join(&n).join(HOOKS);
    assert_eq!(
        mounts,
        [
            format!("type=bind,source={}/{INCLUDES},target={MOUNT},readonly", f.sandbox.dir.display()),
            format!("type=bind,source={},target=/workspaces/base/.git/hooks", ours.display()),
            format!("type=bind,source={},target=/workspaces/base/.git/modules/lib/hooks", f.sandbox.dir.join(&s).join(HOOKS).display()),
        ]
    );
    assert!(sub.join(HOOKS).is_dir(), "a missing hooks dir is made on the host");
    let mut names: Vec<_> = std::fs::read_dir(&ours).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["post-merge", "pre-push"], "only what the record holds, as it holds it");
    assert_eq!(std::fs::read_to_string(ours.join("pre-push")).unwrap(), "#!/bin/sh\nmine\n");
    assert_eq!(std::fs::metadata(ours.join("pre-push")).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(std::fs::read_link(ours.join("post-merge")).unwrap(), Path::new("../../tools/hook"));
    assert!(!f.sandbox.unbound(&f.git) && !f.sandbox.unbound(&sub), "both bound now");

    std::fs::write(ours.join("pre-push"), "the sandbox's own\n").unwrap();
    f.sandbox.prepare(&record, true);
    assert_eq!(std::fs::read_to_string(ours.join("pre-push")).unwrap(), "the sandbox's own\n", "seeded only when made");

    let (mounts, _) = f.sandbox.prepare(&record, false);
    assert_eq!(targets(&mounts), [MOUNT.to_string(), format!("{SIDE_MOUNT}/{n}"), format!("{SIDE_MOUNT}/{s}")]);
    assert!(targets(&mounts)[1..].iter().all(|t| !t.starts_with(&format!("{MOUNT}/"))), "nothing nested in the read-only bind");
    let own = std::fs::read_to_string(f.include(&format!("{n}.config"))).unwrap();
    assert_eq!(own, hooks_path_config(&format!("{SIDE_MOUNT}/{n}")));
    let include = std::fs::read_to_string(f.include(INCLUDE)).unwrap();
    let files: Vec<String> = listed(&include).into_iter().map(|(_, file)| file).collect();
    assert_eq!(files, [format!("{s}.config"), format!("{s}.config"), format!("{n}.config"), format!("{n}.config")]);
    assert!(!f.sandbox.dir.join(INCLUDES).join(&n).exists(), "the include dir holds no hooks dir");
}

#[cfg(unix)]
#[test]
fn a_submodule_named_to_inject_mount_fields_or_holding_a_newline_gets_no_bind_and_is_told() {
    let f = Fixture::new("hooks-inject");
    let record = f.first_run();
    let comma = f.git.join("modules/a,source=/etc,target=/x");
    let newline = f.git.join("modules/b\nc");
    git_dir(&comma);
    git_dir(&newline);
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert_eq!(targets(&mounts), [MOUNT, "/workspaces/base/.git/hooks"], "{mounts:?}");
    assert!(mounts.iter().all(|m| !m.contains("/etc") && !m.contains('\n')), "{mounts:?}");
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings.iter().all(|w| w.contains("a mount spec can't carry")), "{warnings:?}");
    for dir in [&comma, &newline] {
        assert!(!dir.join(HOOKS).exists() && !f.sandbox.dir.join(name(dir)).exists(), "no hooks dir for {}", dir.display());
    }
    assert_eq!(f.guard(3), Vec::<String>::new(), "its name alone is no finding");
}

#[cfg(unix)]
#[test]
fn a_recorded_hooks_symlink_into_a_bound_path_gets_no_bind_one_outside_is_bound_at_its_end_in_the_container() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new("hooks-link");
    std::fs::remove_dir_all(f.git.join("hooks")).unwrap();
    std::fs::create_dir_all(f.base.join(".githooks")).unwrap();
    symlink("../.githooks", f.git.join("hooks")).unwrap();
    let record = f.first_run();
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert_eq!(targets(&mounts), [MOUNT], "{mounts:?}");
    assert!(warnings.len() == 1 && warnings[0].contains("which the sandbox binds"), "{warnings:?}");
    assert!(!f.sandbox.dir.join(name(&f.git)).exists());

    let shared = f.root.join("shared-hooks");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::remove_file(f.git.join("hooks")).unwrap();
    symlink(&shared, f.git.join("hooks")).unwrap();
    std::fs::remove_file(f.record()).unwrap();
    let record = f.first_run();
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(targets(&mounts), [MOUNT, shared.to_str().unwrap()], "crun can't make a mount point through a dangling link");
    assert_eq!(std::fs::read_dir(f.sandbox.dir.join(name(&f.git)).join(HOOKS)).unwrap().count(), 0, "nothing read through it");

    std::fs::remove_file(f.git.join("hooks")).unwrap();
    symlink("../../shared-hooks", f.git.join("hooks")).unwrap();
    std::fs::remove_file(f.record()).unwrap();
    let record = f.first_run();
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(targets(&mounts), [MOUNT, "/workspaces/shared-hooks"], "a relative link resolved against the git dir's place in the container");

    std::fs::remove_file(f.git.join("hooks")).unwrap();
    symlink("/etc", f.git.join("hooks")).unwrap();
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert_eq!(targets(&mounts), [MOUNT]);
    assert!(warnings.len() == 1 && warnings[0].contains("a symlink the git guard's record doesn't hold"), "{warnings:?}");
}

#[test]
fn an_embedded_gitlink_git_dir_gets_a_hooks_dir_at_its_work_tree_path() {
    let f = Fixture::new("hooks-embedded");
    let sub = f.base.join("sub");
    init(&sub);
    git_in(&sub, &["commit", "-q", "--allow-empty", "-m", "x"]);
    git_in(&f.base, &["add", "sub"]);
    let record = f.first_run();
    let embedded = f.base.canonicalize().unwrap().join("sub/.git");
    assert!(record.checkouts[&key(&f.git)].embedded.contains(&key(&embedded)), "{:?}", record.checkouts[&key(&f.git)].embedded);
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(targets(&mounts), [MOUNT, "/workspaces/base/.git/hooks", "/workspaces/base/sub/.git/hooks"]);
}

#[test]
fn past_the_cap_git_dirs_get_no_bind_and_it_is_told_once() {
    let f = Fixture::new("hooks-cap");
    for i in 0..MAX_GIT_DIRS + 5 {
        git_dir(&f.git.join(format!("modules/m{i:03}")));
    }
    let record = f.first_run();
    let (mounts, warnings) = f.sandbox.prepare(&record, true);
    assert_eq!(mounts.len(), 1 + MAX_GIT_DIRS);
    assert!(warnings.len() == 1 && warnings[0].contains(&format!("at most {MAX_GIT_DIRS} git dirs")), "{warnings:?}");
}

#[test]
fn a_hooks_path_moves_into_the_sandboxs_config_a_later_one_replaces_it_and_keep_puts_it_back() {
    let f = Fixture::new("hooks-move");
    git_in(&f.base, &["config", "user.name", "me"]);
    f.first_run();
    git_in(&f.base, &["config", "core.hooksPath", ".husky/_"]);

    let tells = f.guard(3);
    assert_eq!(tells.len(), 1, "{tells:?}");
    for part in ["set core.hookspath = .husky/_ in", "its hooks run in the sandbox, not in your host git", "guard keep G-"] {
        assert!(tells[0].contains(part), "{part}: {tells:?}");
    }
    assert!(f.host_hooks_path().is_empty());
    assert!(std::fs::read_to_string(f.git.join("config")).unwrap().contains("name = me"), "the rest of the file stays");
    let n = name(&f.git);
    let own = f.include(&format!("{n}.config"));
    assert_eq!(std::fs::read_to_string(&own).unwrap(), hooks_path_config(".husky/_"));
    let include = std::fs::read_to_string(f.include(INCLUDE)).unwrap();
    assert_eq!(include, included("", &format!("{n}.config"), &patterns("/workspaces/base/.git", true), false).unwrap());
    assert_eq!(f.guard(4), Vec::<String>::new(), "told once");

    git_in(&f.base, &["config", "core.hooksPath", ".husky"]);
    assert_eq!(f.guard(5).len(), 1);
    assert_eq!(std::fs::read_to_string(&own).unwrap(), hooks_path_config(".husky"), "the later write replaces the old");
    assert_eq!(std::fs::read_to_string(f.include(INCLUDE)).unwrap(), include);

    let (listed, _) = keep::list_at(&f.guard_dir()).unwrap();
    let newest = listed.iter().find(|l| l.manifest.findings[0].to_string() == "core.hookspath = .husky").unwrap();
    assert!(newest.manifest.moved && newest.kept().is_none(), "a move keeps no item");
    let kept = keep::keep_at(&f.record(), &f.guard_dir(), &newest.manifest.id).unwrap();
    assert!(kept.restored && kept.unheld.is_empty(), "{:?}", kept.unheld);
    assert_eq!(f.host_hooks_path(), [".husky"]);
    assert!(f.held().holds_key(&f.git.join("config"), KEY, Some(".husky")));
    assert_eq!(f.guard(6), Vec::<String>::new(), "kept, so it stays put");
}

#[test]
fn a_moved_value_with_a_newline_quotes_and_a_bracket_round_trips_without_breaking_out() {
    let f = Fixture::new("hooks-escape");
    f.first_run();
    let value = "x\"\n[core]\n\tfsmonitor = /tmp/pwn\n[x \"y";
    git_in(&f.base, &["config", "core.hooksPath", value]);
    assert_eq!(f.guard(3).len(), 1);
    let own = std::fs::read_to_string(f.include(&format!("{}.config", name(&f.git)))).unwrap();
    let entries = git::parse_config(&own).unwrap();
    assert_eq!(entries.len(), 1, "{own}");
    assert!(is_hooks_path(&entries[0]) && entries[0].value.as_deref() == Some(value), "{own}");

    let (listed, _) = keep::list_at(&f.guard_dir()).unwrap();
    keep::keep_at(&f.record(), &f.guard_dir(), &listed[0].manifest.id).unwrap();
    assert_eq!(f.host_hooks_path(), [value]);
    let out = std::process::Command::new("git").arg("-C").arg(&f.base).args(["config", "--get", "core.hooksPath"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{value}\n"));
    let fsmonitor = std::process::Command::new("git").arg("-C").arg(&f.base).args(["config", "--get", "core.fsmonitor"]).output().unwrap();
    assert!(fsmonitor.stdout.is_empty(), "nothing broke out of the value");
}

#[test]
fn a_recorded_hooks_path_stays_put_when_the_sandbox_sets_another() {
    let f = Fixture::new("hooks-recorded");
    git_in(&f.base, &["config", "core.hooksPath", ".githooks"]);
    f.first_run();
    assert_eq!(f.guard(2), Vec::<String>::new());
    git_in(&f.base, &["config", "core.hooksPath", ".husky/_"]);
    let tells = f.guard(3);
    assert!(tells.len() == 1 && tells[0].contains("core.hookspath = .husky/_"), "{tells:?}");
    assert_eq!(f.host_hooks_path(), [".githooks"]);
    let n = name(&f.git);
    assert_eq!(std::fs::read_to_string(f.include(&format!("{n}.config"))).unwrap(), hooks_path_config(".husky/_"));
}

#[test]
fn without_the_sandboxs_hooks_dir_a_hooks_path_is_set_aside_as_before() {
    let f = Fixture::new("hooks-nodir");
    f.first_run();
    let unhooked = |now| {
        let budget = crate::git_guard::fs::PASS_BUDGET;
        guard_within(&f.record(), &f.guard_dir(), "web", &f.binds(), Some(&[]), now, budget, &lookup::Offline::default(), None)
    };
    assert_eq!(unhooked(2), Vec::<String>::new());
    git_in(&f.base, &["config", "core.hooksPath", ".husky/_"]);
    let tells = unhooked(3);
    assert!(tells.iter().any(|t| t.contains("devsandbox set the change aside") && t.contains("core.hookspath")), "{tells:?}");
    assert!(f.host_hooks_path().is_empty());
    assert!(!f.include(INCLUDE).exists());
}

#[test]
fn a_hook_in_a_git_dir_with_no_bind_yet_moves_into_the_sandboxs_dir_for_it_and_a_bound_ones_is_only_set_aside() {
    let f = Fixture::new("hooks-unbound");
    let record = f.first_run();
    f.sandbox.prepare(&record, true);
    let sub = f.git.join("modules/late");
    git_dir(&sub);
    std::fs::create_dir_all(sub.join("hooks")).unwrap();
    std::fs::write(sub.join("hooks/post-checkout"), "#!/bin/sh\nlate\n").unwrap();
    std::fs::write(f.git.join("hooks/pre-commit"), "#!/bin/sh\nwritten around the bind\n").unwrap();

    let tells = f.guard(3);
    assert_eq!(tells.len(), 2, "{tells:?}");
    let late = tells.iter().find(|t| t.contains("post-checkout")).unwrap();
    assert!(late.contains("copied there too and runs in the sandbox"), "{late}");
    let around = tells.iter().find(|t| t.contains("pre-commit")).unwrap();
    assert!(!around.contains("copied there"), "{around}");
    assert!(!sub.join("hooks/post-checkout").exists() && !f.git.join("hooks/pre-commit").exists());
    let moved = f.sandbox.dir.join(name(&sub)).join(HOOKS).join("post-checkout");
    assert_eq!(std::fs::read_to_string(moved).unwrap(), "#!/bin/sh\nlate\n");
    assert!(!f.sandbox.dir.join(name(&f.git)).join(HOOKS).join("pre-commit").exists());

    let before = Sandbox { created: false, ..f.sandbox.clone() };
    assert!(!before.unbound(&sub), "before create nothing counts as unbound");
}

#[test]
fn the_system_script_includes_the_mounted_config() {
    assert_eq!(
        SYSTEM_SCRIPT,
        "set -e\n\
         f=/run/devsandbox/git-hooks/config\n\
         [ -w /etc ] || { echo \"/etc isn't writable\" >&2; exit 3; }\n\
         if ! grep -qxF \"\tpath = $f\" /etc/gitconfig 2>/dev/null; then\n  \
         t=/etc/gitconfig.tmp.$$\n  \
         { cat /etc/gitconfig 2>/dev/null || true; printf '[include]\\n\\tpath = %s\\n' \"$f\"; } > \"$t\"\n  \
         chmod 644 \"$t\"\n  \
         mv \"$t\" /etc/gitconfig\n\
         fi\n"
    );
    assert_eq!(format!("{MOUNT}/{INCLUDE}"), "/run/devsandbox/git-hooks/config");
}

#[test]
fn checkout_name_is_the_git_dirs_name() {
    assert!(name(Path::new("/r/repo/.git")).starts_with("repo-"));
    assert_eq!(name(Path::new("/r/repo/.git")), checkout_name(Path::new("/r/repo/.git")));
}
