//! The host's record of the per-instance bind dirs `run` created
//! (`bind-dirs.toml` beside `state.toml`), so `gc` can reap one whose
//! instance left `state.toml` without `rm` deleting it
//! (docs/architecture/instances/decisions.md#per-instance-bind-dirs). It
//! lives in the data dir, never under `shared-volumes/`, which containers
//! may write. `run` adds an entry with every dir it records in
//! `Instance.bind_dirs`; an entry is forgotten only while its dir is gone,
//! or dropped by `gc` once its dir can never be reaped safely.
//! Changes are locked read-modify-writes, as for `state.toml`.

use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::state::State;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub root: PathBuf,
    pub instance: String,
    pub instance_id: String,
    pub path: PathBuf,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Record {
    #[serde(default, rename = "dir")]
    pub entries: Vec<Entry>,
}

impl Record {
    pub fn path() -> Result<PathBuf> {
        Ok(State::path()?.with_file_name("bind-dirs.toml"))
    }

    pub(crate) fn load_at(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => toml::from_str(&contents).with_context(|| format!("invalid bind-dir record {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub(crate) fn update_at<T>(path: &Path, f: impl FnOnce(&mut Record) -> T) -> Result<T> {
        let dir = path.parent().context("bind-dir record path has no parent")?;
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let lock_path = path.with_file_name("bind-dirs.lock");
        let _lock = File::options()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .and_then(|file| file.lock().map(|()| file))
            .with_context(|| format!("cannot lock {}", lock_path.display()))?;
        let mut record = Self::load_at(path)?;
        let before = toml::to_string_pretty(&record).context("cannot serialize the bind-dir record")?;
        let out = f(&mut record);
        let after = toml::to_string_pretty(&record).context("cannot serialize the bind-dir record")?;
        if after != before {
            let tmp = path.with_file_name(format!(".bind-dirs.toml.{}.tmp", std::process::id()));
            std::fs::write(&tmp, after).with_context(|| format!("cannot write {}", tmp.display()))?;
            std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))?;
        }
        Ok(out)
    }
}

pub(crate) fn add_at(path: &Path, root: &Path, instance: &str, instance_id: &str, dirs: &[PathBuf]) -> Result<()> {
    if dirs.is_empty() {
        return Ok(());
    }
    Record::update_at(path, |record| {
        record.entries.retain(|e| !dirs.contains(&e.path));
        record.entries.extend(dirs.iter().map(|dir| Entry {
            root: root.to_path_buf(),
            instance: instance.to_string(),
            instance_id: instance_id.to_string(),
            path: dir.clone(),
        }));
    })
}

pub(crate) fn forget_at(path: &Path, gone: &[PathBuf]) -> Result<()> {
    if gone.is_empty() {
        return Ok(());
    }
    Record::update_at(path, |record| {
        record.entries.retain(|e| !gone.contains(&e.path) || std::fs::symlink_metadata(&e.path).is_ok())
    })
}

pub(crate) fn drop_at(path: &Path, refused: &[PathBuf]) -> Result<()> {
    if refused.is_empty() {
        return Ok(());
    }
    Record::update_at(path, |record| record.entries.retain(|e| !refused.contains(&e.path)))
}

pub(crate) fn orphaned(entry: &Entry, state: &State) -> bool {
    !state.instances.iter().any(|(key, i)| {
        key == &entry.instance || i.instance_id == entry.instance_id || i.bind_dirs.contains(&entry.path)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instance(id: &str, bind_dirs: &[&str]) -> crate::state::Instance {
        let mut i: crate::state::Instance = toml::from_str(&format!(
            "sandbox = \"web\"\ninstance_id = \"{id}\"\ncontainer = \"devsandbox-{id}\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n"
        ))
        .unwrap();
        i.bind_dirs = bind_dirs.iter().map(PathBuf::from).collect();
        i
    }

    #[test]
    fn add_replaces_an_entry_for_the_same_dir_and_forget_drops_only_what_is_gone() {
        let dir = std::env::temp_dir().join(format!("devsandbox-bind-record-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("bind-dirs.toml");
        add_at(&path, Path::new("/cfg"), "web", "web", &[]).unwrap();
        assert!(!path.exists(), "nothing recorded, no file");
        let (a, b) = (PathBuf::from("/cfg/shared-volumes/claude/web"), PathBuf::from("/cfg/shared-volumes/x/web"));
        add_at(&path, Path::new("/cfg"), "web", "web", &[a.clone(), b.clone()]).unwrap();
        add_at(&path, Path::new("/cfg"), "web-2", "web", std::slice::from_ref(&a)).unwrap();
        let entries = Record::load_at(&path).unwrap().entries;
        assert_eq!(entries.len(), 2);
        assert_eq!(entries.iter().find(|e| e.path == a).unwrap().instance, "web-2");
        forget_at(&path, &[b]).unwrap();
        let entries = Record::load_at(&path).unwrap().entries;
        assert_eq!(entries.iter().map(|e| &e.path).collect::<Vec<_>>(), [&a]);
        assert_eq!(entries[0].root, Path::new("/cfg"));
        add_at(&path, Path::new("/cfg"), "web", "web", std::slice::from_ref(&dir)).unwrap();
        forget_at(&path, std::slice::from_ref(&dir)).unwrap();
        assert!(Record::load_at(&path).unwrap().entries.iter().any(|e| e.path == dir), "re-created meanwhile");
        drop_at(&path, std::slice::from_ref(&dir)).unwrap();
        assert!(Record::load_at(&path).unwrap().entries.iter().all(|e| e.path != dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_is_orphaned_only_when_no_instance_could_mount_its_dir() {
        let entry = Entry {
            root: "/cfg".into(),
            instance: "web".into(),
            instance_id: "web-id".into(),
            path: "/cfg/shared-volumes/claude/web-id".into(),
        };
        let mut state = State::default();
        assert!(orphaned(&entry, &state));
        state.instances.insert("other".into(), instance("other", &["/cfg/shared-volumes/claude/other"]));
        assert!(orphaned(&entry, &state));
        state.instances.insert("renamed".into(), instance("renamed", &["/cfg/shared-volumes/claude/web-id"]));
        assert!(!orphaned(&entry, &state), "held by an instance's bind_dirs");
        state.instances.remove("renamed");
        state.instances.insert("web".into(), instance("web-2", &[]));
        assert!(!orphaned(&entry, &state), "the state key is taken again");
        state.instances.remove("web");
        state.instances.insert("again".into(), instance("web-id", &[]));
        assert!(!orphaned(&entry, &state), "the id is taken again, its mount names the dir");
    }
}
