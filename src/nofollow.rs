//! Host file operations under a root a container may write: every path
//! below the root is walked by dir handles (`openat`, `O_NOFOLLOW`), so a
//! symlink planted anywhere on the way fails the walk instead of leading
//! the host user's write outside the root.

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use anyhow::{bail, Result};

pub(crate) fn open_root(path: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn components(rel: &str) -> Result<Vec<CString>> {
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

pub(crate) fn copy_entry(base: &OwnedFd, worktree: &OwnedFd, rel: &str) -> Result<()> {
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

fn walk(root: &Path, comps: &[CString]) -> Result<Option<OwnedFd>> {
    let mut dir = open_root(root)?;
    for (i, c) in comps.iter().enumerate() {
        dir = match open_dir(dir.as_raw_fd(), c) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
            Err(e) => return Err(walk_error(&comps[..=i], e)),
        };
    }
    Ok(Some(dir))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Moved {
    Gone,
    Kept,
    Copied(u64),
    Removed(String),
    Left(String),
}

pub(crate) const MAX_DEPTH: usize = 64;
pub(crate) const MAX_ENTRIES: usize = 10_000;
pub(crate) const MAX_REMOVE: usize = 1_000_000;

pub(crate) fn set_aside(root: &Path, rel: &str, dest: &Path, name: &str, cap: u64, budget: u64) -> Result<Moved> {
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { return Ok(Moved::Gone) };
    let Some(st) = lstatat(dir.as_raw_fd(), leaf)? else { return Ok(Moved::Gone) };
    let to = open_root(dest)?;
    let name = CString::new(name)?;
    if unsafe { libc::renameat(dir.as_raw_fd(), leaf.as_ptr(), to.as_raw_fd(), name.as_ptr()) } == 0 {
        return Ok(Moved::Kept);
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error() {
        Some(libc::ENOENT) => return Ok(Moved::Gone),
        Some(libc::EXDEV) => {}
        _ => return Err(e.into()),
    }
    let moved = if !(is(&st, libc::S_IFREG) || is(&st, libc::S_IFDIR) || is(&st, libc::S_IFLNK)) {
        Moved::Removed("not a file, directory or symlink".into())
    } else {
        let mut limits = Limits { item: cap, budget, copied: 0, entries: 0 };
        let stop = copy_tree(dir.as_raw_fd(), leaf, &st, to.as_raw_fd(), &name, 0, &mut limits)?;
        if stop.is_some() {
            drop_partial(&dest.join(name.to_string_lossy().as_ref()))?;
        }
        match after_copy(stop, limits.copied) {
            Moved::Left(why) => return Ok(Moved::Left(why)),
            moved => moved,
        }
    };
    remove_tree(dir.as_raw_fd(), leaf, &st)?;
    Ok(moved)
}

fn after_copy(stop: Option<Stop>, copied: u64) -> Moved {
    match stop {
        None => Moved::Copied(copied),
        Some(Stop::Item(why)) => Moved::Left(format!("too big to copy across filesystems ({why})")),
        Some(Stop::Budget) => Moved::Left("copying it across filesystems would pass the pass's copy budget".into()),
    }
}

fn drop_partial(copy: &Path) -> io::Result<()> {
    match copy.symlink_metadata() {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(copy),
        Ok(_) => std::fs::remove_file(copy),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

enum Walk {
    Missing,
    Blocked,
    At(OwnedFd, Option<CString>),
}

fn under(root: &Path, rel: &str) -> io::Result<Walk> {
    let comps = if rel.is_empty() {
        Vec::new()
    } else {
        components(rel).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?
    };
    let mut dir = open_root(root)?;
    let Some((leaf, parents)) = comps.split_last() else { return Ok(Walk::At(dir, None)) };
    for c in parents {
        match open_dir(dir.as_raw_fd(), c) {
            Ok(fd) => dir = fd,
            Err(e) => return stopped(dir.as_raw_fd(), c, e),
        }
    }
    Ok(Walk::At(dir, Some(leaf.clone())))
}

fn stopped(dir: RawFd, name: &CString, e: io::Error) -> io::Result<Walk> {
    match e.raw_os_error() {
        Some(libc::ENOENT) => Ok(Walk::Missing),
        Some(libc::ELOOP | libc::ENOTDIR) => match lstatat(dir, name)? {
            Some(st) if is(&st, libc::S_IFLNK) => Ok(Walk::Blocked),
            _ => Ok(Walk::Missing),
        },
        _ => Err(e),
    }
}

fn blocked(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP | libc::ENOTDIR))
}

fn behind_a_symlink() -> io::Error {
    io::Error::other("behind a symlinked directory")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Missing,
    Blocked,
    Is(libc::mode_t),
}

pub(crate) fn kind(root: &Path, rel: &str) -> io::Result<Mode> {
    Ok(match stat_at(root, rel)? {
        Ok(Some(st)) => Mode::Is(st.st_mode & libc::S_IFMT),
        Ok(None) => Mode::Missing,
        Err(()) => Mode::Blocked,
    })
}

pub(crate) fn lstat(root: &Path, rel: &str) -> io::Result<Option<libc::stat>> {
    Ok(stat_at(root, rel)?.ok().flatten())
}

fn stat_at(root: &Path, rel: &str) -> io::Result<std::result::Result<Option<libc::stat>, ()>> {
    let (dir, leaf) = match under(root, rel)? {
        Walk::Missing => return Ok(Ok(None)),
        Walk::Blocked => return Ok(Err(())),
        Walk::At(dir, leaf) => (dir, leaf),
    };
    match leaf {
        Some(leaf) => lstatat(dir.as_raw_fd(), &leaf).map(Ok),
        None => {
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(dir.as_raw_fd(), &mut st) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Ok(Some(st)))
        }
    }
}

pub(crate) fn identity(st: &libc::stat) -> String {
    format!(
        "{}:{}:{:o}:{}:{}.{}:{}.{}",
        st.st_dev, st.st_ino, st.st_mode, st.st_size, st.st_mtime, st.st_mtime_nsec, st.st_ctime, st.st_ctime_nsec
    )
}

pub(crate) fn list(root: &Path, rel: &str) -> io::Result<Option<Vec<std::ffi::OsString>>> {
    let Walk::At(dir, leaf) = under(root, rel)? else { return Ok(None) };
    let dir = match leaf {
        None => dir,
        Some(leaf) => match open_dir(dir.as_raw_fd(), &leaf) {
            Ok(fd) => fd,
            Err(e) if blocked(&e) => return Ok(None),
            Err(e) => return Err(e),
        },
    };
    let names = names_in(dir.as_raw_fd())?;
    Ok(Some(names.into_iter().map(|n| std::ffi::OsStr::from_bytes(n.as_bytes()).to_os_string()).collect()))
}

pub(crate) fn read(root: &Path, rel: &str, cap: u64) -> io::Result<(Vec<u8>, u32)> {
    use std::io::Read;
    let (dir, leaf) = match under(root, rel)? {
        Walk::At(dir, Some(leaf)) => (dir, leaf),
        Walk::Blocked => return Err(behind_a_symlink()),
        _ => return Err(io::ErrorKind::NotFound.into()),
    };
    let file = match openat(dir.as_raw_fd(), &leaf, libc::O_RDONLY | libc::O_NONBLOCK, 0) {
        Ok(fd) => File::from(fd),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => return Err(io::Error::other("a symlink")),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    let big = || io::Error::new(io::ErrorKind::InvalidData, format!("bigger than {cap} bytes"));
    if meta.len() > cap {
        return Err(big());
    }
    let mut bytes = Vec::new();
    (&file).take(cap + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > cap {
        return Err(big());
    }
    Ok((bytes, meta.permissions().mode() & 0o7777))
}

pub(crate) fn readlink(root: &Path, rel: &str) -> io::Result<std::ffi::OsString> {
    let (dir, leaf) = match under(root, rel)? {
        Walk::At(dir, Some(leaf)) => (dir, leaf),
        Walk::Blocked => return Err(behind_a_symlink()),
        _ => return Err(io::ErrorKind::NotFound.into()),
    };
    let target = readlinkat(dir.as_raw_fd(), &leaf)?;
    Ok(std::ffi::OsStr::from_bytes(target.as_bytes()).to_os_string())
}

pub(crate) fn put_back(root: &Path, rel: &str, bytes: &[u8], mode: u32) -> Result<bool> {
    use std::io::Write;
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { return Ok(false) };
    let mut to = match openat(dir.as_raw_fd(), leaf, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode as libc::mode_t) {
        Ok(fd) => File::from(fd),
        Err(e) if exists(&e) => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    to.write_all(bytes)?;
    Ok(true)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Restore<'a> {
    File(&'a [u8], u32),
    Link(&'a std::ffi::OsStr),
}

pub(crate) fn restore(root: &Path, rel: &str, what: Restore, replace: bool) -> Result<()> {
    use std::io::Write;
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { bail!("its parent directory is gone") };
    match lstatat(dir.as_raw_fd(), leaf)? {
        Some(st) if replace && is(&st, libc::S_IFREG) => unlink(dir.as_raw_fd(), leaf, 0)?,
        Some(_) => bail!("the path changed while putting it back"),
        None => {}
    }
    let changed = |e: io::Error| -> anyhow::Error {
        if exists(&e) { anyhow::anyhow!("the path changed while putting it back") } else { e.into() }
    };
    match what {
        Restore::File(bytes, mode) => {
            let mode = mode & 0o777;
            let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
            let mut to = File::from(openat(dir.as_raw_fd(), leaf, flags, mode as libc::mode_t).map_err(changed)?);
            to.set_permissions(std::fs::Permissions::from_mode(mode))?;
            to.write_all(bytes)?;
        }
        Restore::Link(target) => {
            let target = CString::new(target.as_bytes())?;
            if unsafe { libc::symlinkat(target.as_ptr(), dir.as_raw_fd(), leaf.as_ptr()) } < 0 {
                return Err(changed(io::Error::last_os_error()));
            }
        }
    }
    Ok(())
}

pub(crate) fn replace(root: &Path, rel: &str, bytes: &[u8], mode: u32) -> Result<()> {
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { bail!("its parent directory is gone") };
    match lstatat(dir.as_raw_fd(), leaf)? {
        Some(st) if is(&st, libc::S_IFREG) => {}
        Some(_) => bail!("not a regular file"),
        None => bail!("no longer exists"),
    }
    swap_in(&dir, leaf, bytes, mode)
}

pub(crate) fn place(root: &Path, rel: &str, bytes: &[u8], mode: u32) -> Result<()> {
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { bail!("its parent directory is gone") };
    if lstatat(dir.as_raw_fd(), leaf)?.is_some_and(|st| !is(&st, libc::S_IFREG)) {
        bail!("not a regular file");
    }
    swap_in(&dir, leaf, bytes, mode)
}

pub(crate) fn remove_file(root: &Path, rel: &str) -> Result<()> {
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { return Ok(()) };
    unlink(dir.as_raw_fd(), leaf, 0)
}

fn swap_in(dir: &OwnedFd, leaf: &CString, bytes: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let tmp = CString::new(format!(".{}.devsandbox-{}", leaf.to_string_lossy(), std::process::id()))?;
    let mode = mode & 0o777;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL;
    let mut to = File::from(openat(dir.as_raw_fd(), &tmp, flags, mode as libc::mode_t)?);
    let written = to.set_permissions(std::fs::Permissions::from_mode(mode)).and_then(|()| to.write_all(bytes));
    let renamed = written.and_then(|()| {
        match unsafe { libc::renameat(dir.as_raw_fd(), tmp.as_ptr(), dir.as_raw_fd(), leaf.as_ptr()) } {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    });
    if let Err(e) = renamed {
        let _ = unlink(dir.as_raw_fd(), &tmp, 0);
        return Err(e.into());
    }
    Ok(())
}

pub(crate) fn make_dir(root: &Path, rel: &str) -> Result<bool> {
    let comps = components(rel)?;
    let (leaf, parents) = comps.split_last().expect("components is never empty");
    let Some(dir) = walk(root, parents)? else { bail!("its parent directory is gone") };
    if unsafe { libc::mkdirat(dir.as_raw_fd(), leaf.as_ptr(), 0o777) } == 0 {
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if exists(&e) {
        return Ok(false);
    }
    Err(e.into())
}

struct Limits {
    item: u64,
    budget: u64,
    copied: u64,
    entries: usize,
}

fn size(bytes: u64) -> String {
    match bytes {
        0 => "0 bytes".into(),
        b if b % (1 << 20) == 0 => format!("{} MiB", b >> 20),
        b => format!("{b} bytes"),
    }
}

#[derive(Debug, PartialEq)]
enum Stop {
    Item(String),
    Budget,
}

impl Limits {
    fn over(&self, bytes: u64) -> Option<Stop> {
        if self.copied + bytes > self.item {
            Some(Stop::Item(format!("bigger than {}", size(self.item))))
        } else if self.copied + bytes > self.budget {
            Some(Stop::Budget)
        } else {
            None
        }
    }
}

fn copy_tree(
    from: RawFd,
    name: &CString,
    st: &libc::stat,
    to: RawFd,
    as_name: &CString,
    depth: usize,
    limits: &mut Limits,
) -> Result<Option<Stop>> {
    limits.entries += 1;
    if limits.entries > MAX_ENTRIES {
        return Ok(Some(Stop::Item(format!("more than {MAX_ENTRIES} entries"))));
    }
    if depth > MAX_DEPTH {
        return Ok(Some(Stop::Item(format!("deeper than {MAX_DEPTH} levels"))));
    }
    if is(st, libc::S_IFLNK) {
        let target = readlinkat(from, name)?;
        if unsafe { libc::symlinkat(target.as_ptr(), to, as_name.as_ptr()) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
    } else if is(st, libc::S_IFREG) {
        use std::io::Read;
        let src = File::from(openat(from, name, libc::O_RDONLY | libc::O_NONBLOCK, 0)?);
        let meta = src.metadata()?;
        if !meta.is_file() {
            return Ok(None);
        }
        if let Some(stop) = limits.over(meta.len()) {
            return Ok(Some(stop));
        }
        let mode = (meta.permissions().mode() & 0o7777) as libc::mode_t;
        let dst = File::from(openat(to, as_name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL, mode)?);
        let room = limits.item.min(limits.budget) - limits.copied;
        let copied = io::copy(&mut (&src).take(room + 1), &mut &dst)?;
        if let Some(stop) = limits.over(copied) {
            return Ok(Some(stop));
        }
        limits.copied += copied;
    } else if is(st, libc::S_IFDIR) {
        if unsafe { libc::mkdirat(to, as_name.as_ptr(), 0o700) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        let src = open_dir(from, name)?;
        let dst = open_dir(to, as_name)?;
        for child in names_in(src.as_raw_fd())? {
            let Some(cst) = lstatat(src.as_raw_fd(), &child)? else { continue };
            if let Some(stop) = copy_tree(src.as_raw_fd(), &child, &cst, dst.as_raw_fd(), &child, depth + 1, limits)? {
                return Ok(Some(stop));
            }
        }
    }
    Ok(None)
}

fn remove_tree(dir: RawFd, name: &CString, st: &libc::stat) -> Result<()> {
    let mut flags = 0;
    if is(st, libc::S_IFDIR) {
        let top = open_dir(dir, name)?;
        empty_dir(top.as_raw_fd())?;
        flags = libc::AT_REMOVEDIR;
    }
    unlink(dir, name, flags)
}

fn unlink(dir: RawFd, name: &CString, flags: libc::c_int) -> Result<()> {
    if unsafe { libc::unlinkat(dir, name.as_ptr(), flags) } < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOENT) {
            return Err(e.into());
        }
    }
    Ok(())
}

fn empty_dir(top: RawFd) -> Result<()> {
    let mut handled = 0usize;
    let mut lifted = 0usize;
    let mut count = || {
        handled += 1;
        if handled > MAX_REMOVE {
            bail!("more than {MAX_REMOVE} entries to remove");
        }
        Ok(())
    };
    loop {
        let children = names_in(top)?;
        if children.is_empty() {
            return Ok(());
        }
        for child in children {
            count()?;
            let Some(cst) = lstatat(top, &child)? else { continue };
            if !is(&cst, libc::S_IFDIR) {
                unlink(top, &child, 0)?;
                continue;
            }
            let sub = open_dir(top, &child)?;
            for grandchild in names_in(sub.as_raw_fd())? {
                count()?;
                let Some(gst) = lstatat(sub.as_raw_fd(), &grandchild)? else { continue };
                if !is(&gst, libc::S_IFDIR) {
                    unlink(sub.as_raw_fd(), &grandchild, 0)?;
                    continue;
                }
                loop {
                    lifted += 1;
                    let up = CString::new(format!(".devsandbox-removing-{lifted}"))?;
                    if unsafe { libc::renameat(sub.as_raw_fd(), grandchild.as_ptr(), top, up.as_ptr()) } == 0 {
                        break;
                    }
                    let e = io::Error::last_os_error();
                    match e.raw_os_error() {
                        Some(libc::EEXIST | libc::ENOTEMPTY) => count()?,
                        Some(libc::ENOENT) => break,
                        _ => return Err(e.into()),
                    }
                }
            }
            if unsafe { libc::unlinkat(top, child.as_ptr(), libc::AT_REMOVEDIR) } < 0 {
                let e = io::Error::last_os_error();
                if !matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTEMPTY | libc::EEXIST)) {
                    return Err(e.into());
                }
            }
        }
    }
}

fn names_in(dir: RawFd) -> io::Result<Vec<CString>> {
    names_upto(dir, usize::MAX).map(|(names, _)| names)
}

pub(crate) type Entry = (std::ffi::OsString, Option<libc::mode_t>);

pub(crate) struct Dir(OwnedFd);

impl Dir {
    pub(crate) fn open(path: &Path) -> io::Result<Dir> {
        open_root(path).map(Dir)
    }

    pub(crate) fn sub(&self, name: &std::ffi::OsStr) -> io::Result<Option<Dir>> {
        let name = CString::new(name.as_bytes())?;
        match open_dir(self.0.as_raw_fd(), &name) {
            Ok(fd) => Ok(Some(Dir(fd))),
            Err(e) if blocked(&e) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn entries(&self, limit: usize) -> io::Result<Option<Vec<Entry>>> {
        let (names, more) = names_upto(self.0.as_raw_fd(), limit)?;
        if more {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let mode = lstatat(self.0.as_raw_fd(), &name)?.map(|st| st.st_mode & libc::S_IFMT);
            out.push((std::ffi::OsStr::from_bytes(name.as_bytes()).to_os_string(), mode));
        }
        Ok(Some(out))
    }
}

fn names_upto(dir: RawFd, limit: usize) -> io::Result<(Vec<CString>, bool)> {
    use std::os::fd::IntoRawFd;
    let dot = CString::new(".").expect("no NUL");
    let fresh = openat(dir, &dot, libc::O_RDONLY | libc::O_DIRECTORY, 0)?.into_raw_fd();
    let stream = unsafe { libc::fdopendir(fresh) };
    if stream.is_null() {
        let e = io::Error::last_os_error();
        unsafe { libc::close(fresh) };
        return Err(e);
    }
    let mut names = Vec::new();
    let listed = loop {
        clear_errno();
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let e = io::Error::last_os_error();
            break if e.raw_os_error().is_some_and(|n| n != 0) { Err(e) } else { Ok(false) };
        }
        let name = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            if names.len() == limit {
                break Ok(true);
            }
            names.push(name.to_owned());
        }
    };
    unsafe { libc::closedir(stream) };
    listed.map(|more| (names, more))
}

pub(crate) fn hold_dir(path: &Path) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(path.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub(crate) fn fstat(fd: &OwnedFd) -> io::Result<libc::stat> {
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn fd_path(fd: &OwnedFd) -> io::Result<std::path::PathBuf> {
    let path = std::fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
    if !path.is_absolute() || path.as_os_str().as_bytes().ends_with(b" (deleted)") {
        return Err(io::Error::new(io::ErrorKind::NotFound, "removed"));
    }
    Ok(path)
}

#[cfg(target_os = "macos")]
pub(crate) fn fd_path(fd: &OwnedFd) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    buf.truncate(len);
    Ok(std::path::PathBuf::from(std::ffi::OsString::from_vec(buf)))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_os = "macos")))]
pub(crate) fn fd_path(_: &OwnedFd) -> io::Result<std::path::PathBuf> {
    Err(io::ErrorKind::Unsupported.into())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DirMoved {
    Moved,
    Emulated,
    Exists,
}

pub(crate) fn move_dir(root: &Path, from: &str, to: &str, st: &libc::stat) -> Result<DirMoved> {
    let from = components(from)?;
    let (from_leaf, from_parents) = from.split_last().expect("components is never empty");
    let Some(from_dir) = walk(root, from_parents)? else { bail!("its parent directory is gone") };
    match lstatat(from_dir.as_raw_fd(), from_leaf)? {
        Some(now) if is(&now, libc::S_IFDIR) && now.st_dev == st.st_dev && now.st_ino == st.st_ino => {}
        _ => bail!("`{}` is no longer that directory", joined(&from)),
    }
    let to = components(to)?;
    let (to_leaf, to_parents) = to.split_last().expect("components is never empty");
    let Some(to_dir) = walk(root, to_parents)? else { bail!("the parent directory of `{}` is gone", joined(&to)) };
    let (from_fd, to_fd) = (from_dir.as_raw_fd(), to_dir.as_raw_fd());
    let taken = |e: &io::Error| matches!(e.raw_os_error(), Some(libc::EEXIST | libc::ENOTEMPTY));
    match rename_noreplace(from_fd, from_leaf, to_fd, to_leaf) {
        Ok(()) => Ok(DirMoved::Moved),
        Err(e) if taken(&e) => Ok(DirMoved::Exists),
        Err(e) if NO_REPLACE_UNSUPPORTED.contains(&e.raw_os_error().unwrap_or(0)) => {
            match rename_if_absent(from_fd, from_leaf, to_fd, to_leaf) {
                Ok(()) => Ok(DirMoved::Emulated),
                Err(e) if taken(&e) => Ok(DirMoved::Exists),
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(target_os = "linux")]
const NO_REPLACE_UNSUPPORTED: &[libc::c_int] = &[libc::EINVAL, libc::ENOSYS, libc::EPERM];

#[cfg(target_os = "macos")]
const NO_REPLACE_UNSUPPORTED: &[libc::c_int] = &[libc::EINVAL, libc::ENOTSUP];

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
const NO_REPLACE_UNSUPPORTED: &[libc::c_int] = &[libc::ENOSYS];

#[cfg(target_os = "linux")]
fn rename_noreplace(from_dir: RawFd, from: &CString, to_dir: RawFd, to: &CString) -> io::Result<()> {
    let flags = libc::RENAME_NOREPLACE;
    let done = unsafe { libc::syscall(libc::SYS_renameat2, from_dir, from.as_ptr(), to_dir, to.as_ptr(), flags) };
    if done == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(target_os = "macos")]
fn rename_noreplace(from_dir: RawFd, from: &CString, to_dir: RawFd, to: &CString) -> io::Result<()> {
    if unsafe { libc::renameatx_np(from_dir, from.as_ptr(), to_dir, to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_: RawFd, _: &CString, _: RawFd, _: &CString) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::ENOSYS))
}

fn rename_if_absent(from_dir: RawFd, from: &CString, to_dir: RawFd, to: &CString) -> io::Result<()> {
    if lstatat(to_dir, to)?.is_some() {
        return Err(io::Error::from_raw_os_error(libc::EEXIST));
    }
    if unsafe { libc::renameat(from_dir, from.as_ptr(), to_dir, to.as_ptr()) } == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

fn clear_errno() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd", target_os = "dragonfly"))]
    unsafe {
        *libc::__error() = 0;
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("devsandbox-nofollow-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("r/a")).unwrap();
        std::fs::create_dir_all(root.join("dest")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        root
    }

    #[test]
    fn set_aside_never_walks_a_symlink_and_put_back_never_overwrites() {
        let root = temp("aside");
        let (r, dest, outside) = (root.join("r"), root.join("dest"), root.join("outside"));
        std::fs::write(r.join("a/f"), "x").unwrap();
        assert_eq!(set_aside(&r, "a/f", &dest, "item", 1 << 20, u64::MAX).unwrap(), Moved::Kept);
        assert_eq!(std::fs::read_to_string(dest.join("item")).unwrap(), "x");
        assert!(!r.join("a/f").exists());
        assert_eq!(set_aside(&r, "a/f", &dest, "again", 1 << 20, u64::MAX).unwrap(), Moved::Gone, "gone already");
        assert_eq!(set_aside(&r, "gone/f", &dest, "again", 1 << 20, u64::MAX).unwrap(), Moved::Gone, "parent gone");

        assert!(put_back(&r, "a/f", b"y", 0o644).unwrap());
        assert!(!put_back(&r, "a/f", b"z", 0o644).unwrap(), "never overwrites");
        assert_eq!(std::fs::read_to_string(r.join("a/f")).unwrap(), "y");

        std::fs::write(outside.join("f"), "mine").unwrap();
        symlink(&outside, r.join("l")).unwrap();
        assert!(set_aside(&r, "l/f", &dest, "via", 1 << 20, u64::MAX).is_err());
        assert!(put_back(&r, "l/g", b"z", 0o644).is_err());
        assert_eq!(set_aside(&r, "l", &dest, "link", 1 << 20, u64::MAX).unwrap(), Moved::Kept, "the symlink itself moves");
        assert!(dest.join("link").symlink_metadata().unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(outside.join("f")).unwrap(), "mine");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn replace_rewrites_only_a_regular_file_and_make_dir_never_walks_a_symlink() {
        use std::os::unix::fs::MetadataExt;
        let root = temp("replace");
        let (r, outside) = (root.join("r"), root.join("outside"));
        std::fs::write(r.join("a/f"), "old").unwrap();
        replace(&r, "a/f", b"new", 0o640).unwrap();
        assert_eq!(std::fs::read_to_string(r.join("a/f")).unwrap(), "new");
        assert_eq!(std::fs::metadata(r.join("a/f")).unwrap().mode() & 0o777, 0o640);
        assert_eq!(std::fs::read_dir(r.join("a")).unwrap().count(), 1, "no temp file left");
        assert!(replace(&r, "a/gone", b"x", 0o644).is_err(), "never creates");
        symlink(outside.join("f"), r.join("a/l")).unwrap();
        assert!(replace(&r, "a/l", b"x", 0o644).is_err(), "never over a symlink");
        assert!(!outside.join("f").exists());

        assert!(make_dir(&r, "a/hooks").unwrap());
        assert!(!make_dir(&r, "a/hooks").unwrap(), "already there");
        symlink(&outside, r.join("l")).unwrap();
        assert!(make_dir(&r, "l/hooks").is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn place_and_remove_file_act_on_the_path_itself_never_where_a_symlink_leads() {
        let root = temp("place");
        let (r, outside) = (root.join("r"), root.join("outside"));
        std::fs::write(outside.join("f"), "theirs").unwrap();
        for text in ["one", "two"] {
            place(&r, "a/new", text.as_bytes(), 0o600).unwrap();
            assert_eq!(std::fs::read_to_string(r.join("a/new")).unwrap(), text);
        }
        symlink(outside.join("f"), r.join("a/l")).unwrap();
        symlink(&outside, r.join("l")).unwrap();
        assert!(place(&r, "a/l", b"x", 0o600).is_err() && place(&r, "l/f", b"x", 0o600).is_err() && place(&r, "l/g", b"x", 0o600).is_err());
        assert!(remove_file(&r, "l/f").is_err());
        for gone in ["a/l", "a/new", "a/new", "none/new"] {
            remove_file(&r, gone).unwrap();
        }
        assert!(!r.join("a/new").exists() && r.join("a/l").symlink_metadata().is_err());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1);
        assert_eq!(std::fs::read_to_string(outside.join("f")).unwrap(), "theirs");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn restore_writes_a_new_file_or_link_never_through_a_symlink_nor_over_what_is_there() {
        use std::os::unix::fs::MetadataExt;
        let root = temp("restore");
        let (r, outside) = (root.join("r"), root.join("outside"));
        std::fs::write(r.join("a/f"), "put back").unwrap();
        std::fs::hard_link(r.join("a/f"), root.join("held")).unwrap();
        let before = std::fs::metadata(r.join("a/f")).unwrap().ino();
        let err = restore(&r, "a/f", Restore::File(b"mine", 0o4755), false).unwrap_err().to_string();
        assert!(err.contains("changed"), "{err}");
        restore(&r, "a/f", Restore::File(b"mine", 0o4755), true).unwrap();
        let meta = std::fs::metadata(r.join("a/f")).unwrap();
        assert_eq!(std::fs::read_to_string(r.join("a/f")).unwrap(), "mine");
        assert_eq!((meta.mode() & 0o7777, meta.ino() == before), (0o755, false), "a new inode, no setuid");
        assert_eq!(std::fs::read_to_string(root.join("held")).unwrap(), "put back", "never written through");

        restore(&r, "a/l", Restore::Link("../elsewhere".as_ref()), false).unwrap();
        assert_eq!(std::fs::read_link(r.join("a/l")).unwrap(), Path::new("../elsewhere"));
        assert!(restore(&r, "a/l", Restore::File(b"x", 0o644), true).is_err(), "never over a symlink");
        std::fs::create_dir_all(r.join("a/x")).unwrap();
        assert!(restore(&r, "a/x", Restore::File(b"x", 0o644), true).is_err(), "never over a directory");

        symlink(&outside, r.join("l")).unwrap();
        assert!(restore(&r, "l/f", Restore::File(b"x", 0o644), false).is_err());
        assert!(restore(&r, "gone/f", Restore::File(b"x", 0o644), false).unwrap_err().to_string().contains("gone"));
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tree_is_copied_and_removed_without_following_its_symlinks() {
        let root = temp("tree");
        let (r, dest, outside) = (root.join("r"), root.join("dest"), root.join("outside"));
        std::fs::create_dir_all(r.join("a/sub")).unwrap();
        std::fs::write(r.join("a/sub/y"), "y").unwrap();
        std::fs::write(outside.join("keep"), "k").unwrap();
        symlink(&outside, r.join("a/link")).unwrap();
        let (from, to) = (open_root(&r).unwrap(), open_root(&dest).unwrap());
        let name = CString::new("a").unwrap();
        let st = lstatat(from.as_raw_fd(), &name).unwrap().unwrap();
        let mut limits = Limits { item: 10, budget: 10, copied: 0, entries: 0 };
        let got = copy_tree(from.as_raw_fd(), &name, &st, to.as_raw_fd(), &CString::new("item").unwrap(), 0, &mut limits);
        assert_eq!(got.unwrap(), None);
        assert_eq!(limits.copied, 1);
        remove_tree(from.as_raw_fd(), &name, &st).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("item/sub/y")).unwrap(), "y");
        assert_eq!(std::fs::read_link(dest.join("item/link")).unwrap(), outside);
        assert!(!r.join("a").exists());
        assert_eq!(std::fs::read_to_string(outside.join("keep")).unwrap(), "k");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn anchored_reads_never_pass_a_symlinked_dir() {
        let root = temp("reads");
        let (r, outside) = (root.join("r"), root.join("outside"));
        std::fs::write(r.join("a/f"), "x").unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("sub/config"), "theirs").unwrap();
        symlink(&outside, r.join("l")).unwrap();
        symlink(outside.join("sub/config"), r.join("a/link")).unwrap();

        assert_eq!(read(&r, "a/f", 10).unwrap().0, b"x");
        assert!(read(&r, "a/f", 0).unwrap_err().to_string().contains("bigger than 0 bytes"));
        assert_eq!(read(&r, "l/sub/config", 10).unwrap_err().to_string(), "behind a symlinked directory");
        assert_eq!(read(&r, "a/nope", 10).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(read(&r, "a/link", 10).unwrap_err().to_string(), "a symlink");
        assert_eq!(list(&r, "l").unwrap(), None);
        assert_eq!(list(&r, "l/sub").unwrap(), None);
        let mut names = list(&r, "").unwrap().unwrap();
        names.sort();
        assert_eq!(names, ["a", "l"]);
        assert_eq!(kind(&r, "l").unwrap(), Mode::Is(libc::S_IFLNK));
        assert_eq!(kind(&r, "l/sub").unwrap(), Mode::Blocked, "a symlinked dir on the way");
        assert_eq!(kind(&r, "l/sub/config").unwrap(), Mode::Blocked);
        assert_eq!(kind(&r, "a/nope").unwrap(), Mode::Missing);
        assert_eq!(kind(&r, "nope/x").unwrap(), Mode::Missing);
        assert_eq!(kind(&r, "a/f/x").unwrap(), Mode::Missing, "a file on the way is no symlink");
        assert_eq!(kind(&r, "").unwrap(), Mode::Is(libc::S_IFDIR));
        assert_eq!(lstat(&r, "l/sub").unwrap().map(|st| st.st_ino), None);
        assert_eq!(readlink(&r, "l").unwrap(), outside.as_os_str());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn copy_of(r: &Path, dest: &Path, name: &str, limits: &mut Limits) -> Option<Stop> {
        let (from, to) = (open_root(r).unwrap(), open_root(dest).unwrap());
        let name = CString::new(name).unwrap();
        let st = lstatat(from.as_raw_fd(), &name).unwrap().unwrap();
        copy_tree(from.as_raw_fd(), &name, &st, to.as_raw_fd(), &CString::new("item").unwrap(), 0, limits).unwrap()
    }

    #[test]
    fn a_copy_stops_at_its_byte_budget_depth_and_entry_count() {
        let root = temp("limits");
        let (r, dest) = (root.join("r"), root.join("dest"));
        std::fs::create_dir_all(r.join("a/sub")).unwrap();
        std::fs::write(r.join("a/sub/y"), vec![0u8; 600]).unwrap();
        std::fs::write(r.join("a/z"), vec![0u8; 600]).unwrap();
        let mut limits = Limits { item: 1000, budget: u64::MAX, copied: 0, entries: 0 };
        assert_eq!(copy_of(&r, &dest, "a", &mut limits), Some(Stop::Item("bigger than 1000 bytes".into())));
        drop_partial(&dest.join("item")).unwrap();
        let mut limits = Limits { item: 1 << 20, budget: 1000, copied: 0, entries: 0 };
        assert_eq!(copy_of(&r, &dest, "a", &mut limits), Some(Stop::Budget), "the budget, not the item, ran out");
        drop_partial(&dest.join("item")).unwrap();
        let mut limits = Limits { item: 1200, budget: 1200, copied: 0, entries: 0 };
        assert_eq!(copy_of(&r, &dest, "a", &mut limits), None);
        assert_eq!(limits.copied, 1200);
        drop_partial(&dest.join("item")).unwrap();

        let deep: PathBuf = std::iter::once("d".to_string()).chain((0..MAX_DEPTH + 2).map(|_| "d".to_string())).collect();
        std::fs::create_dir_all(r.join(&deep)).unwrap();
        let mut limits = Limits { item: 1 << 20, budget: 1 << 20, copied: 0, entries: 0 };
        assert_eq!(copy_of(&r, &dest, "d", &mut limits), Some(Stop::Item(format!("deeper than {MAX_DEPTH} levels"))));
        drop_partial(&dest.join("item")).unwrap();

        std::fs::create_dir_all(r.join("many")).unwrap();
        for i in 0..MAX_ENTRIES {
            std::fs::write(r.join("many").join(i.to_string()), "").unwrap();
        }
        let mut limits = Limits { item: 1 << 20, budget: 1 << 20, copied: 0, entries: 0 };
        assert_eq!(copy_of(&r, &dest, "many", &mut limits), Some(Stop::Item(format!("more than {MAX_ENTRIES} entries"))));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_item_over_a_copy_limit_is_left_in_place_never_removed() {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(after_copy(None, 7), Moved::Copied(7));
        let left = after_copy(Some(Stop::Item("bigger than 8 MiB".into())), 0);
        assert_eq!(left, Moved::Left("too big to copy across filesystems (bigger than 8 MiB)".into()));
        assert!(matches!(after_copy(Some(Stop::Budget), 0), Moved::Left(why) if why.contains("copy budget")));

        let root = temp("crossfs");
        let shm = PathBuf::from("/dev/shm").join(format!("devsandbox-nofollow-crossfs-{}", std::process::id()));
        let other_fs = std::fs::create_dir_all(&shm).is_ok()
            && std::fs::metadata(&shm).unwrap().dev() != std::fs::metadata(&root).unwrap().dev();
        if other_fs {
            let r = root.join("r");
            std::fs::write(r.join("a/big"), vec![0u8; 100]).unwrap();
            let got = set_aside(&r, "a/big", &shm, "item", 10, u64::MAX).unwrap();
            assert!(matches!(&got, Moved::Left(why) if why.starts_with("too big to copy across filesystems")), "{got:?}");
            assert_eq!(std::fs::read(r.join("a/big")).unwrap().len(), 100, "left in place");
            assert!(!shm.join("item").exists(), "no partial copy");
            assert_eq!(set_aside(&r, "a/big", &shm, "item", 1000, u64::MAX).unwrap(), Moved::Copied(100));
            assert!(!r.join("a/big").exists());
        }
        let _ = std::fs::remove_dir_all(&shm);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_tree_deeper_than_any_limit_is_removed_without_recursing() {
        let root = temp("deep");
        let r = root.join("r");
        let deep: PathBuf = (0..1500).map(|_| "d").collect();
        std::fs::create_dir_all(r.join("t").join(&deep)).unwrap();
        std::fs::write(r.join("t").join(&deep).join("f"), "x").unwrap();
        symlink(root.join("outside"), r.join("t/d/link")).unwrap();
        std::fs::write(root.join("outside/keep"), "k").unwrap();
        let from = open_root(&r).unwrap();
        let name = CString::new("t").unwrap();
        let st = lstatat(from.as_raw_fd(), &name).unwrap().unwrap();
        remove_tree(from.as_raw_fd(), &name, &st).unwrap();
        assert!(!r.join("t").exists());
        assert_eq!(std::fs::read_to_string(root.join("outside/keep")).unwrap(), "k");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_listing_has_its_own_offset_and_lists_every_entry_again() {
        let root = temp("listing");
        let r = root.join("r");
        for name in ["x", "y", "z"] {
            std::fs::write(r.join(name), "").unwrap();
        }
        let dir = open_root(&r).unwrap();
        let first = names_in(dir.as_raw_fd()).unwrap();
        let again = names_in(dir.as_raw_fd()).unwrap();
        assert_eq!(first.len(), 4);
        assert_eq!(first, again);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn move_dir_moves_only_that_dir_and_never_over_a_path() {
        let root = temp("move-dir");
        let r = root.join("r");
        std::fs::create_dir_all(r.join(".git2/refs")).unwrap();
        let st = lstat(&r, ".git2").unwrap().unwrap();
        std::fs::create_dir_all(r.join(".git/x")).unwrap();
        assert_eq!(move_dir(&r, ".git2", ".git", &st).unwrap(), DirMoved::Exists, "a non-empty dir is never replaced");
        std::fs::remove_dir_all(r.join(".git")).unwrap();
        std::fs::write(r.join(".git"), "gitdir: x").unwrap();
        assert_eq!(move_dir(&r, ".git2", ".git", &st).unwrap(), DirMoved::Exists, "nor a file");
        std::fs::remove_file(r.join(".git")).unwrap();
        assert_eq!(move_dir(&r, ".git2", ".git", &st).unwrap(), DirMoved::Moved);
        assert!(r.join(".git/refs").is_dir() && !r.join(".git2").exists());

        let other = lstat(&r, "a").unwrap().unwrap();
        assert!(move_dir(&r, ".git", ".git3", &other).unwrap_err().to_string().contains("no longer that directory"));
        symlink(r.join(".git"), r.join("link")).unwrap();
        let st = lstat(&r, ".git").unwrap().unwrap();
        assert!(move_dir(&r, "link", ".git4", &st).is_err(), "a symlink to it is not it");
        assert!(move_dir(&r, "link/refs", ".git4", &st).is_err(), "nor reached through one");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
