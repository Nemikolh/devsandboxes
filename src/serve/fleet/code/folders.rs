//! A signed config's folders on a member (docs/architecture/daemon/fleet.md,
//! *Config versions*): a member's copy of a signed config root
//! (`mesh::tree_path`, `<data>/devsandbox/mesh/tree/<name>/`) carries no code,
//! so a relative `folder = "../x"` resolves to `mesh/tree/x`, which the
//! authority's run fills from its own checkout.
//!
//! The authority asks which folders a copy has and in what state
//! ([`folders_call`], [`classify`]), then [`bring`]s: [`plan`] (pure), each
//! folder mapped to this host's checkout under the root bound to the copy's
//! name, then [`send`] of a branch and its WIP as a [`FOLDER_KIND`] transfer
//! `--not` the member's tips. A checkout devsandbox landed carries [`MARKER`]
//! in its `.git/`; any other checkout there is the user's and is never
//! touched. A copy's folders are sent without the `ties` and layout checks
//! `super::offer` makes (`super::repo_offer`): the signature is the consent.
//!
//! The member ([`receivers`]) takes a transfer only from the log's authority
//! by its proven key, read per transfer. Its target is checked before the
//! body is accepted and again right before landing, since the path may change
//! meanwhile. The objects go into the authority's repo cache
//! (`<fleet root>/repos/<id>.git`), the one its `code.haves` answers from, so
//! the next delta has its base. A missing folder is cut fresh in a temp dir
//! next to it and renamed into place; a landed one's refs move as
//! `repo::land_from` does for a checkout in use (never recut). The incoming
//! bundle's name carries a nonce beside the body's sha256, as two empty
//! bodies share theirs. [`missing_in`] says where a missing folder comes from.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::repo;
use super::transfer::{Header, Received, Receivers};
use super::{RepoOffer, Transfer};
use crate::config::Config;
use crate::serve::api::ApiError;
use crate::serve::fleet::identity::PublicKey;
use crate::serve::fleet::mesh;

pub const FOLDERS_METHOD: &str = "mesh.folders";
pub const FOLDER_KIND: &str = "mesh-folder";
pub const MARKER: &str = "devsandbox-landed";

/// A folder's state on the member ([`classify`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FolderState {
    /// Nothing there: the authority lands it.
    Missing,
    /// A checkout devsandbox landed ([`MARKER`]): the authority sends the
    /// delta and its refs move.
    Landed,
    /// Something there devsandbox didn't land (a hand clone, a symlink, a
    /// file): never touched.
    User,
    /// Not a folder devsandbox lands: `why` says.
    Unsupported,
}

/// One entry of `mesh.folders`' answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folder {
    /// The entry as the config writes it (`folder`, or a `folders` value).
    pub config: String,
    /// Where it resolves, relative to `mesh/tree/`, normalized; `null`
    /// when it resolves nowhere there (a variable, an absolute path, out
    /// of `mesh/tree/`).
    pub path: Option<String>,
    pub state: FolderState,
    /// A `landed` one's repo identity (its [`MARKER`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Why it's `unsupported`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// `mesh.folders`' answer: the sandbox's `folder` first, then its
/// `folders` values in key order.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Folders {
    pub folders: Vec<Folder>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Missing,
    Landed(String),
    User,
    Blocked(String),
}

pub fn target(copy: &str, config: &str, copies: &BTreeSet<String>) -> Result<String, String> {
    if config.contains("${") {
        return Err("it uses a variable".into());
    }
    if Path::new(config).is_absolute() {
        return Err("it is an absolute path: only a folder relative to the config is landed".into());
    }
    let mut parts: Vec<&str> = vec![copy];
    for c in Path::new(config).components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return Err("it resolves outside `mesh/tree/`".into());
                }
            }
            Component::Normal(n) => parts.push(n.to_str().ok_or("it isn't UTF-8")?),
            Component::RootDir | Component::Prefix(_) => return Err("it is an absolute path".into()),
        }
    }
    let Some(first) = parts.first() else {
        return Err("it resolves to `mesh/tree/` itself".into());
    };
    if *first == copy {
        return Err(format!("it is inside the signed config's copy `{copy}`, which carries no `.git`"));
    }
    if copies.contains(*first) {
        return Err(format!("it is inside the copy of signed config `{first}`"));
    }
    let rel = parts.join("/");
    check_to(&rel, copies)?;
    Ok(rel)
}

pub fn check_to(to: &str, copies: &BTreeSet<String>) -> Result<(), String> {
    let plain = |c: &str| !c.is_empty() && c != "." && c != ".." && !c.contains(['\0', '\n', '\\']);
    if to.is_empty() || to.len() > 1024 || !to.split('/').all(plain) {
        return Err(format!("`{to}` isn't a plain path below `mesh/tree/`"));
    }
    let first = to.split('/').next().unwrap_or_default();
    if copies.contains(first) {
        return Err(format!("`{to}` is inside the copy of signed config `{first}`"));
    }
    Ok(())
}

pub fn classify(copy: &str, entries: &[String], copies: &BTreeSet<String>, probe: impl Fn(&str) -> Probe) -> Vec<Folder> {
    let targets: Vec<Result<String, String>> = entries.iter().map(|e| target(copy, e, copies)).collect();
    let mut out = Vec::with_capacity(entries.len());
    for (i, (config, t)) in entries.iter().zip(&targets).enumerate() {
        let unsupported = |path: Option<String>, why: String| Folder { config: config.clone(), path, state: FolderState::Unsupported, repo: None, why: Some(why) };
        let rel = match t {
            Err(why) => {
                out.push(unsupported(None, why.clone()));
                continue;
            }
            Ok(rel) => rel,
        };
        let nests = targets.iter().enumerate().find(|(j, o)| {
            *j != i && o.as_ref().is_ok_and(|o| o != rel && (Path::new(o).starts_with(rel) || Path::new(rel).starts_with(o)))
        });
        if let Some((j, _)) = nests {
            out.push(unsupported(Some(rel.clone()), format!("it nests with `{}`", entries[j])));
            continue;
        }
        let folder = |state, repo| Folder { config: config.clone(), path: Some(rel.clone()), state, repo, why: None };
        out.push(match probe(rel) {
            Probe::Missing => folder(FolderState::Missing, None),
            Probe::Landed(id) => folder(FolderState::Landed, Some(id)),
            Probe::User => folder(FolderState::User, None),
            Probe::Blocked(why) => unsupported(Some(rel.clone()), why),
        });
    }
    out
}

pub fn probe(tree: &Path, rel: &str) -> Probe {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut at = tree.to_path_buf();
    for (n, p) in parts[..parts.len() - 1].iter().enumerate() {
        at.push(p);
        let shown = parts[..=n].join("/");
        let blocked = match at.symlink_metadata() {
            Ok(m) if m.is_dir() && at.join(".git").symlink_metadata().is_ok() => Some(format!("it is inside the checkout `{shown}`")),
            Ok(m) if m.is_dir() => None,
            Ok(_) => Some(format!("`{shown}` isn't a directory (a symlink or a file)")),
            Err(_) => return Probe::Missing,
        };
        if let Some(why) = blocked {
            return if tree.join(rel).exists() { Probe::User } else { Probe::Blocked(why) };
        }
    }
    let path = tree.join(rel);
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Probe::Missing,
        Ok(m) if m.is_dir() => landed_id(&path).map_or(Probe::User, Probe::Landed),
        _ => Probe::User,
    }
}

fn landed_id(checkout: &Path) -> Option<String> {
    let git = checkout.join(".git");
    if !git.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let marker = git.join(MARKER);
    if !marker.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return None;
    }
    let id = std::fs::read_to_string(&marker).ok()?.trim().to_string();
    repo::check_id(&id).ok().map(|()| id)
}

pub fn folders_call(data: &Path, params: &Value) -> Result<Value, ApiError> {
    let text = |key: &str| {
        params.get(key).and_then(Value::as_str).ok_or_else(|| ApiError::invalid(format!("`{FOLDERS_METHOD}` needs `{key}`, a string")))
    };
    let (root, sandbox) = (Path::new(text("root")?), text("sandbox")?);
    if !root.is_absolute() {
        return Err(ApiError::invalid(format!("`root` {} must be absolute", root.display())));
    }
    let copies = mesh::copy_names(data).map_err(ApiError::internal)?;
    let name = match mesh::copy_of(data, root) {
        Some((name, true)) if copies.contains(&name) => name,
        _ => return Err(ApiError::denied(format!("{} isn't a signed config's copy here (`mesh/tree/<name>`)", root.display()))),
    };
    let config = Config::load(&mesh::tree_path(data, &name)).map_err(|e| ApiError::failed(format!("config root `{name}`: {e:#}")))?;
    let resolved = config.resolve_sandbox(sandbox).map_err(|e| ApiError::not_found(format!("{e:#}")))?;
    let props = &resolved.properties;
    let entries: Vec<String> =
        props.folder.iter().cloned().chain(props.folders.iter().flat_map(|f| f.values()).map(|e| e.path().to_string())).collect();
    let tree = data.join("mesh").join("tree");
    let folders = classify(&name, &entries, &copies, |rel| probe(&tree, rel));
    serde_json::to_value(Folders { folders }).map_err(|e| ApiError::internal(e.into()))
}

pub fn send(r: &RepoOffer, to: &str, tips: &[String], t: &dyn Transfer) -> Result<BTreeMap<String, String>> {
    check_to(to, &BTreeSet::new()).map_err(|e| anyhow!(e))?;
    super::send_repo_as(r, FOLDER_KIND, to, tips, t)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wanted {
    pub config: String,
    pub to: String,
    pub host: PathBuf,
    pub landed: Option<String>,
    pub branch: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub wanted: Vec<Wanted>,
    pub notes: Vec<String>,
}

pub fn plan(folders: &[Folder], bound: &Path, machine: &str, branch: Option<&str>) -> Plan {
    let mut out = Plan::default();
    for (i, f) in folders.iter().enumerate() {
        let config = &f.config;
        match (f.state, &f.path) {
            (FolderState::Missing | FolderState::Landed, Some(to)) => {
                if out.wanted.iter().any(|w| &w.to == to) {
                    continue;
                }
                let landed = if f.state == FolderState::Landed { f.repo.clone() } else { None };
                let branch = if i == 0 { branch.map(str::to_string) } else { None };
                out.wanted.push(Wanted { config: config.clone(), to: to.clone(), host: bound.join(config), landed, branch });
            }
            (FolderState::User, _) => {
                out.notes.push(format!("note: `{config}` on {machine} is a checkout devsandbox didn't land: left as it is"))
            }
            (FolderState::Unsupported, _) => {
                let why = f.why.as_deref().unwrap_or("unsupported");
                out.notes.push(format!("note: `{config}` isn't sent to {machine}: {why}"));
            }
            (_, None) => out.notes.push(format!("note: `{config}` isn't sent to {machine}: it resolves nowhere below `mesh/tree/` there")),
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Brought {
    Nothing(String),
    Notes(Vec<String>),
}

pub fn bring(t: &super::LinkTransfer, remote_root: &Path, sandbox: &str, bound: &Path, branch: Option<&str>) -> Result<Brought, String> {
    let machine = t.worker.as_str();
    let answer = t
        .folders(remote_root, sandbox)
        .map_err(|e| format!("cannot ask {machine} which folders of `{sandbox}` it has: {e:#}"))?;
    let folders = match answer {
        Ok(f) => f,
        Err((code, message)) => return Ok(Brought::Nothing(format!("{FOLDERS_METHOD}: {code}: {message}"))),
    };
    let plan = plan(&folders.folders, bound, machine, branch);
    let mut notes = plan.notes.clone();
    notes.extend(send_planned(&plan.wanted, machine, t)?);
    Ok(Brought::Notes(notes))
}

pub fn send_planned(wanted: &[Wanted], machine: &str, t: &dyn Transfer) -> Result<Vec<String>, String> {
    let fail = |w: &Wanted, why: String| format!("cannot bring `{}` to {machine}: {why}", w.config);
    let mut offers = Vec::with_capacity(wanted.len());
    for w in wanted {
        let host = std::fs::canonicalize(&w.host).map_err(|e| fail(w, format!("{} doesn't resolve here: {e}", w.host.display())))?;
        let offer = super::repo_offer(&host, Path::new(""), w.branch.as_deref()).map_err(|e| {
            fail(
                w,
                match e {
                    super::Unprepared::NotMovable(why) => why,
                    super::Unprepared::Failed(e) => format!("{e:#}"),
                },
            )
        })?;
        if let Some(there) = w.landed.as_deref().filter(|there| *there != offer.id) {
            return Err(fail(
                w,
                format!("mesh/tree/{} there was landed as repo {there}, and {} here is repo {}", w.to, host.display(), offer.id),
            ));
        }
        offers.push(offer);
    }
    if offers.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<String> = offers.iter().map(|o| o.id.clone()).collect::<BTreeSet<_>>().into_iter().collect();
    let haves = t.haves(&ids).map_err(|e| format!("cannot ask {machine} which commits it has: {e:#}"))?;
    let mut notes = Vec::new();
    for (w, o) in wanted.iter().zip(&offers) {
        let tips = haves.tips.get(&o.id).map(Vec::as_slice).unwrap_or_default();
        send(o, &w.to, tips, t).map_err(|e| fail(w, format!("{e:#}")))?;
        notes.push(format!("note: sent `{}` ({}) to {machine}", w.config, o.branch));
    }
    Ok(notes)
}

fn check_authority(data: &Path, peer: &str, key: Option<&PublicKey>) -> Result<()> {
    let stored = crate::serve::fleet::membership_api::load(&data.join("member.toml")).map_err(|e| anyhow!("{}", e.message))?;
    let membership = stored.as_ref().and_then(|s| s.log.membership());
    match (membership, key) {
        (Some(m), Some(key)) if m.authority.0 == peer && m.is_authority(key) => Ok(()),
        (Some(m), _) => bail!("a signed config's folders come from the fleet's authority `{}`, not `{peer}`", m.authority.0),
        (None, _) => bail!("this host is in no fleet: no signed config's folders land here"),
    }
}

fn tree_of(data: &Path) -> Result<PathBuf> {
    let mesh = data.join("mesh");
    let tree = mesh.join("tree");
    for d in [&mesh, &tree] {
        if !d.symlink_metadata().is_ok_and(|m| m.is_dir()) {
            bail!("no signed config is installed here ({} isn't a directory)", d.display());
        }
    }
    Ok(tree)
}

fn check_target(tree: &Path, copies: &BTreeSet<String>, h: &Header, id: &str) -> Result<(String, Probe)> {
    let to = h.to.as_deref().context("a mesh folder names where it goes (`to`, below `mesh/tree/`)")?;
    check_to(to, copies).map_err(|e| anyhow!(e))?;
    match probe(tree, to) {
        p @ Probe::Missing => Ok((to.to_string(), p)),
        Probe::Landed(have) if have == id => Ok((to.to_string(), Probe::Landed(have))),
        Probe::Landed(have) => bail!("mesh/tree/{to} is a checkout devsandbox landed as repo {have}, not {id}: left as it is"),
        Probe::User => bail!("mesh/tree/{to} exists and devsandbox didn't land it (no .git/{MARKER}): a checkout of the user's is never touched"),
        Probe::Blocked(why) => bail!("mesh/tree/{to}: {why}"),
    }
}

pub fn receivers(data: &Path, fleet_root: &Path, peer: &str, key: Option<PublicKey>, receivers: Receivers) -> Receivers {
    let log = receivers.log();
    let in_dir = fleet_root.join("repos").join(".in");
    let (data_in, peer_in) = (data.to_path_buf(), peer.to_string());
    let (data, fleet_root) = (data.to_path_buf(), fleet_root.to_path_buf());
    receivers
        .with(
            FOLDER_KIND,
            super::BUNDLE_LIMIT,
            move |h| {
                check_authority(&data_in, &peer_in, key.as_ref())?;
                let (id, _, _) = super::bundle_refs_of(h)?;
                repo::check_id(id)?;
                let copies = mesh::copy_names(&data_in)?;
                check_target(&tree_of(&data_in)?, &copies, h, id)?;
                Ok(in_dir.join(format!("{}-{}.bundle", h.sha256, repo::nonce())))
            },
            |_| {},
        )
        .then(FOLDER_KIND, move |r: &Received| {
            let landed = (|| {
                let (id, branch, wip) = super::bundle_refs_of(&r.header)?;
                let refs = r.header.refs.as_ref().context("a bundle names its refs")?;
                let tree = tree_of(&data)?;
                let copies = mesh::copy_names(&data)?;
                check_target(&tree, &copies, &r.header, id)?;
                let cache = super::make_cache(&fleet_root, id)?;
                if r.header.size > 0 {
                    repo::unbundle(&cache, &r.path)?;
                }
                repo::set_refs(&cache, refs)?;
                match check_target(&tree, &copies, &r.header, id)? {
                    (to, Probe::Missing) => land_new(&cache, &tree, &to, branch, wip, id),
                    (to, _) => {
                        let at = tree.join(&to);
                        if repo::land_from(&cache, &at, branch, wip, true)? == repo::Landed::Kept {
                            log(&format!(
                                "fleet: {} is dirty or not behind the sent tip: {branch} stays where it is there, the sent tip is in the repo cache",
                                at.display()
                            ));
                        }
                        Ok(())
                    }
                }
            })();
            let _ = std::fs::remove_file(&r.path);
            landed
        })
}

fn land_new(cache: &Path, tree: &Path, to: &str, branch: &str, wip: Option<&str>, id: &str) -> Result<()> {
    let parts: Vec<&str> = to.split('/').collect();
    let (leaf, parents) = parts.split_last().context("a path has a component")?;
    let mut dir = tree.to_path_buf();
    for p in parents {
        dir.push(p);
        super::real_dir(&dir)?;
    }
    let at = dir.join(leaf);
    let temp = dir.join(format!(".{leaf}.landing-{}", repo::nonce()));
    let cut = (|| {
        repo::land_from(cache, &temp, branch, wip, false)?;
        let marker = temp.join(".git").join(MARKER);
        std::fs::write(&marker, format!("{id}\n")).with_context(|| format!("cannot write {}", marker.display()))?;
        std::fs::rename(&temp, &at).with_context(|| format!("cannot move the checkout to {}", at.display()))
    })();
    if cut.is_err() {
        let _ = std::fs::remove_dir_all(&temp);
    }
    cut
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    out
}

pub fn missing_text(what: &str, config: &str, abs: &Path, copy: &str, authority: Option<&str>) -> String {
    let from = match authority {
        Some(a) => format!("the fleet's authority `{a}`"),
        None => "the fleet's authority".to_string(),
    };
    format!(
        "{what} `{config}` does not exist here ({}): the signed config `{copy}` carries no code; \
         run it from {from} (which lands it from its checkout), or clone it there",
        abs.display()
    )
}

pub fn missing_in(data: &Path, dir: &Path, what: &str, config: &str) -> Option<String> {
    let (copy, true) = mesh::copy_of(data, dir)? else { return None };
    let base = std::fs::canonicalize(dir).ok()?;
    let stored = crate::serve::fleet::membership_api::load(&data.join("member.toml")).ok().flatten();
    let authority = stored.as_ref().and_then(|s| s.log.membership()).map(|m| m.authority.0.clone());
    Some(missing_text(what, config, &normalize(&base.join(config)), &copy, authority.as_deref()))
}

pub fn missing_here(dir: &Path, what: &str, config: &str) -> Option<String> {
    let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME")).ok()?;
    missing_in(&data, dir, what, config)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::super::repo::tests::{git, repo_with_branches, scratch};
    use super::super::{haves_of, transfer};
    use super::*;
    use crate::serve::fleet::identity::{SigningKey, Signer};
    use crate::serve::fleet::membership_api::test_support;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_folder_resolves_below_mesh_tree_outside_every_copy() {
        let copies = set(&["cfg", "other"]);
        let t = |c: &str| target("cfg", c, &copies);
        assert_eq!(t("../stackblitz/bolt-aurora").unwrap(), "stackblitz/bolt-aurora");
        assert_eq!(t("../a/./b/../c").unwrap(), "a/c");
        assert_eq!(t("./../web").unwrap(), "web");
        for (c, why) in [
            (".", "inside the signed config's copy `cfg`"),
            ("sub/x", "inside the signed config's copy `cfg`"),
            ("../other/x", "inside the copy of signed config `other`"),
            ("../other", "inside the copy of signed config `other`"),
            ("..", "`mesh/tree/` itself"),
            ("../../x", "outside `mesh/tree/`"),
            ("/abs/x", "absolute path"),
            ("../${localEnv:X}", "uses a variable"),
            ("../a\\b", "isn't a plain path"),
        ] {
            let got = t(c).unwrap_err();
            assert!(got.contains(why), "{c}: {got}");
        }
        assert!(check_to("a/b", &copies).is_ok());
        assert!(check_to(&"a".repeat(1024), &copies).is_ok());
        for bad in ["", "a//b", "a/../b", "./a", "/a", "other/x", "a/\n", "a\\b", "a/\0b", &"a".repeat(1025)] {
            assert!(check_to(bad, &copies).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn classify_maps_each_entry_to_its_state() {
        let copies = set(&["cfg"]);
        let probes: BTreeMap<&str, Probe> = [
            ("web", Probe::Missing),
            ("lib", Probe::Landed("0123456789abcdef".into())),
            ("mine", Probe::User),
            ("x/y", Probe::Blocked("`x` isn't a directory (a symlink or a file)".into())),
        ]
        .into();
        let entries: Vec<String> = ["../web", "../lib", "../mine", "../x/y", "../a", "../a/b", "../web", "."].map(String::from).to_vec();
        let got = classify("cfg", &entries, &copies, |rel| probes.get(rel).cloned().unwrap_or(Probe::Missing));
        let states: Vec<(FolderState, Option<&str>)> = got.iter().map(|f| (f.state, f.path.as_deref())).collect();
        use FolderState::*;
        assert_eq!(
            states,
            [
                (Missing, Some("web")),
                (Landed, Some("lib")),
                (User, Some("mine")),
                (Unsupported, Some("x/y")),
                (Unsupported, Some("a")),
                (Unsupported, Some("a/b")),
                (Missing, Some("web")),
                (Unsupported, None),
            ],
            "the same path twice doesn't nest"
        );
        assert_eq!(got[1].repo.as_deref(), Some("0123456789abcdef"));
        assert_eq!(got[4].why.as_deref(), Some("it nests with `../a/b`"));
        assert_eq!(got[5].why.as_deref(), Some("it nests with `../a`"));
        assert!(got[3].why.as_deref().unwrap().contains("isn't a directory"));
        assert!(got.iter().all(|f| (f.state == Unsupported) == f.why.is_some()));
    }

    #[test]
    fn probe_tells_landed_from_the_users() {
        let dir = scratch("folders-probe");
        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join("plain")).unwrap();
        assert_eq!(probe(&tree, "gone"), Probe::Missing);
        assert_eq!(probe(&tree, "gone/deeper"), Probe::Missing);
        assert_eq!(probe(&tree, "plain"), Probe::User);
        assert_eq!(probe(&tree, "plain/new"), Probe::Missing);
        let user = repo_with_branches(&tree, "user");
        assert_eq!(probe(&tree, "user"), Probe::User);
        assert!(matches!(probe(&tree, "user/sub"), Probe::Blocked(w) if w.contains("inside the checkout `user`")));
        assert_eq!(probe(&tree, "user/README"), Probe::User, "something there inside a checkout is the user's");
        std::fs::write(user.join(".git").join(MARKER), "0123456789abcdef\n").unwrap();
        assert_eq!(probe(&tree, "user"), Probe::Landed("0123456789abcdef".into()));
        std::fs::write(user.join(".git").join(MARKER), "garbage\n").unwrap();
        assert_eq!(probe(&tree, "user"), Probe::User);
        std::os::unix::fs::symlink(&user, tree.join("link")).unwrap();
        assert_eq!(probe(&tree, "link"), Probe::User, "a symlink at the path is the user's");
        std::os::unix::fs::symlink(dir.join("elsewhere"), tree.join("via")).unwrap();
        assert!(matches!(probe(&tree, "via/x"), Probe::Blocked(w) if w.contains("`via` isn't a directory")), "a symlink on the way blocks");
        std::fs::create_dir_all(dir.join("elsewhere/x")).unwrap();
        assert_eq!(probe(&tree, "via/x"), Probe::User);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn data_with_copies(dir: &Path, toml: &str) -> PathBuf {
        let data = dir.join("data");
        for name in ["cfg", "other"] {
            std::fs::create_dir_all(mesh::tree_path(&data, name)).unwrap();
        }
        std::fs::write(mesh::tree_path(&data, "cfg").join("devsandboxes.toml"), toml).unwrap();
        let entry = "hash = \"00\"\nconfig = \"devsandboxes.toml\"\nfiles = []\ndirs = []\n";
        std::fs::write(data.join("mesh/installed.toml"), format!("[cfg]\n{entry}[other]\n{entry}")).unwrap();
        data
    }

    #[test]
    fn mesh_folders_answers_an_installed_copy_only() {
        let dir = scratch("folders-call");
        let data = data_with_copies(
            &dir,
            "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\nfolders = { \"/w/lib\" = \"../lib\", \"/w/cfg\" = \".\" }\n",
        );
        std::fs::create_dir_all(data.join("mesh/tree/lib")).unwrap();
        let copy = mesh::tree_path(&data, "cfg");
        let got = folders_call(&data, &json!({"root": copy, "sandbox": "web"})).unwrap();
        crate::serve::dts::assert_matches("MeshFolders", &got);
        for f in got["folders"].as_array().unwrap() {
            crate::serve::dts::assert_matches("MeshFolder", f);
        }
        let got: Folders = serde_json::from_value(got).unwrap();
        let states: Vec<(&str, Option<&str>, FolderState)> = got.folders.iter().map(|f| (f.config.as_str(), f.path.as_deref(), f.state)).collect();
        assert_eq!(
            states,
            [("../web", Some("web"), FolderState::Missing), (".", None, FolderState::Unsupported), ("../lib", Some("lib"), FolderState::User)]
        );
        let code = |params: Value| folders_call(&data, &params).unwrap_err().code;
        assert_eq!(code(json!({"root": copy.join("sub"), "sandbox": "web"})), "denied");
        assert_eq!(code(json!({"root": data.join("mesh/tree"), "sandbox": "web"})), "denied");
        assert_eq!(code(json!({"root": dir, "sandbox": "web"})), "denied");
        std::fs::create_dir_all(data.join("mesh/tree/stray")).unwrap();
        assert_eq!(code(json!({"root": data.join("mesh/tree/stray"), "sandbox": "web"})), "denied", "not installed");
        assert_eq!(code(json!({"root": copy, "sandbox": "nope"})), "not-found");
        assert_eq!(code(json!({"root": "rel", "sandbox": "web"})), "invalid");
        assert_eq!(code(json!({"root": copy})), "invalid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct Direct(Arc<Receivers>);

    impl Transfer for Direct {
        fn send(&self, header: &Header, body: &mut dyn std::io::Read) -> Result<()> {
            transfer::send(self.0.accept().unwrap(), header, body)
        }
    }

    fn fleet(data: &Path) -> (PublicKey, PublicKey) {
        let (a, m) = (SigningKey::from_seed([1; 32]), SigningKey::from_seed([2; 32]));
        let stored = test_support::fleet("auth", &a, "auth", &[("m", m.public_key())]);
        test_support::write(&data.join("member.toml"), &stored);
        (a.public_key(), m.public_key())
    }

    fn member(data: &Path, peer: &str, key: PublicKey) -> (Direct, PathBuf) {
        let fleet_root = crate::serve::fleet::lent::peer_fleet_root(data, peer).unwrap();
        (Direct(Arc::new(receivers(data, &fleet_root, peer, Some(key), Receivers::new(|_| {})))), fleet_root)
    }

    fn offer(host: &Path, branch: &str, wip: bool) -> RepoOffer {
        let id = repo::identity(repo::Repo::Checkout(host), "HEAD").unwrap();
        RepoOffer { host: host.to_path_buf(), at: PathBuf::new(), branch: branch.into(), wip, id }
    }

    fn tree_state(repo: &Path) -> Vec<String> {
        let status_refreshing_the_index = git(repo, &["status", "--porcelain=v1", "-uall"]);
        vec![
            std::fs::read(repo.join(".git/index")).map(|b| super::super::short_hash(&b)).unwrap_or_default(),
            status_refreshing_the_index,
            git(repo, &["symbolic-ref", "HEAD"]),
            std::fs::read_to_string(repo.join("README")).unwrap_or_default(),
        ]
    }

    #[test]
    fn the_authority_lands_a_missing_folder_then_moves_its_refs() {
        let dir = scratch("folders-land");
        let data = data_with_copies(&dir, "[sandbox.web]\nimage = \"i\"\nfolder = \"../stackblitz/web\"\n");
        let (auth, _) = fleet(&data);
        let src = repo_with_branches(&dir.join("src"), "web");
        std::fs::write(src.join("README"), "dirty\n").unwrap();
        let (t, fleet_root) = member(&data, "auth", auth);
        let o = offer(&src, "main", true);

        let refs = send(&o, "stackblitz/web", &[], &t).unwrap();
        let at = data.join("mesh/tree/stackblitz/web");
        assert_eq!(git(&at, &["symbolic-ref", "--short", "HEAD"]), "main", "missing: cut fresh on main, the WIP applied, marked");
        assert_eq!(git(&at, &["rev-parse", "HEAD"]), refs["refs/heads/main"]);
        assert_eq!(std::fs::read_to_string(at.join("README")).unwrap(), "dirty\n");
        assert_eq!(git(&at, &["status", "--porcelain=v1"]), "M README");
        assert_eq!(git(&at, &["remote"]), "");
        assert_eq!(std::fs::read_to_string(at.join(".git").join(MARKER)).unwrap(), format!("{}\n", o.id));
        assert_eq!(probe(&data.join("mesh/tree"), "stackblitz/web"), Probe::Landed(o.id.clone()));
        let cache = super::super::cache_path(&fleet_root, &o.id);
        assert_eq!(git(&cache, &["rev-parse", "refs/heads/main"]), refs["refs/heads/main"]);
        let leftovers: Vec<_> = std::fs::read_dir(data.join("mesh/tree/stackblitz")).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(leftovers, ["web"], "no landing temp dir left");

        git(&src, &["checkout", "-q", "--", "README"]);
        std::fs::write(src.join("N"), "n\n").unwrap();
        git(&src, &["add", "N"]);
        git(&src, &["commit", "-q", "-m", "n"]);
        let before = tree_state(&at);
        let tips = haves_of(&fleet_root, std::slice::from_ref(&o.id)).unwrap().tips.remove(&o.id).unwrap();
        let refs = send(&o, "stackblitz/web", &tips, &t).unwrap();
        assert_eq!(tree_state(&at), before, "landed and dirty: a delta, the working tree and index untouched");
        assert_eq!(git(&cache, &["rev-parse", "refs/heads/main"]), refs["refs/heads/main"]);
        assert!(!at.join("N").exists());
        let feature = offer(&src, "feature", false);
        let tips = haves_of(&fleet_root, std::slice::from_ref(&o.id)).unwrap().tips.remove(&o.id).unwrap();
        let sent = send(&feature, "stackblitz/web", &tips, &t).unwrap();
        assert_eq!(git(&at, &["rev-parse", "refs/heads/feature"]), sent["refs/heads/feature"], "another branch's ref moved");
        assert_eq!(tree_state(&at), before);

        git(&at, &["checkout", "-q", "--", "README"]);
        let refs = send(&o, "stackblitz/web", &[], &t).unwrap();
        assert_eq!(git(&at, &["rev-parse", "HEAD"]), refs["refs/heads/main"], "clean and behind: fast-forwarded, never recut");
        assert_eq!(std::fs::read_to_string(at.join("N")).unwrap(), "n\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mesh_folder_comes_from_the_authority_to_a_landable_path_only() {
        let dir = scratch("folders-refuse");
        let data = data_with_copies(&dir, "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\n");
        let (auth, m) = fleet(&data);
        let src = repo_with_branches(&dir.join("src"), "web");
        let o = offer(&src, "main", false);
        let tree = data.join("mesh/tree");
        let refused = |t: &Direct, to: &str| format!("{:#}", send(&o, to, &[], t).unwrap_err());

        let err = refused(&member(&data, "m", m).0, "web");
        assert!(err.contains("come from the fleet's authority `auth`, not `m`"), "another member: {err}");
        let err = refused(&member(&data, "auth", m).0, "web");
        assert!(err.contains("not `auth`"), "the authority's name with another key: {err}");
        assert!(!tree.join("web").exists());

        let (t, _) = member(&data, "auth", auth);
        assert!(send(&o, "../web", &[], &t).is_err(), "`..` is refused before anything is sent");
        let err = refused(&t, "cfg/web");
        assert!(err.contains("inside the copy of signed config `cfg`"), "{err}");
        assert!(!tree.join("cfg/web").exists());
        let (size, sha256) = transfer::digest(&b""[..]).unwrap();
        let h = Header {
            kind: FOLDER_KIND.into(),
            name: "repo.bundle".into(),
            size,
            sha256,
            to: Some("x/../../escape".into()),
            repo: Some(o.id.clone()),
            refs: Some([("refs/heads/main".to_string(), "a".repeat(40))].into()),
        };
        let err = format!("{:#}", t.send(&h, &mut &b""[..]).unwrap_err());
        assert!(err.contains("bad transfer path"), "a raw header with `..` never reaches the receiver: {err}");

        let user = repo_with_branches(&tree, "mine");
        std::fs::write(user.join("README"), "mine\n").unwrap();
        let before = tree_state(&user);
        let err = refused(&t, "mine");
        assert!(err.contains("devsandbox didn't land it"), "{err}");
        assert_eq!(tree_state(&user), before, "a user's checkout is untouched");
        std::fs::write(user.join(".git").join(MARKER), "0123456789abcdef\n").unwrap();
        let err = refused(&t, "mine");
        assert!(err.contains("landed as repo 0123456789abcdef"), "{err}");
        assert_eq!(tree_state(&user), before, "a checkout landed as another repo is untouched too");
        std::fs::create_dir_all(dir.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), tree.join("via")).unwrap();
        let err = refused(&t, "via/web");
        assert!(err.contains("`via` isn't a directory"), "through a symlinked parent: {err}");
        assert_eq!(std::fs::read_dir(dir.join("elsewhere")).unwrap().count(), 0);
        let err = refused(&t, "mine/sub");
        assert!(err.contains("inside the checkout `mine`"), "inside a checkout: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_authority_is_read_from_the_log_per_transfer() {
        let dir = scratch("folders-authority-per-transfer");
        let data = data_with_copies(&dir, "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\n");
        let (auth, _) = fleet(&data);
        let src = repo_with_branches(&dir.join("src"), "web");
        let o = offer(&src, "main", false);
        let (t, _) = member(&data, "auth", auth);
        send(&o, "web", &[], &t).unwrap();
        let boss = SigningKey::from_seed([3; 32]);
        test_support::write(&data.join("member.toml"), &test_support::fleet("boss", &boss, "boss", &[]));
        let err = format!("{:#}", send(&o, "web2", &[], &t).unwrap_err());
        assert!(err.contains("come from the fleet's authority `boss`, not `auth`"), "{err}");
        assert!(!data.join("mesh/tree/web2").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nothing_lands_where_mesh_or_its_tree_is_missing_or_not_a_real_dir() {
        let dir = scratch("folders-no-tree");
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let (auth, _) = fleet(&data);
        let src = repo_with_branches(&dir.join("src"), "web");
        let o = offer(&src, "main", false);
        let (t, _) = member(&data, "auth", auth);
        let err = format!("{:#}", send(&o, "web", &[], &t).unwrap_err());
        assert!(err.contains("no signed config is installed here"), "{err}");
        std::fs::create_dir_all(dir.join("elsewhere/tree")).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), data.join("mesh")).unwrap();
        let err = format!("{:#}", send(&o, "web", &[], &t).unwrap_err());
        assert!(err.contains("no signed config is installed here"), "a symlinked mesh/: {err}");
        assert!(!dir.join("elsewhere/tree/web").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn entry(config: &str, path: Option<&str>, state: FolderState) -> Folder {
        let repo = (state == FolderState::Landed).then(|| "0123456789abcdef".to_string());
        let why = (state == FolderState::Unsupported).then(|| "it uses a variable".to_string());
        Folder { config: config.into(), path: path.map(str::to_string), state, repo, why }
    }

    #[test]
    fn the_authority_sends_missing_and_landed_folders_once() {
        use FolderState::*;
        let folders = [
            entry("../web", Some("web"), Missing),
            entry("../lib", Some("lib"), Landed),
            entry("../mine", Some("mine"), User),
            entry("../${localEnv:X}", None, Unsupported),
            entry("./../web", Some("web"), Missing),
        ];
        let bound = Path::new("/h/cfg");
        let got = plan(&folders, bound, "juchu", Some("feature"));
        assert_eq!(
            got.wanted,
            [
                Wanted { config: "../web".into(), to: "web".into(), host: bound.join("../web"), landed: None, branch: Some("feature".into()) },
                Wanted {
                    config: "../lib".into(),
                    to: "lib".into(),
                    host: bound.join("../lib"),
                    landed: Some("0123456789abcdef".into()),
                    branch: None,
                },
            ]
        );
        assert_eq!(
            got.notes,
            [
                "note: `../mine` on juchu is a checkout devsandbox didn't land: left as it is",
                "note: `../${localEnv:X}` isn't sent to juchu: it uses a variable",
            ]
        );
        let got = plan(&[folders[2].clone(), folders[0].clone()], bound, "juchu", Some("feature"));
        assert_eq!(got.wanted.len(), 1, "`--branch` is the `folder`'s only, even when that one isn't sent");
        assert!(got.wanted.iter().all(|w| w.branch.is_none()));
        assert_eq!(plan(&[], bound, "juchu", None), Plan::default());
    }

    #[test]
    fn a_folder_the_authority_cant_send_stops_the_run() {
        let dir = scratch("folders-unsent");
        let data = data_with_copies(&dir, "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\n");
        let (auth, _) = fleet(&data);
        let (t, _) = member(&data, "auth", auth);
        let bound = dir.join("src/cfg");
        std::fs::create_dir_all(&bound).unwrap();
        let src = repo_with_branches(&dir.join("src"), "web");
        let want = |config: &str, landed: Option<&str>| Wanted {
            config: config.into(),
            to: "web".into(),
            host: bound.join(config),
            landed: landed.map(str::to_string),
            branch: None,
        };
        let err = |w: Wanted| send_planned(&[w], "juchu", &t).unwrap_err();
        let e = err(want("../gone", None));
        assert!(e.starts_with("cannot bring `../gone` to juchu: ") && e.contains("doesn't resolve here"), "{e}");
        std::fs::create_dir_all(src.join("sub")).unwrap();
        let e = err(want("../web/sub", None));
        assert!(e.contains("isn't a git checkout"), "a checkout's subdir: {e}");
        let e = err(want("../web", Some("0123456789abcdef")));
        assert!(e.contains("was landed as repo 0123456789abcdef") && e.contains("here is repo"), "{e}");
        let head = git(&src, &["rev-parse", "HEAD"]);
        git(&src, &["checkout", "-q", "--detach", &head]);
        let e = err(want("../web", None));
        assert!(e.contains("detached HEAD"), "{e}");
        assert!(!data.join("mesh/tree/web").exists(), "nothing sent");
        git(&src, &["checkout", "-q", "main"]);
        assert_eq!(send_planned(&[want("../web", None)], "juchu", &t).unwrap(), ["note: sent `../web` (main) to juchu"]);
        assert!(data.join("mesh/tree/web/.git").join(MARKER).is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_folder_in_a_copy_says_how_to_get_it() {
        let text = missing_text("sandbox folder", "../web", Path::new("/d/mesh/tree/web"), "cfg", Some("juchu"));
        assert_eq!(
            text,
            "sandbox folder `../web` does not exist here (/d/mesh/tree/web): the signed config `cfg` carries no code; \
             run it from the fleet's authority `juchu` (which lands it from its checkout), or clone it there"
        );
        assert!(missing_text("`folders` entry", "../x", Path::new("/x"), "cfg", None).contains("run it from the fleet's authority (which"));

        let dir = scratch("folders-missing");
        let data = data_with_copies(&dir, "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\n");
        let copy = mesh::tree_path(&data, "cfg");
        let tree = std::fs::canonicalize(data.join("mesh/tree")).unwrap();
        let got = missing_in(&data, &copy, "sandbox folder", "../web").unwrap();
        assert!(got.contains(&format!("({})", tree.join("web").display())) && got.contains("authority (which"), "{got}");
        fleet(&data);
        assert!(missing_in(&data, &copy, "sandbox folder", "../web").unwrap().contains("authority `auth`"));
        assert_eq!(missing_in(&data, &copy.join("sub"), "sandbox folder", "../web"), None);
        assert_eq!(missing_in(&data, &dir, "sandbox folder", "../web"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
