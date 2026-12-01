//! Git worktrees for repeat instances of one repo, so working trees are never
//! shared (docs/architecture/instances/worktrees.md).
//!
//! A new branch starts from the remote's default branch, not the base repo's
//! `HEAD`, which another agent may be using. Locking, the include copy and
//! `worktree-link` are best effort: a problem warns and never stops a sandbox
//! from starting, except an invalid link entry.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::git::{check_repo, host_git};
use super::origin::{fetch_trusted_origin, Fetched, Refs};

pub(super) fn git_companion_mount(base: &Path) -> String {
    let git = base.join(".git");
    format!("{}:{}", git.display(), git.display())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchSource {
    Local,
    Remote,
    New,
}

fn branch_source(local: bool, remote: bool) -> BranchSource {
    match (local, remote) {
        (true, _) => BranchSource::Local,
        (false, true) => BranchSource::Remote,
        (false, false) => BranchSource::New,
    }
}

pub(super) fn create_worktree(
    base: &Path,
    worktree: &Path,
    branch: &str,
    base_ref: Option<&str>,
    explicit_branch: bool,
    state: &crate::state::State,
    state_path: &Path,
) -> Result<bool> {
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let has_ref = |r: &str| git_query(base, &["show-ref", "--verify", "--quiet", r]).is_some();
    let local_ref = format!("refs/heads/{branch}");
    let remote_ref = format!("refs/remotes/origin/{branch}");
    let wt = worktree.to_string_lossy();
    let source = if has_ref(&local_ref) {
        BranchSource::Local
    } else {
        let start = worktree_start_point(base, base_ref, state_path)?;
        if !has_ref(&remote_ref) && explicit_branch {
            fetch_origin_branch(base, branch, state_path);
        }
        match branch_source(false, has_ref(&remote_ref)) {
            BranchSource::New => {
                create_new_branch_worktree(base, worktree, branch, base_ref, &start)?;
                return Ok(true);
            }
            other => other,
        }
    };
    if let Some(r) = base_ref {
        super::notes::noted!("note: `{branch}` already exists; ignoring worktree base `{r}`");
    }
    if source == BranchSource::Local {
        if let Some(at) = checked_out_at(base, branch) {
            let owner = instance_at(state, &at)
                .map(|i| format!(" (instance `{i}`)"))
                .unwrap_or_default();
            bail!(
                "branch `{branch}` is already checked out at `{}`{owner}; git allows a branch \
                 in only one worktree: switch that checkout to another branch, or pick another `--branch`",
                at.display()
            );
        }
    }
    let upstream = format!("origin/{branch}");
    let mut add = host_git(base)?;
    add.args(["worktree", "add"]);
    match source {
        BranchSource::Local => add.args([&*wt, branch]),
        _ => add.args(["--track", "-b", branch, &*wt, upstream.as_str()]),
    };
    let out = add.output().context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "git worktree add failed for `{}`: {}",
            worktree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    ensure_populated(worktree)?;
    lock_worktree(base, worktree);
    Ok(false)
}

fn create_new_branch_worktree(
    base: &Path,
    worktree: &Path,
    branch: &str,
    base_ref: Option<&str>,
    start: &str,
) -> Result<()> {
    let head = host_git(base)?
        .args([
            "rev-parse",
            "--verify",
            &format!("{start}^{{commit}}"),
        ])
        .output()
        .context("failed to run git (is it installed?)")?;
    if !head.status.success() {
        if let Some(r) = base_ref {
            bail!("worktree base `{r}` is not a commit in `{}`", base.display());
        }
        bail!(
            "base repo `{}` has no commits; cannot create a worktree",
            base.display()
        );
    }
    let status = host_git(base)?
        .args([
            "worktree",
            "add",
            &worktree.to_string_lossy(),
            "-b",
            branch,
            "--no-track",
            start,
        ])
        .status()
        .context("failed to run git (is it installed?)")?;
    if !status.success() {
        bail!("git worktree add failed for `{}`", worktree.display());
    }
    ensure_populated(worktree)?;
    lock_worktree(base, worktree);
    Ok(())
}

pub(super) fn create_detached_worktree(base: &Path, worktree: &Path) -> Result<()> {
    if let Some(parent) = worktree.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let head = host_git(base)?
        .args(["rev-parse", "--verify", "HEAD^{commit}"])
        .output()
        .context("failed to run git (is it installed?)")?;
    if !head.status.success() {
        bail!(
            "base repo `{}` has no commits; cannot create a worktree",
            base.display()
        );
    }
    let out = host_git(base)?
        .args(["worktree", "add", "--detach", &worktree.to_string_lossy(), "HEAD"])
        .output()
        .context("failed to run git (is it installed?)")?;
    if !out.status.success() {
        bail!(
            "git worktree add failed for `{}`: {}",
            worktree.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    ensure_populated(worktree)?;
    lock_worktree(base, worktree);
    Ok(())
}

fn ensure_populated(worktree: &Path) -> Result<()> {
    if !worktree.join(".git").exists() {
        bail!(
            "git worktree add produced an empty worktree at `{}`",
            worktree.display()
        );
    }
    Ok(())
}

const LOCK_REASON: &str = "devsandbox: checked out on the host; a container that mounts this repo's \
                           .git sees it as missing, never prune it from there";

pub(crate) fn lock_worktree(base: &Path, worktree: &Path) {
    let Some(admin) = admin_dir(worktree) else {
        return;
    };
    if !admin.is_dir() {
        super::notes::noted!(
            "warning: git's record of worktree `{}` is gone ({} was pruned); git won't work in it \
             until the record is restored",
            worktree.display(),
            admin.display()
        );
        return;
    }
    if admin.join("locked").exists() {
        return;
    }
    let out = host_git(base).and_then(|mut git| {
        git.args(["worktree", "lock", "--reason", LOCK_REASON])
            .arg(worktree)
            .output()
            .context("failed to run git (is it installed?)")
    });
    let why = match out {
        Ok(out) if out.status.success() => return,
        Ok(out) => String::from_utf8_lossy(&out.stderr).trim().to_string(),
        Err(e) => format!("{e:#}"),
    };
    super::notes::noted!("warning: cannot lock worktree `{}`: {why}", worktree.display());
}

pub(crate) fn lock_instance_worktrees(info: &crate::state::Instance) {
    if let Some(wt) = &info.worktree {
        lock_worktree(&info.base_folder, wt);
    }
    for fm in &info.folders {
        if let Some(wt) = &fm.worktree {
            lock_worktree(&fm.base, wt);
        }
    }
}

pub(crate) fn unlock_worktree(base: &Path, worktree: &Path) {
    if admin_dir(worktree).is_some_and(|admin| !admin.join("locked").exists()) {
        return;
    }
    if let Ok(mut git) = host_git(base) {
        let _ = git.args(["worktree", "unlock"]).arg(worktree).output();
    }
}

fn admin_dir(worktree: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(worktree.join(".git")).ok()?;
    let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
    Some(worktree.join(gitdir))
}

fn fetch_origin_branch(base: &Path, branch: &str, state_path: &Path) {
    let _ = fetch_trusted_origin(state_path, base, Refs::Branch(branch));
}

fn checked_out_at(base: &Path, branch: &str) -> Option<PathBuf> {
    let list = git_query(base, &["worktree", "list", "--porcelain"])?;
    parse_worktree_list(&list)
        .into_iter()
        .find(|w| w.branch.as_deref() == Some(branch))
        .map(|w| w.path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorktreeEntry {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub prunable: bool,
}

pub(crate) fn parse_worktree_list(porcelain: &str) -> Vec<WorktreeEntry> {
    porcelain
        .split("\n\n")
        .filter_map(|record| {
            let (mut path, mut branch, mut prunable) = (None, None, false);
            for line in record.lines() {
                if let Some(p) = line.strip_prefix("worktree ") {
                    path = Some(PathBuf::from(p));
                } else if let Some(b) = line.strip_prefix("branch ") {
                    branch = b.strip_prefix("refs/heads/").map(str::to_string);
                } else if line == "prunable" || line.starts_with("prunable ") {
                    prunable = true;
                }
            }
            Some(WorktreeEntry { path: path?, branch, prunable })
        })
        .collect()
}

pub(crate) fn instance_at(state: &crate::state::State, path: &Path) -> Option<String> {
    let canon = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let want = canon(path);
    state
        .instances
        .iter()
        .find(|(_, i)| canon(&i.folder) == want)
        .map(|(k, _)| k.clone())
}

pub(super) fn copy_worktree_includes(base: &Path, worktree: &Path, patterns: &[String]) {
    let include = base.join(".worktreeinclude");
    let include = include.is_file().then_some(include);
    if include.is_none() && patterns.is_empty() {
        return;
    }
    let paths = match worktree_include_paths(base, include.as_deref(), patterns) {
        Ok(paths) => paths,
        Err(e) => {
            super::notes::noted!("warning: cannot apply worktree includes: {e:#}");
            return;
        }
    };
    copy_include_paths(base, worktree, &paths);
}

#[cfg(unix)]
fn copy_include_paths(base: &Path, worktree: &Path, paths: &[String]) {
    let roots = nofollow::open_root(base)
        .with_context(|| format!("cannot open {}", base.display()))
        .and_then(|b| {
            let w = nofollow::open_root(worktree).with_context(|| format!("cannot open {}", worktree.display()))?;
            Ok((b, w))
        });
    let (base_fd, wt_fd) = match roots {
        Ok(fds) => fds,
        Err(e) => {
            super::notes::noted!("warning: cannot apply worktree includes: {e:#}");
            return;
        }
    };
    for rel in paths {
        if let Err(e) = nofollow::copy_entry(&base_fd, &wt_fd, rel) {
            super::notes::noted!("warning: cannot copy `{rel}` into worktree: {e:#}");
        }
    }
}

#[cfg(not(unix))]
fn copy_include_paths(base: &Path, worktree: &Path, paths: &[String]) {
    for rel in paths {
        if let Err(e) = copy_entry(&base.join(rel), &worktree.join(rel)) {
            super::notes::noted!("warning: cannot copy `{rel}` into worktree: {e:#}");
        }
    }
}

pub(super) fn worker_skip_warning(links: bool, includes: bool) -> Option<String> {
    let what = match (links, includes) {
        (false, false) => return None,
        (true, false) => "worktree-link",
        (false, true) => "worktree includes",
        (true, true) => "worktree-link and worktree includes",
    };
    Some(format!("{what} skipped: this config was placed here, its gitignored files stay on its home host"))
}

const NOTHING_IGNORED: i32 = 1;

fn worktree_include_paths(
    base: &Path,
    include: Option<&Path>,
    patterns: &[String],
) -> Result<Vec<String>> {
    let mut ls = host_git(base)?;
    ls.args(["ls-files", "-z", "--others", "--ignored"]);
    if let Some(include) = include {
        ls.arg(format!("--exclude-from={}", include.display()));
    }
    for p in patterns {
        ls.arg(format!("--exclude={p}"));
    }
    let listed = ls.output().context("failed to run git (is it installed?)")?;
    if !listed.status.success() {
        bail!("git ls-files failed: {}", String::from_utf8_lossy(&listed.stderr).trim());
    }
    if listed.stdout.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = host_git(base)?
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .context("failed to run git (is it installed?)")?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let input = listed.stdout;
    let stdin_feeder = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &input));
    let out = child.wait_with_output().context("git check-ignore failed")?;
    stdin_feeder.join().expect("stdin feeder thread panicked").context("git check-ignore failed")?;
    if !out.status.success() && out.status.code() != Some(NOTHING_IGNORED) {
        bail!("git check-ignore failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect())
}

#[cfg(not(unix))]
fn copy_entry(src: &Path, dst: &Path) -> Result<()> {
    if dst.symlink_metadata().is_ok() {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if src.symlink_metadata()?.is_file() {
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

#[cfg(unix)]
mod nofollow {
    use std::ffi::CString;
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use anyhow::{bail, Result};

    pub(super) fn open_root(path: &Path) -> io::Result<OwnedFd> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    pub(super) fn components(rel: &str) -> Result<Vec<CString>> {
        let trimmed = rel.strip_suffix('/').unwrap_or(rel);
        if trimmed.is_empty() || trimmed.starts_with('/') {
            bail!("not a relative path");
        }
        trimmed
            .split('/')
            .map(|c| {
                if c.is_empty() || c == "." || c == ".." {
                    bail!("unexpected `{c}` component");
                }
                Ok(CString::new(c)?)
            })
            .collect()
    }

    fn openat(dir: RawFd, name: &CString, flags: libc::c_int, mode: libc::mode_t) -> io::Result<OwnedFd> {
        let fd = unsafe {
            libc::openat(dir, name.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, mode as libc::c_uint)
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn open_dir(dir: RawFd, name: &CString) -> io::Result<OwnedFd> {
        openat(dir, name, libc::O_RDONLY | libc::O_DIRECTORY, 0)
    }

    fn lstatat(dir: RawFd, name: &CString) -> io::Result<Option<libc::stat>> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatat(dir, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } < 0 {
            let e = io::Error::last_os_error();
            return if e.raw_os_error() == Some(libc::ENOENT) { Ok(None) } else { Err(e) };
        }
        Ok(Some(st))
    }

    fn is(st: &libc::stat, kind: libc::mode_t) -> bool {
        st.st_mode & libc::S_IFMT == kind
    }

    fn readlinkat(dir: RawFd, name: &CString) -> io::Result<CString> {
        let mut buf = vec![0u8; 4096];
        loop {
            let n = unsafe { libc::readlinkat(dir, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < buf.len() {
                buf.truncate(n);
                return Ok(CString::new(buf)?);
            }
            buf.resize(buf.len() * 2, 0);
        }
    }

    fn exists(e: &io::Error) -> bool {
        e.raw_os_error() == Some(libc::EEXIST)
    }

    fn walk_error(prefix: &[CString], e: io::Error) -> anyhow::Error {
        let at = joined(prefix);
        if matches!(e.raw_os_error(), Some(libc::ELOOP) | Some(libc::ENOTDIR)) {
            anyhow::anyhow!("`{at}` is not a directory (symlinks are not followed)")
        } else {
            anyhow::Error::new(e).context(format!("cannot open `{at}`"))
        }
    }

    fn joined(comps: &[CString]) -> String {
        comps.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/")
    }

    pub(super) fn copy_entry(base: &OwnedFd, worktree: &OwnedFd, rel: &str) -> Result<()> {
        let comps = components(rel)?;
        let (leaf, parents) = comps.split_last().expect("components is never empty");

        let mut src = base.try_clone()?;
        for (i, c) in parents.iter().enumerate() {
            src = open_dir(src.as_raw_fd(), c).map_err(|e| walk_error(&comps[..=i], e))?;
        }
        let Some(st) = lstatat(src.as_raw_fd(), leaf)? else { bail!("no longer exists") };
        let symlink = is(&st, libc::S_IFLNK);
        if !symlink && !is(&st, libc::S_IFREG) {
            return Ok(());
        }

        let mut dst = worktree.try_clone()?;
        for (i, c) in parents.iter().enumerate() {
            if unsafe { libc::mkdirat(dst.as_raw_fd(), c.as_ptr(), 0o777) } < 0 {
                let e = io::Error::last_os_error();
                if !exists(&e) {
                    return Err(anyhow::Error::new(e).context(format!("cannot create `{}`", joined(&comps[..=i]))));
                }
            }
            dst = open_dir(dst.as_raw_fd(), c).map_err(|e| walk_error(&comps[..=i], e))?;
        }
        if lstatat(dst.as_raw_fd(), leaf)?.is_some() {
            return Ok(());
        }

        if symlink {
            let target = readlinkat(src.as_raw_fd(), leaf)?;
            if unsafe { libc::symlinkat(target.as_ptr(), dst.as_raw_fd(), leaf.as_ptr()) } < 0 {
                let e = io::Error::last_os_error();
                if !exists(&e) {
                    return Err(e.into());
                }
            }
            return Ok(());
        }

        let from = File::from(openat(src.as_raw_fd(), leaf, libc::O_RDONLY | libc::O_NONBLOCK, 0)?);
        let meta = from.metadata()?;
        if !meta.is_file() {
            return Ok(());
        }
        let perm = meta.permissions();
        let to = match openat(
            dst.as_raw_fd(),
            leaf,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
            perm.mode() as libc::mode_t & 0o7777,
        ) {
            Ok(fd) => File::from(fd),
            Err(e) if exists(&e) => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        to.set_permissions(perm)?;
        io::copy(&mut &from, &mut &to)?;
        Ok(())
    }
}

pub(super) fn link_shared_files(store: &Path, trees: &[&Path], entries: &[String]) -> Result<()> {
    let Some((base, _)) = trees.split_first() else { return Ok(()) };
    let stores = store.parent().unwrap_or(store);
    if let Err(e) = check_repo(base) {
        super::notes::noted!("warning: worktree-link skipped: {e:#}");
        return Ok(());
    }
    std::fs::create_dir_all(store).with_context(|| format!("cannot create {}", store.display()))?;
    let rels = entries.iter().map(|e| link_entry_path(e)).collect::<Result<Vec<_>>>()?;
    let mut seen = std::collections::BTreeSet::new();
    let expanded = rels.iter().flat_map(|rel| expand_link_glob(rel, &[*base, store]));
    for rel in expanded {
        if !seen.insert(rel.clone()) {
            continue;
        }
        let entry = rel.display();
        if !git_ignores(base, &rel) {
            super::notes::noted!(
                "warning: worktree-link `{entry}` skipped: not gitignored (or tracked) in `{}`",
                base.display()
            );
            continue;
        }
        let shared = store.join(&rel);
        if let Err(e) = adopt(&base.join(&rel), &shared, stores) {
            super::notes::noted!("warning: worktree-link `{entry}`: {e:#}");
            continue;
        }
        if shared.symlink_metadata().is_err() {
            continue;
        }
        for tree in trees {
            match link_into(&tree.join(&rel), &shared, stores) {
                Ok(true) if !git_ignores(tree, &rel) => super::notes::noted!(
                    "warning: worktree-link `{entry}` shows as untracked in `{}`: a `dir/` \
                     gitignore pattern doesn't match a symlink, drop the trailing `/`",
                    tree.display()
                ),
                Ok(_) => {}
                Err(e) => super::notes::noted!("warning: worktree-link `{entry}` in `{}`: {e:#}", tree.display()),
            }
        }
    }
    Ok(())
}

fn link_entry_path(entry: &str) -> Result<PathBuf> {
    use std::path::Component;
    let mut trimmed = entry.trim_end_matches('/');
    while let Some(rest) = trimmed.strip_prefix("./") {
        trimmed = rest.trim_start_matches('/');
    }
    let mut rel = PathBuf::new();
    for c in Path::new(trimmed).components() {
        match c {
            Component::Normal(n) if n != ".git" && n != "**" => rel.push(n),
            Component::Normal(n) if n == "**" => {
                bail!("invalid worktree-link `{entry}`: `**` is not supported, use `*` per path segment")
            }
            _ => bail!(
                "invalid worktree-link `{entry}`: must be a relative path inside the repo (no `..`, `.git`, or absolute path)"
            ),
        }
    }
    if rel.as_os_str().is_empty() {
        bail!("invalid worktree-link `{entry}`: empty path");
    }
    Ok(rel)
}

fn expand_link_glob(rel: &Path, roots: &[&Path]) -> Vec<PathBuf> {
    let mut frontier = vec![PathBuf::new()];
    let segments: Vec<_> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    for (i, seg) in segments.iter().enumerate() {
        if !seg.contains(['*', '?']) {
            frontier.iter_mut().for_each(|p| p.push(seg));
            continue;
        }
        let last = i + 1 == segments.len();
        let mut next = std::collections::BTreeSet::new();
        for prefix in &frontier {
            for root in roots {
                let Ok(dir) = std::fs::read_dir(root.join(prefix)) else { continue };
                for entry in dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let descends = last || entry.path().metadata().is_ok_and(|m| m.is_dir());
                    if name != ".git" && descends && wildcard_match(seg, &name) {
                        next.insert(prefix.join(&name));
                    }
                }
            }
        }
        frontier = next.into_iter().collect();
    }
    frontier
}

fn wildcard_match(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) = (pattern.chars().collect(), name.chars().collect());
    let (mut pi, mut ni) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ni < n.len() {
        match p.get(pi) {
            Some('*') => {
                star = Some((pi + 1, ni));
                pi += 1;
            }
            Some(&c) if c == '?' || c == n[ni] => {
                pi += 1;
                ni += 1;
            }
            _ => match star {
                Some((sp, sn)) => {
                    pi = sp;
                    ni = sn + 1;
                    star = Some((sp, sn + 1));
                }
                None => return false,
            },
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn git_ignores(tree: &Path, rel: &Path) -> bool {
    host_git(tree).is_ok_and(|mut git| {
        git.args(["check-ignore", "-q", "--"])
            .arg(rel)
            .status()
            .is_ok_and(|s| s.success())
    })
}

fn adopt(base_path: &Path, shared: &Path, stores: &Path) -> Result<()> {
    if shared.symlink_metadata().is_ok() {
        return Ok(());
    }
    let Ok(meta) = base_path.symlink_metadata() else { return Ok(()) };
    if meta.file_type().is_symlink() {
        if let Some(old) = old_store_link(base_path, shared, stores) {
            return Err(old_layout_error(base_path, &old, shared));
        }
        return Ok(());
    }
    if let Some(parent) = shared.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::rename(base_path, shared).is_ok() {
        return Ok(());
    }
    if !meta.is_file() {
        bail!(
            "cannot move `{}` into `{}`; move it there yourself",
            base_path.display(),
            shared.display()
        );
    }
    std::fs::copy(base_path, shared)?;
    std::fs::remove_file(base_path)?;
    Ok(())
}

fn old_store_link(path: &Path, shared: &Path, stores: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(path).ok()?;
    (target.is_absolute() && target.starts_with(stores) && target != shared).then_some(target)
}

fn old_layout_error(path: &Path, old: &Path, shared: &Path) -> anyhow::Error {
    anyhow::anyhow!(
        "`{}` links into an old per-sandbox store (`{}`); move the file to `{}` \
         (keep one copy if several old stores differ), delete the link, then `rebuild`",
        path.display(),
        old.display(),
        shared.display()
    )
}

fn link_into(path: &Path, shared: &Path, stores: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Err(_) => {}
        Ok(m) if m.file_type().is_symlink() && std::fs::read_link(path)? == shared => {
            return Ok(false)
        }
        Ok(m) if m.file_type().is_symlink() => {
            if let Some(old) = old_store_link(path, shared, stores) {
                return Err(old_layout_error(path, &old, shared));
            }
            bail!(
                "`{}` already exists and is not a link to `{}`; merge it into the shared copy and delete it",
                path.display(),
                shared.display()
            )
        }
        Ok(_) => bail!(
            "`{}` already exists and is not a link to `{}`; merge it into the shared copy and delete it",
            path.display(),
            shared.display()
        ),
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(shared, path)?;
    #[cfg(not(unix))]
    bail!("symlinks are only supported on unix hosts");
    #[cfg(unix)]
    Ok(true)
}

fn git_query(base: &Path, args: &[&str]) -> Option<String> {
    let out = host_git(base)
        .ok()?
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

const FETCH_FRESH_FOR: std::time::Duration = std::time::Duration::from_secs(120);

fn fetch_is_fresh(modified: std::time::SystemTime, now: std::time::SystemTime) -> bool {
    now.duration_since(modified).map_or(true, |age| age < FETCH_FRESH_FOR)
}

fn fetch_origin(base: &Path, state_path: &Path) -> Result<()> {
    let fresh = git_query(base, &["rev-parse", "--git-path", "FETCH_HEAD"])
        .and_then(|p| std::fs::metadata(base.join(p)).ok())
        .and_then(|m| m.modified().ok())
        .is_some_and(|t| fetch_is_fresh(t, std::time::SystemTime::now()));
    if fresh {
        return Ok(());
    }
    if let Fetched::Failed(stderr) = fetch_trusted_origin(state_path, base, Refs::All { prune: false })? {
        super::notes::noted!(
            "warning: `git fetch origin` failed in `{}`; worktree may start from a stale ref: {stderr}",
            base.display(),
        );
    }
    Ok(())
}

fn worktree_start_point(base: &Path, explicit: Option<&str>, state_path: &Path) -> Result<String> {
    let fallback = || explicit.unwrap_or("HEAD").to_string();
    if git_query(base, &["remote", "get-url", "origin"]).is_none() {
        return Ok(fallback());
    }
    fetch_origin(base, state_path)?;
    if let Some(r) = explicit {
        return Ok(r.to_string());
    }
    if let Some(r) = git_query(base, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"]) {
        return Ok(r);
    }
    for r in ["origin/main", "origin/master"] {
        let full = format!("refs/remotes/{r}");
        if git_query(base, &["show-ref", "--verify", "--quiet", &full]).is_some() {
            return Ok(r.to_string());
        }
    }
    Ok("HEAD".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_companion_mount_uses_identical_paths() {
        let mount = git_companion_mount(Path::new("/home/u/repo"));
        assert_eq!(mount, "/home/u/repo/.git:/home/u/repo/.git");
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

    #[test]
    fn worktree_includes_copy_only_matching_ignored_files() {
        let root = std::env::temp_dir().join(format!("devsandbox-wti-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, wt) = (root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&base).unwrap();
        git(&base, &["init", "-q", "-b", "main"]);
        let write = |rel: &str, body: &str| {
            let p = base.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        write(".gitignore", ".env*\nsecrets/\n.vscode/\n");
        write(".worktreeinclude", "# secrets\n.env*\n!.env.skip\nsecrets/\nnotes.txt\n.vscode/tasks.json\n");
        write(".env.example", "tracked");
        git(&base, &["add", ".gitignore", ".worktreeinclude"]);
        git(&base, &["add", "-f", ".env.example"]);
        git(&base, &["commit", "-q", "-m", "init"]);
        write(".env", "base");
        write(".env.local", "local");
        write(".env.skip", "negated");
        write("secrets/x/key", "k");
        write("notes.txt", "untracked, not ignored");
        write(".vscode/tasks.json", "{}");
        write(".vscode/other.json", "{}");
        create_worktree(&base, &wt, "sandbox/i", None, false, &Default::default(), &root.join("state.toml")).unwrap();
        std::fs::write(wt.join(".env.local"), "mine").unwrap();

        copy_worktree_includes(&base, &wt, &[]);

        let read = |rel: &str| std::fs::read_to_string(wt.join(rel)).ok();
        assert_eq!(read(".env").as_deref(), Some("base"));
        assert_eq!(read(".env.local").as_deref(), Some("mine"));
        assert_eq!(read("secrets/x/key").as_deref(), Some("k"));
        assert_eq!(read(".vscode/tasks.json").as_deref(), Some("{}"));
        assert_eq!(read(".env.skip"), None);
        assert_eq!(read("notes.txt"), None);
        assert_eq!(read(".vscode/other.json"), None);
        assert_eq!(git(&wt, &["status", "--porcelain"]), "");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    fn include_trees(tag: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("devsandbox-wtnf-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (base, wt, outside) = (root.join("base"), root.join("wt"), root.join("outside"));
        for d in [&base, &wt, &outside] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(outside.join("secret"), "host secret").unwrap();
        (root, base, wt, outside)
    }

    #[cfg(unix)]
    #[test]
    fn include_copy_keeps_contents_mode_and_leaf_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let (root, base, wt, _) = include_trees("ok");
        std::fs::create_dir_all(base.join("a/b")).unwrap();
        std::fs::write(base.join("a/b/run.sh"), "#!/bin/sh").unwrap();
        std::fs::set_permissions(base.join("a/b/run.sh"), std::fs::Permissions::from_mode(0o751)).unwrap();
        std::fs::write(base.join(".env"), "base").unwrap();
        std::fs::write(wt.join(".env"), "mine").unwrap();
        std::os::unix::fs::symlink("../elsewhere", base.join("a/link")).unwrap();
        std::fs::create_dir_all(base.join("nested/.git")).unwrap();

        let paths = ["a/b/run.sh", ".env", "a/link", "nested/"].map(String::from);
        copy_include_paths(&base, &wt, &paths);

        assert_eq!(std::fs::read_to_string(wt.join("a/b/run.sh")).unwrap(), "#!/bin/sh");
        let mode = std::fs::metadata(wt.join("a/b/run.sh")).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o751);
        assert_eq!(std::fs::read_to_string(wt.join(".env")).unwrap(), "mine", "never overwrites");
        assert_eq!(std::fs::read_link(wt.join("a/link")).unwrap(), Path::new("../elsewhere"));
        assert!(!wt.join("nested").exists(), "directories are not copied");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn include_copy_never_follows_a_symlinked_source_dir() {
        let (root, base, wt, outside) = include_trees("src");
        std::os::unix::fs::symlink(&outside, base.join("dir")).unwrap();

        copy_include_paths(&base, &wt, &["dir/secret".into()]);

        assert!(wt.join("dir/secret").symlink_metadata().is_err(), "nothing read through the link");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn include_copy_never_follows_a_symlinked_destination_dir() {
        let (root, base, wt, outside) = include_trees("dst");
        std::fs::create_dir_all(base.join("dir/sub")).unwrap();
        std::fs::write(base.join("dir/planted"), "x").unwrap();
        std::fs::write(base.join("dir/sub/deep"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, wt.join("dir")).unwrap();

        copy_include_paths(&base, &wt, &["dir/planted".into(), "dir/sub/deep".into()]);

        let mut written: Vec<_> = std::fs::read_dir(&outside).unwrap().map(|e| e.unwrap().file_name()).collect();
        written.sort();
        assert_eq!(written, ["secret"], "nothing written outside");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn include_paths_are_strictly_relative() {
        for bad in ["", "/etc/passwd", "a/../b", "./a", "a//b", "..", "/"] {
            assert!(nofollow::components(bad).is_err(), "{bad:?}");
        }
        assert_eq!(nofollow::components("a/b").unwrap().len(), 2);
        assert_eq!(nofollow::components("sub/").unwrap().len(), 1);
    }

    fn repo(root: &Path, ignore: &str) -> std::path::PathBuf {
        let _ = std::fs::remove_dir_all(root);
        let base = root.join("base");
        std::fs::create_dir_all(&base).unwrap();
        git(&base, &["init", "-q", "-b", "main"]);
        std::fs::write(base.join(".gitignore"), ignore).unwrap();
        git(&base, &["add", ".gitignore"]);
        git(&base, &["commit", "-q", "-m", "init"]);
        base
    }

    #[test]
    fn worktree_include_config_patterns_extend_and_negate_file() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtip-{}", std::process::id()));
        let base = repo(&root, ".env*\n");
        let wt = root.join("wt");
        std::fs::write(base.join(".worktreeinclude"), ".env\n.env.local\n").unwrap();
        for f in [".env", ".env.local", ".env.test"] {
            std::fs::write(base.join(f), f).unwrap();
        }
        create_worktree(&base, &wt, "sandbox/p", None, false, &Default::default(), &root.join("state.toml")).unwrap();

        copy_worktree_includes(&base, &wt, &["!.env.local".into(), ".env.test".into()]);

        assert!(wt.join(".env").is_file());
        assert!(!wt.join(".env.local").exists(), "config negation must win over the file");
        assert!(wt.join(".env.test").is_file());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worker_skip_warning_names_what_is_skipped() {
        assert_eq!(worker_skip_warning(false, false), None);
        for (links, includes, what) in [
            (true, false, "worktree-link skipped"),
            (false, true, "worktree includes skipped"),
            (true, true, "worktree-link and worktree includes skipped"),
        ] {
            let w = worker_skip_warning(links, includes).unwrap();
            assert!(w.starts_with(what), "{w}");
        }
    }

    #[test]
    fn link_shared_files_adopts_links_and_guards() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtl-{}", std::process::id()));
        let base = repo(&root, ".env*\nsecrets\n");
        let (wt, store) = (root.join("wt"), root.join("store"));
        std::fs::write(base.join(".env"), "base").unwrap();
        std::fs::create_dir_all(base.join("secrets")).unwrap();
        std::fs::write(base.join("secrets/key"), "k").unwrap();
        std::fs::write(base.join("tracked.txt"), "t").unwrap();
        git(&base, &["add", "tracked.txt"]);
        git(&base, &["commit", "-q", "-m", "t"]);
        create_worktree(&base, &wt, "sandbox/l", None, false, &Default::default(), &root.join("state.toml")).unwrap();
        std::fs::write(wt.join(".env.local"), "mine").unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(".env.local"), "shared").unwrap();
        let entries: Vec<String> =
            [".env", "secrets/", ".env.local", "tracked.txt", ".env.missing", ".env"]
                .map(String::from)
                .into();

        for _ in 0..2 {
            link_shared_files(&store, &[&base, &wt], &entries).unwrap();
        }

        let link = |p: &Path| std::fs::read_link(p).ok();
        assert_eq!(std::fs::read_to_string(store.join(".env")).unwrap(), "base");
        assert_eq!(link(&base.join(".env")), Some(store.join(".env")));
        assert_eq!(link(&wt.join(".env")), Some(store.join(".env")));
        assert_eq!(link(&wt.join("secrets")), Some(store.join("secrets")));
        assert_eq!(std::fs::read_to_string(wt.join("secrets/key")).unwrap(), "k");
        assert_eq!(link(&base.join(".env.local")), Some(store.join(".env.local")));
        assert_eq!(std::fs::read_to_string(wt.join(".env.local")).unwrap(), "mine");
        assert!(link(&base.join("tracked.txt")).is_none());
        assert!(!store.join("tracked.txt").exists());
        assert!(base.join(".env.missing").symlink_metadata().is_err());
        std::fs::write(wt.join(".env"), "rotated").unwrap();
        assert_eq!(std::fs::read_to_string(base.join(".env")).unwrap(), "rotated");
        assert_eq!(git(&base, &["status", "--porcelain"]), "");
        assert_eq!(git(&wt, &["status", "--porcelain"]), "");

        for bad in ["../x", "/abs", ".git/config", "a/../../x", "", "./", "**/.env", "a/**"] {
            let err = link_shared_files(&store, &[&base], &[bad.into()]).unwrap_err();
            assert!(err.to_string().contains("invalid worktree-link"), "{bad}: {err}");
        }
        std::fs::write(base.join(".env.late"), "x").unwrap();
        assert!(link_shared_files(&store, &[&base], &[".env.late".into(), "../x".into()]).is_err());
        assert!(!store.join(".env.late").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn link_shared_files_reports_old_store_links_and_never_rewrites_them() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtm-{}", std::process::id()));
        let base = repo(&root, ".env*\n");
        let stores = root.join("shared-files");
        let (old, store) = (stores.join("web"), stores.join("repo-1234"));
        let wt = root.join("wt");
        create_worktree(&base, &wt, "sandbox/a", None, false, &Default::default(), &root.join("state.toml")).unwrap();
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join(".env"), "a").unwrap();
        std::fs::write(old.join(".env.b"), "b").unwrap();
        let symlink = |target: &Path, at: &Path| std::os::unix::fs::symlink(target, at).unwrap();
        symlink(&old.join(".env"), &base.join(".env"));
        symlink(&old.join(".env"), &wt.join(".env"));
        std::fs::write(base.join(".env.b"), "new").unwrap();
        symlink(&old.join(".env.b"), &wt.join(".env.b"));
        let entries: Vec<String> = [".env", ".env.b"].map(String::from).into();

        link_shared_files(&store, &[&base, &wt], &entries).unwrap();

        let link = |p: &Path| std::fs::read_link(p).ok();
        assert_eq!(link(&base.join(".env")), Some(old.join(".env")));
        assert_eq!(link(&wt.join(".env")), Some(old.join(".env")));
        assert_eq!(std::fs::read_to_string(old.join(".env")).unwrap(), "a");
        assert!(store.join(".env").symlink_metadata().is_err());
        assert_eq!(link(&base.join(".env.b")), Some(store.join(".env.b")));
        assert_eq!(link(&wt.join(".env.b")), Some(old.join(".env.b")));
        assert_eq!(std::fs::read_to_string(old.join(".env.b")).unwrap(), "b");

        let err = link_into(&wt.join(".env.b"), &store.join(".env.b"), &stores).unwrap_err();
        assert!(err.to_string().contains("old per-sandbox store"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn link_entry_path_normalizes() {
        for (entry, want) in [
            ("./packages/bolt/.env", "packages/bolt/.env"),
            ("././.env", ".env"),
            (".//x/", "x"),
            ("a/./b", "a/b"),
            ("packages/*/.env", "packages/*/.env"),
        ] {
            assert_eq!(link_entry_path(entry).unwrap(), Path::new(want), "{entry}");
        }
    }

    #[test]
    fn wildcard_matches_one_segment() {
        for (p, n, ok) in [
            ("*", "bolt", true),
            ("*", ".hidden", true),
            ("*", "", true),
            (".env*", ".env.local", true),
            (".env*", ".en", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("*-proxy", "claude-code-proxy", true),
            ("*a*b", "xaxxb", true),
            ("*a*b", "xaxxbc", false),
            ("lit", "lit", true),
            ("lit", "lits", false),
        ] {
            assert_eq!(wildcard_match(p, n), ok, "{p} vs {n}");
        }
    }

    #[test]
    fn link_glob_expands_against_base_and_store() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtg-{}", std::process::id()));
        let base = repo(&root, ".env\nnotadir\n");
        let (wt, store) = (root.join("wt"), root.join("store"));
        for pkg in ["bolt", "proxy", "empty"] {
            std::fs::create_dir_all(base.join("packages").join(pkg)).unwrap();
        }
        std::fs::write(base.join("packages/bolt/.env"), "b").unwrap();
        std::fs::write(base.join("packages/proxy/.env"), "p").unwrap();
        std::fs::write(base.join("packages/notadir"), "").unwrap();
        std::fs::create_dir_all(store.join("packages/gone")).unwrap();
        std::fs::write(store.join("packages/gone/.env"), "g").unwrap();
        create_worktree(&base, &wt, "sandbox/g", None, false, &Default::default(), &root.join("state.toml")).unwrap();

        let mut got = expand_link_glob(Path::new("packages/*/.env"), &[&base, &store]);
        got.sort();
        let want: Vec<PathBuf> = ["bolt", "empty", "gone", "proxy"]
            .iter()
            .map(|p| Path::new("packages").join(p).join(".env"))
            .collect();
        assert_eq!(got, want);

        link_shared_files(&store, &[&base, &wt], &["./packages/*/.env".into()]).unwrap();

        let link = |p: PathBuf| std::fs::read_link(p).ok();
        for pkg in ["bolt", "proxy", "gone"] {
            let rel = format!("packages/{pkg}/.env");
            assert_eq!(link(wt.join(&rel)), Some(store.join(&rel)), "{rel}");
        }
        assert_eq!(std::fs::read_to_string(wt.join("packages/gone/.env")).unwrap(), "g");
        assert!(wt.join("packages/empty/.env").symlink_metadata().is_err());
        assert!(!store.join("packages/empty").exists());
        assert_eq!(git(&base, &["status", "--porcelain"]), "");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn create_worktree_runs_no_repo_controlled_code() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("devsandbox-wtsec-{}", std::process::id()));
        let base = repo(&root, "");
        let marker = root.join("pwned");
        let hook = base.join(".git/hooks/post-checkout");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        create_worktree(&base, &root.join("wt"), "sandbox/h", None, false, &Default::default(), &root.join("state.toml")).unwrap();
        assert!(!marker.exists(), "post-checkout hook ran on the host");

        git(&base, &["config", "core.fsmonitor", &hook.to_string_lossy()]);
        let err = create_worktree(&base, &root.join("wt2"), "sandbox/f", None, false, &Default::default(), &root.join("state.toml")).unwrap_err().to_string();
        assert!(err.contains("refusing to run git on"), "{err}");
        assert!(err.contains(".git/config sets core.fsmonitor"), "{err}");
        assert!(!marker.exists(), "fsmonitor ran on the host");
        assert!(!root.join("wt2").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detached_worktree_starts_at_base_head_without_a_branch() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtdet-{}", std::process::id()));
        let base = repo(&root, "");
        let branches = git(&base, &["branch", "--list"]);
        let wt = root.join("nested/wt");

        create_detached_worktree(&base, &wt).unwrap();
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), git(&base, &["rev-parse", "HEAD"]));
        let symbolic = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["symbolic-ref", "-q", "HEAD"])
            .status()
            .unwrap();
        assert!(!symbolic.success(), "worktree HEAD is not detached");
        assert_eq!(git(&base, &["branch", "--list"]), branches, "a branch was created");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn detached_worktree_needs_a_commit() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtdet0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let base = root.join("base");
        std::fs::create_dir_all(&base).unwrap();
        git(&base, &["init", "-q", "-b", "main"]);
        let err = create_detached_worktree(&base, &root.join("wt")).unwrap_err().to_string();
        assert!(err.contains("has no commits"), "{err}");
        assert!(!root.join("wt").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_includes_absent_file_is_noop() {
        let root = std::env::temp_dir().join(format!("devsandbox-wti0-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let wt = root.join("wt");
        std::fs::create_dir_all(&root).unwrap();
        copy_worktree_includes(&root, &wt, &[]);
        assert!(!wt.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fetch_freshness_window() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::now();
        assert!(fetch_is_fresh(now - Duration::from_secs(60), now));
        assert!(!fetch_is_fresh(now - Duration::from_secs(120), now));
        assert!(!fetch_is_fresh(now - Duration::from_secs(3600), now));
        assert!(fetch_is_fresh(now + Duration::from_secs(5), now));
    }

    #[test]
    fn worktree_starts_from_fetched_origin_default_untracked() {
        let root = std::env::temp_dir().join(format!("devsandbox-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (origin, base, wt) = (root.join("origin"), root.join("base"), root.join("wt"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "-b", "main"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(&root, &["clone", "-q", &origin.to_string_lossy(), "base"]);
        git(&base, &["checkout", "-q", "-b", "feature"]);
        git(&base, &["commit", "-q", "--allow-empty", "-m", "wip"]);
        let feature_tip = git(&base, &["rev-parse", "HEAD"]);
        git(&origin, &["commit", "-q", "--allow-empty", "-m", "two"]);
        let main_tip = git(&origin, &["rev-parse", "HEAD"]);

        create_worktree(&base, &wt, "sandbox/x", None, false, &Default::default(), &root.join("state.toml")).unwrap();

        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), main_tip);
        let upstream = std::process::Command::new("git")
            .arg("-C")
            .arg(&wt)
            .args(["rev-parse", "--abbrev-ref", "@{upstream}"])
            .output()
            .unwrap();
        assert!(!upstream.status.success(), "branch must not track origin");
        assert_eq!(git(&base, &["rev-parse", "HEAD"]), feature_tip);
        assert_eq!(git(&base, &["branch", "--show-current"]), "feature");

        let wt2 = root.join("wt2");
        create_worktree(&base, &wt2, "sandbox/y", Some("feature"), false, &Default::default(), &root.join("state.toml")).unwrap();
        assert_eq!(git(&wt2, &["rev-parse", "HEAD"]), feature_tip);
        let err = create_worktree(&base, &root.join("wt3"), "sandbox/z", Some("nope"), false, &Default::default(), &root.join("state.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("worktree base `nope`"), "{err}");

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn branch_source_prefers_local_then_remote() {
        assert_eq!(branch_source(true, true), BranchSource::Local);
        assert_eq!(branch_source(true, false), BranchSource::Local);
        assert_eq!(branch_source(false, true), BranchSource::Remote);
        assert_eq!(branch_source(false, false), BranchSource::New);
    }

    #[test]
    fn worktree_list_porcelain_finds_branch() {
        let list = "worktree /r\nHEAD 1111\nbranch refs/heads/main\n\n\
                    worktree /w/a\nHEAD 2222\ndetached\n\n\
                    worktree /w/b\nHEAD 3333\nbranch refs/heads/feat/x\n\n\
                    worktree /w/gone\nHEAD 4444\nbranch refs/heads/old\nprunable gitdir file points to non-existent location\n\n\
                    worktree /w/gone2\nHEAD 5555\ndetached\nlocked\nprunable\n\n";
        let entry = |path: &str, branch: Option<&str>, prunable| WorktreeEntry {
            path: path.into(),
            branch: branch.map(str::to_string),
            prunable,
        };
        assert_eq!(
            parse_worktree_list(list),
            vec![
                entry("/r", Some("main"), false),
                entry("/w/a", None, false),
                entry("/w/b", Some("feat/x"), false),
                entry("/w/gone", Some("old"), true),
                entry("/w/gone2", None, true),
            ]
        );
        assert_eq!(parse_worktree_list(""), vec![]);
    }

    fn head_branch(wt: &Path) -> String {
        git(wt, &["rev-parse", "--abbrev-ref", "HEAD"])
    }

    #[test]
    fn worktree_reuses_existing_local_branch() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtlocal-{}", std::process::id()));
        let base = repo(&root, "");
        git(&base, &["branch", "feat/a"]);
        git(&base, &["checkout", "-q", "feat/a"]);
        git(&base, &["commit", "-q", "--allow-empty", "-m", "wip"]);
        let tip = git(&base, &["rev-parse", "HEAD"]);
        git(&base, &["checkout", "-q", "main"]);
        let branches = git(&base, &["for-each-ref", "--format=%(refname)", "refs/heads"]);
        let wt = root.join("wt");

        let created = create_worktree(&base, &wt, "feat/a", Some("main"), true, &Default::default(), &root.join("state.toml")).unwrap();

        assert!(!created);
        assert_eq!(head_branch(&wt), "feat/a");
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), tip);
        assert_eq!(git(&base, &["for-each-ref", "--format=%(refname)", "refs/heads"]), branches);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktree_refuses_branch_checked_out_elsewhere_naming_where() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtbusy-{}", std::process::id()));
        let base = repo(&root, "");
        let canon = base.canonicalize().unwrap();

        let err = create_worktree(&base, &root.join("wt"), "main", None, true, &Default::default(), &root.join("state.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&format!("already checked out at `{}`", canon.display())), "{err}");
        assert!(!err.contains("instance"), "{err}");
        assert!(!root.join("wt").join(".git").exists());

        let state: crate::state::State = toml::from_str(&format!(
            "[instance.web]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = {:?}\nworkspace = \"/w\"\ncreated_unix = 0\n",
            base.to_string_lossy()
        ))
        .unwrap();
        let err = create_worktree(&base, &root.join("wt"), "main", None, true, &state, &root.join("state.toml"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("(instance `web`)"), "{err}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn upstream_of(wt: &Path, branch: &str) -> Option<String> {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(wt)
            .args(["rev-parse", "--abbrev-ref", &format!("{branch}@{{upstream}}")])
            .output()
            .unwrap();
        out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    #[test]
    fn worktree_tracks_remote_only_branch() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtremote-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (origin, seed, base) = (root.join("origin.git"), root.join("seed"), root.join("base"));
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init", "-q", "--bare", "-b", "main", &origin.to_string_lossy()]);
        git(&root, &["clone", "-q", &origin.to_string_lossy(), "seed"]);
        git(&seed, &["checkout", "-q", "-b", "main"]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&seed, &["push", "-q", "origin", "main"]);
        git(&seed, &["checkout", "-q", "-b", "pr/1"]);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "pr"]);
        git(&seed, &["push", "-q", "origin", "pr/1"]);
        let pr_tip = git(&seed, &["rev-parse", "HEAD"]);
        git(&root, &["clone", "-q", &origin.to_string_lossy(), "base"]);

        let wt = root.join("wt");
        let created = create_worktree(&base, &wt, "pr/1", None, true, &Default::default(), &root.join("state.toml")).unwrap();
        assert!(!created);
        assert_eq!(head_branch(&wt), "pr/1");
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), pr_tip);
        assert_eq!(upstream_of(&wt, "pr/1").as_deref(), Some("origin/pr/1"));

        git(&base, &["fetch", "-q", "origin"]);
        for b in ["pr/2", "sandbox/gen"] {
            git(&seed, &["checkout", "-q", "-b", b, "main"]);
            git(&seed, &["commit", "-q", "--allow-empty", "-m", b]);
            git(&seed, &["push", "-q", "origin", b]);
        }
        let wt2 = root.join("wt2");
        assert!(!create_worktree(&base, &wt2, "pr/2", None, true, &Default::default(), &root.join("state.toml")).unwrap());
        assert_eq!(upstream_of(&wt2, "pr/2").as_deref(), Some("origin/pr/2"));
        let wt3 = root.join("wt3");
        assert!(create_worktree(&base, &wt3, "sandbox/gen", None, false, &Default::default(), &root.join("state.toml")).unwrap());
        assert_eq!(upstream_of(&wt3, "sandbox/gen"), None);

        let wt4 = root.join("wt4");
        assert!(create_worktree(&base, &wt4, "feat/new", None, true, &Default::default(), &root.join("state.toml")).unwrap());
        assert_eq!(head_branch(&wt4), "feat/new");
        assert_eq!(upstream_of(&wt4, "feat/new"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn worktrees_are_locked_so_prune_keeps_them() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtlock-{}", std::process::id()));
        let base = repo(&root, "");
        let (wt, detached) = (root.join("wt"), root.join("detached"));
        create_worktree(&base, &wt, "sandbox/k", None, false, &Default::default(), &root.join("state.toml")).unwrap();
        create_detached_worktree(&base, &detached).unwrap();
        let hidden = root.join("hidden");
        std::fs::create_dir_all(&hidden).unwrap();
        for p in [&wt, &detached] {
            std::fs::rename(p, hidden.join(p.file_name().unwrap())).unwrap();
        }
        git(&base, &["worktree", "prune"]);
        for p in [&wt, &detached] {
            std::fs::rename(hidden.join(p.file_name().unwrap()), p).unwrap();
            assert!(git(p, &["status", "--porcelain"]).is_empty(), "{} lost its record", p.display());
        }
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lock_is_lazy_and_idempotent_and_unlock_undoes_it() {
        let root = std::env::temp_dir().join(format!("devsandbox-wtlazy-{}", std::process::id()));
        let base = repo(&root, "");
        let wt = root.join("wt");
        git(&base, &["worktree", "add", "-q", &wt.to_string_lossy(), "-b", "old"]);
        let locked = || admin_dir(&wt).unwrap().join("locked").exists();
        assert!(!locked());
        lock_worktree(&base, &wt);
        assert!(locked());
        lock_worktree(&base, &wt);
        assert!(locked());
        unlock_worktree(&base, &wt);
        assert!(!locked());
        unlock_worktree(&base, &wt);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
