use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fs::{spent, Budget, Kind, Tree, MAX_ITEM, PASS_BUDGET, SPENT};
use super::held::Held;
use super::hooks::{Sandbox, KEY};
use super::lookup::{Networks, Offline};
use super::record::{key, Base, Checkout};
use crate::commands::run::git::{self, Finding, MAX_CONFIG};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub(crate) enum Flag {
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    Symlink {
        target: String,
    },
    File {
        what: String,
        hash: String,
    },
    Unreadable {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stat: Option<String>,
    },
    Gitdir {
        value: String,
    },
    Gitfile {
        content: String,
        why: String,
    },
    Odd {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stat: Option<String>,
    },
    Missing {
        what: String,
    },
    New {
        what: String,
    },
    Embedded {
        why: String,
    },
    Nested {
        why: String,
    },
    Index {
        why: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stat: Option<String>,
    },
    Include {
        key: String,
        value: String,
        file: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hash: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        link: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stat: Option<String>,
        why: String,
    },
}

impl fmt::Display for Flag {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Flag::Key { key, value: Some(value) } => write!(f, "{key} = {value}"),
            Flag::Key { key, value: None } => write!(f, "{key}"),
            Flag::Symlink { target } => write!(f, "a symlink to {target}"),
            Flag::File { what, .. } => write!(f, "{what}"),
            Flag::Unreadable { why, .. } => write!(f, "cannot read it: {why}"),
            Flag::Gitdir { value } => write!(f, "gitdir names {value}, which doesn't name this worktree back"),
            Flag::Gitfile { content, why } => write!(f, "`{content}`: {why}"),
            Flag::Odd { why, .. } => write!(f, "{why}"),
            Flag::Missing { what } => write!(f, "{what} is missing"),
            Flag::New { what } => write!(f, "{what} (not in the record)"),
            Flag::Embedded { why } | Flag::Nested { why } => write!(f, "{why}"),
            Flag::Index { why, .. } => write!(f, "{why}"),
            Flag::Include { key, value, why, .. } => write!(f, "{key} = {value}: {why}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Back {
    Nothing,
    Taken,
    LastCopy,
    Recorded(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Item {
    pub path: PathBuf,
    pub flags: Vec<Flag>,
    pub back: Back,
    pub hint: Option<&'static str>,
    pub config: ConfigFile,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ConfigFile {
    #[default]
    Not,
    Repo,
    Submodule,
}

const UNPARSABLE: &str = "cannot parse it";

pub(crate) const MOVE_BACK: &str = "the recorded .git directory can't be put back: move it back by hand";

pub(crate) const SWAPPED: &str = "a directory other than the git dir it was";

pub(crate) const WAITS: &str = "its git dir has findings that make reading it unsafe, so it is read once those are set aside";

pub(crate) const INDEX_HINT: &str = "until `git reset` rebuilds it from HEAD your git shows every file deleted and untracked, \
     and what was staged is only in the set-aside copy";

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Scope {
    pub common: PathBuf,
    pub roots: Vec<PathBuf>,
    pub trees: Vec<PathBuf>,
    pub gitfiles: Vec<PathBuf>,
    pub bases: Vec<PathBuf>,
    pub absent: bool,
    pub clone: bool,
}

impl Scope {
    pub(crate) fn root_of(&self, path: &Path) -> Option<(PathBuf, PathBuf)> {
        let root = self.roots.iter().filter(|r| path.starts_with(r) && path != r.as_path()).min_by_key(|r| r.components().count())?;
        Some((root.clone(), path.strip_prefix(root).ok()?.to_path_buf()))
    }

    fn place(&self, path: &Path) -> Place {
        if path.starts_with(&self.common) {
            Place::GitDir
        } else if self.trees.iter().any(|t| path.starts_with(t)) {
            Place::Tree
        } else {
            Place::Outside
        }
    }

    fn bound_gitfile(&self, path: &Path) -> bool {
        self.gitfiles.iter().any(|g| g == path) || self.bases.iter().any(|b| b.join(".git") == path)
    }
}

enum Place {
    GitDir,
    Tree,
    Outside,
}

#[derive(Debug, Default)]
pub(crate) struct Pass {
    pub items: Vec<Item>,
    pub clean: Vec<(PathBuf, Vec<u8>, u32)>,
    pub warnings: Vec<String>,
    pub deferred: bool,
    pub urls: urls::Context,
    pub moves: Vec<(PathBuf, String)>,
    pub into: BTreeMap<PathBuf, PathBuf>,
    pub watch: Watch,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Watch {
    pub dirs: BTreeSet<PathBuf>,
    pub named: BTreeMap<PathBuf, BTreeSet<std::ffi::OsString>>,
    pub files: BTreeSet<PathBuf>,
    pub indexes: BTreeSet<PathBuf>,
}

pub(crate) const ROOT_NAMES: &[&str] = &[".git"];

pub(crate) const ABSENT_ROOT_NAMES: &[&str] = &[".git", "HEAD", "objects", "refs", "commondir"];

impl Watch {
    pub(crate) fn extend(&mut self, other: Watch) {
        self.dirs.extend(other.dirs);
        for (dir, names) in other.named {
            self.named.entry(dir).or_default().extend(names);
        }
        self.files.extend(other.files);
        self.indexes.extend(other.indexes);
    }

    pub(crate) fn roots(scope: &Scope) -> Watch {
        let mut watch = Watch::default();
        for root in &scope.roots {
            match (scope.absent, *root == scope.common) {
                (true, _) => watch.name(root, ABSENT_ROOT_NAMES),
                (false, true) => drop(watch.dirs.insert(root.clone())),
                (false, false) => watch.name(root, ROOT_NAMES),
            }
        }
        watch
    }

    fn name(&mut self, dir: &Path, names: &[&str]) {
        self.named.entry(dir.to_path_buf()).or_default().extend(names.iter().map(std::ffi::OsString::from));
    }

    fn within(self, roots: &[PathBuf]) -> Watch {
        let under = |p: &PathBuf| roots.iter().any(|r| p.starts_with(r));
        Watch {
            dirs: self.dirs.into_iter().filter(under).collect(),
            named: self.named.into_iter().filter(|(d, _)| under(d)).collect(),
            files: self.files.into_iter().filter(under).collect(),
            indexes: self.indexes.into_iter().filter(under).collect(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Watching<'a> {
    pub held: &'a Held,
    pub deep: bool,
    pub stop: &'a dyn Fn() -> bool,
}

impl Watching<'_> {
    pub(crate) fn stopping(&self) -> bool {
        (self.stop)()
    }
}

const MAX_INCLUDE_DEPTH: usize = 10;
const MAX_MODULES_DEPTH: usize = 32;
const MAX_LINKS: usize = 8;

#[cfg(test)]
pub(crate) fn pass(scope: &Scope, record: &Checkout) -> Pass {
    pass_within(scope, record, &Budget::new(PASS_BUDGET), &Offline::default(), true)
}

#[cfg(test)]
pub(crate) fn pass_within(scope: &Scope, record: &Checkout, budget: &Budget, net: &dyn Networks, asking: bool) -> Pass {
    pass_moving(scope, record, budget, net, asking, None, None)
}

pub(crate) fn pass_moving(
    scope: &Scope,
    record: &Checkout,
    budget: &Budget,
    net: &dyn Networks,
    asking: bool,
    sandbox: Option<&Sandbox>,
    watching: Option<Watching>,
) -> Pass {
    match scope.absent {
        true => run_absent(scope, record, budget, false, watching),
        false => run(scope, record, budget, false, net, asking, sandbox, watching),
    }
}

#[allow(clippy::too_many_arguments, reason = "a pass's inputs: what it checks, against what, and who asks")]
fn run(
    scope: &Scope,
    record: &Checkout,
    budget: &Budget,
    recording: bool,
    net: &dyn Networks,
    asking: bool,
    sandbox: Option<&Sandbox>,
    watching: Option<Watching>,
) -> Pass {
    let mut c = Collect::new(scope, record, budget, recording, net);
    c.ctx.asking = asking;
    c.sandbox = sandbox;
    c.watching(watching);
    if !c.roots() {
        let common = &scope.common;
        c.gitdirs.insert(common.clone());
        c.git_dir(common, common);
        let mut dirs = Vec::new();
        let mut module_roots = vec![common.clone()];
        for admin in c.worktrees() {
            c.gitdirs.insert(admin.clone());
            dirs.push((admin.clone(), common.clone()));
            if c.worktree(&admin) {
                module_roots.push(admin);
            }
        }
        for gitfile in &scope.gitfiles {
            c.gitfile(gitfile);
        }
        for embedded in c.embedded() {
            c.submodules.insert(embedded.clone());
            dirs.push((embedded.clone(), embedded.clone()));
            module_roots.push(embedded);
        }
        for root in module_roots {
            let mut found = Vec::new();
            c.modules(&root.join("modules"), &mut found, 0);
            for sub in found {
                c.submodules.insert(sub.clone());
                dirs.push((sub.clone(), sub));
            }
        }
        for (gitdir, common) in &dirs {
            c.gitdirs.insert(gitdir.clone());
            c.git_dir(gitdir, common);
        }
        if !scope.clone {
            c.indexes();
            c.legacy_remotes(common);
            for sub in c.submodules.clone() {
                c.legacy_remotes(&sub);
            }
            if !c.stopping() {
                c.urls();
            }
        } else if recording {
            c.urls();
        }
    }
    c.finish()
}

fn run_absent(scope: &Scope, record: &Checkout, budget: &Budget, recording: bool, watching: Option<Watching>) -> Pass {
    let offline = Offline::default();
    let mut c = Collect::new(scope, record, budget, recording, &offline);
    c.watching(watching);
    c.absent_root(&scope.common);
    c.finish()
}

impl<'a> Collect<'a> {
    fn watching(&mut self, watching: Option<Watching<'a>>) {
        if let Some(w) = watching {
            self.deep = w.deep;
            self.held = Some(w.held);
            self.stop = Some(w.stop);
        }
    }

    fn stopping(&self) -> bool {
        self.stop.is_some_and(|stop| stop())
    }
}

impl Collect<'_> {
    fn finish(self) -> Pass {
        let Collect {
            scope,
            mut items,
            seen,
            mut warnings,
            incomplete,
            configs,
            submodules,
            ctx,
            deferred,
            unsettled,
            unanswered,
            capped,
            bound_values,
            moves,
            into,
            watch,
            gitdirs,
            ..
        } = self;
        let mut watch = watch.into_inner();
        watch.extend(Watch::roots(scope));
        watch.dirs.extend(gitdirs);
        watch.dirs.extend(submodules.iter().cloned());
        let watch = watch.within(&scope.roots);
        for item in items.values_mut() {
            item.config = match configs.contains(&item.path) {
                false => ConfigFile::Not,
                true if item.path.parent().is_some_and(|sub| submodules.contains(sub)) => ConfigFile::Submodule,
                true => ConfigFile::Repo,
            };
        }
        if incomplete.get() {
            warnings.push(format!(
                "checked `{}` only in part: {SPENT}, so what it couldn't read is left in place",
                scope.common.display()
            ));
        }
        if !unanswered.is_empty() {
            let repos: Vec<String> = unanswered.iter().map(|r| format!("`{r}`")).collect();
            warnings.push(format!(
                "no answer from GitHub about {} (offline, refused, or no such repo it shows), so their URLs count as \
                 outside the fence's fork networks",
                repos.join(", ")
            ));
        }
        if !capped.is_empty() {
            let repos: Vec<String> = capped.iter().map(|r| format!("`{r}`")).collect();
            warnings.push(format!(
                "did not look up {} on GitHub: this checkout's {} lookups an hour are spent, so their URLs count as \
                 outside the fence's fork networks",
                repos.join(", "),
                super::lookup::MAX_LOOKUPS_PER_HOUR
            ));
        }
        for value in &bound_values {
            warnings.push(format!("`{value}` is under a path a sandbox writes, so it never passes, recorded or kept"));
        }
        let clean = seen.into_iter().filter(|(path, ..)| !items.contains_key(path) && !unsettled.contains(path)).collect();
        Pass { items: items.into_values().collect(), clean, warnings, deferred, urls: ctx, moves: moves.into_iter().collect(), into, watch }
    }
}

pub(crate) fn rederive(
    scope: &Scope,
    record: &Checkout,
    item: &Item,
    bytes: &[u8],
    net: &dyn Networks,
    urls: &urls::Context,
) -> Item {
    let budget = Budget::new(PASS_BUDGET);
    let mut c = Collect::new(scope, record, &budget, false, net);
    c.ctx = urls.clone();
    c.only = Some(item.path.clone());
    match c.top_of(&item.path) {
        top if top == item.path => drop(c.ctx.entries.remove(&top)),
        top => c.ctx.entries.entry(top).or_default().retain(|(f, _)| *f != item.path),
    }
    if item.config == ConfigFile::Submodule
        && let Some(sub) = item.path.parent()
    {
        c.submodules.insert(sub.to_path_buf());
    }
    c.config_bytes(&item.path, bytes);
    c.urls();
    let derived = c.items.remove(&item.path);
    let mut flags = derived.as_ref().map(|d| d.flags.clone()).unwrap_or_default();
    for flag in &item.flags {
        let rederived = match flag {
            Flag::Key { .. } | Flag::Include { .. } => true,
            Flag::File { what, .. } => what.starts_with(UNPARSABLE),
            _ => false,
        };
        if !rederived && !flags.contains(flag) {
            flags.push(flag.clone());
        }
    }
    let back = derived.map(|d| d.back).unwrap_or(Back::Nothing).max(item.back.clone());
    Item { path: item.path.clone(), flags, back, hint: item.hint, config: item.config }
}

pub(crate) fn first_record(scope: &Scope, bases: BTreeMap<String, Base>, now: u64) -> Checkout {
    let mut record = Checkout { recorded_at: now, bases, ..Checkout::default() };
    for _ in 0..=MAX_INCLUDE_DEPTH + MAX_MODULES_DEPTH + 1 {
        if !record.hold(&run(scope, &record, &Budget::new(PASS_BUDGET), true, &Offline::default(), false, None, None).items) {
            break;
        }
    }
    record
}

pub(crate) fn first_absent(scope: &Scope, now: u64) -> Checkout {
    let mut record = Checkout { recorded_at: now, ..Checkout::default() };
    record.hold(&run_absent(scope, &record, &Budget::new(PASS_BUDGET), true, None).items);
    record
}

struct Collect<'a> {
    scope: &'a Scope,
    tree: Tree<'a>,
    record: &'a Checkout,
    recording: bool,
    incomplete: std::cell::Cell<bool>,
    items: BTreeMap<PathBuf, Item>,
    seen: Vec<(PathBuf, Vec<u8>, u32)>,
    warnings: Vec<String>,
    read: BTreeSet<PathBuf>,
    submodules: BTreeSet<PathBuf>,
    configs: BTreeSet<PathBuf>,
    gitdirs: BTreeSet<PathBuf>,
    pointers: BTreeSet<PathBuf>,
    linked: Vec<(PathBuf, PathBuf)>,
    net: &'a dyn Networks,
    ctx: urls::Context,
    only: Option<PathBuf>,
    deferred: bool,
    unsettled: BTreeSet<PathBuf>,
    unanswered: BTreeSet<String>,
    capped: BTreeSet<String>,
    bound_values: BTreeSet<String>,
    sandbox: Option<&'a Sandbox>,
    moves: BTreeMap<PathBuf, String>,
    into: BTreeMap<PathBuf, PathBuf>,
    deep: bool,
    held: Option<&'a Held>,
    stop: Option<&'a dyn Fn() -> bool>,
    watch: std::cell::RefCell<Watch>,
}

impl<'a> Collect<'a> {
    fn new(scope: &'a Scope, record: &'a Checkout, budget: &'a Budget, recording: bool, net: &'a dyn Networks) -> Collect<'a> {
        Collect {
            scope,
            tree: Tree { roots: &scope.roots, budget },
            record,
            recording,
            incomplete: std::cell::Cell::new(false),
            items: BTreeMap::new(),
            seen: Vec::new(),
            warnings: Vec::new(),
            read: BTreeSet::new(),
            submodules: BTreeSet::new(),
            configs: BTreeSet::new(),
            gitdirs: BTreeSet::new(),
            pointers: BTreeSet::new(),
            linked: Vec::new(),
            net,
            ctx: urls::Context::default(),
            only: None,
            deferred: false,
            unsettled: BTreeSet::new(),
            unanswered: BTreeSet::new(),
            capped: BTreeSet::new(),
            bound_values: BTreeSet::new(),
            sandbox: None,
            moves: BTreeMap::new(),
            into: BTreeMap::new(),
            deep: true,
            held: None,
            stop: None,
            watch: std::cell::RefCell::default(),
        }
    }

    fn watch_dir(&self, dir: &Path) {
        self.watch.borrow_mut().dirs.insert(dir.to_path_buf());
    }

    fn watch_named(&self, dir: &Path) {
        self.watch.borrow_mut().name(dir, ROOT_NAMES);
    }

    fn flag(&mut self, path: &Path, flag: Flag, back: Back) {
        if !self.record.holds(path, &flag) {
            self.flag_unheld(path, flag, back);
        }
    }

    fn flag_unheld(&mut self, path: &Path, flag: Flag, back: Back) {
        let item = self.items.entry(path.to_path_buf()).or_insert_with(|| Item {
            path: path.to_path_buf(),
            flags: Vec::new(),
            back: Back::Nothing,
            hint: None,
            config: ConfigFile::Not,
        });
        item.back = item.back.clone().max(back);
        if !item.flags.contains(&flag) {
            item.flags.push(flag);
        }
    }

    fn seen(&mut self, path: &Path, bytes: Vec<u8>, mode: u32) {
        if !self.seen.iter().any(|(p, ..)| p == path) {
            self.seen.push((path.to_path_buf(), bytes, mode));
        }
    }

    fn read(&self, path: &Path, cap: u64) -> std::io::Result<(Vec<u8>, u32)> {
        self.watch.borrow_mut().files.insert(path.to_path_buf());
        self.tree.read(path, cap)
    }

    fn roots(&mut self) -> bool {
        let mut common_lost = false;
        for base in &self.scope.bases {
            let Some(recorded) = self.record.bases.get(&key(base)) else { continue };
            let dotgit = base.join(".git");
            let back = |gitfile: &Option<String>| match gitfile {
                Some(content) => Back::Recorded(content.clone().into_bytes()),
                None => Back::Nothing,
            };
            let kind = self.tree.kind(&dotgit);
            let read = if kind == Kind::File { Some(self.read(&dotgit, MAX_CONFIG)) } else { None };
            if read.as_ref().is_some_and(|r| r.as_ref().is_err_and(spent)) {
                self.incomplete.set(true);
                continue;
            }
            let current = || match &read {
                Some(Ok((bytes, _))) => String::from_utf8_lossy(bytes).into_owned(),
                Some(Err(e)) => format!("? ({e})"),
                None => String::new(),
            };
            let flag = match (kind, &recorded.gitfile) {
                (Kind::Dir, None) if self.held.is_some_and(|h| h.swapped(base)) => Some(self.odd(&dotgit, SWAPPED)),
                (Kind::Dir, None) => None,
                (Kind::File, Some(content)) if current().trim() == content.trim() => None,
                (Kind::File, Some(_)) => Some(Flag::Gitfile { content: current().trim().into(), why: "not the recorded gitfile".into() }),
                (Kind::File, None) => {
                    Some(Flag::Gitfile { content: current().trim().into(), why: "a gitfile where .git was a directory".into() })
                }
                (Kind::Dir, Some(_)) => Some(self.odd(&dotgit, "a directory where .git was a gitfile")),
                (Kind::Symlink, _) => Some(Flag::Symlink { target: self.tree.readlink(&dotgit).unwrap_or_else(|e| format!("? ({e})")) }),
                (Kind::Missing, _) => Some(Flag::Missing { what: ".git".into() }),
                (Kind::Blocked, _) => Some(self.odd(&dotgit, "behind a symlinked directory")),
                (Kind::Other, _) => Some(self.odd(&dotgit, "not a directory or a gitfile")),
            };
            let Some(flag) = flag else { continue };
            self.flag(&dotgit, flag, back(&recorded.gitfile));
            if let Some(item) = self.items.get_mut(&dotgit)
                && recorded.gitfile.is_none()
            {
                item.hint = Some(MOVE_BACK);
            }
            common_lost |= dotgit == self.scope.common;
        }
        common_lost
    }

    fn finding(&mut self, f: Finding) {
        match f {
            Finding::Key { key, .. } if self.scope.clone && git::recordable(&key) => {}
            Finding::Commondir(_) | Finding::Symlink(_) | Finding::Alternates(_) => {
                let path = f.path().to_path_buf();
                self.pointers.insert(path.clone());
                if let Some(flag) = self.pointer_flag(&f) {
                    self.flag(&path, flag, Back::Nothing)
                }
            }
            Finding::Key { file, key, value: Some(value) } if key == KEY && self.movable(&file, &value) => {
                self.unsettled.insert(file.clone());
                self.moves.insert(file, value);
            }
            Finding::Unlisted(_, why) => self.warnings.push(why),
            Finding::Unreadable(p, why) => {
                let flag = Flag::Unreadable { why, stat: self.tree.identity(&p) };
                self.flag(&p, flag, Back::LastCopy)
            }
            Finding::Unparsable(p, why) => {
                if let Some(flag) = self.file_flag(&p, &format!("cannot parse it ({why})"), MAX_CONFIG) {
                    self.flag(&p, flag, Back::LastCopy)
                }
            }
            Finding::Key { file, key, value } => {
                let submodule = key == "core.worktree"
                    && file.file_name().is_some_and(|n| n == "config")
                    && file.parent().is_some_and(|sub| self.submodules.contains(sub));
                let names_back = match file.parent() {
                    Some(sub) if submodule => self.names_back(sub, value.as_deref()),
                    _ => Some(false),
                };
                match names_back {
                    Some(true) => {}
                    None => self.incomplete.set(true),
                    Some(false) => self.flag(&file, Flag::Key { key, value }, Back::LastCopy),
                }
            }
        }
    }

    fn movable(&self, file: &Path, value: &str) -> bool {
        let Some(sandbox) = self.sandbox else { return false };
        let named = file.file_name().is_some_and(|n| n == "config" || n == "config.worktree");
        let flag = Flag::Key { key: KEY.into(), value: Some(value.into()) };
        named
            && !self.recording
            && !self.record.holds(file, &flag)
            && file.parent().is_some_and(|gitdir| self.gitdirs.contains(gitdir) && !sandbox.at(gitdir).is_empty())
    }

    fn pointer_flag(&self, f: &Finding) -> Option<Flag> {
        match f {
            Finding::Commondir(p) => self.file_flag(p, "a commondir in a main git dir", MAX_CONFIG),
            Finding::Alternates(p) => self.file_flag(p, "alternates", MAX_CONFIG),
            Finding::Symlink(p) => Some(self.symlink_flag(p)),
            _ => None,
        }
    }

    fn worktrees(&mut self) -> Vec<PathBuf> {
        let dir = self.scope.common.join("worktrees");
        let mut admins = Vec::new();
        for path in self.list(&dir) {
            match self.tree.kind(&path) {
                Kind::Symlink => {
                    let flag = self.symlink_flag(&path);
                    self.flag(&path, flag, Back::Nothing)
                }
                Kind::Dir => admins.push(path),
                _ => {}
            }
        }
        admins
    }

    fn worktree(&mut self, admin: &Path) -> bool {
        let commondir = admin.join("commondir");
        match self.read(&commondir, MAX_CONFIG) {
            Ok((bytes, mode)) if names(admin, &bytes, &self.scope.common) => self.seen(&commondir, bytes, mode),
            Ok((bytes, _)) => {
                let flag = Flag::File { what: format!("a commondir not naming {}", self.scope.common.display()), hash: hash(&bytes) };
                self.flag(&commondir, flag, Back::LastCopy)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) if self.tree.kind(&commondir) == Kind::Symlink => {}
            Err(e) => self.missed(&commondir, &e, "a commondir", Back::LastCopy),
        }
        let gitdir = admin.join("gitdir");
        let (bytes, mode) = match self.read(&gitdir, MAX_CONFIG) {
            Ok(read) => read,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) if self.tree.kind(&gitdir) == Kind::Symlink => return true,
            Err(e) => {
                self.missed(&gitdir, &e, "a gitdir", Back::LastCopy);
                return true;
            }
        };
        let value = String::from_utf8_lossy(&bytes).trim().to_string();
        let named = admin.join(&value);
        let bound = self.scope.bound_gitfile(&crate::key_guard::lexical(&named));
        let Ok(target) = named.canonicalize() else { return bound };
        if bound || self.scope.bound_gitfile(&target) {
            self.seen(&gitdir, bytes, mode);
            return true;
        }
        let named_back = match target.symlink_metadata() {
            Ok(meta) if meta.is_file() => match self.read_pointer(&target) {
                None => return true,
                Some(bytes) => bytes.and_then(|b| gitfile_points(&target, &b)).is_some_and(|t| t == admin),
            },
            _ => false,
        };
        if named_back {
            self.seen(&gitdir, bytes, mode);
            if let Some(tree) = target.parent() {
                self.linked.push((tree.to_path_buf(), admin.to_path_buf()));
            }
        } else {
            self.flag(&gitdir, Flag::Gitdir { value }, Back::LastCopy);
        }
        true
    }

    fn gitfile(&mut self, path: &Path) {
        match self.tree.kind(path) {
            Kind::Missing => return,
            Kind::Symlink => {
                let flag = self.symlink_flag(path);
                return self.flag(path, flag, Back::LastCopy);
            }
            Kind::Dir => return self.flag(path, self.odd(path, "a directory, not a gitfile"), Back::LastCopy),
            Kind::Other => return self.flag(path, self.odd(path, "not a gitfile"), Back::LastCopy),
            Kind::Blocked => return self.flag(path, self.odd(path, "behind a symlinked directory"), Back::LastCopy),
            Kind::File => {}
        }
        let (bytes, mode) = match self.read(path, MAX_CONFIG) {
            Ok(read) => read,
            Err(e) => return self.missed(path, &e, "a gitfile", Back::LastCopy),
        };
        let content = String::from_utf8_lossy(&bytes).trim().to_string();
        let worktrees = self.scope.common.join("worktrees");
        let admin = gitfile_points(path, &bytes).filter(|t| t.parent() == Some(worktrees.as_path()));
        let named_back = match &admin {
            Some(admin) => match self.read(&admin.join("gitdir"), MAX_CONFIG) {
                Ok((back, _)) => names(admin, &back, path),
                Err(e) if spent(&e) => return self.incomplete.set(true),
                Err(_) => false,
            },
            None => false,
        };
        match admin {
            Some(admin) if named_back => {
                self.seen(path, bytes, mode);
                if let Some(tree) = path.parent() {
                    self.linked.push((tree.to_path_buf(), admin));
                }
            }
            Some(_) => {
                let why = "its worktree admin dir's gitdir doesn't name it back".into();
                self.flag(path, Flag::Gitfile { content, why }, Back::LastCopy)
            }
            None => {
                let why = format!("not a worktree admin dir under {}", worktrees.display());
                self.flag(path, Flag::Gitfile { content, why }, Back::LastCopy)
            }
        }
    }

    fn embedded(&self) -> Vec<PathBuf> {
        let held = self.record.embedded.iter().map(PathBuf::from);
        held.filter(|dir| self.tree.kind(dir) == Kind::Dir).collect()
    }

    fn modules(&mut self, dir: &Path, found: &mut Vec<PathBuf>, depth: usize) {
        if depth > MAX_MODULES_DEPTH {
            return;
        }
        for path in self.list(dir) {
            match self.tree.kind(&path) {
                Kind::Symlink => {
                    let flag = self.symlink_flag(&path);
                    self.flag(&path, flag, Back::Nothing)
                }
                Kind::Dir if self.tree.kind(&path.join("HEAD")) != Kind::Missing => {
                    found.push(path.clone());
                    self.modules(&path.join("modules"), found, depth + 1);
                }
                Kind::Dir => self.modules(&path, found, depth + 1),
                _ => {}
            }
        }
    }

    fn config_files(&mut self, gitdir: &Path, common: &Path) -> Vec<PathBuf> {
        let mut files = BTreeSet::from([common.join("config"), common.join("config.worktree"), gitdir.join("config.worktree")]);
        let admins = self.list(&common.join("worktrees"));
        files.extend(admins.into_iter().filter(|admin| self.tree.kind(admin) == Kind::Dir).map(|admin| admin.join("config.worktree")));
        files.into_iter().collect()
    }

    fn git_dir(&mut self, gitdir: &Path, common: &Path) {
        if self.tree.kind(gitdir) != Kind::Dir {
            return;
        }
        self.view(gitdir, common);
        for f in git::pointer_findings(gitdir, common) {
            self.finding(f);
        }
        for file in self.config_files(gitdir, common) {
            if !self.read.insert(file.clone()) {
                continue;
            }
            self.configs.insert(file.clone());
            match self.read(&file, MAX_CONFIG) {
                Ok((bytes, mode)) => {
                    self.config_bytes(&file, &bytes);
                    self.seen(&file, bytes, mode);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) if spent(&e) && !self.recording => self.incomplete.set(true),
                Err(e) => self.finding(Finding::Unreadable(file, e.to_string())),
            }
        }
        if !self.scope.clone {
            self.hooks(gitdir);
        }
    }

    fn config_bytes(&mut self, file: &Path, bytes: &[u8]) {
        for f in git::file_findings(file, bytes) {
            match f {
                Finding::Unparsable(p, why) => {
                    let flag = Flag::File { what: format!("{UNPARSABLE} ({why})"), hash: hash(bytes) };
                    self.flag(&p, flag, Back::LastCopy)
                }
                f => self.finding(f),
            }
        }
        let top = self.top_of(file);
        self.pool(file, &top, bytes);
        self.includes(file, bytes, 0);
    }

    fn hooks(&mut self, gitdir: &Path) {
        let dir = gitdir.join("hooks");
        if self.tree.kind(&dir) != Kind::Dir {
            return;
        }
        for path in self.list(&dir) {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if name.ends_with(".sample") {
                continue;
            }
            let recorded = self.record.files.get(&key(&path)).cloned();
            let held_stat = self.record.unread.get(&key(&path)).cloned();
            let back = if recorded.is_some() || held_stat.is_some() { Back::LastCopy } else { Back::Nothing };
            let what = format!("hook `{name}`");
            match self.tree.kind(&path) {
                Kind::Symlink => {
                    let flag = self.symlink_flag(&path);
                    self.flag(&path, flag, Back::Nothing)
                }
                Kind::File if !self.recording && recorded.is_none() && held_stat.is_none() => {
                    if self.sandbox.is_some_and(|s| s.unbound(gitdir)) {
                        self.into.insert(path.clone(), gitdir.to_path_buf());
                    }
                    self.flag(&path, Flag::New { what }, Back::Nothing)
                }
                Kind::File if !self.recording && recorded.is_none() => {
                    let stat = self.tree.identity(&path);
                    if stat != held_stat {
                        self.flag(&path, Flag::Odd { why: format!("{what} changed since it was recorded"), stat }, back)
                    }
                }
                Kind::File => match self.read(&path, MAX_ITEM) {
                    Ok((bytes, mode)) => {
                        let got = hash(&bytes);
                        if recorded.as_ref() == Some(&got) {
                            self.seen(&path, bytes, mode);
                        } else {
                            self.flag(&path, Flag::File { what, hash: got }, back);
                        }
                    }
                    Err(e) => self.missed(&path, &e, &what, back),
                },
                _ => {}
            }
        }
    }

    fn includes(&mut self, file: &Path, bytes: &[u8], depth: usize) {
        if depth >= MAX_INCLUDE_DEPTH {
            return;
        }
        let Ok(entries) = git::parse_config(&String::from_utf8_lossy(bytes)) else { return };
        for e in entries.iter().filter(|e| is_include(e)) {
            let (name, Some(value)) = (e.name(), e.value.as_deref()) else { continue };
            if !self.record.holds_key(file, &name, Some(value)) {
                continue;
            }
            let target = include_target(file, value);
            let place = self.scope.place(&target);
            if matches!(place, Place::Outside) {
                continue;
            }
            let resolved = self.resolve(&target);
            let link = (!resolved.links.is_empty()).then(|| describe(&target, &resolved.links));
            let read = if matches!(self.scope.place(&resolved.end), Place::Outside) {
                None
            } else {
                match self.tree.kind(&resolved.end) {
                    Kind::Missing if link.is_none() => continue,
                    Kind::Missing => None,
                    Kind::File => match self.read(&resolved.end, MAX_CONFIG) {
                        Ok(read) => Some(Ok(read)),
                        Err(e) if spent(&e) && !self.recording => {
                            self.incomplete.set(true);
                            continue;
                        }
                        Err(e) => Some(Err(e.to_string())),
                    },
                    Kind::Symlink | Kind::Blocked => Some(Err("behind more than 8 symlinks".to_string())),
                    _ => Some(Err("not a regular file".to_string())),
                }
            };
            let got = match &read {
                Some(Ok((bytes, _))) => Some(hash(bytes)),
                _ => None,
            };
            let stat = match (&read, &link) {
                (Some(Err(_)), None) => self.tree.identity(&target),
                _ => None,
            };
            let why = match (&read, &link) {
                (Some(Err(why)), _) => format!("the included file is {why}"),
                (_, Some(link)) if self.record.links.get(&key(&target)) != Some(link) => {
                    format!("reached through a symlink the record doesn't hold ({link})")
                }
                _ => "the included file changed since it was recorded".to_string(),
            };
            let flag = Flag::Include { key: name, value: value.to_string(), file: target.clone(), hash: got, link, stat, why };
            let top = self.top_of(file);
            if self.record.holds(file, &flag) {
                if let Some(Ok((bytes, mode))) = read {
                    self.ctx.units.insert(target.clone(), top.clone());
                    if matches!(place, Place::GitDir) && resolved.links.is_empty() {
                        self.pool(&target, &top, &bytes);
                    }
                    self.includes(&target, &bytes, depth + 1);
                    if matches!(place, Place::GitDir) && resolved.links.is_empty() {
                        self.seen(&target, bytes, mode);
                    }
                }
                continue;
            }
            match (place, read) {
                (Place::GitDir, Some(Ok((bytes, _)))) if resolved.links.is_empty() => {
                    self.configs.insert(target.clone());
                    let flag = Flag::File { what: "an included file not as recorded".into(), hash: hash(&bytes) };
                    self.flag(&target, flag, Back::LastCopy);
                    for f in git::file_findings(&target, &bytes) {
                        self.finding(f);
                    }
                    self.pool(&target, &top, &bytes);
                }
                (Place::GitDir, Some(Err(why))) if resolved.links.is_empty() => {
                    let flag = self.odd(&target, &format!("an included file that is {why}"));
                    self.flag(&target, flag, Back::LastCopy)
                }
                _ => self.flag(file, flag, Back::Taken),
            }
        }
    }

    fn resolve(&self, target: &Path) -> Resolved {
        let mut links = Vec::new();
        let mut path = target.to_path_buf();
        while links.len() < MAX_LINKS {
            let at = match self.tree.kind(&path) {
                Kind::Symlink => path.clone(),
                Kind::Blocked => match self.first_link(&path) {
                    Some(at) => at,
                    None => break,
                },
                _ => break,
            };
            let Ok(text) = self.tree.readlink(&at) else { break };
            let rest = path.strip_prefix(&at).map(Path::to_path_buf).unwrap_or_default();
            let parent = at.parent().unwrap_or(Path::new("/"));
            path = crate::key_guard::lexical(&parent.join(&text).join(rest));
            links.push((at, text));
        }
        Resolved { links, end: path }
    }

    fn first_link(&self, path: &Path) -> Option<PathBuf> {
        let mut at = PathBuf::new();
        for c in path.components() {
            at.push(c);
            if self.tree.kind(&at) == Kind::Symlink {
                return Some(at);
            }
        }
        None
    }

    fn list(&mut self, dir: &Path) -> Vec<PathBuf> {
        self.watch_dir(dir);
        match self.tree.list(dir) {
            Ok(paths) => paths,
            Err(e) => {
                self.warnings.push(format!("cannot list {}: {e}", dir.display()));
                Vec::new()
            }
        }
    }

    fn symlink_flag(&self, path: &Path) -> Flag {
        Flag::Symlink { target: self.tree.readlink(path).unwrap_or_else(|e| format!("? ({e})")) }
    }

    fn file_flag(&self, path: &Path, what: &str, cap: u64) -> Option<Flag> {
        match self.read(path, cap) {
            Ok((bytes, _)) => Some(Flag::File { what: what.to_string(), hash: hash(&bytes) }),
            Err(e) if spent(&e) && !self.recording => {
                let at = key(path);
                if self.record.files.contains_key(&at) || self.record.unread.contains_key(&at) {
                    self.incomplete.set(true);
                    None
                } else {
                    Some(Flag::New { what: what.to_string() })
                }
            }
            Err(e) => Some(self.odd(path, &format!("{what} that can't be read: {e}"))),
        }
    }

    fn missed(&mut self, path: &Path, e: &std::io::Error, what: &str, back: Back) {
        if spent(e) && !self.recording {
            return self.incomplete.set(true);
        }
        let flag = self.odd(path, &format!("{what} that can't be read: {e}"));
        self.flag(path, flag, back)
    }

    fn odd(&self, path: &Path, why: &str) -> Flag {
        Flag::Odd { why: why.to_string(), stat: self.tree.identity(path) }
    }

    fn read_pointer(&self, path: &Path) -> Option<Option<Vec<u8>>> {
        let Ok(bytes) = git::read_regular(path) else { return Some(None) };
        let size = bytes.len() as u64;
        if size > self.tree.budget.left() {
            self.incomplete.set(true);
            return None;
        }
        self.tree.budget.spend(size);
        Some(Some(bytes))
    }

    fn names_back(&self, sub: &Path, worktree: Option<&str>) -> Option<bool> {
        let (Some(value), Ok(sub)) = (worktree, sub.canonicalize()) else { return Some(false) };
        let Ok(tree) = sub.join(value).canonicalize() else { return Some(false) };
        let dotgit = tree.join(".git");
        let bytes = self.read_pointer(&dotgit)?;
        Some(bytes.and_then(|b| gitfile_points(&dotgit, &b)).is_some_and(|t| t == sub))
    }
}

struct Resolved {
    links: Vec<(PathBuf, String)>,
    end: PathBuf,
}

fn describe(target: &Path, links: &[(PathBuf, String)]) -> String {
    match links {
        [(at, text)] if at == target => text.clone(),
        _ => links.iter().map(|(at, text)| format!("{} -> {text}", at.display())).collect::<Vec<_>>().join(", "),
    }
}

pub(crate) fn is_include(e: &git::Entry) -> bool {
    e.key == "path" && matches!((e.section.as_str(), &e.subsection), ("include", None) | ("includeif", Some(_)))
}

fn include_target(file: &Path, value: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = match (value.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => file.parent().unwrap_or(Path::new("/")).join(value),
    };
    crate::key_guard::lexical(&path)
}

fn names(dir: &Path, bytes: &[u8], want: &Path) -> bool {
    dir.join(String::from_utf8_lossy(bytes).trim()).canonicalize().is_ok_and(|p| p == want)
}

pub(crate) fn gitfile_points(dotgit: &Path, bytes: &[u8]) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(bytes);
    let path = text.strip_prefix("gitdir:")?.trim();
    dotgit.parent()?.join(path).canonicalize().ok()
}

pub(crate) fn hash(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

mod index;
mod urls;

pub(crate) use urls::{origin_passes, Context};

#[cfg(test)]
mod tests;
