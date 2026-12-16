//! `replaced.json`, next to `access.json`: each claim kind the broker
//! replaced a sandbox's own token for, per instance and incarnation
//! (docs/architecture/credentials/broker.md, *Replaced tokens*), so `run`,
//! `start` and `rebuild` warn that the sandbox still holds that login. No
//! token, no header: the instance id, its incarnation and the kind only.
//!
//! Written by the daemon's broker the first time it injects a replaced call
//! of a kind for an incarnation, and by `rm` and `gc` dropping an instance's
//! entries, under the sibling `replaced.lock`, temp file and rename
//! (`serve::locked_file`). A write over a file that doesn't parse replaces
//! it and hands the parse error back, for its writer to report. Kept out of
//! every container by `key_guard`.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub instance_id: String,
    pub incarnation: String,
    pub kind: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Replaced {
    pub entries: Vec<Entry>,
}

impl Replaced {
    pub fn add(&mut self, instance_id: &str, incarnation: &str, kind: &str) {
        let entry = Entry { instance_id: instance_id.to_string(), incarnation: incarnation.to_string(), kind: kind.to_string() };
        if !self.entries.contains(&entry) {
            self.entries.push(entry);
        }
    }

    pub fn kinds_of(&self, instance_id: &str, incarnation: &str) -> Vec<&str> {
        self.entries
            .iter()
            .filter(|e| e.instance_id == instance_id && e.incarnation == incarnation)
            .map(|e| e.kind.as_str())
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    version: u32,
    #[serde(default)]
    replaced: Vec<Entry>,
}

pub fn path(data: &Path) -> PathBuf {
    data.join(crate::daemon_config::REPLACED)
}

pub fn parse(text: &str) -> Result<Replaced> {
    let doc: Doc = serde_json::from_str(text)?;
    if doc.version != VERSION {
        bail!("unsupported version {} (expected {VERSION})", doc.version);
    }
    Ok(Replaced { entries: doc.replaced })
}

pub fn serialize(replaced: &Replaced) -> Result<String> {
    let doc = Doc { version: VERSION, replaced: replaced.entries.clone() };
    Ok(serde_json::to_string_pretty(&doc).context("cannot serialize replaced tokens")? + "\n")
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn invalid(path: &Path) -> String {
    format!("invalid {}", path.display())
}

pub fn load(path: &Path) -> Result<Replaced> {
    match read(path)? {
        Some(text) => parse(&text).with_context(|| invalid(path)),
        None => Ok(Replaced::default()),
    }
}

pub fn update<T>(path: &Path, f: impl FnOnce(&mut Replaced) -> T) -> Result<(T, Option<String>)> {
    let unparsed = RefCell::new(None);
    let load = |p: &Path| -> Result<Replaced> {
        let Some(text) = read(p)? else { return Ok(Replaced::default()) };
        Ok(parse(&text).unwrap_or_else(|e| {
            *unparsed.borrow_mut() = Some(format!("{}: {e:#}: replaced, its entries lost", invalid(p)));
            Replaced::default()
        }))
    };
    let out = crate::serve::locked_file::update(path, load, serialize, f)?;
    Ok((out, unparsed.into_inner()))
}

pub fn record(data: &Path, instance_id: &str, incarnation: &str, kind: &str) -> Result<Option<String>> {
    Ok(update(&path(data), |r| r.add(instance_id, incarnation, kind))?.1)
}

pub fn forget_instance(data: &Path, instance_id: &str) -> Result<Option<String>> {
    retain(data, |id| id != instance_id)
}

pub fn retain(data: &Path, keep: impl Fn(&str) -> bool) -> Result<Option<String>> {
    let path = path(data);
    if !path.exists() {
        return Ok(None);
    }
    Ok(update(&path, |r| r.entries.retain(|e| keep(&e.instance_id)))?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-replaced-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn round_trips_versioned_and_adds_each_entry_once() {
        let mut r = Replaced::default();
        r.add("i1", "a", "mcp:linear");
        r.add("i1", "a", "mcp:linear");
        r.add("i1", "a", "mcp:notion");
        r.add("i1", "b", "mcp:linear");
        r.add("i2", "c", "mcp:linear");
        assert_eq!(r.entries.len(), 4);
        assert_eq!(r.kinds_of("i1", "a"), ["mcp:linear", "mcp:notion"]);
        assert_eq!(r.kinds_of("i1", "b"), ["mcp:linear"], "a reused id's new incarnation is its own");
        assert!(r.kinds_of("i3", "a").is_empty());
        let text = serialize(&r).unwrap();
        assert!(text.starts_with("{\n  \"version\": 1,\n  \"replaced\": ["), "{text}");
        assert_eq!(parse(&text).unwrap(), r);
        let err = format!("{:#}", parse("{\"version\": 2}").unwrap_err());
        assert!(err.contains("unsupported version 2"), "{err}");
        assert!(parse("{\"version\": 1, \"bogus\": 1}").is_err());
    }

    #[test]
    fn record_writes_under_the_lock_forget_drops_one_instance_and_a_corrupt_file_is_replaced_saying_so() {
        let data = dir("forget");
        assert_eq!(record(&data, "i1", "a", "mcp:linear").unwrap(), None);
        record(&data, "i1", "a", "mcp:linear").unwrap();
        record(&data, "i2", "c", "mcp:notion").unwrap();
        assert!(data.join("replaced.lock").exists());
        assert_eq!(load(&path(&data)).unwrap().entries.len(), 2);
        assert_eq!(forget_instance(&data, "i1").unwrap(), None);
        let left = load(&path(&data)).unwrap();
        assert!(left.kinds_of("i1", "a").is_empty());
        assert_eq!(left.kinds_of("i2", "c"), ["mcp:notion"]);
        retain(&data, |_| false).unwrap();
        assert_eq!(load(&path(&data)).unwrap(), Replaced::default());
        let none = dir("forget-none");
        assert_eq!(forget_instance(&none, "i1").unwrap(), None);
        assert!(!none.exists(), "nothing to drop writes nothing");

        std::fs::write(path(&data), "{").unwrap();
        assert!(format!("{:#}", load(&path(&data)).unwrap_err()).contains("invalid"));
        let why = record(&data, "i3", "d", "mcp:linear").unwrap().expect("the corrupt file is reported");
        assert!(why.contains("invalid") && why.contains("replaced.json") && why.contains("replaced, its entries lost"), "{why}");
        assert_eq!(load(&path(&data)).unwrap().kinds_of("i3", "d"), ["mcp:linear"]);
        std::fs::write(path(&data), "{").unwrap();
        assert!(forget_instance(&data, "i3").unwrap().is_some(), "rm's and gc's writes report it too");
        let _ = std::fs::remove_dir_all(&data);
    }
}
