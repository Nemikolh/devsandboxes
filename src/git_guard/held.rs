//! The root `.git` dirs the daemon's watch holds open (docs/architecture/instances/mounts-and-state.md,
//! *Git guard*, *Root `.git`*): an fd taken when a watch arms keeps naming
//! that git dir wherever a sandbox renames it, so a pass tells a dir swapped
//! in for it (`mv .git .git2 && git init`) and moves the held one back. Only
//! a held dir that still exists under the same bound root, and isn't reached
//! through a symlink, goes back. Unix only: off unix nothing is held.

use std::path::{Path, PathBuf};

use anyhow::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Back {
    pub from: PathBuf,
    pub atomic: bool,
}

#[derive(Default)]
pub(crate) struct Held {
    #[cfg(unix)]
    dirs: std::collections::BTreeMap<PathBuf, std::os::fd::OwnedFd>,
}

#[cfg(unix)]
impl Held {
    pub(crate) fn hold(&mut self, base: &Path) {
        if self.dirs.contains_key(base) {
            return;
        }
        if let Ok(fd) = crate::nofollow::hold_dir(&base.join(".git")) {
            self.dirs.insert(base.to_path_buf(), fd);
        }
    }

    pub(crate) fn swapped(&self, base: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        let Some((_, _, held)) = self.existing(base) else { return false };
        match base.join(".git").symlink_metadata() {
            Ok(now) if now.is_dir() => (now.dev(), now.ino()) != held,
            _ => false,
        }
    }

    pub(crate) fn put_back(&self, base: &Path, root: &Path) -> Result<Option<Back>> {
        use crate::nofollow::DirMoved;
        let Some((at, st, _)) = self.existing(base) else { return Ok(None) };
        let dotgit = base.join(".git");
        if at == dotgit || !at.starts_with(root) {
            return Ok(None);
        }
        let rel = |p: &Path| p.strip_prefix(root).ok().and_then(Path::to_str).map(str::to_string);
        let (Some(from), Some(to)) = (rel(&at), rel(&dotgit)) else { return Ok(None) };
        Ok(match crate::nofollow::move_dir(root, &from, &to, &st)? {
            DirMoved::Moved => Some(Back { from: at, atomic: true }),
            DirMoved::Emulated => Some(Back { from: at, atomic: false }),
            DirMoved::Exists => anyhow::bail!("`{}` exists again", dotgit.display()),
        })
    }

    fn existing(&self, base: &Path) -> Option<(PathBuf, libc::stat, (u64, u64))> {
        use std::os::unix::fs::MetadataExt;
        let fd = self.dirs.get(base)?;
        let st = crate::nofollow::fstat(fd).ok()?;
        let held = std::fs::File::from(fd.try_clone().ok()?).metadata().ok()?;
        let held = (held.dev(), held.ino());
        let at = crate::nofollow::fd_path(fd).ok()?;
        let meta = at.symlink_metadata().ok()?;
        (meta.is_dir() && (meta.dev(), meta.ino()) == held).then_some((at, st, held))
    }
}

#[cfg(not(unix))]
impl Held {
    pub(crate) fn hold(&mut self, _: &Path) {}

    pub(crate) fn swapped(&self, _: &Path) -> bool {
        false
    }

    pub(crate) fn put_back(&self, _: &Path, _: &Path) -> Result<Option<Back>> {
        Ok(None)
    }
}
