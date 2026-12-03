//! `asks.json`, next to `access.json`: the permission requests still open
//! and the late `once` grants not yet taken
//! (docs/architecture/credentials/broker.md, *Permission requests*), so
//! they outlive the daemon that opened them. The daemon's
//! [`Registry`](crate::broker::asks::Registry) writes it when a request
//! opens or is joined, is answered, or a grant is made or taken, and reads
//! it once, at startup; a held call never moves, its retry joins the
//! request the successor loaded. A grant is taken only if it is still in
//! the file, so of two daemons sharing it one takes it. Times are unix
//! milliseconds, so a restart keeps every deadline; each write drops the
//! expired entries.
//!
//! Two daemons overlap during a handoff, so every write is a
//! read-modify-write under the sibling `asks.lock`, to a temp file created
//! 0600 and renamed (`serve::locked_file::update_private`). A write over a
//! file that doesn't parse replaces it: the startup read is what reports
//! it. Kept out of every container by `key_guard`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::broker::asks::{AskKey, LATE_GRANT};

pub const VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRequest {
    pub id: String,
    pub instance: String,
    pub sandbox: String,
    pub key: AskKey,
    pub kind: String,
    pub method: String,
    pub route: String,
    pub opened: u64,
    pub held_until_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LateGrant {
    pub id: String,
    pub key: AskKey,
    pub until_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenAsks {
    pub requests: Vec<OpenRequest>,
    pub grants: Vec<LateGrant>,
}

impl OpenAsks {
    pub fn prune(&mut self, now_ms: u64) {
        let late = LATE_GRANT.as_millis() as u64;
        self.requests.retain(|r| now_ms < r.held_until_ms.saturating_add(late));
        self.grants.retain(|g| now_ms < g.until_ms);
    }

    pub fn put_request(&mut self, request: OpenRequest) {
        match self.requests.iter_mut().find(|r| r.id == request.id) {
            Some(r) => *r = request,
            None => self.requests.push(request),
        }
    }

    pub fn remove_request(&mut self, id: &str) {
        self.requests.retain(|r| r.id != id);
    }

    pub fn put_grant(&mut self, grant: LateGrant) {
        self.grants.retain(|g| g.id != grant.id);
        self.grants.push(grant);
    }

    pub fn remove_grant(&mut self, id: &str) {
        self.grants.retain(|g| g.id != id);
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    version: u32,
    #[serde(default)]
    requests: Vec<OpenRequest>,
    #[serde(default)]
    grants: Vec<LateGrant>,
}

pub fn path(data: &Path) -> PathBuf {
    data.join(crate::daemon_config::ASKS)
}

pub fn parse(text: &str) -> Result<OpenAsks> {
    let doc: Doc = serde_json::from_str(text)?;
    if doc.version != VERSION {
        bail!("unsupported version {} (expected {VERSION})", doc.version);
    }
    Ok(OpenAsks { requests: doc.requests, grants: doc.grants })
}

pub fn serialize(open: &OpenAsks) -> Result<String> {
    let doc = Doc { version: VERSION, requests: open.requests.clone(), grants: open.grants.clone() };
    Ok(serde_json::to_string_pretty(&doc).context("cannot serialize open requests")? + "\n")
}

fn read(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn load(path: &Path) -> Result<OpenAsks> {
    match read(path)? {
        Some(text) => parse(&text).with_context(|| format!("invalid {}", path.display())),
        None => Ok(OpenAsks::default()),
    }
}

fn load_or_empty(path: &Path) -> Result<OpenAsks> {
    Ok(read(path)?.and_then(|t| parse(&t).ok()).unwrap_or_default())
}

pub fn update<T>(path: &Path, f: impl FnOnce(&mut OpenAsks) -> T) -> Result<T> {
    crate::serve::locked_file::update_private(path, load_or_empty, serialize, f)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: &str, held_until_ms: u64) -> OpenRequest {
        OpenRequest {
            id: id.into(),
            instance: "web-1".into(),
            sandbox: "web".into(),
            key: AskKey { instance_id: "i1".into(), credential: "github-work".into(), scope: "pr.write".into(), repo: None, presence: None },
            kind: "github".into(),
            method: "POST".into(),
            route: "/repos/o/r/pulls".into(),
            opened: 1_790_000_000,
            held_until_ms,
        }
    }

    #[test]
    fn round_trips_versioned() {
        let mut open = OpenAsks::default();
        open.put_request(request("R-AAAAAAAAAAAA", 5));
        open.put_grant(LateGrant { id: "R-BBBBBBBBBBBB".into(), key: request("x", 0).key, until_ms: 9 });
        let text = serialize(&open).unwrap();
        assert!(text.starts_with("{\n  \"version\": 1,\n  \"requests\": ["), "{text}");
        assert!(!text.contains("\"repo\""), "an unset repo is left out: {text}");
        assert_eq!(parse(&text).unwrap(), open);
        let err = format!("{:#}", parse("{\"version\": 2}").unwrap_err());
        assert!(err.contains("unsupported version 2"), "{err}");
        assert!(parse("{\"version\": 1, \"bogus\": 1}").is_err());
    }

    #[test]
    fn put_replaces_by_id_and_prune_drops_what_expired() {
        let late = LATE_GRANT.as_millis() as u64;
        let mut open = OpenAsks::default();
        open.put_request(request("R-AAAAAAAAAAAA", 1));
        open.put_request(request("R-AAAAAAAAAAAA", 1000));
        open.put_request(request("R-BBBBBBBBBBBB", 2000));
        open.put_grant(LateGrant { id: "R-CCCCCCCCCCCC".into(), key: request("x", 0).key, until_ms: 1000 + late });
        assert_eq!(open.requests.len(), 2);
        open.prune(1000 + late);
        assert_eq!(open.requests.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(), ["R-BBBBBBBBBBBB"]);
        assert!(open.grants.is_empty());
        open.remove_request("R-BBBBBBBBBBBB");
        assert_eq!(open, OpenAsks::default());
    }

    #[test]
    fn update_writes_0600_under_the_lock_and_replaces_a_corrupt_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("dsv-open-asks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = path(&dir);
        update(&p, |o| o.put_request(request("R-AAAAAAAAAAAA", 1))).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o7777, 0o600);
        assert!(dir.join("asks.lock").exists());
        std::fs::write(&p, "{").unwrap();
        assert!(format!("{:#}", load(&p).unwrap_err()).contains("invalid"));
        update(&p, |o| o.put_request(request("R-BBBBBBBBBBBB", 1))).unwrap();
        assert_eq!(load(&p).unwrap().requests, [request("R-BBBBBBBBBBBB", 1)]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
