//! The git guard (docs/architecture/instances/mounts-and-state.md, *Git
//! guard*): a sandbox binds the user's checkout read-write, `.git`
//! included, so code in it can plant what the user's own git on the host
//! runs, or point it at another repo. At `run`, `start`, `stop` and `rm` the
//! guard checks every checkout an instance binds and sets aside what the
//! record of its first `run` doesn't hold, putting back the last good copy
//! where one is kept.
//!
//! Best effort: an error warns and never fails the command, and only the
//! paths [`checks`] lists are closed. The record (`git-guard.toml`) is
//! written once per bound base, at its first `run`, so what was there before
//! any sandbox is the user's; it keeps which common dir that base's `.git`
//! named, and the guard never takes a common dir from the current `.git`,
//! which the sandbox can rewrite. Every file it reads or moves under a bound
//! path goes through handles that never follow a symlink ([`fs`]). Set-aside
//! items are never deleted unless too big to copy. The record, the last
//! good copies and the set-aside items live in the data dir, which
//! `key_guard` keeps out of every container.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::state::{Instance, State};

mod acts;
mod checks;
mod fs;
mod record;

use checks::Scope;
use record::{key, Base, Record};

pub(crate) const RECORD: &str = "git-guard.toml";
pub(crate) const LOCK: &str = "git-guard.lock";
pub(crate) const DIR: &str = "git-guard";

pub(crate) fn guarded(data: &Path) -> ([PathBuf; 2], PathBuf) {
    ([data.join(RECORD), data.join(LOCK)], data.join(DIR))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Bind<'a> {
    pub base: &'a Path,
    pub worktree: Option<&'a Path>,
}

pub(crate) fn binds(inst: &Instance) -> Vec<Bind<'_>> {
    std::iter::once(Bind { base: &inst.base_folder, worktree: inst.worktree.as_deref() })
        .chain(inst.folders.iter().map(|f| Bind { base: &f.base, worktree: f.worktree.as_deref() }))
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

pub(crate) fn guard(instance: &str, binds: &[Bind]) {
    let tells = match paths() {
        Ok((record, dir)) => guard_at(&record, &dir, instance, binds, Instance::now()),
        Err(e) => vec![format!("git guard: {e:#}")],
    };
    tells.into_iter().for_each(warn);
}

pub(crate) fn guard_instance(key: &str, inst: &Instance) {
    guard(key, &binds(inst));
}

pub(crate) struct After {
    instance: String,
    binds: Vec<(PathBuf, Option<PathBuf>)>,
}

impl After {
    pub(crate) fn new(instance: &str, binds: &[Bind]) -> After {
        let binds = binds.iter().map(|b| (b.base.to_path_buf(), b.worktree.map(Path::to_path_buf))).collect();
        After { instance: instance.to_string(), binds }
    }
}

impl Drop for After {
    fn drop(&mut self) {
        let binds: Vec<_> = self.binds.iter().map(|(base, wt)| Bind { base, worktree: wt.as_deref() }).collect();
        guard(&self.instance, &binds);
    }
}

fn record_at(path: &Path, binds: &[Bind], now: u64) -> Result<Vec<String>> {
    Record::update_at(path, |record| {
        let mut warnings = Vec::new();
        let mut fresh: BTreeMap<PathBuf, (Scope, BTreeMap<String, Base>)> = BTreeMap::new();
        for bind in binds {
            let Ok(base) = bind.base.canonicalize() else { continue };
            if record.holder(&base).is_some() {
                continue;
            }
            let (common, root) = match first_root(&base) {
                Ok(Some(found)) => found,
                Ok(None) => continue,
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

fn guard_at(record: &Path, dir: &Path, instance: &str, binds: &[Bind], now: u64) -> Vec<String> {
    guard_within(record, dir, instance, binds, now, fs::PASS_BUDGET)
}

fn guard_within(record: &Path, dir: &Path, instance: &str, binds: &[Bind], now: u64, reads: u64) -> Vec<String> {
    let acted = Record::update_at(record, |record| {
        let (scopes, mut tells) = scopes(binds, record);
        for scope in &scopes {
            let Some(held) = record.checkouts.get(&key(&scope.common)) else { continue };
            let pass = checks::pass_within(scope, held, &fs::Budget::new(reads));
            let copies = fs::Budget::new(fs::COPY_BUDGET);
            let ctx = acts::Ctx { dir: &dir.join(checkout_name(&scope.common)), instance, now, budget: &copies };
            tells.extend(acts::apply(&ctx, scope, pass));
        }
        tells
    });
    acted.unwrap_or_else(|e| vec![format!("git guard: {e:#}")])
}

fn checkout_name(common: &Path) -> String {
    let named = if common.file_name().is_some_and(|n| n == ".git") { common.parent().unwrap_or(common) } else { common };
    let base = named.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "root".into());
    let hash = crate::config::short_hash(&common.to_string_lossy());
    format!("{base}-{}", &hash[..8])
}

fn scopes(binds: &[Bind], record: &Record) -> (Vec<Scope>, Vec<String>) {
    let mut scopes: BTreeMap<PathBuf, Scope> = BTreeMap::new();
    let mut warnings = Vec::new();
    for bind in binds {
        let Ok(base) = bind.base.canonicalize() else { continue };
        let Some(common) = record.holder(&base).map(PathBuf::from) else {
            if base.join(".git").symlink_metadata().is_ok() {
                warnings.push(format!("git guard: `{}` has no record yet, so it isn't checked", base.display()));
            }
            continue;
        };
        let scope = scopes.entry(common.clone()).or_insert_with(|| new_scope(&common));
        add_bind(scope, &base, bind.worktree);
    }
    (scopes.into_values().collect(), warnings)
}

#[cfg(test)]
mod tests;
