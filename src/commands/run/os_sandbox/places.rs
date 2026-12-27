//! Where the things a policy names are on this host
//! (docs/architecture/instances/os-sandbox.md, *The policy*): the logins,
//! histories and sockets to hide, and the git files the user's own git acts
//! on. The lists are pure; the rest looks at the disk, and follows every
//! link, as both sandboxes go by where a path really is.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::policy::{Access, Kind, Rule, check_name};
use crate::commands::run::git;
use crate::state::Instance;

pub(super) type Var<'a> = &'a dyn Fn(&str) -> Option<OsString>;

const IN_HOME: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".terraform.d/credentials.tfrc.json",
    ".password-store",
    ".claude/.credentials.json",
    ".claude.json",
    ".codex/auth.json",
    ".Xauthority",
    ".bash_history",
    ".bash_sessions",
    ".zsh_history",
    ".zsh_sessions",
    ".mozilla",
    "snap/firefox",
    "snap/chromium",
    ".var/app/org.mozilla.firefox",
    ".var/app/com.google.Chrome",
    ".var/app/org.chromium.Chromium",
    ".var/app/com.brave.Browser",
    "Library/Keychains",
    "Library/Cookies",
    "Library/Safari",
    "Library/Containers/com.apple.Safari",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Arc",
    "Library/Application Support/Vivaldi",
];

const IN_CONFIG: &[&str] = &[
    "devsandbox",
    "gcloud",
    "gh",
    "git/credentials",
    "google-chrome",
    "google-chrome-beta",
    "chromium",
    "BraveSoftware",
    "microsoft-edge",
    "vivaldi",
];

const IN_DATA: &[&str] = &["keyrings", "kwalletd", "fish/fish_history"];

const MOVED: &[(&str, &str)] = &[
    ("GNUPGHOME", ""),
    ("DOCKER_CONFIG", ""),
    ("GH_CONFIG_DIR", ""),
    ("CLOUDSDK_CONFIG", ""),
    ("AZURE_CONFIG_DIR", ""),
    ("PASSWORD_STORE_DIR", ""),
    ("AWS_SHARED_CREDENTIALS_FILE", ""),
    ("AWS_CONFIG_FILE", ""),
    ("KUBECONFIG", ""),
    ("NETRC", ""),
    ("HISTFILE", ""),
    ("XAUTHORITY", ""),
    ("NPM_CONFIG_USERCONFIG", ""),
    ("npm_config_userconfig", ""),
    ("CARGO_HOME", "credentials"),
    ("CARGO_HOME", "credentials.toml"),
    ("CODEX_HOME", "auth.json"),
    ("CLAUDE_CONFIG_DIR", ".credentials.json"),
    ("CLAUDE_CONFIG_DIR", ".claude.json"),
    ("ZDOTDIR", ".zsh_history"),
];

const SOCKET_VARS: &[&str] = &["SSH_AUTH_SOCK", "DOCKER_HOST", "CONTAINER_HOST", "TMUX", "VSCODE_IPC_HOOK", "VSCODE_IPC_HOOK_CLI"];

const USUAL_SOCKETS: &[&str] = &["/var/run/docker.sock", "/run/docker.sock", "/run/podman/podman.sock"];

pub(super) fn hidden(home: &Path, var: Var) -> Vec<PathBuf> {
    let base = |name: &str, usual: &str| {
        let moved = var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        std::iter::once(home.join(usual)).chain(moved).collect::<Vec<_>>()
    };
    let below = |bases: Vec<PathBuf>, names: &[&str]| -> Vec<PathBuf> { bases.iter().flat_map(|b| names.iter().map(|n| b.join(n))).collect() };
    let mut out: Vec<PathBuf> = IN_HOME.iter().map(|n| home.join(n)).collect();
    out.extend(below(base("XDG_CONFIG_HOME", ".config"), IN_CONFIG));
    out.extend(below(base("XDG_DATA_HOME", ".local/share"), IN_DATA));
    for (name, file) in MOVED {
        let Some(value) = var(name) else { continue };
        let set = std::env::split_paths(&value).map(|p| if file.is_empty() { p } else { p.join(file) });
        out.extend(set.filter(|p| p.is_absolute() && !home.starts_with(p) && !p.starts_with("/dev")));
    }
    out
}

pub(super) fn devsandboxes(home: &Path, var: Var) -> Vec<PathBuf> {
    use crate::serve::endpoint::{socket_dir_from, state_dir_from};
    let home = Some(home.as_os_str());
    let data = crate::daemon_config::data_dir_from(var("XDG_DATA_HOME"), home.map(OsStr::to_os_string)).ok();
    let state = state_dir_from(var("XDG_STATE_HOME").as_deref(), home);
    let runtime = socket_dir_from(var("XDG_RUNTIME_DIR").as_deref(), var("XDG_STATE_HOME").as_deref(), home);
    data.into_iter().chain(state).chain(runtime).collect()
}

pub(super) fn cache(home: &Path, var: Var) -> PathBuf {
    let moved = var("XDG_CACHE_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    moved.unwrap_or_else(|| home.join(".cache")).join("devsandbox")
}

pub(super) fn socket_in(value: &OsStr) -> Option<PathBuf> {
    let value = value.to_str()?;
    let value = value.strip_prefix("unix://").unwrap_or(value);
    let path = value.split(',').next().filter(|p| p.starts_with('/'))?;
    Some(path.into())
}

pub(super) fn named_sockets(var: Var) -> Vec<PathBuf> {
    let named = SOCKET_VARS.iter().filter_map(|name| socket_in(&var(name)?));
    named.chain(USUAL_SOCKETS.iter().map(PathBuf::from)).collect()
}

pub(super) fn bound_sockets(proc_net_unix: &str) -> Vec<PathBuf> {
    let path = |line: &str| line.find(" /").map(|at| PathBuf::from(&line[at + 1..]));
    let mut out: Vec<PathBuf> = proc_net_unix.lines().skip(1).filter_map(path).collect();
    out.sort();
    out.dedup();
    out
}

pub(super) fn listening_sockets() -> Vec<PathBuf> {
    match cfg!(target_os = "linux") {
        true => bound_sockets(&std::fs::read_to_string("/proc/net/unix").unwrap_or_default()),
        false => Vec::new(),
    }
}

pub(super) fn real_socket(path: &Path) -> Option<PathBuf> {
    let real = path.canonicalize().ok()?;
    let is_socket = std::os::unix::fs::FileTypeExt::is_socket(&real.metadata().ok()?.file_type());
    (is_socket && check_name(&real).is_ok()).then_some(real)
}

pub(super) fn find(path: &Path) -> Option<(PathBuf, Kind)> {
    let real = crate::worker_policy::resolve(path)?;
    let kind = match real.metadata() {
        Ok(meta) if meta.is_dir() => Kind::Dir,
        Ok(_) => Kind::File,
        Err(_) => Kind::Absent,
    };
    Some((real, kind))
}

pub(super) fn rules(paths: impl IntoIterator<Item = PathBuf>, access: Access) -> Vec<Rule> {
    paths.into_iter().filter_map(|p| find(&p)).map(|(path, kind)| Rule::new(path, access, kind)).collect()
}

pub(super) fn kept(path: &Path) -> Vec<Rule> {
    let name = path.file_name().unwrap_or_default();
    let Some(real_dir) = path.parent().and_then(|d| d.canonicalize().ok()) else { return Vec::new() };
    let mut out = rules([path.to_path_buf()], Access::ReadOnly);
    if path.is_symlink() {
        out.push(Rule::new(real_dir.join(name), Access::ReadOnly, Kind::Link));
    }
    out
}

const ACTED_ON: [&str; 5] = ["config", "config.worktree", "hooks", "commondir", "gitdir"];

#[derive(Debug, Default)]
pub(super) struct Git {
    pub common: Option<PathBuf>,
    pub dirs: Vec<PathBuf>,
    pub others: Vec<PathBuf>,
    pub pointers: Vec<PathBuf>,
}

impl Git {
    pub(super) fn of(info: &Instance) -> Result<Git> {
        let Some(top) = info.base_folder.ancestors().find(|d| d.join(".git").symlink_metadata().is_ok()) else {
            return Ok(Git::default());
        };
        let (own, common) = git::git_dirs(top)?;
        let common = common.canonicalize().with_context(|| format!("cannot resolve {}", common.display()))?;
        let mut out = Git { pointers: vec![top.join(".git")], ..Git::default() };
        let admins = common.join("worktrees");
        let mine: Vec<PathBuf> = [own.canonicalize().ok(), info.worktree.as_deref().and_then(admin_of)].into_iter().flatten().collect();
        out.dirs.push(common.clone());
        for admin in dirs_in(&admins) {
            let gitfile = std::fs::read_to_string(admin.join("gitdir")).ok().map(|text| admin.join(text.trim()));
            let tree = gitfile.as_deref().and_then(Path::parent).and_then(|t| t.canonicalize().ok());
            if mine.contains(&admin) || tree.is_some_and(|t| t.starts_with(&info.folder)) {
                out.dirs.push(admin);
            } else {
                out.others.push(admin);
            }
            out.pointers.extend(gitfile);
        }
        let submodules = crate::git_guard::hooks::submodule_dirs(&out.dirs);
        out.dirs.extend(submodules);
        out.pointers.retain(|p| p.is_file());
        out.common = Some(common);
        Ok(out)
    }

    pub(super) fn rules(&self) -> Vec<Rule> {
        let mut out: Vec<Rule> = Vec::new();
        out.extend(self.common.iter().map(|c| Rule::new(c, Access::Writable, Kind::Dir)));
        out.extend(self.others.iter().map(|d| Rule::new(d, Access::ReadOnly, Kind::Dir)));
        let acted_on = self.dirs.iter().flat_map(|d| ACTED_ON.map(|n| d.join(n)));
        out.extend(self.pointers.iter().cloned().chain(acted_on).flat_map(|p| kept(&p)));
        out
    }

    pub(super) fn fill_in(&self) -> Result<()> {
        for dir in &self.dirs {
            let (hooks, config) = (dir.join("hooks"), dir.join("config.worktree"));
            if hooks.symlink_metadata().is_err() {
                std::fs::create_dir(&hooks).with_context(|| format!("cannot create {}", hooks.display()))?;
            }
            super::create_if_missing(&config, "")?;
        }
        Ok(())
    }
}

fn admin_of(worktree: &Path) -> Option<PathBuf> {
    git::git_dirs(worktree).ok()?.0.canonicalize().ok()
}

fn dirs_in(dir: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut out: Vec<PathBuf> = entries.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    out.sort();
    out
}

pub(super) fn set_aside_commondir(common: &Path) -> Result<Option<PathBuf>> {
    let planted = common.join("commondir");
    if planted.symlink_metadata().is_err() {
        return Ok(None);
    }
    let free = (1..).map(|n| common.join(format!("commondir.refused-{n}"))).find(|p| p.symlink_metadata().is_err());
    let to = free.context("no free name")?;
    std::fs::rename(&planted, &to).with_context(|| format!("cannot move {} away", planted.display()))?;
    Ok(Some(to))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::run::git::tests::{base_and_worktree, temp};

    fn vars(set: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |name| set.iter().find(|(k, _)| *k == name).map(|(_, v)| v.into())
    }

    #[test]
    fn logins_are_hidden_where_they_usually_are_and_where_the_env_moved_them() {
        let var = vars(&[
            ("XDG_CONFIG_HOME", "/cfg"),
            ("GH_CONFIG_DIR", "/moved/gh"),
            ("CARGO_HOME", "/cargo"),
            ("KUBECONFIG", "/k/one:/k/two"),
            ("AWS_CONFIG_FILE", "/dev/null"),
            ("GNUPGHOME", "/home"),
            ("DOCKER_CONFIG", "relative"),
        ]);
        let got = hidden(Path::new("/home/u"), &var);
        for path in ["/home/u/.ssh", "/home/u/.config/gh", "/cfg/gh", "/moved/gh", "/cargo/credentials.toml", "/k/one", "/k/two"] {
            assert!(got.contains(&path.into()), "{path}");
        }
        for path in ["/dev/null", "/home", "relative"] {
            assert!(!got.contains(&path.into()), "{path}");
        }
    }

    #[test]
    fn devsandboxs_own_dirs_follow_the_env() {
        let var = vars(&[("XDG_DATA_HOME", "/d"), ("XDG_RUNTIME_DIR", "/run/user/1")]);
        let got = devsandboxes(Path::new("/home/u"), &var);
        assert_eq!(got, ["/d/devsandbox", "/home/u/.local/state/devsandbox", "/run/user/1/devsandbox"].map(PathBuf::from));
        assert_eq!(cache(Path::new("/home/u"), &var), Path::new("/home/u/.cache/devsandbox"));
    }

    #[test]
    fn a_socket_is_read_from_each_way_of_naming_one() {
        let read = |v: &str| socket_in(OsStr::new(v)).map(|p| p.display().to_string());
        assert_eq!(read("/a/agent.1").unwrap(), "/a/agent.1");
        assert_eq!(read("unix:///var/run/d.sock").unwrap(), "/var/run/d.sock");
        assert_eq!(read("/tmp/tmux-1/default,123,0").unwrap(), "/tmp/tmux-1/default");
        assert_eq!((read("tcp://1.2.3.4:2375"), read("")), (None, None));
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n\
                     0000000000000000: 00000002 00000000 00010000 0001 01 21 /home/u/my agent.sock\n\
                     0000000000000000: 00000003 00000000 00000000 0001 03 22\n\
                     0000000000000000: 00000002 00000000 00010000 0001 01 23 @/tmp/.X11-unix/X0\n";
        assert_eq!(bound_sockets(table), [PathBuf::from("/home/u/my agent.sock")]);
    }

    fn instance(base: &Path, worktree: Option<&Path>) -> Instance {
        let mut info = crate::broker::policy::tests::instance("web", Vec::new());
        info.base_folder = base.to_path_buf();
        info.worktree = worktree.map(Path::to_path_buf);
        info.folder = worktree.unwrap_or(base).to_path_buf();
        info
    }

    #[test]
    fn a_worktree_writes_the_shared_git_dir_but_not_what_your_own_git_acts_on() {
        let root = temp("os-sandbox-git").canonicalize().unwrap();
        let (base, worktree) = base_and_worktree(&root);
        let (base, worktree) = (base.canonicalize().unwrap(), worktree.canonicalize().unwrap());
        let common = base.join(".git");
        let sub = common.join("modules/lib/sub");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let of_worktree = Git::of(&instance(&base, Some(&worktree))).unwrap();
        assert_eq!(of_worktree.common.as_ref(), Some(&common));
        let admin = admin_of(&worktree).unwrap();
        assert_eq!(of_worktree.dirs, [common.clone(), admin.clone(), sub.clone()]);
        assert!(of_worktree.others.is_empty());
        assert_eq!(of_worktree.pointers, [worktree.join(".git")]);
        let rules = of_worktree.rules();
        let says = |path: PathBuf| rules.iter().find(|r| r.path == path).map(|r| (r.access, r.kind));
        assert_eq!(says(common.clone()), Some((Access::Writable, Kind::Dir)));
        assert_eq!(says(common.join("config")), Some((Access::ReadOnly, Kind::File)));
        assert_eq!(says(common.join("commondir")), Some((Access::ReadOnly, Kind::Absent)));
        assert_eq!(says(admin.join("commondir")), Some((Access::ReadOnly, Kind::File)));
        assert_eq!(says(sub.join("config")), Some((Access::ReadOnly, Kind::Absent)));
        assert_eq!(says(worktree.join(".git")), Some((Access::ReadOnly, Kind::File)));

        let of_base = Git::of(&instance(&base, None)).unwrap();
        assert_eq!(of_base.others, [admin], "another tree's admin dir is not this instance's");
        assert_eq!(Git::of(&instance(&root, None)).unwrap().common, None, "a folder outside any repo");
        std::fs::create_dir(root.join("odd")).unwrap();
        std::os::unix::fs::symlink(&common, root.join("odd/.git")).unwrap();
        assert!(Git::of(&instance(&root.join("odd"), None)).is_err(), "never started with a git dir left unprotected");

        of_worktree.fill_in().unwrap();
        assert!(sub.join("hooks").is_dir() && common.join("config.worktree").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_link_in_the_place_of_a_kept_file_is_kept_with_what_it_leads_to() {
        let root = temp("os-sandbox-link").canonicalize().unwrap();
        std::fs::write(root.join("real"), "").unwrap();
        std::os::unix::fs::symlink("real", root.join("config")).unwrap();
        let got = kept(&root.join("config"));
        let want = [("real", Kind::File), ("config", Kind::Link)].map(|(n, kind)| Rule::new(root.join(n), Access::ReadOnly, kind));
        assert_eq!(got, want);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_planted_commondir_is_moved_out_of_the_way() {
        let common = temp("os-sandbox-commondir");
        std::fs::create_dir_all(&common).unwrap();
        assert_eq!(set_aside_commondir(&common).unwrap(), None);
        for n in 1..3 {
            std::fs::write(common.join("commondir"), "/evil").unwrap();
            assert_eq!(set_aside_commondir(&common).unwrap(), Some(common.join(format!("commondir.refused-{n}"))));
            assert!(!common.join("commondir").exists());
        }
        std::fs::remove_dir_all(&common).unwrap();
    }
}
