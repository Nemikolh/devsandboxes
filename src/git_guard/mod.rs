//! The git guard (docs/architecture/instances/mounts-and-state.md, *Git
//! guard*): a sandbox binds the user's checkout read-write, `.git`
//! included, so code in it can plant what the user's own git on the host
//! runs, or point it at another repo. At `run`, `start`, `stop` and `rm`, and
//! on the daemon's watch ([`watch_pass`], `serve::guard`), the guard checks
//! every checkout an instance binds and sets aside what the record of its
//! first `run` doesn't hold, putting back the last good copy where one is
//! kept; a `core.hooksPath` moves into the sandbox's own git config instead
//! ([`hooks`]). A watch pass also returns what it read, for the watch to
//! watch, and skips check 8 and check 9's enclosing-repo part unless an index
//! changed; the commands' passes always run both. A clone devsandbox seeded
//! (`checkout = "clone"`, [`record_clone`]) is no checkout of the user's:
//! their git never reads it, so its scope (`Scope::clone`) sets aside only
//! what `host_git` refuses beyond the three classes it passes there.
//!
//! Best effort: an error warns and never fails the command, and only the
//! paths [`checks`] lists are closed. The record (`git-guard.toml`) is
//! written once per bound base, at its first `run`, so what was there before
//! any sandbox is the user's; it keeps which common dir that base's `.git`
//! named, and the guard never takes a common dir from the current `.git`,
//! which the sandbox can rewrite. Every file it reads or moves under a bound
//! path goes through handles that never follow a symlink ([`fs`]). Set-aside
//! items are never deleted: one too big to copy is left in place. The
//! record, the cache of check 6's GitHub answers ([`lookup`]), the last
//! good copies and the set-aside items live in the data dir, which
//! `key_guard` keeps out of every container.
//!
//! Only the user can say a change is theirs: each command pass notes the
//! checkouts it covered ([`noted`]) for the question asked once the command
//! is done (`commands::guard::ask_noted`), and with [`ask_after`] on, a tell
//! leaves out the commands that answer it, since the question follows.
//! Every pass that sets an item aside, the watch's too, also syncs the
//! instance's guard threads in the Inbox (`asks`), and every answer
//! ([`keep`]) marks its thread done (or gone) and syncs again, so the
//! dashboard can ask too. All of it runs under the record's lock, taken
//! before the Inbox's: nothing takes them the other way round, and an
//! answer can't slip between reading a manifest and writing its thread.
//! The Inbox is `inbox.json` beside the record; failing to write it is one
//! more tell.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use anyhow::Result;

use crate::config::{substitute, Config, MountContext, SandboxProperties};
use crate::state::{Instance, State};

mod acts;
mod asks;
mod checks;
mod fs;
mod held;
pub(crate) mod hooks;
pub(crate) mod keep;
mod lookup;
mod record;

pub(crate) use acts::{Acted, Answer, Manifest};
pub(crate) use checks::{Flag, Watch};
use checks::{Scope, Watching};
pub(crate) use held::Held;
use lookup::Networks;
use record::{key, Base, Record};

pub(crate) const RECORD: &str = "git-guard.toml";
pub(crate) const LOCK: &str = "git-guard.lock";
pub(crate) const LOOKUPS: &str = "git-guard-lookups.toml";
pub(crate) const DIR: &str = "git-guard";

pub(crate) fn guarded(data: &Path) -> ([PathBuf; 3], PathBuf) {
    ([data.join(RECORD), data.join(LOCK), data.join(LOOKUPS)], data.join(DIR))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Github {
    pub repos: Vec<String>,
    pub credential: Option<String>,
}

impl Github {
    pub(crate) fn of(repos: &[String], access: Option<&BTreeMap<String, crate::config::Access>>, profile: Option<&str>) -> Github {
        let named = access.and_then(|a| a.get(GITHUB)).and_then(|a| a.credential.as_deref());
        Github { repos: repos.to_vec(), credential: credential(named, profile) }
    }
}

const GITHUB: &str = "github";

#[cfg(unix)]
fn credential(named: Option<&str>, profile: Option<&str>) -> Option<String> {
    use crate::credentials::home;
    let state = State::path().ok()?;
    let data = state.parent()?;
    let home = home::load(&home::path(data)).ok()?;
    let (name, _) = home::resolve(&home, GITHUB, named, profile).ok().flatten()?;
    lookup::token(data, name).map(|_| name.to_string())
}

#[cfg(not(unix))]
fn credential(_: Option<&str>, _: Option<&str>) -> Option<String> {
    None
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Bind<'a> {
    pub base: &'a Path,
    pub worktree: Option<&'a Path>,
    pub off: bool,
}

pub(crate) fn binds(inst: &Instance) -> Vec<Bind<'_>> {
    let resolved = inst.config_dir.as_deref().and_then(|dir| Config::load(dir).and_then(|c| c.resolve_sandbox(&inst.sandbox)).ok());
    binds_with(inst, resolved.as_ref().map(|r| &r.properties))
}

fn binds_with<'a>(inst: &'a Instance, props: Option<&SandboxProperties>) -> Vec<Bind<'a>> {
    let config_dir = inst.config_dir.as_deref().unwrap_or(Path::new(""));
    let checkout = inst.checkout.as_ref().unwrap_or(&inst.base_folder);
    let (config, folder) = (config_dir.to_string_lossy(), checkout.to_string_lossy());
    let basename = checkout.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
    let shared = config_dir.join("shared-volumes");
    let ctx = MountContext {
        config_dir: &config,
        workspace_folder: &folder,
        workspace_folder_basename: &basename,
        shared_volumes: &shared.to_string_lossy(),
        instance: &inst.instance_id,
        container_env: None,
    };
    let off_at = |target: Option<&str>| props.is_some_and(|p| off(p, &ctx, target));
    std::iter::once(Bind { base: &inst.base_folder, worktree: inst.worktree.as_deref(), off: off_at(None) })
        .chain(inst.folders.iter().map(|f| Bind { base: &f.base, worktree: f.worktree.as_deref(), off: off_at(Some(&f.target)) }))
        .collect()
}

pub(crate) fn off(props: &SandboxProperties, ctx: &MountContext, target: Option<&str>) -> bool {
    let entry = target.and_then(|t| props.folders.iter().flatten().find(|(key, _)| substitute(key, ctx) == t));
    entry.and_then(|(_, e)| e.git_guard()).or(props.git_guard) == Some(false)
}

pub(crate) fn off_warning(base: &Path) -> String {
    format!(
        "`git-guard = false` turns the git guard off for `{}` while no running instance binding it keeps it \
         on: what a sandbox plants in its .git for your own git stays there",
        base.display()
    )
}

pub(crate) fn held(common: &Path) -> crate::commands::run::git::Holds {
    paths().map(|(record, _)| held_at(&record, common)).unwrap_or_default()
}

fn held_at(record: &Path, common: &Path) -> crate::commands::run::git::Holds {
    use crate::commands::run::git::{Held, Holds};
    let Ok(record) = Record::load_at(record) else { return Holds::default() };
    let Some(held) = record.checkouts.get(&key(common)) else { return Holds::default() };
    let keys = held.keys.iter().map(|k| Held { file: k.file.clone(), key: k.key.clone(), value: k.value.clone() }).collect();
    Holds { clone: held.clone, keys }
}

type Binders = Option<Vec<(PathBuf, bool)>>;

fn binders(acting: &str) -> Binders {
    let list = || crate::runtime::backend().list(true, crate::runtime::NAME_PREFIX);
    let binds_of = |i: &Instance| binds(i).into_iter().map(|b| (b.base.to_path_buf(), b.off)).collect();
    binders_from(acting, State::load(), list, binds_of)
}

fn binders_from(
    acting: &str,
    state: Result<State>,
    list: impl FnOnce() -> Result<Vec<crate::runtime::ContainerRow>>,
    binds_of: impl Fn(&Instance) -> Vec<(PathBuf, bool)>,
) -> Binders {
    let state = state.ok()?;
    let running: Option<Vec<String>> =
        list().ok().map(|rows| rows.into_iter().filter(|r| r.is_running()).map(|r| r.name).collect());
    Some(binding(acting, &state, running.as_deref(), binds_of))
}

fn binding(
    acting: &str,
    state: &State,
    running: Option<&[String]>,
    binds_of: impl Fn(&Instance) -> Vec<(PathBuf, bool)>,
) -> Vec<(PathBuf, bool)> {
    state
        .instances
        .iter()
        .filter(|(key, i)| key.as_str() != acting && running.is_none_or(|r| r.contains(&i.container)))
        .flat_map(|(_, i)| binds_of(i))
        .collect()
}

fn paths() -> Result<(PathBuf, PathBuf)> {
    let state = State::path()?;
    Ok((state.with_file_name(RECORD), state.with_file_name(DIR)))
}

fn warn(line: impl std::fmt::Display) {
    crate::commands::run::notes::warn(line);
}

pub(crate) fn record(binds: &[Bind]) {
    match paths().and_then(|(record, _)| record_at(&record, binds, Instance::now())) {
        Ok(warnings) => warnings.into_iter().for_each(warn),
        Err(e) => warn(format_args!("git guard: cannot record the checkouts: {e:#}")),
    }
}

pub(crate) fn record_clone(clone: &Path, seeded: bool) {
    match paths().and_then(|(record, _)| record_clone_at(&record, clone, seeded, Instance::now())) {
        Ok(warnings) => warnings.into_iter().for_each(warn),
        Err(e) => warn(format_args!("git guard: cannot record the clone: {e:#}")),
    }
}

fn record_clone_at(path: &Path, clone: &Path, seeded: bool, now: u64) -> Result<Vec<String>> {
    Record::update_at(path, |record| {
        let base = match clone.canonicalize() {
            Ok(base) => base,
            Err(e) => return vec![format!("git guard: not recording the clone `{}`: {e}", clone.display())],
        };
        if seeded {
            record.checkouts.retain(|_, c| !(c.clone && c.bases.contains_key(&key(&base))));
        }
        if record.keyed(&base).is_some() {
            return Vec::new();
        }
        let common = base.join(".git");
        let not = |why: &str| vec![format!("git guard: not recording the clone `{}`: {why}", base.display())];
        match common.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return not("its .git is not a directory"),
            Err(_) => return not("it has no .git"),
        }
        if common.canonicalize().ok().as_ref() != Some(&common) {
            return not("its .git resolves elsewhere");
        }
        if record.checkouts.contains_key(&key(&common)) || record.absent.contains_key(&key(&common)) {
            return not("its git dir is recorded already");
        }
        let mut scope = Scope { clone: true, ..new_scope(&common) };
        add_bind(&mut scope, &base, None);
        let held = checks::first_record(&scope, BTreeMap::from([(key(&base), Base::default())]), now);
        record.checkouts.insert(key(&common), record::Checkout { clone: true, ..held });
        Vec::new()
    })
}

pub(crate) fn guard(instance: &str, owner: &str, binds: &[Bind], github: &Github, sandbox: Option<&hooks::Sandbox>) {
    let others = if binds.iter().any(|b| b.off) { binders(instance) } else { Some(Vec::new()) };
    let now = Instance::now();
    let tells = match paths() {
        Ok((record, dir)) => {
            let net = networks(&record, github, now);
            let asking = ASKING.load(Ordering::Relaxed);
            let who = Who { instance, owner };
            guard_noting(&record, &dir, who, binds, others.as_deref(), now, &*net, sandbox, asking)
        }
        Err(e) => vec![format!("git guard: {e:#}")],
    };
    tells.into_iter().for_each(warn);
}

#[allow(clippy::too_many_arguments, reason = "the guard's inputs, each injected by its tests")]
fn guard_noting(
    record: &Path,
    dir: &Path,
    who: Who,
    binds: &[Bind],
    others: Option<&[(PathBuf, bool)]>,
    now: u64,
    net: &dyn Networks,
    sandbox: Option<&hooks::Sandbox>,
    asking: bool,
) -> Vec<String> {
    let tells = guard_core(record, dir, who, binds, others, now, fs::PASS_BUDGET, net, sandbox, None, asking).tells;
    note(checkouts_at(record, binds));
    tells
}

#[derive(Debug, Clone, Copy)]
struct Who<'a> {
    instance: &'a str,
    owner: &'a str,
}


pub(crate) fn one_line(text: &str) -> String {
    crate::inbox::sanitize(text).replace('\n', " ")
}

static ASKING: AtomicBool = AtomicBool::new(false);
static NOTED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

pub(crate) fn ask_after() {
    ASKING.store(true, Ordering::Relaxed);
}

pub(crate) fn note_instance(inst: &Instance) {
    if let Ok((record, _)) = paths() {
        note(checkouts_at(&record, &binds(inst)));
    }
}

pub(crate) fn noted() -> Vec<PathBuf> {
    NOTED.lock().map(|n| n.iter().cloned().collect()).unwrap_or_default()
}

fn note(checkouts: Vec<PathBuf>) {
    if let Ok(mut noted) = NOTED.lock() {
        noted.extend(checkouts);
    }
}

fn checkouts_at(record: &Path, binds: &[Bind]) -> Vec<PathBuf> {
    let Ok(record) = Record::load_at(record) else { return Vec::new() };
    binds.iter().filter_map(|b| b.base.canonicalize().ok()).filter_map(|base| record.keyed(&base)).collect()
}

#[cfg(unix)]
fn networks(record: &Path, github: &Github, now: u64) -> Box<dyn Networks> {
    Box::new(lookup::Lookups::live(record.with_file_name(LOOKUPS), github, now))
}

#[cfg(not(unix))]
fn networks(_: &Path, github: &Github, _: u64) -> Box<dyn Networks> {
    Box::new(lookup::Offline { fence: github.repos.iter().cloned().collect() })
}

pub(crate) fn guard_instance(key: &str, inst: &Instance) {
    let resolved = inst.config_dir.as_deref().and_then(|dir| Config::load(dir).and_then(|c| c.resolve_sandbox(&inst.sandbox)).ok());
    let props = resolved.as_ref().map(|r| &r.properties);
    let github = Github::of(&inst.github_repos, props.and_then(|p| p.access.as_ref()), inst.profile.as_deref());
    guard(key, &inst.instance_id, &binds_with(inst, props), &github, hooks::of_instance(inst).as_ref());
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Fetcher {
    pub instance: String,
    pub github: Github,
    pub binds: Vec<(PathBuf, bool)>,
}

impl Fetcher {
    pub(crate) fn of_instance(key: &str, inst: &Instance) -> Fetcher {
        let resolved = inst.config_dir.as_deref().and_then(|dir| Config::load(dir).and_then(|c| c.resolve_sandbox(&inst.sandbox)).ok());
        let props = resolved.as_ref().map(|r| &r.properties);
        let github = Github::of(&inst.github_repos, props.and_then(|p| p.access.as_ref()), inst.profile.as_deref());
        let binds = binds_with(inst, props).into_iter().map(|b| (b.base.to_path_buf(), b.off)).collect();
        Fetcher { instance: key.to_string(), github, binds }
    }
}

pub(crate) fn origin_trusted(repo: &Path, common: &Path, url: &str, by: &Fetcher) -> bool {
    let Ok((record, _)) = paths() else { return false };
    let others = if by.binds.iter().any(|(_, off)| *off) { binders(&by.instance) } else { Some(Vec::new()) };
    let net = networks(&record, &by.github, Instance::now());
    origin_trusted_at(&record, repo, common, url, &by.binds, others.as_deref(), &*net)
}

fn origin_trusted_at(
    record: &Path,
    repo: &Path,
    common: &Path,
    url: &str,
    own: &[(PathBuf, bool)],
    others: Option<&[(PathBuf, bool)]>,
    net: &dyn Networks,
) -> bool {
    let (Ok(record), Ok(base)) = (Record::load_at(record), repo.canonicalize()) else { return false };
    if record.keyed(&base).is_some_and(|held| held != common) {
        return false;
    }
    let Some(held) = record.checkouts.get(&key(common)) else { return true };
    let binds_it = |b: &PathBuf| b.canonicalize().ok().is_some_and(|b| record.keyed(&b).as_deref() == Some(common));
    if own.iter().any(|(b, _)| binds_it(b)) && others_off(&record, common, Some(own)) && others_off(&record, common, others) {
        return true;
    }
    let mut scope = Scope { clone: held.clone, ..new_scope(common) };
    for base in held.bases.keys() {
        add_bind(&mut scope, Path::new(base), None);
    }
    net.at(common);
    checks::origin_passes(&scope, held, net, url)
}

pub(crate) fn binds_checkout(inst: &Instance) -> bool {
    let mut bases = std::iter::once(&inst.base_folder).chain(inst.folders.iter().map(|f| &f.base));
    bases.any(|base| base.is_absolute() && base.join(".git").symlink_metadata().is_ok())
}

#[derive(Debug, Default)]
pub(crate) struct Guarded {
    pub tells: Vec<String>,
    pub acted: Vec<Acted>,
    pub watch: Watch,
}

pub(crate) fn watch_pass(
    key: &str,
    state: &State,
    running: &[String],
    held: &mut Held,
    deep: bool,
    stop: &dyn Fn() -> bool,
) -> Guarded {
    let Some(inst) = state.instances.get(key) else { return Guarded::default() };
    let resolved = inst.config_dir.as_deref().and_then(|dir| Config::load(dir).and_then(|c| c.resolve_sandbox(&inst.sandbox)).ok());
    let props = resolved.as_ref().map(|r| &r.properties);
    let github = Github::of(&inst.github_repos, props.and_then(|p| p.access.as_ref()), inst.profile.as_deref());
    let own = binds_with(inst, props);
    for base in own.iter().filter_map(|b| b.base.canonicalize().ok()) {
        held.hold(&base);
    }
    let others = match own.iter().any(|b| b.off) {
        true => binding(key, state, Some(running), |i| binds(i).into_iter().map(|b| (b.base.to_path_buf(), b.off)).collect()),
        false => Vec::new(),
    };
    let now = Instance::now();
    let sandbox = hooks::of_instance(inst);
    let watching = Watching { held, deep, stop };
    match paths() {
        Ok((record, dir)) => {
            let net = networks(&record, &github, now);
            let who = Who { instance: key, owner: &inst.instance_id };
            guard_core(&record, &dir, who, &own, Some(&others), now, fs::PASS_BUDGET, &*net, sandbox.as_ref(), Some(watching), false)
        }
        Err(e) => Guarded { tells: vec![format!("git guard: {e:#}")], ..Guarded::default() },
    }
}

pub(crate) struct After {
    instance: String,
    owner: String,
    binds: Vec<(PathBuf, Option<PathBuf>, bool)>,
    github: Github,
    sandbox: Option<hooks::Sandbox>,
}

impl After {
    pub(crate) fn new(instance: &str, owner: &str, binds: &[Bind], github: &Github, sandbox: Option<&hooks::Sandbox>) -> After {
        let binds = binds.iter().map(|b| (b.base.to_path_buf(), b.worktree.map(Path::to_path_buf), b.off)).collect();
        let sandbox = sandbox.map(|s| hooks::Sandbox { created: true, ..s.clone() });
        After { instance: instance.to_string(), owner: owner.to_string(), binds, github: github.clone(), sandbox }
    }
}

impl Drop for After {
    fn drop(&mut self) {
        let binds: Vec<_> =
            self.binds.iter().map(|(base, wt, off)| Bind { base, worktree: wt.as_deref(), off: *off }).collect();
        guard(&self.instance, &self.owner, &binds, &self.github, self.sandbox.as_ref());
    }
}

fn record_at(path: &Path, binds: &[Bind], now: u64) -> Result<Vec<String>> {
    Record::update_at(path, |record| {
        let mut warnings = Vec::new();
        let mut fresh: BTreeMap<PathBuf, (Scope, BTreeMap<String, Base>)> = BTreeMap::new();
        for bind in binds {
            let Ok(base) = bind.base.canonicalize() else { continue };
            if record.keyed(&base).is_some() {
                continue;
            }
            let (common, root) = match first_root(&base) {
                Ok(Some(found)) => found,
                Ok(None) => {
                    record.absent.insert(key(&base), checks::first_absent(&absent_scope(&base), now));
                    continue;
                }
                Err(why) => {
                    warnings.push(format!("git guard: not recording `{}`: {why}", base.display()));
                    continue;
                }
            };
            if let Some(held) = record.checkouts.get_mut(&key(&common)) {
                held.bases.insert(key(&base), root);
                continue;
            }
            let (scope, bases) = fresh.entry(common.clone()).or_insert_with(|| (new_scope(&common), BTreeMap::new()));
            add_bind(scope, &base, bind.worktree);
            bases.insert(key(&base), root);
        }
        for (common, (scope, bases)) in fresh {
            record.checkouts.insert(key(&common), checks::first_record(&scope, bases, now));
        }
        warnings
    })
}

fn first_root(base: &Path) -> std::result::Result<Option<(PathBuf, Base)>, String> {
    let dotgit = base.join(".git");
    let meta = match dotgit.symlink_metadata() {
        Ok(meta) => meta,
        Err(_) => return Ok(None),
    };
    if meta.is_dir() {
        let common = dotgit.canonicalize().map_err(|e| format!("cannot resolve its .git: {e}"))?;
        return Ok(Some((common, Base::default())));
    }
    if meta.is_symlink() {
        return Err(".git is a symlink".into());
    }
    let bytes = crate::commands::run::git::read_regular(&dotgit).map_err(|e| format!("cannot read its .git: {e}"))?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let target = checks::gitfile_points(&dotgit, &bytes).ok_or("its .git names no git dir")?;
    let root = Base { gitfile: Some(content) };
    match target.parent().filter(|p| p.file_name().is_some_and(|n| n == "worktrees")) {
        Some(worktrees) => {
            let common = worktrees.parent().unwrap_or(worktrees).to_path_buf();
            let resolves = crate::commands::run::git::resolves_to;
            if resolves(&target, "commondir", &common) && resolves(&target, "gitdir", &dotgit) {
                Ok(Some((common, root)))
            } else {
                Err(format!("its .git names {}, a worktree admin dir that doesn't name it back", target.display()))
            }
        }
        None if target.join("HEAD").symlink_metadata().is_ok() => Ok(Some((target, root))),
        None => Err(format!("its .git names {}, which is not a git dir", target.display())),
    }
}

fn new_scope(common: &Path) -> Scope {
    Scope { common: common.to_path_buf(), roots: vec![common.to_path_buf()], ..Scope::default() }
}

fn absent_scope(base: &Path) -> Scope {
    let at = vec![base.to_path_buf()];
    Scope { common: base.to_path_buf(), roots: at.clone(), trees: at, absent: true, ..Scope::default() }
}

fn add_bind(scope: &mut Scope, base: &Path, worktree: Option<&Path>) {
    let add = |list: &mut Vec<PathBuf>, path: PathBuf| {
        if !list.contains(&path) {
            list.push(path);
        }
    };
    add(&mut scope.roots, base.to_path_buf());
    add(&mut scope.bases, base.to_path_buf());
    match worktree.map(Path::canonicalize) {
        Some(Ok(wt)) => {
            add(&mut scope.roots, wt.clone());
            add(&mut scope.gitfiles, wt.join(".git"));
            add(&mut scope.trees, wt);
        }
        Some(Err(_)) => {}
        None => add(&mut scope.trees, base.to_path_buf()),
    }
}

#[cfg(test)]
pub(crate) fn record_for_tests(record: &Path, binds: &[Bind]) -> Vec<String> {
    record_at(record, binds, 1).unwrap()
}

#[cfg(test)]
pub(crate) fn origin_trusted_for_tests(
    record: &Path,
    repo: &Path,
    common: &Path,
    url: &str,
    own: &[(PathBuf, bool)],
    others: Option<&[(PathBuf, bool)]>,
    fence: &[&str],
) -> bool {
    let net = lookup::Offline { fence: fence.iter().map(|r| r.to_string()).collect() };
    origin_trusted_at(record, repo, common, url, own, others, &net)
}

#[cfg(test)]
pub(crate) fn watch_pass_at(record: &Path, dir: &Path, instance: &str, binds: &[Bind], held: &mut Held, deep: bool) -> Guarded {
    for base in binds.iter().filter_map(|b| b.base.canonicalize().ok()) {
        held.hold(&base);
    }
    let watching = Some(Watching { held, deep, stop: &|| false });
    let owner = format!("{instance}-id");
    let who = Who { instance, owner: &owner };
    guard_core(record, dir, who, binds, Some(&[]), 3, fs::PASS_BUDGET, &lookup::Offline::default(), None, watching, false)
}

#[cfg(test)]
fn guard_at(record: &Path, dir: &Path, instance: &str, binds: &[Bind], now: u64) -> Vec<String> {
    guard_among(record, dir, instance, binds, Some(&[]), now, &lookup::Offline::default())
}

#[cfg(test)]
fn guard_among(
    record: &Path,
    dir: &Path,
    instance: &str,
    binds: &[Bind],
    others: Option<&[(PathBuf, bool)]>,
    now: u64,
    net: &dyn Networks,
) -> Vec<String> {
    guard_within(record, dir, instance, binds, others, now, fs::PASS_BUDGET, net, None)
}

#[cfg(test)]
#[allow(clippy::too_many_arguments, reason = "the guard's inputs, each injected by its tests")]
fn guard_within(
    record: &Path,
    dir: &Path,
    instance: &str,
    binds: &[Bind],
    others: Option<&[(PathBuf, bool)]>,
    now: u64,
    reads: u64,
    net: &dyn Networks,
    sandbox: Option<&hooks::Sandbox>,
) -> Vec<String> {
    let owner = format!("{instance}-id");
    guard_core(record, dir, Who { instance, owner: &owner }, binds, others, now, reads, net, sandbox, None, false).tells
}

#[allow(clippy::too_many_arguments, reason = "the guard's inputs, each injected by its tests")]
fn guard_core(
    record: &Path,
    dir: &Path,
    who: Who,
    binds: &[Bind],
    others: Option<&[(PathBuf, bool)]>,
    now: u64,
    reads: u64,
    net: &dyn Networks,
    sandbox: Option<&hooks::Sandbox>,
    watching: Option<Watching>,
    asking: bool,
) -> Guarded {
    let inbox = asks::inbox(record);
    let guarded = Record::update_at(record, |record| {
        let (scopes, tells) = scopes(binds, record);
        let mut out = Guarded { tells, ..Guarded::default() };
        for (scope, off) in &scopes {
            if watching.is_some_and(|w| w.stopping()) {
                break;
            }
            if *off && others_off(record, &scope.common, others) {
                out.watch.extend(Watch::roots(scope));
                continue;
            }
            let held = if scope.absent { &record.absent } else { &record.checkouts };
            let Some(held) = held.get(&key(&scope.common)) else { continue };
            net.at(&scope.common);
            let copies = fs::Budget::new(fs::COPY_BUDGET);
            let ctx = acts::Ctx {
                record: held,
                dir: &dir.join(checkout_name(&scope.common)),
                instance: who.instance,
                owner: who.owner,
                now,
                budget: &copies,
                net,
                sandbox,
                held: watching.map(|w| w.held),
                asking,
            };
            let mut pass = checks::pass_moving(scope, held, &fs::Budget::new(reads), net, false, sandbox, watching);
            let later = pass.deferred;
            out.watch.extend(std::mem::take(&mut pass.watch));
            let mut told = acts::apply_noting(&ctx, scope, pass, &mut out.acted);
            if later && !watching.is_some_and(|w| w.stopping()) {
                let mut pass = checks::pass_moving(scope, held, &fs::Budget::new(reads), net, true, sandbox, watching);
                out.watch.extend(std::mem::take(&mut pass.watch));
                for tell in acts::apply_noting(&ctx, scope, pass, &mut out.acted) {
                    if !told.contains(&tell) {
                        told.push(tell);
                    }
                }
            }
            out.tells.extend(told);
        }
        out.tells.extend(net.save().map(|why| format!("git guard: {why}")));
        if out.acted.iter().any(|a| a.id.is_some()) {
            out.tells.extend(asks::sync(&inbox, dir, who.owner));
        }
        out
    });
    guarded.unwrap_or_else(|e| Guarded { tells: vec![format!("git guard: {e:#}")], ..Guarded::default() })
}

fn checkout_name(common: &Path) -> String {
    let named = if common.file_name().is_some_and(|n| n == ".git") { common.parent().unwrap_or(common) } else { common };
    let base = named.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let hash = crate::config::short_hash(&common.to_string_lossy());
    format!("{base}-{}", &hash[..8])
}

fn others_off(record: &Record, common: &Path, others: Option<&[(PathBuf, bool)]>) -> bool {
    let Some(others) = others else { return false };
    let binding = |base: &PathBuf| base.canonicalize().ok().is_some_and(|b| record.keyed(&b).as_deref() == Some(common));
    others.iter().filter(|(base, _)| binding(base)).all(|(_, off)| *off)
}

fn scopes(binds: &[Bind], record: &Record) -> (Vec<(Scope, bool)>, Vec<String>) {
    let mut scopes: BTreeMap<PathBuf, (Scope, bool)> = BTreeMap::new();
    let mut warnings = Vec::new();
    for bind in binds {
        let Ok(base) = bind.base.canonicalize() else { continue };
        if record.absent.contains_key(&key(&base)) {
            let (_, off) = scopes.entry(base.clone()).or_insert_with(|| (absent_scope(&base), true));
            *off &= bind.off;
            continue;
        }
        let Some(common) = record.holder(&base).map(PathBuf::from) else {
            if base.join(".git").symlink_metadata().is_ok() {
                warnings.push(format!("git guard: `{}` has no record yet, so it isn't checked", base.display()));
            }
            continue;
        };
        let clone = record.checkouts.get(&key(&common)).is_some_and(|c| c.clone);
        let (scope, off) = scopes.entry(common.clone()).or_insert_with(|| (Scope { clone, ..new_scope(&common) }, true));
        add_bind(scope, &base, bind.worktree);
        *off &= bind.off;
    }
    (scopes.into_values().collect(), warnings)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) fn ask_for_tests(m: &Manifest) -> crate::inbox::GuardAsk {
    asks::ask(m, Path::new("/d/G-1"))
}
