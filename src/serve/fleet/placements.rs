//! `placements.json`, next to `state.toml`: the runs this host placed on
//! other machines (docs/architecture/daemon/fleet.md, *The placement
//! record*). This host is a placed instance's home: the record keeps what
//! only it may say about the placement (the id it minted, the profile it
//! chose, the remotes of the checkouts the code came from, and the checkout
//! fetch-back lands in), never what the worker says.
//!
//! Only the daemon writes it: `placed_run` [`record`]s an entry before it
//! forwards a placed run, its `instance` empty until the answer names it
//! ([`settle`]: a run that surely made no instance drops it, one that may
//! still be running there keeps it pending, as the worker's instance
//! carries its id), and `remote_rm` drops it once an `rm` of that instance
//! typed here is answered `ok`. Both return the ids they dropped, whose
//! kept *this instance* answers the daemon forgets. The worker's `CRED` `wire` sets its
//! `claims` (`fleet::wiring::answer`), clearing `sent`, the digest of the
//! last `state` the worker took (`fleet::cred_state::digest`), and a
//! brokered login relayed over `CRED` `call` adds a claim's minted phantoms
//! (`fleet::cred_call::Placed`). Every write is a read-modify-write under an
//! exclusive lock (`serve::locked_file`), as two daemons can overlap during
//! a handoff. A file of another version is never rewritten: placing refuses
//! until it is deleted, while `rm` and `done` read it as empty
//! ([`load_for_removal`]), since this version can fetch nothing back from
//! it anyway.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::devsbd::control::CROCKFORD;
use crate::serve::fleet::placed::MovedFolder;
use crate::state::FolderRemotes;

pub const VERSION: u32 = 2;

pub const ID_PREFIX: &str = "P-";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub machine: String,
    #[serde(default)]
    pub instance: String,
    pub sandbox: String,
    pub root: PathBuf,
    #[serde(default)]
    pub profile: Option<String>,
    #[serde(default)]
    pub moved: Option<MovedFolder>,
    #[serde(default)]
    pub remotes: BTreeMap<String, FolderRemotes>,
    #[serde(default)]
    pub github: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<PlacedClaim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacedClaim {
    pub kind: String,
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builtin: bool,
    pub version: String,
    pub claim: String,
    pub phantom: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minted: BTreeMap<String, String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Doc {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    placements: Vec<Entry>,
}

pub fn fresh_id() -> Result<String> {
    crate::broker::asks::fresh_id(ID_PREFIX).map_err(anyhow::Error::msg)
}

pub fn valid_id(id: &str) -> bool {
    id.strip_prefix(ID_PREFIX).is_some_and(|rest| rest.len() == 12 && rest.bytes().all(|b| CROCKFORD.contains(&b)))
}

pub fn check_placed_run(data: &Path, dir: &Path, id: &str) -> Result<()> {
    if !valid_id(id) {
        bail!("bad --placement `{id}`: a placement id is `{ID_PREFIX}` and 12 Crockford base32 characters");
    }
    if crate::worker_policy::fleet_root_of(data, dir)?.is_none() {
        bail!("--placement is for a run placed by another member, in its fleet root; {} isn't one", dir.display());
    }
    Ok(())
}

pub fn path_next_to(state: &Path) -> PathBuf {
    state.with_file_name("placements.json")
}

pub fn parse(text: &str) -> Result<Vec<Entry>> {
    let doc: Doc = serde_json::from_str(text)?;
    if doc.version != VERSION {
        bail!("unsupported version {} (expected {VERSION})", doc.version);
    }
    Ok(doc.placements)
}

pub fn serialize(entries: &[Entry]) -> Result<String> {
    let mut text = serde_json::to_string_pretty(&Doc { version: VERSION, placements: entries.to_vec() })
        .context("cannot serialize placements")?;
    text.push('\n');
    Ok(text)
}

pub fn load(path: &Path) -> Result<Vec<Entry>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).with_context(|| unusable(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn unusable(path: &Path) -> String {
    format!(
        "invalid {0} (delete it to place runs again; the placements it records then can't be fetched back: \
         `rm --force` their instances)",
        path.display()
    )
}

pub fn other_version(text: &str) -> Option<u64> {
    let version = serde_json::from_str::<serde_json::Value>(text).ok()?.get("version")?.as_u64()?;
    (version != u64::from(VERSION)).then_some(version)
}

pub fn load_for_removal(path: &Path) -> Result<(Vec<Entry>, Option<String>)> {
    match std::fs::read_to_string(path) {
        Ok(text) => match other_version(&text) {
            Some(v) => Ok((
                Vec::new(),
                Some(format!(
                    "{} is version {v}, this devsandbox reads {VERSION}: nothing it records is fetched back \
                     (delete it to place runs again)",
                    path.display()
                )),
            )),
            None => Ok((parse(&text).with_context(|| unusable(path))?, None)),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Vec::new(), None)),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

pub fn update<T>(path: &Path, f: impl FnOnce(&mut Vec<Entry>) -> T) -> Result<T> {
    crate::serve::locked_file::update(path, load, |e| serialize(e), f)
}

pub fn record(entries: &mut Vec<Entry>, entry: Entry) {
    entries.retain(|e| e.id != entry.id);
    entries.push(entry);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended<'a> {
    Named(&'a str),
    NoInstance,
    Unsettled,
}

pub fn valid_instance(name: &str) -> bool {
    name.len() <= crate::serve::opens::MAX_INSTANCE && crate::serve::opens::valid_instance(name)
}

fn drop_where(entries: &mut Vec<Entry>, gone: impl Fn(&Entry) -> bool) -> Vec<String> {
    let dropped = entries.iter().filter(|e| gone(e)).map(|e| e.id.clone()).collect();
    entries.retain(|e| !gone(e));
    dropped
}

pub fn settle(entries: &mut Vec<Entry>, id: &str, ended: Ended) -> Vec<String> {
    let instance = match ended {
        Ended::Unsettled => return Vec::new(),
        Ended::Named(name) if valid_instance(name) => name,
        Ended::Named(_) | Ended::NoInstance => return drop_where(entries, |e| e.id == id),
    };
    let Some(machine) = entries.iter().find(|e| e.id == id).map(|e| e.machine.clone()) else { return Vec::new() };
    let dropped = drop_where(entries, |e| e.id != id && e.machine == machine && e.instance == instance);
    if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
        e.instance = instance.to_string();
    }
    dropped
}

pub fn remove(entries: &mut Vec<Entry>, machine: &str, instance: &str) -> Vec<String> {
    drop_where(entries, |e| e.machine == machine && e.instance == instance)
}

pub fn find<'a>(entries: &'a [Entry], machine: Option<&str>, instance: &str) -> Result<&'a Entry, String> {
    let matches: Vec<&Entry> = entries
        .iter()
        .filter(|e| !e.instance.is_empty() && e.instance == instance && machine.is_none_or(|m| e.machine == m))
        .collect();
    match (matches.as_slice(), machine) {
        ([one], _) => Ok(one),
        ([], Some(m)) => Err(format!("this host didn't place `{m}/{instance}`")),
        ([], None) => Err(format!("this host placed no instance `{instance}`")),
        (many, _) => {
            let names: Vec<String> = many.iter().map(|e| format!("{}/{}", e.machine, e.instance)).collect();
            Err(format!("`{instance}` is ambiguous: {}", names.join(", ")))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(machine: &str, instance: &str) -> Entry {
        let remotes = FolderRemotes { github: vec!["o/web".into()], recorded_at: 7, ..Default::default() };
        Entry {
            id: format!("P-{machine}/{instance}"),
            machine: machine.into(),
            instance: instance.into(),
            sandbox: "web".into(),
            root: "/w/cfg".into(),
            profile: Some("work".into()),
            moved: Some(MovedFolder {
                local: "/w/web".into(),
                remote: "/d/fleet/control_plane/roots/0123456789abcdef/web".into(),
                repo: "fedcba9876543210".into(),
                branch: "main".into(),
            }),
            remotes: BTreeMap::from([("/w/web".to_string(), remotes)]),
            github: vec!["o/web".into()],
            claims: vec![PlacedClaim {
                kind: "sentry".into(),
                features: vec!["./sentry".into()],
                builtin: false,
                version: "ab12".into(),
                claim: "{}".into(),
                phantom: "sntrys_x".into(),
                minted: BTreeMap::from([("refresh_token".to_string(), "sntrys_y".to_string())]),
            }],
            lfs: Some(29002),
            sent: Some("ab".into()),
        }
    }

    #[test]
    fn the_path_is_next_to_state_toml() {
        assert_eq!(path_next_to(Path::new("/d/devsandbox/state.toml")), PathBuf::from("/d/devsandbox/placements.json"));
    }

    #[test]
    fn entries_round_trip_and_the_version_is_checked() {
        let entries = vec![entry("lap", "web-2"), Entry { moved: None, profile: None, claims: Vec::new(), lfs: None, sent: None, ..entry("box", "") }];
        let text = serialize(&entries).unwrap();
        assert!(text.contains("\"version\": 2"), "{text}");
        assert_eq!(parse(&text).unwrap(), entries);
        assert_eq!(parse("{\"version\": 2}").unwrap(), vec![]);
        assert!(parse("{\"version\": 1, \"placements\": []}").is_err(), "a version-1 file is refused");
        assert!(parse("{}").is_err(), "no version");
        assert!(parse("not json").is_err());
    }

    #[test]
    fn ids_are_fresh_and_checked() {
        let (a, b) = (fresh_id().unwrap(), fresh_id().unwrap());
        assert!(valid_id(&a) && valid_id(&b) && a != b, "{a} {b}");
        for not in ["", "P-", "R-0123456789AB", "P-0123456789A", "P-0123456789ABC", "P-0123456789AI", "p-0123456789AB", "P-0123456789ab"] {
            assert!(!valid_id(not), "{not}");
        }
    }

    #[test]
    fn a_placed_run_is_only_taken_in_a_fleet_root() {
        let data = std::env::temp_dir().join(format!("devsandbox-placements-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let placed = data.join("fleet/box/roots/0123456789abcdef/cfg");
        let own = data.join("own");
        std::fs::create_dir_all(&placed).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        let id = fresh_id().unwrap();
        check_placed_run(&data, &placed, &id).unwrap();
        let e = check_placed_run(&data, &own, &id).unwrap_err().to_string();
        assert!(e.starts_with("--placement is for a run placed by another member"), "{e}");
        let e = check_placed_run(&data, &placed, "P-nope").unwrap_err().to_string();
        assert!(e.starts_with("bad --placement `P-nope`"), "{e}");
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn a_pending_entry_is_named_by_the_answer_or_dropped() {
        let pending = |id: &str| Entry { id: id.into(), ..entry("lap", "") };
        let mut all = vec![entry("lap", "web-2"), entry("box", "web-2"), pending("P-000000000001"), pending("P-000000000002")];
        assert_eq!(find(&all, Some("lap"), "").unwrap_err(), "this host didn't place `lap/`", "pending: not found");
        assert_eq!(settle(&mut all, "P-000000000001", Ended::Named("web-2")), ["P-lap/web-2"], "the dropped ids");
        let names: Vec<(&str, &str)> = all.iter().map(|e| (e.id.as_str(), e.instance.as_str())).collect();
        assert_eq!(names, [("P-box/web-2", "web-2"), ("P-000000000001", "web-2"), ("P-000000000002", "")], "lap's older web-2 replaced");
        assert_eq!(find(&all, Some("lap"), "web-2").unwrap().id, "P-000000000001");
        assert!(settle(&mut all, "P-000000000002", Ended::Unsettled).is_empty());
        assert_eq!(all.len(), 3, "a run that may still be running there stays pending");
        assert_eq!(settle(&mut all, "P-000000000002", Ended::NoInstance), ["P-000000000002"]);
        assert_eq!(all.len(), 2, "a failed run's entry dropped");
        let before = all.clone();
        assert!(settle(&mut all, "P-gone", Ended::Named("web-2")).is_empty());
        assert!(settle(&mut all, "P-gone", Ended::NoInstance).is_empty());
        assert_eq!(all, before, "an unknown id changes nothing");
    }

    #[test]
    fn a_bad_name_in_the_answer_drops_only_its_own_entry() {
        let pending = |id: &str| Entry { id: id.into(), ..entry("lap", "") };
        for bad in ["", "-x", "a/b", "a b", "x\n", &"a".repeat(257)] {
            let mut all = vec![pending("P-000000000001"), pending("P-000000000002"), entry("lap", "web-2")];
            settle(&mut all, "P-000000000001", Ended::Named(bad));
            let ids: Vec<&str> = all.iter().map(|e| e.id.as_str()).collect();
            assert_eq!(ids, ["P-000000000002", "P-lap/web-2"], "{bad:?}: as a failed run, its own entry only");
        }
        assert!(valid_instance("web-2") && valid_instance("a.b_c") && valid_instance(&"a".repeat(256)));
    }

    #[test]
    fn a_file_of_another_version_reads_as_empty_for_removal_only() {
        let dir = std::env::temp_dir().join(format!("devsandbox-placements-v1-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("placements.json");
        assert_eq!(load_for_removal(&path).unwrap(), (vec![], None));
        std::fs::write(&path, "{\"version\": 1, \"placements\": [{\"machine\": \"lap\"}]}").unwrap();
        let (entries, warning) = load_for_removal(&path).unwrap();
        assert!(entries.is_empty());
        assert!(warning.unwrap().starts_with(&format!("{} is version 1, this devsandbox reads 2", path.display())));
        let e = format!("{:#}", update(&path, |e| record(e, entry("lap", ""))).unwrap_err());
        assert!(e.contains("delete it to place runs again") && e.contains("can't be fetched back"), "{e}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"version\": 1"), "never rewritten");
        std::fs::write(&path, "not json").unwrap();
        assert!(format!("{:#}", load_for_removal(&path).unwrap_err()).contains("delete it"), "unreadable: still refused");
        update(&path, |e| e.clear()).unwrap_err();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_records_replaces_removes_and_keeps_a_bad_file() {
        let dir = std::env::temp_dir().join(format!("devsandbox-placements-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("placements.json");
        assert_eq!(load(&path).unwrap(), vec![]);
        update(&path, |e| record(e, entry("lap", "web-2"))).unwrap();
        update(&path, |e| record(e, entry("box", "web-2"))).unwrap();
        let feature = |e: Entry| Entry { moved: e.moved.map(|m| MovedFolder { branch: "feature".into(), ..m }), ..e };
        update(&path, |e| record(e, feature(entry("lap", "web-2")))).unwrap();
        let got = load(&path).unwrap();
        assert_eq!(got, vec![entry("box", "web-2"), feature(entry("lap", "web-2"))], "the same id replaced");
        let other = dir.join("sub/placements.json");
        update(&other, |_| ()).unwrap();
        assert!(!other.exists());
        assert_eq!(update(&path, |e| remove(e, "lap", "web-2")).unwrap(), ["P-lap/web-2"]);
        assert!(update(&path, |e| remove(e, "lap", "nope")).unwrap().is_empty());
        assert_eq!(load(&path).unwrap(), vec![entry("box", "web-2")], "only lap/web-2 dropped");
        std::fs::write(&path, "{\"version\": 9}").unwrap();
        assert!(update(&path, |e| e.clear()).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"version\": 9}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn find_takes_a_qualified_or_an_unambiguous_bare_name() {
        let entries = vec![entry("lap", "web-2"), entry("box", "web-2"), entry("box", "api")];
        assert_eq!(find(&entries, Some("box"), "web-2").unwrap(), &entries[1]);
        assert_eq!(find(&entries, None, "api").unwrap(), &entries[2]);
        assert_eq!(find(&entries, None, "web-2").unwrap_err(), "`web-2` is ambiguous: lap/web-2, box/web-2");
        assert_eq!(find(&entries, Some("lap"), "api").unwrap_err(), "this host didn't place `lap/api`");
        assert_eq!(find(&entries, None, "x").unwrap_err(), "this host placed no instance `x`");
    }
}
