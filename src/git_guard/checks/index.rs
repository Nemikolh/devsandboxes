use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use super::{gitfile_points, Back, Collect, Flag, INDEX_HINT, MAX_MODULES_DEPTH, UNPARSABLE, WAITS};
use crate::commands::run::git::{self, Finding, IndexAt, IndexEntry, IndexError, GITLINK, MAX_CONFIG, SPARSE_DIR};
use crate::git_guard::fs::{spent, Kind, SPENT};
use crate::git_guard::record::key;

const IN_TRACKED: &str = "in a tracked dir";
const AT_ABSENT_ROOT: &str = "at a bound folder that had no git at its first run";

struct Source {
    tree: PathBuf,
    gitfile: Option<String>,
    gitdir: PathBuf,
    common: PathBuf,
    by_dir: bool,
    depth: usize,
}

impl Source {
    fn at(&self) -> IndexAt<'_> {
        match self.by_dir {
            true => IndexAt::GitDir(&self.gitdir),
            false => IndexAt::Tree { tree: &self.tree, gitfile: self.gitfile.as_deref() },
        }
    }
}

impl Collect<'_> {
    pub(super) fn indexes(&mut self) {
        let before: Vec<PathBuf> = self.items.keys().cloned().collect();
        let spent = self.incomplete.get();
        let common = self.scope.common.clone();
        let mut queue = VecDeque::new();
        for base in &self.scope.bases {
            let Some(recorded) = self.record.bases.get(&key(base)) else { continue };
            let dotgit = base.join(".git");
            let gitdir = match &recorded.gitfile {
                None => dotgit,
                Some(content) => match gitfile_points(&dotgit, content.as_bytes()) {
                    Some(dir) => dir,
                    None => continue,
                },
            };
            let gitfile = recorded.gitfile.clone();
            queue.push_back(Source { tree: base.clone(), gitfile, gitdir, common: common.clone(), by_dir: false, depth: 0 });
        }
        for (tree, admin) in &self.linked {
            let (tree, gitdir) = (tree.clone(), admin.clone());
            queue.push_back(Source { tree, gitfile: None, gitdir, common: common.clone(), by_dir: false, depth: 0 });
        }
        let mut read = BTreeSet::new();
        while let Some(source) = queue.pop_front() {
            if self.stopping() {
                break;
            }
            if !read.insert(source.gitdir.clone()) {
                continue;
            }
            let index = source.gitdir.join("index");
            if !self.recording && spent {
                self.warnings.push(format!("did not read `{}` this pass: {SPENT}, so its config may be unread", index.display()));
                continue;
            }
            if !self.recording && before.iter().any(|p| self.blocks(&source, p)) {
                self.warnings.push(format!("did not read `{}` this pass: {WAITS}", index.display()));
                continue;
            }
            for (sub, tree) in self.index(&source, &index) {
                if source.depth < MAX_MODULES_DEPTH {
                    let depth = source.depth + 1;
                    queue.push_back(Source { tree, gitfile: None, gitdir: sub.clone(), common: sub, by_dir: true, depth });
                }
            }
        }
    }

    fn blocks(&self, s: &Source, path: &Path) -> bool {
        let owner = self.gitdirs.iter().filter(|g| path.starts_with(g)).max_by_key(|g| g.components().count());
        let mine = owner.is_some_and(|g| *g == s.gitdir || *g == s.common);
        let read_by_git = self.configs.contains(path) || self.pointers.contains(path);
        path == s.tree.join(".git")
            || path == s.gitdir.join("commondir")
            || path == s.gitdir.join("gitdir")
            || (mine && read_by_git)
    }

    fn index(&mut self, s: &Source, index: &Path) -> Vec<(PathBuf, PathBuf)> {
        {
            let mut watch = self.watch.borrow_mut();
            watch.files.insert(index.to_path_buf());
            watch.indexes.insert(index.to_path_buf());
        }
        match self.tree.kind(index) {
            Kind::Missing | Kind::Blocked => return Vec::new(),
            Kind::File | Kind::Symlink => {}
            Kind::Dir | Kind::Other => {
                if !self.recording {
                    self.index_flag(index, "not a regular file".into());
                }
                return Vec::new();
            }
        }
        let read = git::read_index(s.at(), &|f: &Finding| self.recording || self.passes(f));
        let entries = match read {
            Ok(entries) => entries,
            Err(_) if self.recording => return Vec::new(),
            Err(IndexError::Skipped(why)) => {
                self.warnings.push(format!("did not check `{}`: {why}", index.display()));
                return Vec::new();
            }
            Err(IndexError::Unreadable(why)) => {
                self.index_flag(index, format!("git cannot read it: {why}"));
                return Vec::new();
            }
        };
        let (refused, entries): (Vec<IndexEntry>, Vec<IndexEntry>) = entries.into_iter().partition(|e| refused_path(&e.path));
        if let Some(e) = refused.first().filter(|_| !self.recording) {
            self.index_flag(index, format!("it lists `{}`, a path git refuses to check out", e.path.display()));
        }
        let gitlinks: BTreeSet<&Path> = entries.iter().filter(|e| e.mode == GITLINK).map(|e| e.path.as_path()).collect();
        let mut subs = Vec::new();
        for path in &gitlinks {
            if let Some(sub) = self.gitlink(&s.tree, path, &[]) {
                subs.push((sub, s.tree.join(path)));
            }
        }
        let tracked = if self.deep { tracked_dirs(&entries) } else { BTreeSet::new() };
        for dir in tracked {
            if !gitlinks.contains(dir.as_path()) {
                self.nested(&s.tree.join(dir), IN_TRACKED);
            }
        }
        subs
    }

    pub(super) fn passes(&self, f: &Finding) -> bool {
        let flag = match f {
            Finding::Unreadable(p, why) => Some(Flag::Unreadable { why: why.clone(), stat: self.tree.identity(p) }),
            Finding::Unparsable(p, _) => self.file_flag(p, UNPARSABLE, MAX_CONFIG),
            f => self.pointer_flag(f),
        };
        flag.is_some_and(|flag| self.record.holds(f.path(), &flag))
    }

    fn index_flag(&mut self, index: &Path, why: String) {
        let stat = self.tree.identity(index);
        self.flag(index, Flag::Index { why, stat }, Back::Nothing);
        if let Some(item) = self.items.get_mut(index) {
            item.hint = Some(INDEX_HINT);
        }
    }

    fn gitlink(&mut self, tree: &Path, path: &Path, modules: &[PathBuf]) -> Option<PathBuf> {
        let at = tree.join(path);
        self.watch_named(&at);
        let dotgit = at.join(".git");
        match self.tree.kind(&dotgit) {
            Kind::Missing | Kind::Blocked => None,
            Kind::Dir => {
                let flag = Flag::Embedded { why: "a git dir at a gitlink's path".into() };
                let held = self.record.holds(&dotgit, &flag);
                self.flag(&dotgit, flag, Back::Nothing);
                held.then_some(dotgit)
            }
            Kind::Symlink => {
                let flag = self.symlink_flag(&dotgit);
                self.flag(&dotgit, flag, Back::Nothing);
                None
            }
            Kind::Other => {
                let flag = self.odd(&dotgit, "a gitlink's .git that is not a gitfile");
                self.flag(&dotgit, flag, Back::Nothing);
                None
            }
            Kind::File => {
                let bytes = match self.read(&dotgit, MAX_CONFIG) {
                    Ok((bytes, _)) => bytes,
                    Err(e) => {
                        self.missed(&dotgit, &e, "a gitlink's .git", Back::Nothing);
                        return None;
                    }
                };
                let submodule = |sub: &PathBuf| {
                    self.submodules.contains(sub)
                        || (modules.iter().any(|m| sub.starts_with(m)) && sub.join("HEAD").symlink_metadata().is_ok())
                };
                if let Some(sub) = gitfile_points(&dotgit, &bytes).filter(submodule) {
                    match self.worktree_names(&sub, &at) {
                        Some(true) => return Some(sub),
                        Some(false) => {}
                        None => {
                            self.incomplete.set(true);
                            return None;
                        }
                    }
                }
                let content = String::from_utf8_lossy(&bytes).trim().to_string();
                let why = "a gitlink's .git not naming a submodule git dir whose core.worktree names it back".into();
                self.flag(&dotgit, Flag::Gitfile { content, why }, Back::Nothing);
                None
            }
        }
    }

    fn worktree_names(&self, sub: &Path, at: &Path) -> Option<bool> {
        let config = sub.join("config");
        let read = match self.scope.root_of(&config) {
            Some(_) => self.read(&config, MAX_CONFIG).map(|(bytes, _)| bytes),
            None => git::read_regular(&config),
        };
        let bytes = match read {
            Ok(bytes) => bytes,
            Err(e) if spent(&e) => return None,
            Err(_) => return Some(false),
        };
        let Ok(entries) = git::parse_config(&String::from_utf8_lossy(&bytes)) else { return Some(false) };
        let worktree = entries.iter().rev().find(|e| e.section == "core" && e.subsection.is_none() && e.key == "worktree");
        let (Some(value), Ok(at)) = (worktree.and_then(|e| e.value.as_deref()), at.canonicalize()) else { return Some(false) };
        Some(sub.join(value).canonicalize().is_ok_and(|tree| tree == at))
    }

    fn nested(&mut self, dir: &Path, place: &str) {
        let present = |c: &Self, name: &str| !matches!(c.tree.kind(&dir.join(name)), Kind::Missing | Kind::Blocked);
        if present(self, ".git") {
            self.flag(&dir.join(".git"), Flag::Nested { why: format!("a .git {place}") }, Back::Nothing);
        }
        if present(self, "HEAD") && (present(self, "objects") && present(self, "refs") || present(self, "commondir")) {
            let why = format!("a HEAD beside objects and refs or a commondir {place}: a bare git dir");
            self.flag(&dir.join("HEAD"), Flag::Nested { why }, Back::Nothing);
        }
    }

    pub(super) fn absent_root(&mut self, base: &Path) {
        self.nested(base, AT_ABSENT_ROOT);
        if !self.deep {
            return;
        }
        let Some(repo) = enclosing(base) else { return };
        let Ok(rel) = base.strip_prefix(&repo) else { return };
        let read = git::read_index(IndexAt::Tree { tree: &repo, gitfile: None }, &|_: &Finding| false);
        let skipped = |why: String| format!("did not check the tracked dirs under `{}` in `{}`: {why}", base.display(), repo.display());
        let entries = match read {
            Ok(entries) => entries,
            Err(IndexError::Unreadable(why) | IndexError::Skipped(why)) => {
                self.warnings.push(skipped(why));
                return;
            }
        };
        let modules = match git::git_dirs(&repo) {
            Ok((gitdir, common)) => [gitdir, common].iter().filter_map(|d| d.join("modules").canonicalize().ok()).collect(),
            Err(_) => Vec::new(),
        };
        let under: Vec<IndexEntry> = entries
            .into_iter()
            .filter(|e| !refused_path(&e.path))
            .filter_map(|e| {
                let path = e.path.strip_prefix(rel).ok().filter(|p| !p.as_os_str().is_empty())?.to_path_buf();
                Some(IndexEntry { mode: e.mode, path })
            })
            .collect();
        let gitlinks: BTreeSet<&Path> = under.iter().filter(|e| e.mode == GITLINK).map(|e| e.path.as_path()).collect();
        for path in &gitlinks {
            self.gitlink(base, path, &modules);
        }
        for dir in tracked_dirs(&under) {
            if !gitlinks.contains(dir.as_path()) {
                self.nested(&base.join(dir), IN_TRACKED);
            }
        }
    }
}

pub(super) fn refused_path(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .split(|b| *b == b'/')
        .any(|c| c.is_empty() || c == b"." || c == b".." || c.eq_ignore_ascii_case(b".git"))
}

pub(super) fn tracked_dirs(entries: &[IndexEntry]) -> BTreeSet<PathBuf> {
    let mut dirs = BTreeSet::new();
    for e in entries {
        let own = (e.mode == SPARSE_DIR).then_some(e.path.as_path());
        for dir in own.into_iter().chain(e.path.ancestors().skip(1)) {
            if dir.as_os_str().is_empty() || !dirs.insert(dir.to_path_buf()) {
                break;
            }
        }
    }
    dirs
}

pub(super) fn enclosing(base: &Path) -> Option<PathBuf> {
    let ceilings: Vec<PathBuf> = std::env::var_os("GIT_CEILING_DIRECTORIES")
        .map(|v| std::env::split_paths(&v).filter_map(|p| p.canonicalize().ok()).collect())
        .unwrap_or_default();
    let across = std::env::var("GIT_DISCOVERY_ACROSS_FILESYSTEM")
        .is_ok_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"));
    let start = device(base);
    for dir in base.ancestors().skip(1) {
        if ceilings.iter().any(|c| c == dir) || (!across && device(dir) != start) {
            return None;
        }
        if dir.join(".git").symlink_metadata().is_ok() {
            return Some(dir.to_path_buf());
        }
        if ["HEAD", "objects", "refs"].iter().all(|n| dir.join(n).symlink_metadata().is_ok()) {
            return None;
        }
    }
    None
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    std::os::unix::fs::MetadataExt::dev(&path.metadata().ok()?).into()
}

#[cfg(not(unix))]
fn device(_: &Path) -> Option<u64> {
    None
}
