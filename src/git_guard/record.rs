use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::checks::{Flag, Item};

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct Record {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub absent: BTreeMap<String, Checkout>,
    #[serde(default, rename = "checkout")]
    pub checkouts: BTreeMap<String, Checkout>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Checkout {
    #[serde(default)]
    pub recorded_at: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clone: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bases: BTreeMap<String, Base>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", rename = "key")]
    pub keys: Vec<Key>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub links: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub unread: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub worktrees: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gitfiles: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub embedded: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub nested: BTreeSet<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Base {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gitfile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Key {
    pub file: PathBuf,
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

pub(crate) fn key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Checkout {
    pub(crate) fn holds(&self, path: &Path, flag: &Flag) -> bool {
        let at = key(path);
        match flag {
            Flag::Key { key, value } => {
                self.keys.iter().any(|k| k.file == path && &k.key == key && &k.value == value)
            }
            Flag::Symlink { target } => self.links.get(&at) == Some(target),
            Flag::File { hash, .. } => self.files.get(&at) == Some(hash),
            Flag::Unreadable { stat, .. } | Flag::Odd { stat, .. } | Flag::Index { stat, .. } => {
                stat.is_some() && self.unread.get(&at) == stat.as_ref()
            }
            Flag::Gitdir { value } => path.parent().is_some_and(|admin| self.worktrees.get(&key(admin)) == Some(value)),
            Flag::Gitfile { content, .. } => self.gitfiles.get(&at) == Some(content),
            Flag::Embedded { .. } => self.embedded.contains(&at),
            Flag::Nested { .. } => self.nested.contains(&at),
            Flag::Include { file, hash, link, stat, .. } => {
                let at = key(file);
                let held = |kept: &BTreeMap<String, String>, got: &Option<String>| {
                    got.as_ref().is_none_or(|got| kept.get(&at) == Some(got))
                };
                (hash.is_some() || link.is_some() || stat.is_some())
                    && held(&self.files, hash)
                    && held(&self.links, link)
                    && held(&self.unread, stat)
            }
            Flag::Missing { .. } | Flag::New { .. } => false,
        }
    }

    pub(crate) fn holds_key(&self, file: &Path, name: &str, value: Option<&str>) -> bool {
        self.keys.iter().any(|k| k.file == file && k.key == name && k.value.as_deref() == value)
    }

    pub(crate) fn hold(&mut self, items: &[Item]) -> bool {
        let mut grew = false;
        for item in items {
            let at = key(&item.path);
            for flag in &item.flags {
                if self.holds(&item.path, flag) {
                    continue;
                }
                match flag {
                    Flag::Key { key, value } => {
                        self.keys.push(Key { file: item.path.clone(), key: key.clone(), value: value.clone() })
                    }
                    Flag::Symlink { target } => {
                        self.links.insert(at.clone(), target.clone());
                    }
                    Flag::File { hash, .. } => {
                        self.files.insert(at.clone(), hash.clone());
                    }
                    Flag::Unreadable { stat: Some(stat), .. }
                    | Flag::Odd { stat: Some(stat), .. }
                    | Flag::Index { stat: Some(stat), .. } => {
                        self.unread.insert(at.clone(), stat.clone());
                    }
                    Flag::Gitdir { value } => match item.path.parent() {
                        Some(admin) => {
                            self.worktrees.insert(key(admin), value.clone());
                        }
                        None => continue,
                    },
                    Flag::Gitfile { content, .. } => {
                        self.gitfiles.insert(at.clone(), content.clone());
                    }
                    Flag::Embedded { .. } => {
                        self.embedded.insert(at.clone());
                    }
                    Flag::Nested { .. } => {
                        self.nested.insert(at.clone());
                    }
                    Flag::Include { file, hash, link, stat, .. } if hash.is_some() || link.is_some() || stat.is_some() => {
                        let at = key(file);
                        for (kept, got) in [(&mut self.files, hash), (&mut self.links, link), (&mut self.unread, stat)] {
                            if let Some(got) = got {
                                kept.insert(at.clone(), got.clone());
                            }
                        }
                    }
                    Flag::Unreadable { stat: None, .. }
                    | Flag::Odd { stat: None, .. }
                    | Flag::Index { stat: None, .. }
                    | Flag::Include { .. } => continue,
                    Flag::Missing { .. } | Flag::New { .. } => continue,
                }
                grew = true;
            }
        }
        grew
    }
}

impl Record {
    pub(crate) fn holder(&self, base: &Path) -> Option<&str> {
        let base = key(base);
        self.checkouts.iter().find(|(_, c)| c.bases.contains_key(&base)).map(|(common, _)| common.as_str())
    }

    pub(crate) fn keyed(&self, base: &Path) -> Option<PathBuf> {
        match self.holder(base) {
            Some(common) => Some(PathBuf::from(common)),
            None => self.absent.contains_key(&key(base)).then(|| base.to_path_buf()),
        }
    }

    pub(crate) fn held_mut(&mut self, at: &Path) -> Option<&mut Checkout> {
        let at = key(at);
        if self.checkouts.contains_key(&at) { self.checkouts.get_mut(&at) } else { self.absent.get_mut(&at) }
    }

    pub(crate) fn load_at(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => toml::from_str(&contents).with_context(|| format!("invalid git guard record {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub(crate) fn update_at<T>(path: &Path, f: impl FnOnce(&mut Record) -> T) -> Result<T> {
        let dir = path.parent().context("git guard record path has no parent")?;
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let lock_path = path.with_file_name(super::LOCK);
        let _lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .and_then(|file| file.lock().map(|()| file))
            .with_context(|| format!("cannot lock {}", lock_path.display()))?;
        let mut record = Self::load_at(path)?;
        let before = toml::to_string_pretty(&record).context("cannot serialize the git guard record")?;
        let out = f(&mut record);
        let after = toml::to_string_pretty(&record).context("cannot serialize the git guard record")?;
        if after != before {
            let tmp = path.with_file_name(format!(".{}.{}.tmp", super::RECORD, std::process::id()));
            std::fs::write(&tmp, after).with_context(|| format!("cannot write {}", tmp.display()))?;
            std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
        }
        Ok(out)
    }
}
