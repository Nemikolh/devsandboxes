use std::io;
use std::path::{Path, PathBuf};

#[cfg(unix)]
pub(crate) use crate::nofollow::Moved;

pub(crate) const MAX_ITEM: u64 = 8 << 20;
pub(crate) const PASS_BUDGET: u64 = 64 << 20;
pub(crate) const COPY_BUDGET: u64 = 64 << 20;
pub(crate) const SPENT: &str = "the pass's read budget is spent";

pub(crate) fn spent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::QuotaExceeded
}

#[derive(Debug)]
pub(crate) struct Budget(std::cell::Cell<u64>);

impl Budget {
    pub(crate) fn new(bytes: u64) -> Budget {
        Budget(std::cell::Cell::new(bytes))
    }

    pub(crate) fn left(&self) -> u64 {
        self.0.get()
    }

    pub(crate) fn spend(&self, bytes: u64) {
        self.0.set(self.0.get().saturating_sub(bytes));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Missing,
    Blocked,
    Dir,
    File,
    Symlink,
    Other,
}

pub(crate) struct Tree<'a> {
    pub roots: &'a [PathBuf],
    pub budget: &'a Budget,
}

impl Tree<'_> {
    fn locate(&self, path: &Path) -> Option<(&Path, String)> {
        let root = self.roots.iter().filter(|r| path.starts_with(r)).min_by_key(|r| r.components().count())?;
        Some((root, path.strip_prefix(root).ok()?.to_str()?.to_string()))
    }

    pub(crate) fn kind(&self, path: &Path) -> Kind {
        let Some((root, rel)) = self.locate(path) else { return Kind::Missing };
        kind(root, &rel)
    }

    pub(crate) fn list(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let Some((root, rel)) = self.locate(dir) else { return Ok(Vec::new()) };
        let mut out: Vec<PathBuf> = list(root, &rel)?.unwrap_or_default().into_iter().map(|name| dir.join(name)).collect();
        out.sort();
        Ok(out)
    }

    pub(crate) fn read(&self, path: &Path, cap: u64) -> io::Result<(Vec<u8>, u32)> {
        let Some((root, rel)) = self.locate(path) else { return Err(io::ErrorKind::NotFound.into()) };
        let left = self.budget.left();
        match read(root, &rel, cap.min(left)) {
            Ok((bytes, mode)) => {
                self.budget.spend(bytes.len() as u64);
                Ok((bytes, mode))
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidData && left < cap => Err(io::Error::new(io::ErrorKind::QuotaExceeded, SPENT)),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn identity(&self, path: &Path) -> Option<String> {
        let (root, rel) = self.locate(path)?;
        identity(root, &rel)
    }

    pub(crate) fn readlink(&self, path: &Path) -> io::Result<String> {
        let Some((root, rel)) = self.locate(path) else { return Err(io::ErrorKind::NotFound.into()) };
        readlink(root, &rel).map(|t| t.to_string_lossy().into_owned())
    }
}

#[cfg(unix)]
fn kind(root: &Path, rel: &str) -> Kind {
    use crate::nofollow::Mode;
    match crate::nofollow::kind(root, rel) {
        Ok(Mode::Is(libc::S_IFDIR)) => Kind::Dir,
        Ok(Mode::Is(libc::S_IFREG)) => Kind::File,
        Ok(Mode::Is(libc::S_IFLNK)) => Kind::Symlink,
        Ok(Mode::Is(_)) => Kind::Other,
        Ok(Mode::Blocked) => Kind::Blocked,
        Ok(Mode::Missing) | Err(_) => Kind::Missing,
    }
}

#[cfg(unix)]
fn identity(root: &Path, rel: &str) -> Option<String> {
    crate::nofollow::lstat(root, rel).ok().flatten().map(|st| crate::nofollow::identity(&st))
}

#[cfg(unix)]
use crate::nofollow::{list, put_back, read, readlink, restore, set_aside, Restore};
#[cfg(unix)]
pub(crate) use crate::nofollow::{make_dir, replace};

#[cfg(not(unix))]
pub(crate) use plain::{identity, kind, list, make_dir, put_back, read, readlink, replace, restore, set_aside, Moved, Restore};

#[cfg(not(unix))]
mod plain {
    use std::io;
    use std::path::{Path, PathBuf};

    use anyhow::{bail, Result};

    use super::Kind;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Moved {
        Gone,
        Kept,
        Copied(u64),
        Removed(String),
        Left(String),
    }

    fn walk(root: &Path, rel: &str) -> Result<PathBuf, Kind> {
        let comps: Vec<_> = Path::new(rel).components().collect();
        let mut at = root.to_path_buf();
        for (i, c) in comps.iter().enumerate() {
            at.push(c);
            if i + 1 < comps.len() {
                match at.symlink_metadata() {
                    Ok(m) if m.is_dir() => {}
                    Ok(m) if m.is_symlink() => return Err(Kind::Blocked),
                    _ => return Err(Kind::Missing),
                }
            }
        }
        Ok(at)
    }

    fn below(root: &Path, rel: &str) -> Option<PathBuf> {
        walk(root, rel).ok()
    }

    pub(crate) fn kind(root: &Path, rel: &str) -> Kind {
        match walk(root, rel).map(|p| p.symlink_metadata()) {
            Ok(Ok(m)) if m.is_symlink() => Kind::Symlink,
            Ok(Ok(m)) if m.is_dir() => Kind::Dir,
            Ok(Ok(m)) if m.is_file() => Kind::File,
            Ok(Ok(_)) => Kind::Other,
            Ok(Err(_)) => Kind::Missing,
            Err(kind) => kind,
        }
    }

    pub(crate) fn list(root: &Path, rel: &str) -> io::Result<Option<Vec<std::ffi::OsString>>> {
        if kind(root, rel) != Kind::Dir {
            return Ok(None);
        }
        let dir = below(root, rel).expect("kind found it");
        Ok(Some(std::fs::read_dir(dir)?.map(|e| e.map(|e| e.file_name())).collect::<io::Result<_>>()?))
    }

    pub(crate) fn read(root: &Path, rel: &str, cap: u64) -> io::Result<(Vec<u8>, u32)> {
        match kind(root, rel) {
            Kind::Missing => return Err(io::ErrorKind::NotFound.into()),
            Kind::Blocked => return Err(io::Error::other("behind a symlinked directory")),
            Kind::Symlink => return Err(io::Error::other("a symlink")),
            Kind::File => {}
            _ => return Err(io::Error::other("not a regular file")),
        }
        let path = below(root, rel).expect("kind found it");
        if path.metadata()?.len() > cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("bigger than {cap} bytes")));
        }
        Ok((std::fs::read(path)?, 0o644))
    }

    pub(crate) fn identity(root: &Path, rel: &str) -> Option<String> {
        let meta = below(root, rel)?.symlink_metadata().ok()?;
        let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("{:?}:{}:{}", meta.file_type(), meta.len(), modified.as_nanos()))
    }

    pub(crate) fn readlink(root: &Path, rel: &str) -> io::Result<std::ffi::OsString> {
        let path = below(root, rel).ok_or(io::ErrorKind::NotFound)?;
        Ok(std::fs::read_link(path)?.into_os_string())
    }

    pub(crate) fn set_aside(root: &Path, rel: &str, dest: &Path, name: &str, cap: u64, budget: u64) -> Result<Moved> {
        let Some(path) = below(root, rel) else { return Ok(Moved::Gone) };
        let Ok(meta) = path.symlink_metadata() else { return Ok(Moved::Gone) };
        let to = dest.join(name);
        if std::fs::rename(&path, &to).is_ok() {
            return Ok(Moved::Kept);
        }
        if meta.is_dir() {
            bail!("a directory on another filesystem");
        }
        let moved = if !meta.is_file() {
            Moved::Removed("not a file".into())
        } else if meta.len() > cap {
            return Ok(Moved::Left(format!("too big to copy across filesystems (bigger than {cap} bytes)")));
        } else if meta.len() > budget {
            return Ok(Moved::Left("copying it across filesystems would pass the pass's copy budget".into()));
        } else {
            Moved::Copied(std::fs::copy(&path, &to)?)
        };
        std::fs::remove_file(&path)?;
        Ok(moved)
    }

    #[derive(Debug, Clone, Copy)]
    pub(crate) enum Restore<'a> {
        File(&'a [u8], u32),
        Link(&'a std::ffi::OsStr),
    }

    pub(crate) fn restore(root: &Path, rel: &str, what: Restore, replace: bool) -> Result<()> {
        use std::io::Write;
        let Some(path) = below(root, rel) else { bail!("behind a symlinked directory, or its parent is gone") };
        match path.symlink_metadata() {
            Ok(meta) if replace && meta.is_file() => std::fs::remove_file(&path)?,
            Ok(_) => bail!("the path changed while putting it back"),
            Err(_) => {}
        }
        match what {
            Restore::File(bytes, _) => std::fs::File::options().write(true).create_new(true).open(&path)?.write_all(bytes)?,
            Restore::Link(_) => bail!("a symlink can't be put back on this platform"),
        }
        Ok(())
    }

    pub(crate) fn replace(root: &Path, rel: &str, bytes: &[u8], _: u32) -> Result<()> {
        let Some(path) = below(root, rel) else { bail!("behind a symlinked directory, or its parent is gone") };
        match path.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            _ => bail!("not a regular file"),
        }
        let tmp = path.with_extension(format!("devsandbox-{}", std::process::id()));
        std::fs::write(&tmp, bytes)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub(crate) fn make_dir(root: &Path, rel: &str) -> Result<bool> {
        let Some(path) = below(root, rel) else { bail!("behind a symlinked directory, or its parent is gone") };
        match std::fs::create_dir(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    pub(crate) fn put_back(root: &Path, rel: &str, bytes: &[u8], _: u32) -> Result<bool> {
        use std::io::Write;
        let Some(path) = below(root, rel) else { return Ok(false) };
        match std::fs::File::options().write(true).create_new(true).open(path) {
            Ok(mut file) => {
                file.write_all(bytes)?;
                Ok(true)
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(e) => Err(e.into()),
        }
    }
}

pub(crate) fn set_aside_item(root: &Path, rel: &str, dest: &Path, name: &str, budget: &Budget) -> anyhow::Result<Moved> {
    let moved = set_aside(root, rel, dest, name, MAX_ITEM, budget.left())?;
    if let Moved::Copied(bytes) = moved {
        budget.spend(bytes);
    }
    Ok(moved)
}

pub(crate) fn put_back_item(root: &Path, rel: &str, bytes: &[u8], mode: u32) -> anyhow::Result<bool> {
    put_back(root, rel, bytes, mode)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Content {
    File(Vec<u8>, u32),
    Link(std::ffi::OsString),
}

impl Content {
    pub(crate) fn hash(&self) -> String {
        match self {
            Content::File(bytes, _) => super::checks::hash(bytes),
            Content::Link(target) => super::checks::hash(format!("symlink:{}", target.to_string_lossy()).as_bytes()),
        }
    }

    pub(crate) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Content::File(bytes, _) => Some(bytes),
            Content::Link(_) => None,
        }
    }
}

pub(crate) fn content_of(path: &Path) -> Option<Content> {
    let meta = path.symlink_metadata().ok()?;
    if meta.is_symlink() {
        return std::fs::read_link(path).ok().map(|t| Content::Link(t.into_os_string()));
    }
    read_once(path).map(|(bytes, mode)| Content::File(bytes, mode))
}

fn read_once(path: &Path) -> Option<(Vec<u8>, u32)> {
    use std::io::Read;
    let mut options = std::fs::File::options();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok().filter(|m| m.is_file() && m.len() <= MAX_ITEM)?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    (&file).take(MAX_ITEM + 1).read_to_end(&mut bytes).ok()?;
    #[cfg(unix)]
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777;
    #[cfg(not(unix))]
    let mode = 0o644;
    (bytes.len() as u64 <= MAX_ITEM).then_some((bytes, mode))
}

pub(crate) fn restore_item(root: &Path, rel: &str, content: &Content, replace: bool) -> anyhow::Result<()> {
    let what = match content {
        Content::File(bytes, mode) => Restore::File(bytes, *mode),
        Content::Link(target) => Restore::Link(target),
    };
    restore(root, rel, what, replace)
}
