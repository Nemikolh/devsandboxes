//! The one way the host runs git on a sandbox's repo.
//!
//! A sandbox bind-mounts the repo (and, for worktree instances, the base
//! repo's `.git`) read-write, so anything in the container can write
//! `.git/config` and `.git/hooks`. Host git reads both: a planted hook, or a
//! config key such as `core.fsmonitor`, `core.sshCommand`, a filter driver or
//! `include.path`, would run as the host user during `worktree add`, `fetch`,
//! `worktree remove`, … — and dispatchers let a container trigger those calls
//! itself. [`host_git`] therefore disables hooks and fsmonitor on the command
//! line and refuses repos whose local config holds anything outside a small
//! allowlist of keys known not to run commands. The config is read as files,
//! never via `git config`, which would follow includes.
//!
//! The same container can also *point* host git elsewhere: a `gitdir:` file
//! or `commondir` naming another host repo, or a symlink in the git dir
//! (`refs/heads`, `objects`, `index`, …) redirecting its reads and writes.
//! So a `.git` symlink is refused, a `gitdir:` file only accepted when it is
//! a linked worktree git itself made (`<common>/worktrees/<name>` whose
//! `gitdir` back-pointer names this checkout), `commondir` only in such an
//! admin dir, and no symlink may sit in the git dirs where git looks
//! ([`symlinks`]). [`dir_findings`] lists every refused key and every
//! pointer in the git dirs [`git_dirs`] resolved: the one definition of
//! dangerous, which [`host_git`] refuses on.
//!
//! A sandbox also writes the checkout's `.gitattributes`: `filter=<name>`
//! there makes a host checkout (`worktree add`, `reset --hard`, …) run a
//! filter driver the *user's* global or system config defines, git-lfs
//! included (which then fetches with the user's credentials from a URL the
//! sandbox's `.lfsconfig` names). The repo's own `filter.*` keys are refused
//! above; for the rest every host git gets `GIT_LFS_SKIP_SMUDGE=1` and, per
//! driver name in those configs ([`filter_args`]), overrides that make it
//! pass content through unchanged.
//!
//! A config the parser can't read refuses the repo (fail closed): whatever
//! git might read differently is refused. [`read_remotes`] only reads data,
//! for a checkout a sandbox may have written: no key is refused, the file is
//! opened without following a symlink or blocking (a planted FIFO is
//! refused), at most [`MAX_CONFIG`] bytes are read, and `include.path` /
//! `includeIf` are never followed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

pub(crate) fn host_git(repo: &Path) -> Result<Command> {
    let filters = checked(repo, &crate::git_guard::held)?;
    Ok(git_command(repo, &filters))
}

pub(crate) fn host_git_bare(dir: &Path) -> Result<Command> {
    check_dirs(dir, dir, dir)?;
    let mut cmd = Command::new("git");
    cmd.args(SAFE_ARGS).args(filter_args()).arg("--git-dir").arg(dir);
    Ok(safe_env(cmd))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum IndexAt<'a> {
    Tree { tree: &'a Path, gitfile: Option<&'a str> },
    GitDir(&'a Path),
}

pub(crate) fn host_git_index(at: IndexAt, passes: &dyn Fn(&Finding) -> bool) -> Result<Command> {
    let (shown, gitdir, common) = match at {
        IndexAt::Tree { tree, gitfile } => {
            let (gitdir, common) = match git_dirs(tree) {
                Ok(dirs) => dirs,
                Err(e) => held_gitfile(tree, gitfile).ok_or(e)?,
            };
            (tree, gitdir, common)
        }
        IndexAt::GitDir(dir) => (dir, dir.to_path_buf(), dir.to_path_buf()),
    };
    let refused = dir_findings(&gitdir, &common)
        .into_iter()
        .find(|f| !matches!(f, Finding::Key { .. } | Finding::Unlisted(..)) && !passes(f));
    if let Some(f) = refused {
        bail!("refusing to read the index of {}: {}", shown.display(), f.refusal(shown));
    }
    let mut cmd = Command::new(index_git());
    cmd.args(SAFE_ARGS).args(filter_args());
    match at {
        IndexAt::Tree { tree, .. } => cmd.arg("-C").arg(tree),
        IndexAt::GitDir(dir) => cmd.arg("--git-dir").arg(dir).current_dir("/"),
    };
    cmd.arg("ls-files");
    if sparse_listing() {
        cmd.arg("--sparse");
    }
    cmd.args(["--stage", "-z"]);
    let mut cmd = safe_env(cmd);
    cmd.env_remove("GIT_INDEX_FILE");
    Ok(cmd)
}

#[cfg(test)]
thread_local! {
    pub(crate) static INDEX_GIT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

fn index_git() -> PathBuf {
    #[cfg(test)]
    if let Some(program) = INDEX_GIT.with(|g| g.borrow().clone()) {
        return program;
    }
    PathBuf::from("git")
}

fn held_gitfile(tree: &Path, held: Option<&str>) -> Option<(PathBuf, PathBuf)> {
    let dotgit = tree.join(".git");
    let bytes = read_regular(&dotgit).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    if text.trim() != held?.trim() {
        return None;
    }
    let dir = tree.join(text.strip_prefix("gitdir:")?.trim()).canonicalize().ok()?;
    Some((dir.clone(), dir))
}

fn sparse_listing() -> bool {
    static SPARSE: OnceLock<bool> = OnceLock::new();
    *SPARSE.get_or_init(|| {
        let out = safe_env(Command::new("git")).arg("--version").current_dir("/").stderr(Stdio::null()).output();
        let version = out.ok().and_then(|o| parse_version(&String::from_utf8_lossy(&o.stdout)));
        version.is_none_or(|v| v >= SPARSE_SINCE)
    })
}

const SPARSE_SINCE: (u32, u32) = (2, 35);

fn parse_version(out: &str) -> Option<(u32, u32)> {
    let mut parts = out.trim().strip_prefix("git version ")?.split(['.', ' ']);
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

pub(crate) const INDEX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
pub(crate) const MAX_INDEX_LISTING: usize = 128 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexEntry {
    pub mode: u32,
    pub path: PathBuf,
}

pub(crate) const GITLINK: u32 = 0o160000;
pub(crate) const SPARSE_DIR: u32 = 0o040000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexError {
    Unreadable(String),
    Skipped(String),
}

pub(crate) fn read_index(at: IndexAt, passes: &dyn Fn(&Finding) -> bool) -> std::result::Result<Vec<IndexEntry>, IndexError> {
    read_index_within(at, passes, MAX_INDEX_LISTING, INDEX_TIMEOUT)
}

pub(crate) fn read_index_within(
    at: IndexAt,
    passes: &dyn Fn(&Finding) -> bool,
    cap: usize,
    timeout: std::time::Duration,
) -> std::result::Result<Vec<IndexEntry>, IndexError> {
    let mut cmd = host_git_index(at, passes).map_err(|e| IndexError::Skipped(format!("{e:#}")))?;
    let out = run_listing(&mut cmd, cap, timeout).map_err(IndexError::Skipped)?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(match control_read(&cmd, cap, timeout) {
            Ok(()) => IndexError::Unreadable(format!("git failed: {why}")),
            Err(control) => IndexError::Skipped(format!("git fails without the index too: {control}")),
        });
    }
    parse_stage(&out.stdout).map_err(IndexError::Skipped)
}

fn run_listing(cmd: &mut Command, cap: usize, timeout: std::time::Duration) -> std::result::Result<crate::runtime::bounded::Output, String> {
    use crate::runtime::bounded;
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(cmd, 0);
    let out = bounded::run(cmd, cap, timeout).map_err(|e| match e {
        bounded::Error::TimedOut(d) => format!("git timed out after {}", bounded::human(d)),
        bounded::Error::Io(e) => format!("cannot run git: {e}"),
    })?;
    if out.truncated {
        return Err(format!("git listed more than {cap} bytes"));
    }
    if out.status.code().is_none() {
        return Err(format!("git was killed: {}", out.status));
    }
    Ok(out)
}

fn control_read(cmd: &Command, cap: usize, timeout: std::time::Duration) -> std::result::Result<(), String> {
    let dir = fresh_dir().map_err(|e| format!("cannot make a dir for a read without the index: {e}"))?;
    let mut control = Command::new(cmd.get_program());
    control.args(cmd.get_args()).stdin(Stdio::null());
    for (key, value) in cmd.get_envs() {
        match value {
            Some(value) => control.env(key, value),
            None => control.env_remove(key),
        };
    }
    if let Some(at) = cmd.get_current_dir() {
        control.current_dir(at);
    }
    control.env("GIT_INDEX_FILE", dir.join("index"));
    let out = run_listing(&mut control, cap, timeout);
    let _ = std::fs::remove_dir_all(&dir);
    let out = out?;
    match out.status.success() {
        true => Ok(()),
        false => Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("").trim().to_string()),
    }
}

fn fresh_dir() -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("devsandbox-index-{}-{n}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    Ok(dir)
}

pub(crate) fn parse_stage(out: &[u8]) -> std::result::Result<Vec<IndexEntry>, String> {
    let mut entries = Vec::new();
    for record in out.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let bad = || format!("unexpected ls-files output `{}`", String::from_utf8_lossy(record));
        let tab = record.iter().position(|b| *b == b'\t').ok_or_else(bad)?;
        let (head, path) = (&record[..tab], &record[tab + 1..]);
        let mode = head.split(|b| *b == b' ').next().and_then(|m| std::str::from_utf8(m).ok()).ok_or_else(bad)?;
        let mode = u32::from_str_radix(mode, 8).map_err(|_| bad())?;
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if path.is_empty() {
            return Err(bad());
        }
        entries.push(IndexEntry { mode, path: path_of(path) });
    }
    Ok(entries)
}

#[cfg(unix)]
fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(bytes))
}

#[cfg(not(unix))]
fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

pub(crate) fn host_git_new(dir: &Path) -> Result<Command> {
    if !dir.is_dir() {
        bail!("refusing to run git in {}: not a directory", dir.display());
    }
    if dir.join(".git").symlink_metadata().is_ok() {
        bail!("refusing to run git in {}: it holds a .git already", dir.display());
    }
    Ok(git_command(dir, &[]))
}

const SAFE_ARGS: [&str; 4] = ["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];

fn git_command(repo: &Path, held_filters: &[String]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(SAFE_ARGS).args(filter_args()).args(held_filters).arg("-C").arg(repo);
    safe_env(cmd)
}

fn safe_env(mut cmd: Command) -> Command {
    cmd.stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .envs(FILTER_VALUES);
    for var in ["GIT_DIR", "GIT_COMMON_DIR", "GIT_WORK_TREE"] {
        cmd.env_remove(var);
    }
    cmd
}

fn filter_args() -> &'static [String] {
    static ARGS: OnceLock<Vec<String>> = OnceLock::new();
    ARGS.get_or_init(|| neutral_filter_args(&user_filter_names(&[])))
}

const FILTER_VALUES: [(&str, &str); 3] =
    [("DEVSANDBOX_GIT_EMPTY", ""), ("DEVSANDBOX_GIT_CAT", "cat"), ("DEVSANDBOX_GIT_FALSE", "false")];

fn neutral_filter_args(names: &BTreeSet<String>) -> Vec<String> {
    let [(empty, _), (cat, _), (no, _)] = FILTER_VALUES;
    names
        .iter()
        .flat_map(|name| {
            [("smudge", cat), ("clean", cat), ("process", empty), ("required", no)]
                .map(|(key, var)| format!("--config-env=filter.{name}.{key}={var}"))
        })
        .collect()
}

fn user_filter_names(env: &[(&str, &std::ffi::OsStr)]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for scope in ["--global", "--system"] {
        let mut cmd = safe_env(Command::new("git"));
        cmd.args(["config", scope, "--includes", "-z", "--name-only", "--get-regexp", r"^filter\."])
            .current_dir("/")
            .envs(env.iter().copied())
            .stderr(Stdio::null());
        if let Some(out) = cmd.output().ok().filter(|out| out.status.success()) {
            names.extend(parse_filter_names(&out.stdout));
        }
    }
    names
}

fn parse_filter_names(out: &[u8]) -> BTreeSet<String> {
    out.split(|b| *b == 0)
        .filter_map(|key| String::from_utf8_lossy(key).strip_prefix("filter.")?.rsplit_once('.').map(|(name, _)| name.to_string()))
        .filter(|name| !name.is_empty())
        .collect()
}

pub(crate) fn check_repo(repo: &Path) -> Result<()> {
    checked(repo, &crate::git_guard::held).map(drop)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Held {
    pub file: PathBuf,
    pub key: String,
    pub value: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Holds {
    pub clone: bool,
    pub keys: Vec<Held>,
}

type HeldOf<'a> = &'a dyn Fn(&Path) -> Holds;

fn checked(repo: &Path, held_of: HeldOf) -> Result<Vec<String>> {
    let (gitdir, common) = git_dirs(repo)?;
    check_held(repo, &gitdir, &common, held_of)
}

fn check_held(repo: &Path, gitdir: &Path, common: &Path, held_of: HeldOf) -> Result<Vec<String>> {
    let canonical = common.canonicalize().ok();
    let held = canonical.as_deref().map(held_of).unwrap_or_default();
    let passes = |f: &Finding| match (f, &canonical) {
        (Finding::Key { key, .. }, Some(_)) if held.clone => recordable(key),
        (Finding::Key { file, key, value }, Some(canonical)) => {
            recordable(key)
                && file.strip_prefix(common).is_ok_and(|rel| {
                    let file = canonical.join(rel);
                    held.keys.iter().any(|h| h.file == file && &h.key == key && &h.value == value)
                })
        }
        _ => false,
    };
    let findings = dir_findings(gitdir, common);
    if let Some(f) = findings.iter().find(|f| !passes(f)) {
        bail!("refusing to run git on {}: {}", repo.display(), f.refusal(repo));
    }
    let mut filters: BTreeSet<String> =
        held.keys.iter().filter(|h| recordable(&h.key)).filter_map(|h| filter_name(&h.key)).collect();
    if held.clone {
        filters.extend(findings.iter().filter_map(|f| match f {
            Finding::Key { key, .. } => filter_name(key),
            _ => None,
        }));
    }
    Ok(neutral_filter_args(&filters))
}

fn filter_name(key: &str) -> Option<String> {
    let (name, _) = key.strip_prefix("filter.")?.rsplit_once('.')?;
    (!name.is_empty()).then(|| name.to_string())
}

pub(crate) fn recordable(key: &str) -> bool {
    let Some((section, rest)) = key.split_once('.') else { return false };
    let driver = || rest.rsplit_once('.').is_some_and(|(name, _)| !name.is_empty());
    match section {
        "core" => matches!(rest, "hookspath" | "fsmonitor" | "editor"),
        "filter" | "diff" | "merge" => driver(),
        "alias" | "gpg" => true,
        "sequence" => rest == "editor",
        "commit" | "tag" => rest == "gpgsign",
        "user" => rest == "signingkey",
        "remote" => rest == "pushdefault",
        _ => false,
    }
}

pub(crate) struct Origin {
    pub common: PathBuf,
    pub url: Option<String>,
}

pub(crate) fn read_origin(repo: &Path) -> Result<Origin> {
    let (gitdir, common) = git_dirs(repo)?;
    check_held(repo, &gitdir, &common, &crate::git_guard::held)?;
    let config = common.join("config");
    let url = match std::fs::read(&config) {
        Ok(bytes) => {
            let entries = parse_config(&String::from_utf8_lossy(&bytes))
                .map_err(|why| anyhow::anyhow!("cannot parse {} ({why})", config.display()))?;
            origin_url(&entries)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", config.display())),
    };
    let common = common.canonicalize().with_context(|| format!("cannot resolve {}", common.display()))?;
    Ok(Origin { common, url })
}

pub(crate) const MAX_CONFIG: u64 = 1 << 20;

pub(crate) fn read_remotes(repo: &Path, keep: impl Fn(&str) -> bool) -> Result<Vec<crate::state::FolderRemote>> {
    let (_, common) = git_dirs(repo)?;
    let config = common.join("config");
    let bytes = match read_regular(&config) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", config.display())),
    };
    let entries = parse_config(&String::from_utf8_lossy(&bytes))
        .map_err(|why| anyhow::anyhow!("cannot parse {} ({why})", config.display()))?;
    Ok(remotes_of(&entries, keep))
}

pub(crate) fn read_regular(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind, Read};
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path)?.is_symlink() {
        return Err(Error::other("a symlink"));
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::other("not a regular file"));
    }
    if meta.len() > MAX_CONFIG {
        return Err(Error::new(ErrorKind::InvalidData, format!("bigger than {MAX_CONFIG} bytes")));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CONFIG + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_CONFIG {
        return Err(Error::new(ErrorKind::InvalidData, format!("bigger than {MAX_CONFIG} bytes")));
    }
    Ok(bytes)
}

fn remotes_of(entries: &[Entry], keep: impl Fn(&str) -> bool) -> Vec<crate::state::FolderRemote> {
    let mut out: Vec<crate::state::FolderRemote> = Vec::new();
    for e in entries.iter().filter(|e| e.section == "remote") {
        let (Some(name), Some(value)) = (&e.subsection, e.value.as_deref().filter(|v| !v.is_empty())) else {
            continue;
        };
        if !matches!(e.key.as_str(), "url" | "pushurl") || !keep(value) {
            continue;
        }
        let i = match out.iter().position(|r| &r.name == name) {
            Some(i) => i,
            None => {
                out.push(crate::state::FolderRemote { name: name.clone(), ..Default::default() });
                out.len() - 1
            }
        };
        let list = if e.key == "url" { &mut out[i].urls } else { &mut out[i].pushurls };
        list.push(value.to_string());
    }
    out
}

fn origin_url(entries: &[Entry]) -> Option<String> {
    entries
        .iter()
        .find(|e| e.section == "remote" && e.subsection.as_deref() == Some("origin") && e.key == "url")
        .and_then(|e| e.value.clone())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Finding {
    Commondir(PathBuf),
    Symlink(PathBuf),
    Alternates(PathBuf),
    Unlisted(PathBuf, String),
    Unreadable(PathBuf, String),
    Unparsable(PathBuf, String),
    Key { file: PathBuf, key: String, value: Option<String> },
}

impl Finding {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Finding::Commondir(p)
            | Finding::Symlink(p)
            | Finding::Alternates(p)
            | Finding::Unlisted(p, _)
            | Finding::Unreadable(p, _)
            | Finding::Unparsable(p, _) => p,
            Finding::Key { file, .. } => file,
        }
    }

    fn refusal(&self, repo: &Path) -> String {
        let shown = |p: &Path| p.strip_prefix(repo).unwrap_or(p).display().to_string();
        match self {
            Finding::Commondir(p) => format!(
                "{} exists in a main git dir, which points host git at another repo; a sandbox may \
                 have written it — review and remove it",
                shown(p)
            ),
            Finding::Symlink(p) => format!(
                "{} is a symlink, which points host git at files outside the repo; a sandbox may \
                 have written it — review and remove it",
                shown(p)
            ),
            Finding::Alternates(p) => format!(
                "{} exists, which points host git at another object store; a sandbox may have \
                 written it — review and remove it",
                shown(p)
            ),
            Finding::Unlisted(_, why) => why.clone(),
            Finding::Unreadable(p, why) => format!("cannot read {}: {why}", shown(p)),
            Finding::Unparsable(p, why) => format!("cannot parse {} ({why}); review and fix it by hand", shown(p)),
            Finding::Key { file, key, value } if key == PUSH_DEFAULT => format!(
                "{} sets {key} to `{}`, which names no configured remote, so a push goes to that URL; a sandbox \
                 may have written it — review and remove it",
                shown(file),
                value.as_deref().unwrap_or_default()
            ),
            Finding::Key { file, key, .. } => format!(
                "{} sets {key}, which can run commands on the host; a sandbox may have \
                 written it — review and remove it",
                shown(file)
            ),
        }
    }
}

fn check_dirs(repo: &Path, gitdir: &Path, common: &Path) -> Result<()> {
    match dir_findings(gitdir, common).first() {
        Some(f) => bail!("refusing to run git on {}: {}", repo.display(), f.refusal(repo)),
        None => Ok(()),
    }
}

pub(crate) fn dir_findings(gitdir: &Path, common: &Path) -> Vec<Finding> {
    let mut found = pointer_findings(gitdir, common);
    let mut entries = Vec::new();
    for file in config_files(gitdir, common, &mut found) {
        match read_regular(&file) {
            Ok(bytes) => {
                found.extend(file_findings(&file, &bytes));
                let parsed = parse_config(&String::from_utf8_lossy(&bytes)).unwrap_or_default();
                entries.extend(parsed.into_iter().map(|e| (file.clone(), e)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => found.push(Finding::Unreadable(file, e.to_string())),
        }
    }
    let view = read_by(gitdir, common, &entries);
    found.extend(push_default_findings(&view));
    found
}

pub(crate) fn read_by<'a>(gitdir: &Path, common: &Path, entries: &'a [(PathBuf, Entry)]) -> Vec<&'a (PathBuf, Entry)> {
    let (config, own) = (common.join("config"), gitdir.join("config.worktree"));
    let worktree = worktree_config(entries.iter().filter(|(f, _)| *f == config).map(|(_, e)| e));
    entries.iter().filter(|(f, _)| *f == config || (worktree && *f == own)).collect()
}

pub(crate) fn worktree_config<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> bool {
    let set = entries.into_iter().filter(|e| e.section == "extensions" && e.subsection.is_none() && e.key == "worktreeconfig").last();
    set.is_some_and(|e| git_bool(e.value.as_deref()))
}

pub(crate) fn git_bool(value: Option<&str>) -> bool {
    match value.map(str::to_ascii_lowercase).as_deref() {
        None | Some("true" | "yes" | "on") => true,
        Some(v) => v.parse::<i64>().is_ok_and(|n| n != 0),
    }
}

pub(crate) const PUSH_DEFAULT: &str = "remote.pushdefault";

fn push_default_findings(view: &[&(PathBuf, Entry)]) -> Vec<Finding> {
    let names = remote_names(view.iter().map(|(_, e)| e));
    view.iter()
        .filter(|(_, e)| e.name() == PUSH_DEFAULT)
        .filter(|(_, e)| !e.value.as_deref().is_some_and(|v| names_a_remote(v, &names)))
        .map(|(file, e)| Finding::Key { file: file.clone(), key: PUSH_DEFAULT.into(), value: e.value.clone() })
        .collect()
}

pub(crate) fn remote_urls<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> std::collections::BTreeMap<String, Vec<String>> {
    let mut remotes: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for e in entries.into_iter().filter(|e| e.section == "remote") {
        let Some(name) = &e.subsection else { continue };
        let urls = remotes.entry(name.clone()).or_default();
        if e.key == "url" {
            match e.value.as_deref().filter(|v| !v.is_empty()) {
                Some(url) => urls.push(url.to_string()),
                None => urls.clear(),
            }
        }
    }
    remotes
}

pub(crate) fn remote_names<'a>(entries: impl IntoIterator<Item = &'a Entry>) -> BTreeSet<String> {
    remote_urls(entries).into_iter().filter(|(_, urls)| !urls.is_empty()).map(|(name, _)| name).collect()
}

pub(crate) fn names_a_remote(value: &str, names: &BTreeSet<String>) -> bool {
    value == "." || names.contains(value)
}

pub(crate) fn pointer_findings(gitdir: &Path, common: &Path) -> Vec<Finding> {
    let mut found = Vec::new();
    let commondir = gitdir.join("commondir");
    if gitdir == common && commondir.symlink_metadata().is_ok() {
        found.push(Finding::Commondir(commondir));
    }
    symlinks(gitdir, common, &mut found);
    let alternates = common.join("objects/info/alternates");
    if alternates.symlink_metadata().is_ok() {
        found.push(Finding::Alternates(alternates));
    }
    found
}

pub(crate) fn file_findings(file: &Path, bytes: &[u8]) -> Vec<Finding> {
    match parse_config(&String::from_utf8_lossy(bytes)) {
        Err(why) => vec![Finding::Unparsable(file.to_path_buf(), why)],
        Ok(entries) => entries
            .iter()
            .filter_map(|e| refusal(e).map(|key| Finding::Key { file: file.to_path_buf(), key, value: e.value.clone() }))
            .collect(),
    }
}

pub(crate) fn git_dirs(repo: &Path) -> Result<(PathBuf, PathBuf)> {
    let refuse = |what: String| anyhow::anyhow!("refusing to run git on {}: {what}", repo.display());
    let dotgit = repo.join(".git");
    let meta = std::fs::symlink_metadata(&dotgit).map_err(|_| refuse("no .git found".into()))?;
    if meta.is_symlink() {
        return Err(refuse(
            ".git is a symlink, which points host git at another repo; a sandbox may have written \
             it — review and remove it"
                .into(),
        ));
    }
    if meta.is_dir() {
        return Ok((dotgit.clone(), dotgit));
    }
    let text = std::fs::read_to_string(&dotgit).with_context(|| format!("cannot read {}", dotgit.display()))?;
    let Some(path) = text.strip_prefix("gitdir:").map(str::trim) else {
        bail!("refusing to run git on {}: .git is not a `gitdir:` file", repo.display());
    };
    let unlinked = |why: &str| {
        refuse(format!(
            ".git points at {path}, {why}; a sandbox may have written it — review and remove it"
        ))
    };
    let gitdir = repo
        .join(path)
        .canonicalize()
        .map_err(|e| unlinked(&format!("which cannot be resolved ({e})")))?;
    let common = match gitdir.parent() {
        Some(worktrees) if worktrees.file_name().is_some_and(|n| n == "worktrees") => worktrees.parent(),
        _ => None,
    }
    .ok_or_else(|| unlinked("which is not a linked worktree's `<repo>/worktrees/<name>` dir"))?
    .to_path_buf();
    let this = dotgit.canonicalize().with_context(|| format!("cannot resolve {}", dotgit.display()))?;
    if !resolves_to(&gitdir, "gitdir", &this) {
        return Err(unlinked("whose `gitdir` back-pointer does not name this checkout"));
    }
    if !resolves_to(&gitdir, "commondir", &common) {
        return Err(unlinked(&format!("whose `commondir` does not name {}", common.display())));
    }
    Ok((gitdir, common))
}

pub(crate) fn resolves_to(dir: &Path, file: &str, want: &Path) -> bool {
    read_regular(&dir.join(file))
        .ok()
        .and_then(|bytes| dir.join(String::from_utf8_lossy(&bytes).trim()).canonicalize().ok())
        .is_some_and(|p| p == want)
}

fn unlisted(path: PathBuf, verb: &str, e: std::io::Error) -> Finding {
    let why = format!("cannot {verb} {}: {e}", path.display());
    Finding::Unlisted(path, why)
}

pub(crate) const MAX_WALK_ENTRIES: usize = 200_000;
pub(crate) const MAX_WALK_DEPTH: usize = 400;

fn symlinks(gitdir: &Path, common: &Path, found: &mut Vec<Finding>) {
    symlinks_within(gitdir, common, found, MAX_WALK_ENTRIES)
}

fn too_many(dir: &Path, cap: usize) -> Finding {
    let why = format!("cannot list {}: more than {cap} entries under the git dir's refs, logs and objects", dir.display());
    Finding::Unlisted(dir.to_path_buf(), why)
}

#[cfg(unix)]
fn symlinks_within(gitdir: &Path, common: &Path, found: &mut Vec<Finding>, cap: usize) {
    use crate::nofollow::Dir;
    let mut walk = Walk { found, left: cap, cap };
    let mut roots = vec![gitdir];
    if common != gitdir {
        roots.push(common);
    }
    let mut opened = Vec::new();
    for root in roots {
        match Dir::open(root) {
            Ok(dir) => {
                if walk.list(&dir, root).is_none() {
                    return;
                }
                opened.push((root, dir));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => walk.found.push(unlisted(root.to_path_buf(), "list", e)),
        }
    }
    if let Some((_, dir)) = opened.iter().find(|(root, _)| *root == common) {
        for sub in ["objects", "objects/info", "objects/pack"] {
            if !walk.under(dir, common, sub, false) {
                return;
            }
        }
    }
    for sub in ["refs", "logs"] {
        for (root, dir) in &opened {
            if !walk.under(dir, root, sub, true) {
                return;
            }
        }
    }
}

#[cfg(unix)]
struct Walk<'a> {
    found: &'a mut Vec<Finding>,
    left: usize,
    cap: usize,
}

#[cfg(unix)]
impl Walk<'_> {
    fn list(&mut self, dir: &crate::nofollow::Dir, path: &Path) -> Option<Vec<std::ffi::OsString>> {
        match dir.entries(self.left) {
            Ok(Some(entries)) => {
                self.left -= entries.len();
                let mut subdirs = Vec::new();
                for (name, mode) in entries {
                    match mode {
                        Some(libc::S_IFLNK) => self.found.push(Finding::Symlink(path.join(&name))),
                        Some(libc::S_IFDIR) => subdirs.push(name),
                        _ => {}
                    }
                }
                Some(subdirs)
            }
            Ok(None) => {
                self.found.push(too_many(path, self.cap));
                self.left = 0;
                None
            }
            Err(e) => {
                self.found.push(unlisted(path.to_path_buf(), "list", e));
                Some(Vec::new())
            }
        }
    }

    fn under(&mut self, root: &crate::nofollow::Dir, root_path: &Path, sub: &str, recurse: bool) -> bool {
        let mut path = root_path.to_path_buf();
        let mut dir = None;
        for part in sub.split('/') {
            path.push(part);
            let from = dir.as_ref().unwrap_or(root);
            match from.sub(std::ffi::OsStr::new(part)) {
                Ok(Some(next)) => dir = Some(next),
                Ok(None) => return true,
                Err(e) => {
                    self.found.push(unlisted(path, "open", e));
                    return true;
                }
            }
        }
        let Some(dir) = dir else { return true };
        if recurse { self.tree(dir, path) } else { self.list(&dir, &path).is_some() }
    }

    fn tree(&mut self, top: crate::nofollow::Dir, path: PathBuf) -> bool {
        let Some(subdirs) = self.list(&top, &path) else { return false };
        let mut stack = vec![(top, path, subdirs)];
        while let Some((dir, path, subdirs)) = stack.last_mut() {
            let Some(name) = subdirs.pop() else {
                stack.pop();
                continue;
            };
            let child_path = path.join(&name);
            let child = dir.sub(&name);
            match child {
                Ok(Some(child)) => {
                    if stack.len() >= MAX_WALK_DEPTH {
                        let why = format!("cannot list {}: deeper than {MAX_WALK_DEPTH} levels", child_path.display());
                        self.found.push(Finding::Unlisted(child_path, why));
                        return false;
                    }
                    let Some(subdirs) = self.list(&child, &child_path) else { return false };
                    stack.push((child, child_path, subdirs));
                }
                Ok(None) => {}
                Err(e) => self.found.push(unlisted(child_path, "open", e)),
            }
        }
        true
    }
}

#[cfg(not(unix))]
fn symlinks_within(gitdir: &Path, common: &Path, found: &mut Vec<Finding>, cap: usize) {
    let mut left = cap;
    let mut dirs = std::collections::VecDeque::from([(gitdir.to_path_buf(), false)]);
    if common != gitdir {
        dirs.push_back((common.to_path_buf(), false));
    }
    for sub in ["objects", "objects/info", "objects/pack"] {
        dirs.push_back((common.join(sub), false));
    }
    for sub in ["refs", "logs"] {
        dirs.push_back((gitdir.join(sub), true));
        if common != gitdir {
            dirs.push_back((common.join(sub), true));
        }
    }
    while let Some((dir, recurse)) = dirs.pop_front() {
        if !std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) => {
                found.push(unlisted(dir, "list", e));
                continue;
            }
        };
        for entry in entries {
            if left == 0 {
                found.push(too_many(&dir, cap));
                return;
            }
            left -= 1;
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    found.push(unlisted(dir.clone(), "list", e));
                    break;
                }
            };
            match entry.file_type() {
                Err(e) => found.push(unlisted(entry.path(), "stat", e)),
                Ok(kind) if kind.is_symlink() => found.push(Finding::Symlink(entry.path())),
                Ok(kind) if recurse && kind.is_dir() => dirs.push_back((entry.path(), true)),
                Ok(_) => {}
            }
        }
    }
}

fn config_files(gitdir: &Path, common: &Path, found: &mut Vec<Finding>) -> Vec<PathBuf> {
    let mut files = std::collections::BTreeSet::new();
    files.insert(common.join("config"));
    files.insert(common.join("config.worktree"));
    files.insert(gitdir.join("config.worktree"));
    let worktrees = common.join("worktrees");
    match std::fs::read_dir(&worktrees) {
        Ok(dir) => {
            for entry in dir {
                match entry {
                    Ok(entry) => files.insert(entry.path().join("config.worktree")),
                    Err(e) => {
                        found.push(unlisted(worktrees.clone(), "list", e));
                        break;
                    }
                };
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => found.push(unlisted(worktrees, "list", e)),
    }
    files.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Entry {
    pub section: String,
    pub subsection: Option<String>,
    pub key: String,
    pub value: Option<String>,
}

impl Entry {
    pub(crate) fn name(&self) -> String {
        match &self.subsection {
            Some(sub) => format!("{}.{sub}.{}", self.section, self.key),
            None => format!("{}.{}", self.section, self.key),
        }
    }
}

pub(crate) fn refusal(e: &Entry) -> Option<String> {
    let key = e.key.as_str();
    let value = e.value.as_deref().unwrap_or("").trim_start();
    let ext_url = || value.to_ascii_lowercase().starts_with("ext::");
    let allowed = match (e.section.as_str(), e.subsection.as_deref()) {
        ("core", None) => matches!(
            key,
            "repositoryformatversion"
                | "filemode"
                | "bare"
                | "logallrefupdates"
                | "ignorecase"
                | "precomposeunicode"
                | "symlinks"
                | "autocrlf"
                | "eol"
                | "safecrlf"
                | "sparsecheckout"
                | "sparsecheckoutcone"
        ),
        ("extensions", _) => key != "partialclone",
        ("worktree" | "rerere" | "color" | "advice", _) => true,
        ("index", None) => key == "sparse",
        ("maintenance", None) => matches!(key, "auto" | "strategy"),
        ("remote", None) => key == "pushdefault",
        ("remote", Some(_)) => match key {
            "url" | "pushurl" if ext_url() => return Some(format!("{} to an ext:: URL", e.name())),
            "url" | "pushurl" | "fetch" | "tagopt" | "prune" | "mirror" | "gh-resolved" | "github-pr-remote" => true,
            _ => false,
        },
        ("branch", Some(_)) => {
            matches!(
                key,
                "remote" | "merge" | "rebase" | "pushremote" | "description" | "vscode-merge-base" | "gh-merge-base"
            ) || key.starts_with("github-pr-")
        }
        ("user", None) => matches!(key, "name" | "email"),
        ("init", None) => key == "defaultbranch",
        ("pull", None) => matches!(key, "rebase" | "ff"),
        ("push", None) => matches!(key, "default" | "autosetupremote"),
        ("fetch", None) => key == "prune",
        ("gc", _) => !key.contains("hook"),
        ("lfs", sub) => {
            let sub = sub.unwrap_or("").to_ascii_lowercase();
            !(key == "standalonetransferagent"
                || sub.starts_with("customtransfer")
                || sub.starts_with("extension"))
        }
        ("submodule", Some(_)) => match key {
            "url" if ext_url() => return Some(format!("{} to an ext:: URL", e.name())),
            "update" if value.starts_with('!') => {
                return Some(format!("{} to a `!command`", e.name()))
            }
            "url" | "active" | "update" | "branch" => true,
            _ => false,
        },
        _ => false,
    };
    (!allowed).then(|| e.name())
}

pub(crate) fn parse_config(text: &str) -> std::result::Result<Vec<Entry>, String> {
    let s: Vec<char> = text.strip_prefix('\u{feff}').unwrap_or(text).chars().collect();
    Ok(parse_spans(&s)?.into_iter().map(|(e, _)| e).collect())
}

pub(crate) fn without_entries(text: &str, drop: impl Fn(&Entry) -> bool) -> std::result::Result<String, String> {
    let bom = text.starts_with('\u{feff}');
    let s: Vec<char> = text.strip_prefix('\u{feff}').unwrap_or(text).chars().collect();
    let spans: Vec<_> = parse_spans(&s)?.into_iter().filter(|(e, _)| drop(e)).map(|(_, span)| span).collect();
    let kept = s.iter().enumerate().filter(|(i, _)| !spans.iter().any(|span| span.contains(i))).map(|(_, c)| c);
    Ok(bom.then_some('\u{feff}').into_iter().chain(kept.copied()).collect())
}

fn parse_spans(s: &[char]) -> std::result::Result<Vec<(Entry, std::ops::Range<usize>)>, String> {
    let mut p = Parser { s, i: 0, line: 1 };
    let mut section: Option<(String, Option<String>)> = None;
    let mut entries = Vec::new();
    while let Some(c) = p.peek() {
        match c {
            c if c.is_whitespace() => p.bump(),
            '#' | ';' => p.skip_comment(),
            '[' => {
                p.bump();
                section = Some(p.header()?);
            }
            c if c.is_ascii_alphabetic() => {
                let Some((sec, sub)) = &section else {
                    return Err(p.err("key before any [section]"));
                };
                let start = p.i;
                let key = p.key();
                p.skip_blanks();
                let value = match p.peek() {
                    Some('=') => {
                        p.bump();
                        Some(p.value()?)
                    }
                    None | Some('\n' | '\r' | '#' | ';') => None,
                    Some(c) => return Err(p.err(&format!("unexpected `{c}` after key `{key}`"))),
                };
                entries.push((Entry { section: sec.clone(), subsection: sub.clone(), key, value }, start..p.i));
            }
            c => return Err(p.err(&format!("unexpected `{c}`"))),
        }
    }
    Ok(entries)
}

struct Parser<'a> {
    s: &'a [char],
    i: usize,
    line: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }

    fn bump(&mut self) {
        if self.peek() == Some('\n') {
            self.line += 1;
        }
        self.i += 1;
    }

    fn err(&self, why: &str) -> String {
        format!("line {}: {why}", self.line)
    }

    fn skip_comment(&mut self) {
        while self.peek().is_some_and(|c| c != '\n') {
            self.bump();
        }
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn header(&mut self) -> std::result::Result<(String, Option<String>), String> {
        let mut name = String::new();
        while let Some(c) = self.peek().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.')) {
            name.push(c.to_ascii_lowercase());
            self.bump();
        }
        if name.is_empty() {
            return Err(self.err("empty section name"));
        }
        match self.peek() {
            Some(']') => {
                self.bump();
                Ok(match name.split_once('.') {
                    Some((sec, sub)) => (sec.to_string(), Some(sub.to_string())),
                    None => (name, None),
                })
            }
            Some(' ' | '\t') => {
                self.skip_blanks();
                if self.peek() != Some('"') {
                    return Err(self.err("expected `\"` in section header"));
                }
                self.bump();
                let mut sub = String::new();
                loop {
                    match self.peek() {
                        None | Some('\n') => return Err(self.err("unterminated subsection")),
                        Some('"') => break,
                        Some('\\') => {
                            self.bump();
                            match self.peek() {
                                None | Some('\n') => return Err(self.err("unterminated subsection")),
                                Some(c) => sub.push(c),
                            }
                        }
                        Some(c) => sub.push(c),
                    }
                    self.bump();
                }
                self.bump();
                if self.peek() != Some(']') {
                    return Err(self.err("expected `]` after subsection"));
                }
                self.bump();
                Ok((name, Some(sub)))
            }
            _ => Err(self.err("malformed section header")),
        }
    }

    fn key(&mut self) -> String {
        let mut key = String::new();
        while let Some(c) = self.peek().filter(|c| c.is_ascii_alphanumeric() || *c == '-') {
            key.push(c.to_ascii_lowercase());
            self.bump();
        }
        key
    }

    fn value(&mut self) -> std::result::Result<String, String> {
        self.skip_blanks();
        let (mut v, mut keep, mut quoted) = (String::new(), 0, false);
        loop {
            match self.peek() {
                None | Some('\n') if quoted => return Err(self.err("unterminated quote")),
                None | Some('\n') => break,
                Some('#' | ';') if !quoted => {
                    self.skip_comment();
                    break;
                }
                Some('"') => quoted = !quoted,
                Some('\\') => {
                    self.bump();
                    match self.peek() {
                        Some('\n') => {}
                        Some('\r') if self.s.get(self.i + 1) == Some(&'\n') => self.bump(),
                        Some(c @ ('n' | 't' | 'b' | '\\' | '"')) => {
                            v.push(match c {
                                'n' => '\n',
                                't' => '\t',
                                'b' => '\u{8}',
                                c => c,
                            });
                            keep = v.len();
                        }
                        _ => return Err(self.err("invalid escape in value")),
                    }
                }
                Some(c @ (' ' | '\t' | '\r')) if !quoted => v.push(c),
                Some(c) => {
                    v.push(c);
                    keep = v.len();
                }
            }
            self.bump();
        }
        v.truncate(keep);
        Ok(v)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn entry(section: &str, sub: Option<&str>, key: &str, value: Option<&str>) -> Entry {
        Entry {
            section: section.into(),
            subsection: sub.map(Into::into),
            key: key.into(),
            value: value.map(Into::into),
        }
    }

    #[test]
    fn parses_git_config_syntax() {
        let text = "\u{feff}# comment\n\
            [Core]\n\
            \trepositoryFormatVersion = 0\n\
            \tBare\n\
            ; another\n\
            [remote \"Or\\\"ig\\\\in\"]\n\
            \turl = git@h:o/r.git   # trailing comment\n\
            \tfetch = \"+refs/heads/*:refs/remotes/origin/*\" \n\
            [branch.Main] remote = origin\n\
            [user]\n\
            \tname = \"a ; b\" c\\\n\
            d\n\
            \temail=x\\t@y\r\n";
        let got = parse_config(text).unwrap();
        assert_eq!(
            got,
            [
                entry("core", None, "repositoryformatversion", Some("0")),
                entry("core", None, "bare", None),
                entry("remote", Some("Or\"ig\\in"), "url", Some("git@h:o/r.git")),
                entry("remote", Some("Or\"ig\\in"), "fetch", Some("+refs/heads/*:refs/remotes/origin/*")),
                entry("branch", Some("main"), "remote", Some("origin")),
                entry("user", None, "name", Some("a ; b cd")),
                entry("user", None, "email", Some("x\t@y")),
            ]
        );
    }

    #[test]
    fn without_entries_drops_only_their_spans() {
        let text = "\u{feff}[include] path = a ; why\n[core]\n\tbare = false\n\tpath = \"b\\\n c\"\n[includeIf \"gitdir:x\"]\n\tpath = a\n";
        let out = without_entries(text, |e| e.key == "path" && e.value.as_deref() == Some("a")).unwrap();
        assert_eq!(out, "\u{feff}[include] \n[core]\n\tbare = false\n\tpath = \"b\\\n c\"\n[includeIf \"gitdir:x\"]\n\t\n");
        let names: Vec<_> = parse_config(&out).unwrap().iter().map(Entry::name).collect();
        assert_eq!(names, ["core.bare", "core.path"]);
        assert!(without_entries("[core\n", |_| true).is_err());
    }

    #[test]
    fn unparseable_config_errors() {
        for bad in [
            "bare = true\n",
            "[core\n",
            "[]\n",
            "[remote \"x]\n",
            "[remote x]\n",
            "[core]\n\tname = \"open\n",
            "[core]\n\tname = bad\\q\n",
            "[core]\n\t!key = 1\n",
            "[core]\n\tkey value\n",
        ] {
            assert!(parse_config(bad).is_err(), "{bad:?}");
        }
        assert_eq!(parse_config("[core]\n\tx = \"a\n").unwrap_err(), "line 2: unterminated quote");
    }

    #[test]
    fn allowlist_accepts_and_refuses() {
        let config_and_refused_key: &[(&str, Option<&str>)] = &[
            ("[core]\nrepositoryformatversion = 0\nfilemode\nbare = false\nlogallrefupdates = true", None),
            ("[Core]\nIgnoreCase = true\nsymlinks = false\nautocrlf = input\neol = lf", None),
            ("[extensions]\nworktreeConfig = true\nobjectFormat = sha256", None),
            ("[remote \"origin\"]\nurl = git@github.com:o/r.git\nfetch = +refs/heads/*:refs/remotes/origin/*\nprune = true", None),
            ("[branch \"main\"]\nremote = origin\nmerge = refs/heads/main\nvscode-merge-base = origin/main\ngithub-pr-owner-number = o#r#1", None),
            ("[user]\nname = a\nemail = b", None),
            ("[init]\ndefaultBranch = main\n[pull]\nrebase = true\n[push]\nautoSetupRemote = true\n[fetch]\nprune = true", None),
            ("[gc]\nauto = 0\n[gc \"refs/x\"]\nreflogExpire = never", None),
            ("[lfs]\nrepositoryformatversion = 0\n[lfs \"https://h/r.git/info/lfs\"]\naccess = basic", None),
            ("[submodule \"s\"]\nurl = ../s.git\nactive = true\nupdate = rebase", None),
            ("[worktree]\nguessRemote = true\n[rerere]\nenabled = true\n[color]\nui = auto\n[advice]\ndetachedHead = false", None),
            ("[remote \"origin\"]\ngh-resolved = base\ngithub-pr-remote = true\n[branch \"b\"]\ngh-merge-base = main", None),
            ("[core]\nsparseCheckout = true\nsparseCheckoutCone = true\n[index]\nsparse = true", None),
            ("[submodule \"s\"]\nbranch = main\n[maintenance]\nauto = false\nstrategy = incremental", None),
            ("[extensions]\npartialClone = origin", Some("extensions.partialclone")),
            ("[index]\nthreads = 4", Some("index.threads")),
            ("[maintenance \"gc\"]\nenabled = true", Some("maintenance.gc.enabled")),
            ("[core]\nfsmonitor = /tmp/x", Some("core.fsmonitor")),
            ("[CORE]\nFsMonitor = true", Some("core.fsmonitor")),
            ("[core]\nsshCommand = sh", Some("core.sshcommand")),
            ("[core]\nhooksPath = /tmp", Some("core.hookspath")),
            ("[core]\nalternateRefsCommand = x", Some("core.alternaterefscommand")),
            ("[core \"x\"]\nbare = false", Some("core.x.bare")),
            ("[include]\npath = /tmp/evil", Some("include.path")),
            ("[includeIf \"gitdir:x\"]\npath = /tmp/evil", Some("includeif.gitdir:x.path")),
            ("[filter \"lfs\"]\nprocess = git-lfs filter-process", Some("filter.lfs.process")),
            ("[diff \"x\"]\ntextconv = sh", Some("diff.x.textconv")),
            ("[credential]\nhelper = !sh", Some("credential.helper")),
            ("[url \"ext::sh\"]\ninsteadOf = https://", Some("url.ext::sh.insteadof")),
            ("[remote \"origin\"]\nurl = ext::sh -c x", Some("remote.origin.url to an ext:: URL")),
            ("[remote \"origin\"]\npushurl = EXT::sh", Some("remote.origin.pushurl to an ext:: URL")),
            ("[remote \"origin\"]\nuploadpack = sh", Some("remote.origin.uploadpack")),
            ("[remote]\npushDefault = origin", None),
            ("[branch \"main\"]\nsomething = x", Some("branch.main.something")),
            ("[gc]\npreAutoHook = x", Some("gc.preautohook")),
            ("[lfs \"customtransfer.x\"]\npath = sh", Some("lfs.customtransfer.x.path")),
            ("[lfs \"extension.x\"]\nclean = sh", Some("lfs.extension.x.clean")),
            ("[lfs]\nstandalonetransferagent = x", Some("lfs.standalonetransferagent")),
            ("[submodule \"s\"]\nupdate = !sh -c x", Some("submodule.s.update to a `!command`")),
            ("[submodule \"s\"]\nurl = ext::sh", Some("submodule.s.url to an ext:: URL")),
            ("[http]\nproxy = x", Some("http.proxy")),
        ];
        for (text, want) in config_and_refused_key {
            let entries = parse_config(text).unwrap();
            assert_eq!(entries.iter().find_map(refusal).as_deref(), *want, "{text}");
        }
    }

    #[test]
    fn origin_url_is_the_first_url_of_remote_origin() {
        let url = |text: &str| origin_url(&parse_config(text).unwrap());
        assert_eq!(url("[core]\nbare = false"), None);
        assert_eq!(url("[remote \"upstream\"]\nurl = /u\n[remote \"Origin\"]\nurl = /x"), None);
        assert_eq!(url("[remote \"origin\"]\nfetch = x\nURL = /a\nurl = /b\n[remote \"origin\"]\nurl = /c"), Some("/a".into()));
        assert_eq!(url("[remote.ORIGIN]\nurl = /legacy\n[remote \"origin\"]\nurl = /b"), Some("/legacy".into()));
    }

    #[test]
    fn read_origin_keys_checkouts_by_canonical_common_dir() {
        let root = temp("origin");
        let (base, wt) = base_and_worktree(&root);
        let none = read_origin(&base).unwrap();
        assert_eq!((none.common, none.url), (base.join(".git").canonicalize().unwrap(), None));
        git_in(&base, &["remote", "add", "origin", "/srv/repo.git"]);
        for repo in [&base, &wt] {
            let o = read_origin(repo).unwrap();
            assert_eq!((o.common, o.url.as_deref()), (base.join(".git").canonicalize().unwrap(), Some("/srv/repo.git")));
        }
        std::fs::write(base.join(".git/config.worktree"), "[core]\n\tfsmonitor = x\n").unwrap();
        assert!(read_origin(&base).is_err(), "refused like check_repo");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wrapper_disables_hooks_fsmonitor_filters_and_prompts_and_drops_env_pointing_at_another_repo() {
        let cmd = git_command(Path::new("/r"), &[]);
        assert_eq!(cmd.get_program(), "git");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_str().unwrap()).collect();
        let mut want = vec!["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];
        want.extend(filter_args().iter().map(String::as_str));
        want.extend(["-C", "/r"]);
        assert_eq!(args, want);
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("GIT_TERMINAL_PROMPT".as_ref(), Some("0".as_ref()))));
        assert!(envs.contains(&("GIT_LFS_SKIP_SMUDGE".as_ref(), Some("1".as_ref()))));
        assert!(envs.contains(&("GIT_NO_LAZY_FETCH".as_ref(), Some("1".as_ref()))));
        assert!(envs.contains(&("DEVSANDBOX_GIT_EMPTY".as_ref(), Some("".as_ref()))));
        assert!(envs.contains(&("GIT_DIR".as_ref(), None)));
    }

    #[test]
    fn filter_names_and_overrides() {
        let names = parse_filter_names(b"filter.lfs.process\0filter.lfs.smudge\0filter.a.b.clean\0filter.x=y.required\0filter..smudge\0core.x\0");
        assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(), ["a.b", "lfs", "x=y"]);
        let args = neutral_filter_args(&BTreeSet::from(["x=y".to_string()]));
        assert_eq!(
            args,
            [
                "--config-env=filter.x=y.smudge=DEVSANDBOX_GIT_CAT",
                "--config-env=filter.x=y.clean=DEVSANDBOX_GIT_CAT",
                "--config-env=filter.x=y.process=DEVSANDBOX_GIT_EMPTY",
                "--config-env=filter.x=y.required=DEVSANDBOX_GIT_FALSE",
            ]
        );
    }

    const LFS_POINTER: &str = "version https://git-lfs.github.com/spec/v1\n\
        oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

    #[cfg(unix)]
    fn repo_with_user_filters(root: &Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let script = root.join("filter.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}/marker\ncat\n", root.display())).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let section = |name: &str| {
            let s = script.display();
            format!("[filter \"{name}\"]\n\tsmudge = {s}\n\tclean = {s}\n\tprocess = {s}\n\trequired = true\n")
        };
        std::fs::write(root.join("included"), section("my.dot")).unwrap();
        let global = root.join("global");
        let include = format!("[include]\n\tpath = {}\n", root.join("included").display());
        std::fs::write(&global, section("lfs") + &section("x=y") + &include).unwrap();

        let base = root.join("base");
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join(".gitattributes"), "*.bin filter=lfs\n*.txt filter=my.dot\n*.dat filter=x=y\n").unwrap();
        std::fs::write(base.join("big.bin"), LFS_POINTER).unwrap();
        std::fs::write(base.join("a.txt"), "a\n").unwrap();
        std::fs::write(base.join("b.dat"), "b\n").unwrap();
        git_in(&base, &["add", "."]);
        git_in(&base, &["commit", "-q", "-m", "x"]);
        (base, global)
    }

    #[cfg(unix)]
    #[test]
    fn host_checkouts_never_run_user_filters() {
        let root = temp("filters");
        let (base, global) = repo_with_user_filters(&root);
        let env = [("GIT_CONFIG_GLOBAL", global.as_os_str())];
        let names = user_filter_names(&env);
        for name in ["lfs", "my.dot", "x=y"] {
            assert!(names.contains(name), "{name}: {names:?}");
        }
        let marker = root.join("marker");
        let git = |repo: &Path, args: &[&str]| {
            let ok = host_git(repo)
                .unwrap()
                .args(neutral_filter_args(&names))
                .envs(env)
                .args(args)
                .status()
                .unwrap()
                .success();
            assert!(ok, "git {args:?}");
        };
        let checked_out = |dir: &Path| {
            assert!(!marker.exists(), "a filter ran");
            assert_eq!(std::fs::read_to_string(dir.join("big.bin")).unwrap(), LFS_POINTER);
            assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
            assert_eq!(std::fs::read_to_string(dir.join("b.dat")).unwrap(), "b\n");
        };

        let wt = root.join("wt");
        git(&base, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        checked_out(&wt);
        for f in ["big.bin", "a.txt", "b.dat"] {
            std::fs::remove_file(wt.join(f)).unwrap();
        }
        git(&wt, &["reset", "-q", "--hard"]);
        checked_out(&wt);
        git(&wt, &["status", "--porcelain"]);
        assert!(!marker.exists(), "a filter ran");

        std::fs::remove_file(wt.join("a.txt")).unwrap();
        let ran = Command::new("git").arg("-C").arg(&wt).args(["reset", "-q", "--hard"]).envs(env).status().unwrap();
        assert!(marker.exists(), "control: filter not run ({ran})");
        std::fs::remove_dir_all(&root).unwrap();
    }

    pub(crate) fn temp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("devsandbox-git-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    pub(crate) fn git_in(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    pub(crate) fn base_and_worktree(root: &Path) -> (PathBuf, PathBuf) {
        let (base, wt) = (root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join("f"), "x\n").unwrap();
        git_in(&base, &["add", "f"]);
        git_in(&base, &["commit", "-q", "-m", "x"]);
        git_in(&base, &["worktree", "add", "-q", "-b", "wt", wt.to_str().unwrap()]);
        (base, wt)
    }

    fn refusal_of(repo: &Path) -> String {
        format!("{:#}", check_repo(repo).unwrap_err())
    }

    #[test]
    fn the_record_passes_neutralized_and_unread_keys_only() {
        let root = temp("held");
        let (base, wt) = base_and_worktree(&root);
        let common = base.join(".git").canonicalize().unwrap();
        let config = common.join("config");
        let held = |key: &str, value: &str| Held { file: config.clone(), key: key.into(), value: Some(value.into()) };
        let recorded = vec![
            held("diff.lockb.textconv", "bun"),
            held("alias.x", "!rm -rf /"),
            held("filter.lfs.process", "git-lfs filter-process"),
            held("filter.lfs.required", "true"),
            held("core.hookspath", ".husky"),
            held("core.sshcommand", "pwn"),
            held("include.path", "../x"),
            held("remote.origin.url to an ext:: URL", "ext::sh -c pwn"),
            held("diff.external", "pwn"),
        ];
        let asked = std::cell::RefCell::new(Vec::new());
        let of = |c: &Path| {
            asked.borrow_mut().push(c.to_path_buf());
            Holds { keys: if c == common { recorded.clone() } else { Vec::new() }, clone: false }
        };
        for (key, value) in [
            ("diff.lockb.textconv", "bun"),
            ("alias.x", "!rm -rf /"),
            ("filter.lfs.process", "git-lfs filter-process"),
            ("filter.lfs.required", "true"),
            ("core.hooksPath", ".husky"),
        ] {
            git_in(&base, &["config", key, value]);
        }
        for repo in [&base, &wt] {
            let filters = checked(repo, &of).unwrap();
            assert_eq!(filters, neutral_filter_args(&BTreeSet::from(["lfs".to_string()])), "the recorded filter is neutral");
        }
        assert_eq!(*asked.borrow(), [common.clone(), common.clone()], "looked up by canonical common dir");
        assert!(format!("{:#}", checked(&base, &|_| Holds::default()).unwrap_err()).contains("sets core.hookspath"), "unrecorded");

        git_in(&base, &["config", "alias.x", "other"]);
        assert!(format!("{:#}", checked(&base, &of).unwrap_err()).contains("sets alias.x"), "another value");
        git_in(&base, &["config", "alias.x", "!rm -rf /"]);
        std::fs::write(common.join("config.worktree"), "[alias]\n\tx = !rm -rf /\n").unwrap();
        assert!(format!("{:#}", checked(&base, &of).unwrap_err()).contains("config.worktree sets alias.x"), "another file");
        std::fs::remove_file(common.join("config.worktree")).unwrap();

        for (key, value, refused) in [
            ("core.sshCommand", "pwn", "sets core.sshcommand"),
            ("include.path", "../x", "sets include.path"),
            ("remote.origin.url", "ext::sh -c pwn", "remote.origin.url to an ext:: URL"),
            ("diff.external", "pwn", "sets diff.external"),
        ] {
            git_in(&base, &["config", key, value]);
            let err = format!("{:#}", checked(&base, &of).unwrap_err());
            assert!(err.contains(refused), "{key}: {err}");
            git_in(&base, &["config", "--unset", key]);
        }
        checked(&base, &of).unwrap();

        std::fs::write(common.join("objects/info/alternates"), "/elsewhere\n").unwrap();
        assert!(format!("{:#}", checked(&base, &of).unwrap_err()).contains("alternates exists"), "pointers never pass");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn remote_push_default_passes_naming_a_remote_or_as_recorded() {
        let root = temp("pushdefault");
        let base = root.join("base");
        std::fs::create_dir_all(&base).unwrap();
        git_in(&base, &["init", "-q", "-b", "main"]);
        git_in(&base, &["remote", "add", "origin", "https://github.com/o/r"]);
        let common = base.join(".git").canonicalize().unwrap();
        let none = |_: &Path| Holds::default();
        for named in ["origin", "."] {
            git_in(&base, &["config", "remote.pushDefault", named]);
            checked(&base, &none).unwrap();
        }
        git_in(&base, &["config", "remote.pushDefault", "elsewhere"]);
        let err = format!("{:#}", checked(&base, &none).unwrap_err());
        assert!(err.contains("sets remote.pushdefault to `elsewhere`, which names no configured remote"), "{err}");
        let held = Held { file: common.join("config"), key: "remote.pushdefault".into(), value: Some("elsewhere".into()) };
        let recorded = |c: &Path| Holds { keys: if c == common { vec![held.clone()] } else { Vec::new() }, clone: false };
        checked(&base, &recorded).unwrap();
        git_in(&base, &["config", "remote.pushDefault", "https://evil.example/x"]);
        assert!(checked(&base, &recorded).is_err(), "another value");
        git_in(&base, &["config", "remote.pushDefault", "x"]);
        std::fs::write(common.join("config.worktree"), "[remote \"x\"]\n\tprune = true\n").unwrap();
        assert!(checked(&base, &none).is_err(), "a remote without a URL is no name");
        std::fs::write(common.join("config.worktree"), "[remote \"x\"]\n\turl = /srv/x\n").unwrap();
        assert!(checked(&base, &none).is_err(), "git reads no config.worktree without extensions.worktreeConfig");
        git_in(&base, &["config", "extensions.worktreeConfig", "true"]);
        checked(&base, &none).unwrap();
        std::fs::write(common.join("config.worktree"), "[remote \"x\"]\n\turl = /srv/x\n\turl =\n").unwrap();
        assert!(checked(&base, &none).is_err(), "a reset URL list names no remote");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_clone_passes_the_three_classes_with_no_record() {
        let root = temp("clone-classes");
        let (base, _) = base_and_worktree(&root);
        let clone = |_: &Path| Holds { clone: true, keys: Vec::new() };
        for (key, value) in [("alias.x", "!pwn"), ("diff.lockb.textconv", "bun"), ("core.hooksPath", ".husky"), ("filter.lfs.process", "pwn"), ("remote.pushDefault", "https://evil.example/x")] {
            git_in(&base, &["config", key, value]);
        }
        assert!(checked(&base, &|_| Holds::default()).is_err(), "refused on a checkout with no record");
        let filters = checked(&base, &clone).unwrap();
        assert_eq!(filters, neutral_filter_args(&BTreeSet::from(["lfs".to_string()])), "its filters are neutral");
        for (key, value, refused) in [("core.sshCommand", "pwn", "sets core.sshcommand"), ("include.path", "../x", "sets include.path")] {
            git_in(&base, &["config", key, value]);
            assert!(format!("{:#}", checked(&base, &clone).unwrap_err()).contains(refused), "{key}");
            git_in(&base, &["config", "--unset", key]);
        }
        std::fs::write(base.join(".git/objects/info/alternates"), "/elsewhere\n").unwrap();
        assert!(checked(&base, &clone).is_err(), "pointers never pass");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recordable_keys_are_the_neutralized_and_the_unread() {
        for key in ["core.hookspath", "core.fsmonitor", "core.editor", "filter.a.b.smudge", "diff.lockb.textconv", "merge.ours.driver", "alias.co", "gpg.program", "gpg.ssh.program", "sequence.editor", "commit.gpgsign", "tag.gpgsign", "user.signingkey", "remote.pushdefault"] {
            assert!(recordable(key), "{key}");
        }
        for key in ["core.sshcommand", "core.pager", "diff.external", "merge.tool", "filter..smudge", "include.path", "includeif.gitdir:x.path", "credential.helper", "remote.o.url to an ext:: URL", "remote.o.url", "submodule.s.update to a `!command`", "core"] {
            assert!(!recordable(key), "{key}");
        }
        assert_eq!(filter_name("filter.a.b.clean").as_deref(), Some("a.b"));
        assert_eq!(filter_name("diff.a.textconv"), None);
    }

    #[test]
    fn git_dirs_for_checkout_and_linked_worktree() {
        let root = temp("dirs");
        let (base, wt) = base_and_worktree(&root);
        let common = base.join(".git").canonicalize().unwrap();

        assert_eq!(git_dirs(&base).unwrap(), (base.join(".git"), base.join(".git")));
        assert_eq!(git_dirs(&wt).unwrap(), (common.join("worktrees/wt"), common.clone()));
        check_repo(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../base/.git/worktrees/wt\n").unwrap();
        std::fs::write(common.join("worktrees/wt/gitdir"), "../../../../wt/.git\n").unwrap();
        assert_eq!(git_dirs(&wt).unwrap().0, common.join("worktrees/wt"));
        assert!(git_dirs(&root).is_err(), "no .git");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn redirected_gitdir_and_commondir_refuse() {
        let root = temp("redirect");
        let (base, wt) = base_and_worktree(&root);
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git_in(&other, &["init", "-q"]);

        let checkout = root.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join(".git"), format!("gitdir: {}\n", other.join(".git").display())).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains("not a linked worktree's"), "{err}");

        let admin = base.join(".git/worktrees/wt");
        std::fs::write(checkout.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains("back-pointer does not name this checkout"), "{err}");

        let forged_admin = other.join(".git/worktrees/x");
        std::fs::create_dir_all(&forged_admin).unwrap();
        std::fs::write(forged_admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(forged_admin.join("gitdir"), format!("{}\n", wt.join(".git").display())).unwrap();
        std::fs::write(checkout.join(".git"), format!("gitdir: {}\n", forged_admin.display())).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains("back-pointer does not name this checkout"), "{err}");
        std::fs::write(forged_admin.join("gitdir"), format!("{}\n", checkout.join(".git").display())).unwrap();
        std::fs::remove_file(forged_admin.join("commondir")).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains("`commondir` does not name"), "{err}");

        std::fs::write(admin.join("commondir"), format!("{}\n", other.join(".git").display())).unwrap();
        let err = refusal_of(&wt);
        assert!(err.contains("`commondir` does not name"), "{err}");
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        check_repo(&wt).unwrap();

        std::fs::write(base.join(".git/commondir"), format!("{}\n", other.join(".git").display())).unwrap();
        let err = refusal_of(&base);
        assert!(err.contains(".git/commondir exists in a main git dir"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_in_git_dirs_refuse() {
        use std::os::unix::fs::symlink;
        let root = temp("symlinks");
        let (base, wt) = base_and_worktree(&root);
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        let git = base.join(".git");

        for (rel, is_dir) in [("refs/heads", true), ("objects", true), ("index", false), ("refs/heads/main", false), ("objects/pack", true), ("logs/HEAD", false)] {
            let p = git.join(rel);
            let saved = root.join("saved");
            std::fs::rename(&p, &saved).unwrap();
            let target = if is_dir { elsewhere.clone() } else { elsewhere.join("f") };
            symlink(&target, &p).unwrap();
            for repo in [&base, &wt] {
                let err = refusal_of(repo);
                assert!(err.contains(&format!("{rel} is a symlink")), "{rel}: {err}");
            }
            std::fs::remove_file(&p).unwrap();
            std::fs::rename(&saved, &p).unwrap();
            check_repo(&base).unwrap();
        }

        symlink(elsewhere.join("f"), git.join("worktrees/wt/index.lock")).unwrap();
        let err = refusal_of(&wt);
        assert!(err.contains("worktrees/wt/index.lock is a symlink"), "{err}");
        std::fs::remove_file(git.join("worktrees/wt/index.lock")).unwrap();

        let checkout = root.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        symlink(&git, checkout.join(".git")).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains(".git is a symlink"), "{err}");
        std::fs::remove_file(checkout.join(".git")).unwrap();
        symlink(wt.join(".git"), checkout.join(".git")).unwrap();
        let err = refusal_of(&checkout);
        assert!(err.contains(".git is a symlink"), "{err}");

        let via = root.join("via");
        symlink(&root, &via).unwrap();
        check_repo(&via.join("base")).unwrap();
        check_repo(&via.join("wt")).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn bare_repo_refuses_symlinks_and_commondir() {
        use std::os::unix::fs::symlink;
        let root = temp("bare");
        let cache = root.join("c.git");
        std::fs::create_dir_all(&cache).unwrap();
        git_in(&cache, &["init", "-q", "--bare"]);
        host_git_bare(&cache).unwrap();
        symlink(root.join("x"), cache.join("refs/heads/main")).unwrap();
        let err = format!("{:#}", host_git_bare(&cache).unwrap_err());
        assert!(err.contains("refs/heads/main is a symlink"), "{err}");
        std::fs::remove_file(cache.join("refs/heads/main")).unwrap();
        std::fs::write(cache.join("commondir"), "/elsewhere\n").unwrap();
        let err = format!("{:#}", host_git_bare(&cache).unwrap_err());
        assert!(err.contains("commondir exists in a main git dir"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stage_output_parses_into_modes_and_paths() {
        let out = b"100644 587be6b4c3f93f93c489c0111bba5596147a26cb 0\ta/f\0\
            160000 3590e7f9eb3d08e5405560998831497e544c9701 0\tsub\0\
            040000 983cffd4ddbf8aaba853c6ca754c30dbd08ff89b 0\tb/\0\
            100644 587be6b4c3f93f93c489c0111bba5596147a26cb 2\ttab\there\0";
        let got = parse_stage(out).unwrap();
        let want = [(0o100644, "a/f"), (GITLINK, "sub"), (SPARSE_DIR, "b"), (0o100644, "tab\there")];
        assert_eq!(got, want.map(|(mode, path)| IndexEntry { mode, path: path.into() }));
        assert_eq!(parse_stage(b"").unwrap(), []);
        for bad in [&b"100644 x 0 a\0"[..], b"10064z x 0\ta\0", b"040000 x 0\t/\0"] {
            assert!(parse_stage(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        }
    }

    #[test]
    fn versions_parse_and_sparse_listing_needs_2_35() {
        assert_eq!(parse_version("git version 2.56.1\n"), Some((2, 56)));
        assert_eq!(parse_version("git version 2.39.5 (Apple Git-154)"), Some((2, 39)));
        assert_eq!(parse_version("git version 3.0"), Some((3, 0)));
        assert_eq!(parse_version("hub version 2.14"), None);
        assert!((2, 34) < SPARSE_SINCE && (2, 35) >= SPARSE_SINCE && (3, 0) > SPARSE_SINCE);
    }

    fn index_args(cmd: &Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).skip(SAFE_ARGS.len() + filter_args().len()).collect()
    }

    #[cfg(unix)]
    #[test]
    fn the_index_read_runs_only_ls_files_and_takes_host_gits_pointer_checks_but_its_keys() {
        let root = temp("index-read");
        let (base, wt) = base_and_worktree(&root);
        let git = base.join(".git");
        git_in(&base, &["config", "core.fsmonitor", "/tmp/pwn"]);
        let none = |_: &Finding| false;
        let cmd = host_git_index(IndexAt::Tree { tree: &base, gitfile: None }, &none).unwrap();
        let ls = if sparse_listing() { vec!["ls-files", "--sparse"] } else { vec!["ls-files"] };
        let want: Vec<String> = ["-C", base.to_str().unwrap()].into_iter().chain(ls.clone()).chain(["--stage", "-z"]).map(Into::into).collect();
        assert_eq!(index_args(&cmd), want);
        assert!(cmd.get_envs().any(|(k, v)| k == "GIT_INDEX_FILE" && v.is_none()));
        assert!(cmd.get_envs().any(|(k, v)| k == "GIT_NO_LAZY_FETCH" && v == Some("1".as_ref())));
        let cmd = host_git_index(IndexAt::GitDir(&git), &none).unwrap();
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/")), "no prefix narrows the listing");
        assert_eq!(index_args(&cmd)[..2], ["--git-dir".to_string(), git.display().to_string()]);
        let entries = read_index(IndexAt::Tree { tree: &wt, gitfile: None }, &none).unwrap();
        assert_eq!(entries.iter().map(|e| e.path.clone()).collect::<Vec<_>>(), [PathBuf::from("f")]);
        INDEX_GIT.with(|g| *g.borrow_mut() = Some(root.join("no-git")));
        let got = read_index(IndexAt::Tree { tree: &wt, gitfile: None }, &none);
        INDEX_GIT.with(|g| *g.borrow_mut() = None);
        assert!(matches!(&got, Err(IndexError::Skipped(why)) if why.contains("cannot run git")), "{got:?}");
        let index = git.join("worktrees/wt/index");
        let good = std::fs::read(&index).unwrap();
        std::fs::write(&index, "DIRC garbage").unwrap();
        let got = read_index(IndexAt::Tree { tree: &wt, gitfile: None }, &none);
        assert!(matches!(&got, Err(IndexError::Unreadable(why)) if why.starts_with("git failed")), "{got:?}");
        std::fs::write(&index, good).unwrap();
        let config = git.join("config");
        let plain = std::fs::read_to_string(&config).unwrap();
        let unknown = plain.replace("repositoryformatversion = 0", "repositoryformatversion = 1") + "[extensions]\n\tzzz = true\n";
        std::fs::write(&config, unknown).unwrap();
        let got = read_index(IndexAt::Tree { tree: &wt, gitfile: None }, &none);
        assert_eq!(got, Err(IndexError::Skipped("git fails without the index too: fatal: unknown repository extension found:".into())));
        std::fs::write(&config, plain).unwrap();

        let hooks = root.join("shared-hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::remove_dir_all(git.join("hooks")).unwrap();
        std::os::unix::fs::symlink(&hooks, git.join("hooks")).unwrap();
        let err = format!("{:#}", host_git_index(IndexAt::Tree { tree: &base, gitfile: None }, &none).unwrap_err());
        assert!(err.contains("refusing to read the index of") && err.contains("hooks is a symlink"), "{err}");
        let got = read_index(IndexAt::Tree { tree: &base, gitfile: None }, &none);
        assert!(matches!(&got, Err(IndexError::Skipped(why)) if why.contains("refusing")), "a refusal is no unreadable index: {got:?}");
        let held = |f: &Finding| f.path() == git.join("hooks");
        host_git_index(IndexAt::Tree { tree: &base, gitfile: None }, &held).unwrap();

        let separate = root.join("separate");
        std::fs::create_dir_all(&separate).unwrap();
        git_in(&separate, &["init", "-q", "--separate-git-dir", root.join("sep.git").to_str().unwrap()]);
        let gitfile = std::fs::read_to_string(separate.join(".git")).unwrap();
        assert!(host_git_index(IndexAt::Tree { tree: &separate, gitfile: None }, &none).is_err(), "git_dirs refuses it");
        read_index(IndexAt::Tree { tree: &separate, gitfile: Some(&gitfile) }, &none).unwrap();
        assert!(host_git_index(IndexAt::Tree { tree: &separate, gitfile: Some("gitdir: /elsewhere") }, &none).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_include_hangs_no_index_read_and_a_long_listing_is_bounded() {
        let root = temp("index-fifo");
        let (base, _) = base_and_worktree(&root);
        let none = |_: &Finding| false;
        let at = IndexAt::Tree { tree: &base, gitfile: None };
        assert!(matches!(read_index_within(at, &none, 8, INDEX_TIMEOUT), Err(IndexError::Skipped(why)) if why.contains("more than 8 bytes")));
        let fifo = root.join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let config = base.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(&format!("[include]\n\tpath = {}\n", fifo.display()));
        std::fs::write(&config, text).unwrap();
        let started = std::time::Instant::now();
        let got = read_index_within(at, &none, MAX_INDEX_LISTING, std::time::Duration::from_secs(1));
        assert!(matches!(&got, Err(IndexError::Skipped(why)) if why.contains("timed out")), "{got:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn check_repo_reads_every_config_and_alternates() {
        let root = temp("check");
        let git = |args: &[&str]| {
            let ok = Command::new("git").arg("-C").arg(&root).args(args).status().unwrap().success();
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        check_repo(&root).unwrap();

        let wtconf = root.join(".git/worktrees/x/config.worktree");
        std::fs::create_dir_all(wtconf.parent().unwrap()).unwrap();
        std::fs::write(&wtconf, "[core]\n\tfsmonitor = /tmp/pwn\n").unwrap();
        let err = check_repo(&root).unwrap_err().to_string();
        assert!(err.contains(".git/worktrees/x/config.worktree sets core.fsmonitor"), "{err}");
        std::fs::remove_file(&wtconf).unwrap();

        std::fs::write(root.join(".git/config.worktree"), "[core\n").unwrap();
        let err = check_repo(&root).unwrap_err().to_string();
        assert!(err.contains("cannot parse .git/config.worktree (line 1:"), "{err}");
        std::fs::remove_file(root.join(".git/config.worktree")).unwrap();

        std::fs::write(root.join(".git/objects/info/alternates"), "/elsewhere\n").unwrap();
        let err = check_repo(&root).unwrap_err().to_string();
        assert!(err.contains(".git/objects/info/alternates exists"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn findings_list_every_pointer_and_key_in_order() {
        let root = temp("findings");
        git_in(&root, &["init", "-q", "-b", "main"]);
        let git = root.join(".git");
        assert_eq!(dir_findings(&git, &git), []);
        std::fs::write(git.join("commondir"), "/elsewhere\n").unwrap();
        std::os::unix::fs::symlink("/elsewhere", git.join("refs/heads/a")).unwrap();
        std::os::unix::fs::symlink("/elsewhere", git.join("refs/tags/b")).unwrap();
        std::fs::write(git.join("objects/info/alternates"), "/elsewhere\n").unwrap();
        std::fs::write(git.join("config"), "[core]\n\tfsmonitor = x\n\tsshCommand = y\n").unwrap();
        std::fs::write(git.join("config.worktree"), "[core\n").unwrap();
        let mut got = dir_findings(&git, &git);
        got[1..3].sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
        assert_eq!(
            got,
            [
                Finding::Commondir(git.join("commondir")),
                Finding::Symlink(git.join("refs/heads/a")),
                Finding::Symlink(git.join("refs/tags/b")),
                Finding::Alternates(git.join("objects/info/alternates")),
                Finding::Key { file: git.join("config"), key: "core.fsmonitor".into(), value: Some("x".into()) },
                Finding::Key { file: git.join("config"), key: "core.sshcommand".into(), value: Some("y".into()) },
                Finding::Unparsable(git.join("config.worktree"), "line 1: malformed section header".into()),
            ]
        );
        let err = refusal_of(&root);
        assert!(err.contains(".git/commondir exists in a main git dir"), "the first finding refuses: {err}");

        let fifo = root.join("fifo");
        assert!(Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        std::fs::remove_file(git.join("config.worktree")).unwrap();
        std::os::unix::fs::symlink(&fifo, git.join("config.worktree")).unwrap();
        let got = dir_findings(&git, &git);
        assert!(got.contains(&Finding::Symlink(git.join("config.worktree"))), "{got:?}");
        assert!(
            got.iter().any(|f| matches!(f, Finding::Unreadable(p, _) if *p == git.join("config.worktree"))),
            "a symlinked config is never followed: {got:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_refs_logs_or_objects_dir_is_a_finding_and_never_listed() {
        use std::os::unix::fs::symlink;
        let root = temp("linked-refs");
        git_in(&root, &["init", "-q", "-b", "main"]);
        let git = root.join(".git");
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("heads")).unwrap();
        std::fs::create_dir_all(elsewhere.join("info")).unwrap();
        symlink("/", elsewhere.join("heads/planted")).unwrap();
        symlink("/", elsewhere.join("info/planted")).unwrap();
        symlink("/", elsewhere.join("top")).unwrap();
        for dir in ["refs", "logs", "objects"] {
            let _ = std::fs::remove_dir_all(git.join(dir));
            symlink(&elsewhere, git.join(dir)).unwrap();
        }
        let got = dir_findings(&git, &git);
        let mut links: Vec<_> = got
            .iter()
            .filter_map(|f| match f {
                Finding::Symlink(p) => Some(p.strip_prefix(&git).unwrap().to_path_buf()),
                _ => None,
            })
            .collect();
        links.sort();
        assert_eq!(links, [PathBuf::from("logs"), PathBuf::from("objects"), PathBuf::from("refs")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_deep_refs_chain_is_walked_by_handles_and_a_huge_one_capped() {
        let root = temp("deeprefs");
        git_in(&root, &["init", "-q", "-b", "main"]);
        let git = root.join(".git");
        let deep: PathBuf = std::iter::once("refs").chain(std::iter::repeat_n("d", 300)).collect();
        std::fs::create_dir_all(git.join(&deep)).unwrap();
        std::os::unix::fs::symlink("/elsewhere", git.join(&deep).join("x")).unwrap();
        let started = std::time::Instant::now();
        let found = dir_findings(&git, &git);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
        assert_eq!(found, [Finding::Symlink(git.join(&deep).join("x"))]);

        let mut found = Vec::new();
        symlinks_within(&git, &git, &mut found, 50);
        match found.as_slice() {
            [Finding::Unlisted(_, why)] => assert!(why.contains("more than 50 entries"), "{why}"),
            other => panic!("{other:?}"),
        }
        let err = refusal_of(&root);
        assert!(!err.contains("more than"), "the real cap passes this repo: {err}");

        std::fs::remove_file(git.join(&deep).join("x")).unwrap();
        check_repo(&root).unwrap();
        let deeper: PathBuf = std::iter::once("refs").chain(std::iter::repeat_n("d", MAX_WALK_DEPTH + 1)).collect();
        std::fs::create_dir_all(git.join(&deeper)).unwrap();
        let err = refusal_of(&root);
        assert!(err.contains(&format!("deeper than {MAX_WALK_DEPTH} levels")), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[ignore = "reads this checkout's real config; run with --ignored"]
    fn real_repo_passes() {
        check_repo(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    }

    fn remote(name: &str, urls: &[&str], pushurls: &[&str]) -> crate::state::FolderRemote {
        crate::state::FolderRemote {
            name: name.into(),
            urls: urls.iter().map(|u| u.to_string()).collect(),
            pushurls: pushurls.iter().map(|u| u.to_string()).collect(),
        }
    }

    #[test]
    fn reads_every_remote_url_and_pushurl() {
        let text = "[remote \"origin\"]\n\
            \turl = \"git@github.com:o/r.git\" ; quoted\n\
            \tpushurl = https://github.com/o/r\n\
            \turl = /home/u/mirror\n\
            \tfetch = +refs/heads/*:refs/remotes/origin/*\n\
            [include]\n\tpath = /etc/evil\n\
            [includeIf \"gitdir:/\"]\n\tpath = x\n\
            [branch \"main\"]\n\tremote = https://github.com/planted/x\n\
            [remote \"Up\\\"stream\"]\n\turl =\n\turl = https://github.com/u/r\n\tpushurl = file:///x\n\
            [remote \"local\"]\n\turl = ../other\n\
            [remote.Legacy]\n\turl = https://gitlab.com/l/r\n\
            [remote \"origin\"]\n\tpushurl = git@gitlab.com:o/r\n";
        let entries = parse_config(text).unwrap();
        let keep = |u: &str| crate::credentials::fence::parse(u).is_some();
        assert_eq!(
            remotes_of(&entries, keep),
            [
                remote("origin", &["git@github.com:o/r.git"], &["https://github.com/o/r", "git@gitlab.com:o/r"]),
                remote("Up\"stream", &["https://github.com/u/r"], &[]),
                remote("legacy", &["https://gitlab.com/l/r"], &[]),
            ]
        );
    }

    #[test]
    fn read_remotes_refuses_a_symlinked_or_huge_config() {
        let root = temp("remotes");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_in(&repo, &["init", "-q"]);
        git_in(&repo, &["remote", "add", "origin", "https://github.com/o/r"]);
        let all = |_: &str| true;
        assert_eq!(read_remotes(&repo, all).unwrap(), [remote("origin", &["https://github.com/o/r"], &[])]);

        let config = repo.join(".git/config");
        let elsewhere = root.join("elsewhere");
        std::fs::write(&elsewhere, "[remote \"x\"]\n\turl = https://github.com/x/y\n").unwrap();
        std::fs::remove_file(&config).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&elsewhere, &config).unwrap();
            let err = read_remotes(&repo, all).unwrap_err();
            assert!(format!("{err:#}").contains("cannot read"), "{err:#}");
            std::fs::remove_file(&config).unwrap();
            let ok = Command::new("mkfifo").arg(&config).status().unwrap().success();
            assert!(ok);
            assert!(read_remotes(&repo, all).is_err(), "a FIFO is refused, not waited on");
            std::fs::remove_file(&config).unwrap();
        }
        assert!(read_remotes(&repo, all).unwrap().is_empty(), "no config: no remotes");
        std::fs::write(&config, format!("[core]\n#{}\n", "x".repeat(MAX_CONFIG as usize))).unwrap();
        assert!(read_remotes(&repo, all).is_err());

        std::fs::write(&config, "[remote \"origin\"]\n\turl = https://github.com/o/r\n").unwrap();
        let (base, wt) = base_and_worktree(&root.join("wt"));
        git_in(&base, &["remote", "add", "origin", "git@github.com:b/r"]);
        assert_eq!(read_remotes(&wt, all).unwrap(), [remote("origin", &["git@github.com:b/r"], &[])]);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
