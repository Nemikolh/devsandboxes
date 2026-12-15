use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::acts::{Answer, Manifest, ITEM, LAST, MANIFEST};
use super::checks::{hash, Back, ConfigFile, Flag, Item};
use super::fs::{content_of, put_back_item, replace, restore_item, Budget, Content, Kind, Tree, MAX_ITEM};
use super::hooks::{hooks_path_config, with_hooks_path, KEY};
use super::record::Record;

pub(crate) struct Listed {
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl Listed {
    pub(crate) fn kept(&self) -> Option<PathBuf> {
        (self.manifest.removed.is_none() && !self.manifest.moved).then(|| self.dir.join(ITEM))
    }
}

pub(crate) fn list() -> Result<(Vec<Listed>, Vec<String>)> {
    let (_, dir) = super::paths()?;
    list_at(&dir)
}

pub(crate) fn keep(id: &str) -> Result<Kept> {
    let (record, dir) = super::paths()?;
    keep_at(&record, &dir, id)
}

pub(crate) fn still_set_aside(id: &str) -> bool {
    let Ok((_, dir)) = super::paths() else { return false };
    let manifest = locate(&dir, id).ok().flatten().and_then(|at| read_manifest(&at).ok());
    manifest.is_some_and(|m| m.answer != Some(Answer::Kept))
}

pub(crate) fn dismiss(id: &str) -> Result<Dismissed> {
    let (record, dir) = super::paths()?;
    dismiss_at(&record, &dir, id)
}

#[derive(Debug)]
pub(crate) struct Dismissed {
    pub manifest: Manifest,
    pub inbox: Option<String>,
}

pub(super) fn dismiss_at(record: &Path, dir: &Path, id: &str) -> Result<Dismissed> {
    let inbox = super::asks::inbox(record);
    Record::update_at(record, |_| {
        let Some(at) = locate(dir, id)? else { return Err(gone_locked(&inbox, dir, id)) };
        let mut manifest = read_manifest(&at)?;
        if manifest.answer == Some(Answer::Kept) {
            let also = super::asks::answered(&inbox, dir, &manifest, Answer::Kept).map(|w| format!(" ({w})")).unwrap_or_default();
            bail!("{id} is kept already: you said you made this change{also}");
        }
        manifest.answer = Some(Answer::Dismissed);
        write_manifest(&at, &manifest)?;
        let warning = super::asks::answered(&inbox, dir, &manifest, Answer::Dismissed);
        Ok(Dismissed { manifest, inbox: warning })
    })?
}

pub(super) fn list_at(dir: &Path) -> Result<(Vec<Listed>, Vec<String>)> {
    let (mut out, mut warnings) = (Vec::new(), Vec::new());
    for checkout in subdirs(dir)? {
        for at in subdirs(&checkout)?.into_iter().filter(|d| d.file_name().is_some_and(|n| n != LAST)) {
            match read_manifest(&at) {
                Ok(manifest) => out.push(Listed { dir: at, manifest }),
                Err(e) => warnings.push(format!("{e:#}")),
            }
        }
    }
    out.sort_by(|a, b| (&b.manifest.time, &b.manifest.id).cmp(&(&a.manifest.time, &a.manifest.id)));
    Ok((out, warnings))
}

fn subdirs(dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("cannot list {}", dir.display())),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            out.push(entry.path());
        }
    }
    out.sort();
    Ok(out)
}

fn read_manifest(at: &Path) -> Result<Manifest> {
    let path = at.join(MANIFEST);
    let text = std::fs::read_to_string(&path).with_context(|| format!("cannot read {}", path.display()))?;
    toml::from_str(&text).with_context(|| format!("cannot parse {}", path.display()))
}

fn write_manifest(at: &Path, manifest: &Manifest) -> Result<()> {
    let path = at.join(MANIFEST);
    let text = toml::to_string_pretty(manifest).context("cannot serialize the set-aside manifest")?;
    let tmp = at.join(format!(".{MANIFEST}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, text).with_context(|| format!("cannot write {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("cannot write {}", path.display()))
}

fn locate(dir: &Path, id: &str) -> Result<Option<PathBuf>> {
    let well_formed = id.strip_prefix("G-").is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()));
    if well_formed {
        for checkout in subdirs(dir)? {
            let at = checkout.join(id);
            if at.join(MANIFEST).is_file() {
                return Ok(Some(at));
            }
        }
    }
    Ok(None)
}

fn gone(id: &str) -> String {
    format!("no set-aside item `{id}`; `devsandbox guard ls` lists them")
}

fn gone_locked(inbox: &Path, dir: &Path, id: &str) -> anyhow::Error {
    let also = super::asks::gone(inbox, dir, id).map(|w| format!(" ({w})")).unwrap_or_default();
    anyhow::anyhow!("{}{also}", gone(id))
}

pub(crate) struct Kept {
    pub manifest: Manifest,
    pub restored: bool,
    pub by_hand: Option<PathBuf>,
    pub held: Vec<Flag>,
    pub unheld: Vec<Flag>,
    pub inbox: Option<String>,
}

type Restored = (bool, Vec<Flag>, Vec<Flag>, Option<String>);

pub(super) fn keep_at(record: &Path, dir: &Path, id: &str) -> Result<Kept> {
    let inbox = super::asks::inbox(record);
    let Some(at) = locate(dir, id)? else {
        return Err(Record::update_at(record, |_| gone_locked(&inbox, dir, id))?);
    };
    let manifest = read_manifest(&at)?;
    let item = at.join(ITEM);
    let rel = manifest.path.strip_prefix(&manifest.root).ok().and_then(Path::to_str).filter(|r| !r.is_empty());
    let rel = rel.with_context(|| format!("{} is not below {}", manifest.path.display(), manifest.root.display()))?;
    let present = item.symlink_metadata().is_ok();
    let (restored, held, unheld, warning) = Record::update_at(record, |r| -> Result<Restored> {
        let checkout = r
            .held_mut(&manifest.checkout)
            .with_context(|| format!("the git guard has no record of {}", manifest.checkout.display()))?;
        let content = match &manifest.item_hash {
            Some(want) if present => Some(verified(&item, want, manifest.item_mode)?),
            _ => None,
        };
        let roots = [manifest.root.clone()];
        let tree = Tree { roots: &roots, budget: &Budget::new(MAX_ITEM) };
        let key_back = match manifest.moved {
            true => {
                key_back(&tree, &manifest, rel).with_context(|| format!("cannot put it back in {}", manifest.path.display()))?;
                true
            }
            false => false,
        };
        if let Some(content) = &content {
            let replace = vacant(&tree, &manifest, &item)?;
            restore_item(&manifest.root, rel, content, replace)
                .with_context(|| format!("cannot put {} back at {}", item.display(), manifest.path.display()))?;
        }
        let stat = content.as_ref().and_then(|_| tree.identity(&manifest.path));
        let flags = kept(&manifest.findings, content.as_ref().and_then(Content::bytes), stat);
        checkout.hold(&[Item {
            path: manifest.path.clone(),
            flags: flags.clone(),
            back: Back::Nothing,
            hint: None,
            config: ConfigFile::Not,
        }]);
        let (mut held, mut unheld) = (Vec::new(), Vec::new());
        for (found, kept) in manifest.findings.iter().zip(&flags) {
            let list = if checkout.holds(&manifest.path, kept) { &mut held } else { &mut unheld };
            list.push(found.clone());
        }
        let restored = content.is_some() || key_back;
        match present && !restored {
            false => std::fs::remove_dir_all(&at).with_context(|| format!("cannot remove {}", at.display()))?,
            true => write_manifest(&at, &Manifest { answer: Some(Answer::Kept), ..manifest.clone() })?,
        }
        let warning = super::asks::answered(&inbox, dir, &manifest, Answer::Kept);
        Ok((restored, held, unheld, warning))
    })??;
    let by_hand = (present && !restored).then(|| item.clone());
    Ok(Kept { manifest, restored, by_hand, held, unheld, inbox: warning })
}

fn key_back(tree: &Tree, manifest: &Manifest, rel: &str) -> Result<()> {
    let mut values = manifest.findings.iter().filter_map(|f| match f {
        Flag::Key { key, value: Some(value) } if key == KEY => Some(value),
        _ => None,
    });
    let Some(value) = values.next_back() else { return Ok(()) };
    match tree.read(&manifest.path, crate::commands::run::git::MAX_CONFIG) {
        Ok((bytes, mode)) => {
            let text = String::from_utf8(bytes).context("not UTF-8")?;
            replace(&manifest.root, rel, with_hooks_path(&text, value).as_bytes(), mode)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            put_back_item(&manifest.root, rel, hooks_path_config(value).as_bytes(), 0o644).map(drop)
        }
        Err(e) => Err(e.into()),
    }
}

fn verified(item: &Path, want: &str, mode: Option<u32>) -> Result<Content> {
    match content_of(item).filter(|c| c.hash() == want) {
        Some(Content::File(bytes, _)) => Ok(Content::File(bytes, mode.unwrap_or(0o644))),
        Some(link) => Ok(link),
        None => bail!(
            "not putting {} back: it changed since the git guard set it aside, so its findings no longer list \
             what it holds; review it and move it by hand",
            item.display()
        ),
    }
}

fn vacant(tree: &Tree, manifest: &Manifest, item: &Path) -> Result<bool> {
    let refuse = || {
        anyhow::anyhow!(
            "not putting {} back: {} no longer holds what the git guard put there (it may hold your edit); \
             compare the two and move it by hand",
            item.display(),
            manifest.path.display()
        )
    };
    match tree.kind(&manifest.path) {
        Kind::Missing => Ok(false),
        Kind::File => match (tree.read(&manifest.path, MAX_ITEM), &manifest.put_back_hash) {
            (Ok((bytes, _)), Some(want)) if hash(&bytes) == *want => Ok(true),
            _ => Err(refuse()),
        },
        _ => Err(refuse()),
    }
}

fn kept(flags: &[Flag], item: Option<&[u8]>, stat: Option<String>) -> Vec<Flag> {
    flags
        .iter()
        .map(|f| match f {
            Flag::New { what } | Flag::File { what, .. } => match (item, &stat) {
                (Some(bytes), _) => Flag::File { what: what.clone(), hash: hash(bytes) },
                (None, Some(_)) => Flag::Odd { why: what.clone(), stat: stat.clone() },
                (None, None) => f.clone(),
            },
            Flag::Unreadable { why, .. } => Flag::Unreadable { why: why.clone(), stat: stat.clone() },
            Flag::Odd { why, .. } => Flag::Odd { why: why.clone(), stat: stat.clone() },
            Flag::Index { why, .. } => Flag::Index { why: why.clone(), stat: stat.clone() },
            f => f.clone(),
        })
        .collect()
}
