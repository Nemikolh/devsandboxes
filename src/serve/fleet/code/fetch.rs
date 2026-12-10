//! Fetch-back (docs/architecture/daemon/fleet.md, *Fetch-back*): a placed instance's branch and WIP come back to the host
//! that placed it, as hidden refs in the checkout the placement came from.
//!
//! - **On the worker** ([`fetch_call`], `instances.fetch` from a link
//!   peer): the instance's `folder` working tree snapshotted onto
//!   `refs/devsandbox/wip/<instance_id>` (kept there: the instance's latest
//!   WIP), its branch and that ref bundled `--not` the asker's haves into
//!   `<the asker's fleet root>/out/<token>.bundle`, for the asker to pull
//!   ([`serves`]: only files under its own `out/`, each removed once pulled;
//!   ones older than [`OUT_STALE`] swept when a new one is made).
//! - **On the placing host** ([`fetch_back`], `placements.fetch` from a
//!   local client): the placement's local checkout from `placements.json`
//!   (never from the worker's answer), its tips as the haves, the worker's
//!   answer pulled on a `TRANSFER` stream this host opened
//!   (`Transfer::pull`), its objects unbundled into the checkout and
//!   [`land`]ed as `refs/devsandbox/<machine>/<instance>/heads/<branch>`
//!   and `…/wip`: the user's branches, index, `HEAD` and working tree are
//!   never touched.
//! - **From a clone** ([`clone_back`], `devsandbox fetch` of a local
//!   instance on `checkout = "clone"`, docs/architecture/instances/worktrees.md,
//!   *Clones*): the same snapshot and bundle, made on the clone (or the
//!   instance's worktree of it) into a temp file in the checkout's git dir,
//!   and [`land_refs`]ed as `refs/devsandbox/clone/<instance>/…`: the clone
//!   is sandbox-written, so only its objects and the refs named here cross.
//!
//! A placement brings back only the sandbox's `folder` repo; a clone
//! instance brings back its `folder` and each `folders` clone.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::repo::{self, QUICK, Repo, WHOLE, run};
use super::{BUNDLE_LIMIT, Transfer, wip};
use crate::commands::run::host_git;
use crate::serve::api::ApiError;
use crate::serve::fleet::placed::MovedFolder;
use crate::serve::fleet::placements::Entry;
use crate::serve::fleet::transfer::Receivers;
use crate::state::{Instance, State};

pub const FETCH_METHOD: &str = "instances.fetch";
pub const PLACEMENTS_FETCH: &str = "placements.fetch";
pub const FETCH_KIND: &str = "fetch-bundle";
pub const OUT_DIR: &str = "out";
pub const OUT_STALE: Duration = Duration::from_secs(60 * 60);
pub const FETCH_WAIT: Duration = Duration::from_secs(2 * WHOLE.as_secs() + 5 * 60);
pub const CLI_WAIT: Duration = Duration::from_secs(4 * 60 * 60);

/// `instances.fetch`'s answer (`InstancesFetched`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fetched {
    /// The repo's identity over the WIP's history (`repo::identity`).
    pub repo: String,
    pub branch: String,
    /// `refs/heads/<branch>` and `refs/devsandbox/wip/<instance_id>`, each at
    /// its commit.
    pub refs: BTreeMap<String, String>,
    /// The bundle's name under `out/` to pull, `None` when the asker has
    /// every commit already.
    pub bundle: Option<String>,
}

/// `placements.fetch`'s answer (`PlacementsFetched`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchedBack {
    pub machine: String,
    pub instance: String,
    /// The local checkout the refs are in.
    pub folder: PathBuf,
    /// The refs set there, full name → commit.
    pub refs: BTreeMap<String, String>,
    /// The bundle's size in bytes (0: nothing new came).
    pub fetched: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Before {
    Nothing,
    Required,
    Skipped,
    BestEffort,
}

pub fn before(method: &str, params: &Value, placed: bool) -> Before {
    let flag = |k: &str| params.get(k).and_then(Value::as_bool);
    match method {
        _ if !placed => Before::Nothing,
        "rm" if flag("force") == Some(true) => Before::Skipped,
        "rm" => Before::Required,
        "instances.done" if flag("done") == Some(true) => Before::BestEffort,
        _ => Before::Nothing,
    }
}

pub fn find_instance<'a>(state: &'a State, name: &str) -> Option<(&'a String, &'a Instance)> {
    state.instances.get_key_value(name).or_else(|| state.instances.iter().find(|(k, i)| id_of(k, i) == name))
}

fn id_of<'a>(key: &'a str, i: &'a Instance) -> &'a str {
    if i.instance_id.is_empty() { key } else { &i.instance_id }
}

pub fn fetch_call(state: &State, fleet_root: &Path, params: &Value) -> Result<Value, ApiError> {
    let instance = params.get("instance").and_then(Value::as_str).ok_or_else(|| ApiError::invalid(format!("`{FETCH_METHOD}` needs `instance`")))?;
    let haves = match params.get("haves") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) if list.len() <= repo::HAVES_CAP => list
            .iter()
            .map(|v| {
                let id = v.as_str().ok_or_else(|| ApiError::invalid("`haves` holds commit ids"))?;
                repo::check_oid(id).map_err(|e| ApiError::invalid(format!("{e:#}")))?;
                Ok(id.to_string())
            })
            .collect::<Result<_, ApiError>>()?,
        Some(_) => return Err(ApiError::invalid(format!("`haves` is a list of at most {} commit ids", repo::HAVES_CAP))),
    };
    let (key, inst) = find_instance(state, instance).ok_or_else(|| ApiError::not_found(format!("no instance `{instance}`")))?;
    let fetched = fetch_of(id_of(key, inst), inst, fleet_root, &haves).map_err(|e| ApiError::failed(format!("{e:#}")))?;
    serde_json::to_value(fetched).map_err(|e| ApiError::internal(e.into()))
}

pub fn fetch_of(id: &str, inst: &Instance, fleet_root: &Path, haves: &[String]) -> Result<Fetched> {
    let folder = &inst.folder;
    let wip_ref = format!("refs/devsandbox/wip/{id}");
    wip::check_wip_ref(&wip_ref).with_context(|| format!("instance id `{id}` can't name a ref"))?;
    let Some(checkout) = repo::probe(folder)? else { bail!("{} isn't a git checkout", folder.display()) };
    let branch = match (&inst.worktree, &inst.branch, checkout.branch) {
        (Some(_), Some(b), _) => b.clone(),
        (_, _, Some(b)) => b,
        _ => bail!("{} has a detached HEAD (check out a branch there first)", folder.display()),
    };
    repo::check_branch(&branch)?;
    let heads = format!("refs/heads/{branch}");
    let snap = kept_snapshot(folder, &wip_ref)?;
    let tip = repo::commit_at(Repo::Checkout(folder), &heads)?.with_context(|| format!("{} has no commit on {branch} yet", folder.display()))?;
    let id = repo::identity(Repo::Checkout(folder), &wip_ref)?;
    let out = fleet_root.join(OUT_DIR);
    super::real_dir(&out)?;
    sweep(&out, OUT_STALE);
    let name = format!("{}.bundle", repo::nonce());
    let file = out.join(&name);
    let made = repo::bundle_refs(Repo::Checkout(folder), &[&heads, &wip_ref], haves, &file).inspect_err(|_| {
        let _ = std::fs::remove_file(&file);
    })?;
    let refs = [(heads, tip), (wip_ref, snap.wip)].into();
    Ok(Fetched { repo: id, branch, refs, bundle: made.then_some(name) })
}

fn kept_snapshot(folder: &Path, wip_ref: &str) -> Result<wip::Snapshot> {
    let old = repo::commit_at(Repo::Checkout(folder), wip_ref)?;
    let mut snap = wip::snapshot(folder, wip_ref)?;
    if let Some(old) = old.filter(|o| *o != snap.wip)
        && same_snapshot(folder, old.as_str(), &snap.wip)?
    {
        run(host_git(folder)?.args(["update-ref", wip_ref, &old]), QUICK).with_context(|| format!("cannot set {wip_ref}"))?;
        snap.wip = old;
    }
    Ok(snap)
}

fn same_snapshot(checkout: &Path, a: &str, b: &str) -> Result<bool> {
    repo::check_oid(a)?;
    repo::check_oid(b)?;
    let out = run(host_git(checkout)?.args(["rev-parse", &format!("{a}^{{tree}}"), &format!("{a}^"), &format!("{b}^{{tree}}"), &format!("{b}^")]), QUICK)?;
    let ids: Vec<&str> = out.lines().collect();
    Ok(ids.len() == 4 && ids[0] == ids[2] && ids[1] == ids[3])
}

fn sweep(out: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(out) else { return };
    let now = SystemTime::now();
    for e in entries.flatten() {
        let Ok(meta) = e.path().symlink_metadata() else { continue };
        let old = meta.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|d| d > age);
        if meta.is_file() && old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

fn is_out_name(name: &str) -> bool {
    name.strip_suffix(".bundle").is_some_and(|t| !t.is_empty() && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-')))
}

pub fn serves(fleet_root: &Path, receivers: Receivers) -> Receivers {
    let out = fleet_root.join(OUT_DIR);
    receivers.serves(
        FETCH_KIND,
        move |name| {
            if !is_out_name(name) {
                bail!("`{name}` isn't a bundle this host makes");
            }
            if !out.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                bail!("no {name} to pull here");
            }
            let path = out.join(name);
            match path.symlink_metadata() {
                Ok(m) if m.is_file() => Ok(path),
                Ok(_) => bail!("{name} isn't a file"),
                Err(_) => bail!("no {name} to pull here"),
            }
        },
        |path| {
            let _ = std::fs::remove_file(path);
        },
    )
}

pub const CLONE_REFS: &str = "clone";

pub fn hidden_prefix(machine: &str, instance: &str) -> Result<String> {
    for (what, c) in [("machine", machine), ("instance", instance)] {
        ref_component(what, c)?;
    }
    if matches!(machine, "wip" | "root" | CLONE_REFS) {
        bail!("machine name `{machine}` can't name a ref (devsandbox keeps refs/devsandbox/{machine} for itself)");
    }
    Ok(format!("refs/devsandbox/{machine}/{instance}"))
}

pub fn clone_prefix(instance: &str) -> Result<String> {
    ref_component("instance", instance)?;
    Ok(format!("refs/devsandbox/{CLONE_REFS}/{instance}"))
}

fn ref_component(what: &str, c: &str) -> Result<()> {
    if c.contains('/') || repo::check_branch(c).is_err() {
        bail!("{what} name `{c}` can't name a ref");
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClonedBack {
    pub refs: BTreeMap<String, String>,
    pub fetched: u64,
}

pub fn clone_back(tree: &Path, id: &str, recorded: Option<&str>, checkout: &Path, prefix: &str) -> Result<ClonedBack> {
    let wip_ref = format!("refs/devsandbox/wip/{id}");
    wip::check_wip_ref(&wip_ref).with_context(|| format!("instance id `{id}` can't name a ref"))?;
    let Some(at) = repo::probe(tree)? else { bail!("{} isn't a git checkout", tree.display()) };
    if repo::probe(checkout)?.is_none() {
        bail!("{} isn't a git checkout any more", checkout.display());
    }
    let branch = recorded.map(str::to_string).or(at.branch);
    if let Some(b) = &branch {
        repo::check_branch(b)?;
    }
    let snap = kept_snapshot(tree, &wip_ref)?;
    let mut set = BTreeMap::new();
    let mut sources = Vec::new();
    if let Some(b) = &branch {
        let heads = format!("refs/heads/{b}");
        let tip = repo::commit_at(Repo::Checkout(tree), &heads)?.with_context(|| format!("{} has no commit on {b} yet", tree.display()))?;
        set.insert(format!("{prefix}/heads/{b}"), tip);
        sources.push(heads);
    }
    set.insert(format!("{prefix}/wip"), snap.wip);
    sources.push(wip_ref);
    let haves = repo::tips(Repo::Checkout(checkout))?;
    let file = repo::TempPath::new(&Repo::Checkout(checkout).git_dir()?, "fetch");
    let names: Vec<&str> = sources.iter().map(String::as_str).collect();
    let made = repo::bundle_refs(Repo::Checkout(tree), &names, &haves, &file.0)?;
    let fetched = match made {
        true => file.0.metadata().with_context(|| format!("cannot read {}", file.0.display()))?.len(),
        false => 0,
    };
    let refs = land_refs(checkout, set, made.then_some(file.0.as_path()))?;
    Ok(ClonedBack { refs, fetched })
}

pub fn fetch_back(entry: &Entry, ask: impl FnOnce(&[String]) -> Result<Fetched>, t: &dyn Transfer) -> Result<FetchedBack> {
    let prefix = hidden_prefix(&entry.machine, &entry.instance)?;
    let moved = entry.moved.as_ref().with_context(|| format!("{}/{} was placed with no repo from this host", entry.machine, entry.instance))?;
    let local = &moved.local;
    check_local(entry, moved)?;
    let haves = repo::tips(Repo::Checkout(local))?;
    let fetched = ask(&haves)?;
    if fetched.repo != moved.repo {
        bail!("{} on {} is repo {}, not {} as placed from {}", entry.instance, entry.machine, fetched.repo, moved.repo, local.display());
    }
    let file = repo::TempPath::new(&Repo::Checkout(local).git_dir()?, "fetch");
    let (bundle, size) = match &fetched.bundle {
        Some(name) => {
            let size = t.pull(FETCH_KIND, name, BUNDLE_LIMIT, &file.0).with_context(|| format!("cannot pull {name} from {}", entry.machine))?;
            (Some(file.0.as_path()), size)
        }
        None => (None, 0),
    };
    let refs = land(local, &prefix, &fetched, bundle)?;
    Ok(FetchedBack { machine: entry.machine.clone(), instance: entry.instance.clone(), folder: local.clone(), refs, fetched: size })
}

pub fn check_local(entry: &Entry, moved: &MovedFolder) -> Result<()> {
    let local = &moved.local;
    if repo::probe(local)?.is_none() {
        bail!("{} (where {}/{} was placed from) isn't a git checkout any more", local.display(), entry.machine, entry.instance);
    }
    let heads = format!("refs/heads/{}", moved.branch);
    for rev in [heads.as_str(), repo::ROOT_REF, "HEAD"] {
        if repo::commit_at(Repo::Checkout(local), rev)?.is_some() && repo::identity(Repo::Checkout(local), rev)? == moved.repo {
            return Ok(());
        }
    }
    bail!("{} isn't repo {} any more (where {}/{} was placed from)", local.display(), moved.repo, entry.machine, entry.instance)
}

pub fn land(checkout: &Path, prefix: &str, fetched: &Fetched, bundle: Option<&Path>) -> Result<BTreeMap<String, String>> {
    repo::check_branch(&fetched.branch)?;
    let heads = format!("refs/heads/{}", fetched.branch);
    let tip = fetched.refs.get(&heads).with_context(|| format!("the answer has no {heads}"))?;
    let wips: Vec<&String> = fetched.refs.iter().filter(|(n, _)| **n != heads).map(|(_, id)| id).collect();
    let ([wip_id], true) = (wips.as_slice(), fetched.refs.keys().all(|n| *n == heads || n.starts_with("refs/devsandbox/wip/"))) else {
        bail!("the answer carries {heads} and one WIP ref, not {}", fetched.refs.keys().cloned().collect::<Vec<_>>().join(", "));
    };
    let set: BTreeMap<String, String> = [(format!("{prefix}/heads/{}", fetched.branch), tip.clone()), (format!("{prefix}/wip"), (*wip_id).clone())].into();
    land_refs(checkout, set, bundle)
}

pub fn land_refs(checkout: &Path, set: BTreeMap<String, String>, bundle: Option<&Path>) -> Result<BTreeMap<String, String>> {
    for (name, id) in &set {
        repo::check_ref(name)?;
        repo::check_oid(id)?;
    }
    if let Some(b) = bundle {
        repo::unbundle_into(Repo::Checkout(checkout), b)?;
    }
    for id in set.values() {
        if repo::commit_at(Repo::Checkout(checkout), id)?.as_deref() != Some(id.as_str()) {
            bail!("commit {id} is neither in the bundle nor already in {}", checkout.display());
        }
    }
    for (name, id) in &set {
        run(host_git(checkout)?.args(["update-ref", name, id]), QUICK).with_context(|| format!("cannot set {name}"))?;
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;

    use serde_json::json;

    use super::super::repo::tests::{git, repo_with_branches, scratch};
    use super::*;

    fn state(body: &str) -> State {
        toml::from_str(body).unwrap()
    }

    fn pair() -> (UnixStream, UnixStream) {
        let (a, b) = UnixStream::pair().unwrap();
        for s in [&a, &b] {
            s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            s.set_write_timeout(Some(Duration::from_secs(30))).unwrap();
        }
        (a, b)
    }

    fn instance_toml(name: &str, id: &str, folder: &Path, extra: &str) -> String {
        format!(
            "[instance.{name}]\nsandbox = \"web\"\ninstance_id = \"{id}\"\ncontainer = \"c-{name}\"\nworkspace = \"/w\"\ncreated_unix = 0\nfolder = \"{}\"\n{extra}",
            folder.display()
        )
    }

    fn user_state(repo: &Path) -> Vec<String> {
        vec![
            std::fs::read(repo.join(".git/index")).map(|b| super::super::short_hash(&b)).unwrap_or_default(),
            git(repo, &["status", "--porcelain=v1", "-uall"]),
            git(repo, &["symbolic-ref", "HEAD"]),
            git(repo, &["for-each-ref", "refs/heads"]),
            git(repo, &["stash", "list"]),
        ]
    }

    fn out_files(fleet: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(fleet.join(OUT_DIR)).map(|d| d.flatten().map(|e| e.file_name().into_string().unwrap()).collect()).unwrap_or_default();
        names.sort();
        names
    }

    #[test]
    fn the_worker_bundles_a_direct_instances_branch_and_wip() {
        let dir = scratch("fetch-direct");
        let web = repo_with_branches(&dir, "web");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::write(web.join("README"), "dirty\n").unwrap();
        let s = state(&instance_toml("web", "web-id", &web, ""));
        let got = fetch_call(&s, &fleet, &json!({"instance": "web"})).unwrap();
        crate::serve::dts::assert_matches("InstancesFetched", &got);
        let f: Fetched = serde_json::from_value(got).unwrap();
        assert_eq!(f.branch, "main");
        let main = git(&web, &["rev-parse", "main"]);
        let wip = git(&web, &["rev-parse", "refs/devsandbox/wip/web-id"]);
        assert_eq!(f.refs, [("refs/heads/main".to_string(), main.clone()), ("refs/devsandbox/wip/web-id".to_string(), wip.clone())].into());
        assert_eq!(git(&web, &["show", &format!("{wip}:README")]), "dirty", "the WIP ref stays on the worker");
        assert_eq!(f.repo, repo::identity(Repo::Checkout(&web), "HEAD").unwrap());
        let name = f.bundle.clone().unwrap();
        assert!(is_out_name(&name), "{name}");
        assert_eq!(out_files(&fleet), [name.clone()], "only under the peer's out/");
        assert_eq!(git(&web, &["status", "--porcelain=v1"]), "M README", "the worker's checkout untouched");
        let again: Fetched =
            serde_json::from_value(fetch_call(&s, &fleet, &json!({"instance": "web-id", "haves": [main, wip]})).unwrap()).unwrap();
        assert_eq!(again.bundle, None, "by its id too; with every commit as a have there is nothing new");
        assert_eq!(out_files(&fleet), [name]);
        let code = |p: Value| fetch_call(&s, &fleet, &p).unwrap_err().code;
        assert_eq!(code(json!({})), "invalid");
        assert_eq!(code(json!({"instance": "nope"})), "not-found");
        assert_eq!(code(json!({"instance": "web", "haves": ["HEAD"]})), "invalid");
        git(&web, &["checkout", "-q", "--detach"]);
        let err = fetch_call(&s, &fleet, &json!({"instance": "web"})).unwrap_err();
        assert!(err.code == "failed" && err.message.contains("detached HEAD"), "{err:?}");
        let bad = state(&instance_toml("web", "a..b", &web, ""));
        assert!(fetch_call(&bad, &fleet, &json!({"instance": "web"})).unwrap_err().message.contains("can't name a ref"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_worker_bundles_a_worktree_instance_from_its_worktree() {
        let dir = scratch("fetch-worktree");
        let web = repo_with_branches(&dir, "web");
        let wt = dir.join("wt");
        git(&web, &["worktree", "add", "-q", "-b", "joan/web-2", wt.to_str().unwrap()]);
        std::fs::write(wt.join("new"), "n\n").unwrap();
        git(&wt, &["add", "new"]);
        git(&wt, &["commit", "-q", "-m", "on the worktree"]);
        std::fs::write(wt.join("untracked"), "u\n").unwrap();
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let extra = format!("base_folder = \"{}\"\nworktree = \"{}\"\nbranch = \"joan/web-2\"\n", web.display(), wt.display());
        let s = state(&instance_toml("web-2", "web-2", &wt, &extra));
        let f: Fetched = serde_json::from_value(fetch_call(&s, &fleet, &json!({"instance": "web-2"})).unwrap()).unwrap();
        assert_eq!(f.branch, "joan/web-2");
        assert_eq!(f.refs["refs/heads/joan/web-2"], git(&wt, &["rev-parse", "HEAD"]));
        let wip = &f.refs["refs/devsandbox/wip/web-2"];
        assert_eq!(git(&web, &["show", &format!("{wip}:untracked")]), "u");
        let bundle = fleet.join(OUT_DIR).join(f.bundle.unwrap());
        let listed = git(&web, &["bundle", "list-heads", bundle.to_str().unwrap()]);
        assert!(listed.contains("refs/heads/joan/web-2") && listed.contains("refs/devsandbox/wip/web-2"), "the bundle carries both refs: {listed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unchanged_snapshot_keeps_the_previous_wip_commit_so_a_second_fetch_carries_nothing() {
        let dir = scratch("fetch-same-wip");
        let web = repo_with_branches(&dir, "web");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        std::fs::write(web.join("README"), "dirty\n").unwrap();
        let s = state(&instance_toml("web", "web-id", &web, ""));
        let first: Fetched = serde_json::from_value(fetch_call(&s, &fleet, &json!({"instance": "web"})).unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        let haves: Vec<String> = first.refs.values().cloned().collect();
        let second: Fetched = serde_json::from_value(fetch_call(&s, &fleet, &json!({"instance": "web", "haves": haves})).unwrap()).unwrap();
        assert_eq!(second.refs, first.refs);
        assert_eq!(second.bundle, None);
        assert_eq!(git(&web, &["rev-parse", "refs/devsandbox/wip/web-id"]), first.refs["refs/devsandbox/wip/web-id"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_instance_without_an_instance_id_is_named_by_its_key() {
        let dir = scratch("fetch-no-id");
        let s = state(&instance_toml("web", "", &dir, ""));
        let (key, inst) = find_instance(&s, "web").unwrap();
        assert_eq!(id_of(key, inst), "web");
        assert!(find_instance(&s, "other").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_waits_nest_the_worker_inside_the_asker_inside_the_cli() {
        assert!(FETCH_WAIT > WHOLE * 2);
        assert!(CLI_WAIT > FETCH_WAIT + WHOLE);
    }

    #[test]
    fn stale_out_files_are_swept() {
        let dir = scratch("fetch-sweep");
        let out = dir.join("out");
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(out.join("old.bundle"), "x").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        sweep(&out, Duration::from_millis(10));
        assert!(!out.join("old.bundle").exists());
        assert!(out.join("sub").exists(), "only files");
        std::fs::write(out.join("new.bundle"), "x").unwrap();
        sweep(&out, OUT_STALE);
        assert!(out.join("new.bundle").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_peers_own_out_files_are_served() {
        let dir = scratch("fetch-serves");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(fleet.join(OUT_DIR)).unwrap();
        std::fs::write(fleet.join("secret.bundle"), "s").unwrap();
        std::fs::write(fleet.join(OUT_DIR).join("1a-2.bundle"), "body").unwrap();
        std::os::unix::fs::symlink(fleet.join("secret.bundle"), fleet.join(OUT_DIR).join("2b.bundle")).unwrap();
        let r = Arc::new(serves(&fleet, Receivers::new(|_| {})));
        let pull = |name: &str| {
            let dest = dir.join("got");
            let _ = std::fs::remove_file(&dest);
            let (a, b) = pair();
            let r = Arc::clone(&r);
            let server = std::thread::spawn(move || r.receive(b));
            let got = crate::serve::fleet::transfer::pull(a, FETCH_KIND, name, 100, &dest);
            let _ = server.join().unwrap();
            got.map(|n| (n, std::fs::read_to_string(&dest).unwrap()))
        };
        assert_eq!(pull("1a-2.bundle").unwrap(), (4, "body".to_string()));
        assert!(!fleet.join(OUT_DIR).join("1a-2.bundle").exists(), "removed once pulled");
        for (name, why) in [("1a-2.bundle", "no 1a-2.bundle"), ("2b.bundle", "isn't a file"), ("secret.txt", "isn't a bundle"), ("..", "bad transfer name")] {
            let err = format!("{:#}", pull(name).unwrap_err());
            assert!(err.contains(why), "{name}: {err}");
        }
        assert!(fleet.join("secret.bundle").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rm_fetches_back_first_unless_forced_and_done_best_effort() {
        assert_eq!(before("rm", &json!({"instance": "web-2"}), true), Before::Required);
        assert_eq!(before("rm", &json!({"instance": "web-2", "force": false, "ask": true}), true), Before::Required);
        assert_eq!(before("rm", &json!({"instance": "web-2", "force": true}), true), Before::Skipped);
        assert_eq!(before("rm", &json!({"instance": "web-2"}), false), Before::Nothing, "not placed from here");
        assert_eq!(before("rm", &json!({"instance": "web-2", "force": true}), false), Before::Nothing);
        assert_eq!(before("instances.done", &json!({"instance": "web-2", "done": true}), true), Before::BestEffort);
        assert_eq!(before("instances.done", &json!({"instance": "web-2", "done": false}), true), Before::Nothing, "undone");
        assert_eq!(before("instances.done", &json!({"instance": "web-2", "done": true}), false), Before::Nothing);
        assert_eq!(before("stop", &json!({"instance": "web-2"}), true), Before::Nothing);
    }

    #[test]
    fn hidden_refs_take_plain_names_only() {
        assert_eq!(hidden_prefix("lap", "web-2").unwrap(), "refs/devsandbox/lap/web-2");
        for (m, i) in [("a/b", "x"), ("lap", "a/b"), ("..", "x"), ("lap", "-x"), ("lap", ""), ("wip", "x"), ("root", "x"), ("clone", "x"), ("lap", "x.lock")] {
            assert!(hidden_prefix(m, i).is_err(), "{m}/{i}");
        }
        assert_eq!(clone_prefix("web-2").unwrap(), "refs/devsandbox/clone/web-2");
        for i in ["a/b", "", "-x", "x.lock"] {
            assert!(clone_prefix(i).is_err(), "{i}");
        }
    }

    fn placed(tag: &str) -> (PathBuf, PathBuf, PathBuf, Entry) {
        let dir = scratch(tag);
        let web = repo_with_branches(&dir, "web");
        let there = dir.join("there");
        git(&dir, &["clone", "-q", web.to_str().unwrap(), there.to_str().unwrap()]);
        std::fs::write(there.join("README"), "worker\n").unwrap();
        git(&there, &["commit", "-q", "-am", "on the worker"]);
        std::fs::write(there.join("wip"), "uncommitted\n").unwrap();
        let moved = MovedFolder {
            local: web.clone(),
            remote: there.clone(),
            repo: repo::identity(Repo::Checkout(&web), "HEAD").unwrap(),
            branch: "main".into(),
        };
        let entry = Entry {
            id: "P-0123456789AB".into(),
            machine: "lap".into(),
            instance: "web-2".into(),
            sandbox: "web".into(),
            root: dir.join("cfg"),
            profile: None,
            moved: Some(moved),
            remotes: Default::default(),
            github: Vec::new(),
            claims: Vec::new(),
            lfs: None,
            sent: None,
        };
        (dir, web, there, entry)
    }

    struct OutDir(PathBuf);
    impl Transfer for OutDir {
        fn send(&self, _: &crate::serve::fleet::transfer::Header, _: &mut dyn std::io::Read) -> Result<()> {
            unreachable!()
        }
        fn pull(&self, kind: &str, name: &str, limit: u64, dest: &Path) -> Result<u64> {
            let (a, b) = pair();
            let r = serves(&self.0, Receivers::new(|_| {}));
            let server = std::thread::spawn(move || r.receive(b).map(|_| ()));
            let got = crate::serve::fleet::transfer::pull(a, kind, name, limit, dest);
            server.join().unwrap()?;
            got
        }
    }

    #[test]
    fn fetch_back_lands_hidden_refs_only() {
        let (dir, web, there, entry) = placed("fetch-back");
        std::fs::write(web.join("README"), "local dirty\n").unwrap();
        git(&web, &["stash", "-q"]);
        std::fs::write(web.join("F2"), "untracked here\n").unwrap();
        let before = user_state(&web);
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let s = state(&instance_toml("web-2", "web-2", &there, ""));
        let ask = |haves: &[String]| -> Result<Fetched> {
            let v = fetch_call(&s, &fleet, &json!({"instance": "web-2", "haves": haves})).map_err(|e| anyhow::anyhow!(e.message))?;
            Ok(serde_json::from_value(v)?)
        };
        let got = fetch_back(&entry, ask, &OutDir(fleet.clone())).unwrap();
        crate::serve::dts::assert_matches("PlacementsFetched", &serde_json::to_value(&got).unwrap());
        assert!(got.fetched > 0);
        let heads = "refs/devsandbox/lap/web-2/heads/main";
        assert_eq!(got.refs.keys().collect::<Vec<_>>(), [heads, "refs/devsandbox/lap/web-2/wip"]);
        assert_eq!(git(&web, &["rev-parse", heads]), git(&there, &["rev-parse", "main"]));
        assert_eq!(git(&web, &["show", "refs/devsandbox/lap/web-2/wip:wip"]), "uncommitted");
        assert_eq!(git(&web, &["show", &format!("{heads}:README")]), "worker");
        assert_eq!(user_state(&web), before, "the user's branches, index, HEAD, tree and stash are untouched");
        assert_eq!(out_files(&fleet), Vec::<String>::new(), "pulled, so removed");
        let temps: Vec<_> = std::fs::read_dir(web.join(".git")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("devsandbox-")).collect();
        assert!(temps.is_empty(), "{temps:?}");

        let again = fetch_back(&entry, ask, &OutDir(fleet.clone())).unwrap();
        assert_eq!((again.fetched, &again.refs), (0, &got.refs));

        let err = |e: &Entry| format!("{:#}", fetch_back(e, ask, &OutDir(fleet.clone())).unwrap_err());
        assert!(err(&Entry { machine: "a/b".into(), ..entry.clone() }).contains("can't name a ref"), "a placement whose names can't be refs");
        let moved = entry.moved.clone().unwrap();
        let other_repo = Entry { moved: Some(MovedFolder { repo: "0000000000000000".into(), ..moved.clone() }), ..entry.clone() };
        assert!(err(&other_repo).contains("isn't repo 0000000000000000 any more"), "a placement whose repo isn't the checkout's");
        assert!(err(&Entry { moved: None, ..entry.clone() }).contains("was placed with no repo from this host"), "nothing to land in");
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        git(&other, &["init", "-q", "-b", "main"]);
        git(&other, &["commit", "-q", "--allow-empty", "-m", "x"]);
        let other_s = state(&instance_toml("web-2", "web-2", &other, ""));
        let lie = |haves: &[String]| -> Result<Fetched> {
            let v = fetch_call(&other_s, &fleet, &json!({"instance": "web-2", "haves": haves})).map_err(|e| anyhow::anyhow!(e.message))?;
            Ok(serde_json::from_value(v)?)
        };
        let e = format!("{:#}", fetch_back(&entry, lie, &OutDir(fleet.clone())).unwrap_err());
        assert!(e.contains(&format!("not {} as placed from", moved.repo)), "{e}");
        assert_eq!(user_state(&web), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn cloned(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let dir = scratch(tag);
        let web = repo_with_branches(&dir, "web");
        std::fs::write(web.join("README"), "local dirty\n").unwrap();
        git(&web, &["stash", "-q"]);
        std::fs::write(web.join("F2"), "untracked here\n").unwrap();
        let clone = dir.join("clone");
        repo::copy_checkout(&web, &clone).unwrap();
        (dir, web, clone)
    }

    fn all_refs(repo: &Path) -> String {
        git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
    }

    fn temps(repo: &Path) -> Vec<String> {
        std::fs::read_dir(repo.join(".git")).unwrap().flatten().map(|e| e.file_name().into_string().unwrap()).filter(|n| n.starts_with("devsandbox-")).collect()
    }

    const PREFIX: &str = "refs/devsandbox/clone/web";

    #[test]
    fn a_clone_lands_its_branch_and_wip_in_the_checkout_as_hidden_refs_only() {
        let (dir, web, clone) = cloned("clone-back");
        std::fs::write(clone.join("README"), "clone\n").unwrap();
        git(&clone, &["commit", "-q", "-am", "on the clone"]);
        git(&clone, &["branch", "evil"]);
        git(&clone, &["tag", "evil"]);
        std::fs::write(clone.join("F"), "uncommitted\n").unwrap();
        std::fs::write(clone.join("new"), "untracked\n").unwrap();
        let (before, refs_before) = (user_state(&web), all_refs(&web));
        let clone_status = git(&clone, &["status", "--porcelain=v1", "-uall"]);

        let got = clone_back(&clone, "web-id", None, &web, PREFIX).unwrap();
        let heads = format!("{PREFIX}/heads/main");
        let wip = format!("{PREFIX}/wip");
        assert_eq!(got.refs.keys().collect::<Vec<_>>(), [&heads, &wip]);
        assert!(got.fetched > 0);
        assert_eq!(git(&web, &["rev-parse", &heads]), git(&clone, &["rev-parse", "main"]));
        assert_eq!(git(&web, &["show", &format!("{heads}:README")]), "clone");
        assert_eq!(git(&web, &["show", &format!("{wip}:F")]), "uncommitted");
        assert_eq!(git(&web, &["show", &format!("{wip}:new")]), "untracked");
        assert_eq!(git(&web, &["rev-parse", &format!("{wip}^")]), git(&clone, &["rev-parse", "main"]));
        assert_eq!(user_state(&web), before, "the user's branches, index, HEAD, tree and stash are untouched");
        let added: Vec<String> = all_refs(&web).lines().filter(|l| !refs_before.lines().any(|b| b == *l)).map(|l| l.split(' ').next().unwrap().to_string()).collect();
        assert_eq!(added, [heads.clone(), wip.clone()], "only the two refs, none of the clone's others");
        assert!(temps(&web).is_empty() && !web.join(".git/FETCH_HEAD").exists(), "{:?}", temps(&web));
        assert_eq!(git(&clone, &["status", "--porcelain=v1", "-uall"]), clone_status, "the clone's tree untouched");

        let again = clone_back(&clone, "web-id", None, &web, PREFIX).unwrap();
        assert_eq!((again.fetched, &again.refs), (0, &got.refs), "nothing new carries nothing");

        git(&clone, &["checkout", "-q", "--detach"]);
        let detached = clone_back(&clone, "web-id", None, &web, PREFIX).unwrap();
        assert_eq!(detached.refs.keys().collect::<Vec<_>>(), [&wip], "a detached tree lands its WIP only");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_of_a_clone_lands_its_recorded_branch() {
        let (dir, web, clone) = cloned("clone-back-wt");
        let wt = dir.join("two");
        git(&clone, &["worktree", "add", "-q", "-b", "sandbox/two", wt.to_str().unwrap()]);
        std::fs::write(wt.join("mine"), "two\n").unwrap();
        git(&wt, &["add", "mine"]);
        git(&wt, &["commit", "-q", "-m", "on two"]);
        let got = clone_back(&wt, "two", Some("sandbox/two"), &web, "refs/devsandbox/clone/two").unwrap();
        assert_eq!(got.refs["refs/devsandbox/clone/two/heads/sandbox/two"], git(&wt, &["rev-parse", "HEAD"]));
        assert_eq!(git(&web, &["for-each-ref", "--format=%(refname)", "refs/devsandbox/clone/two/heads"]), "refs/devsandbox/clone/two/heads/sandbox/two");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hostile_clone_runs_nothing_and_names_no_odd_ref() {
        let (dir, web, clone) = cloned("clone-back-hostile");
        let marker = dir.join("ran");
        let script = dir.join("run.sh");
        std::fs::write(&script, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
        std::fs::set_permissions(&script, <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755)).unwrap();
        for hook in ["reference-transaction", "post-index-change", "pre-auto-gc"] {
            std::fs::copy(&script, clone.join(".git/hooks").join(hook)).unwrap();
        }
        std::fs::write(clone.join("dirty"), "d\n").unwrap();
        let refs_before = all_refs(&web);
        git(&clone, &["config", "core.fsmonitor", script.to_str().unwrap()]);
        let err = format!("{:#}", clone_back(&clone, "web", None, &web, PREFIX).unwrap_err());
        assert!(err.contains("core.fsmonitor"), "an unrecorded clone's fsmonitor is refused: {err}");
        git(&clone, &["config", "--unset", "core.fsmonitor"]);
        clone_back(&clone, "web", None, &web, PREFIX).unwrap();
        assert!(!marker.exists(), "no hook ran");

        git(&clone, &["checkout", "-q", "-b", "we#ird"]);
        let landed = all_refs(&web);
        let err = format!("{:#}", clone_back(&clone, "web", None, &web, PREFIX).unwrap_err());
        assert!(err.contains("isn't a branch name devsandbox moves"), "{err}");
        assert_eq!(all_refs(&web), landed, "nothing landed");
        assert!(clone_back(&clone, "web", Some("-x"), &web, PREFIX).is_err(), "nor a recorded one");
        assert!(clone_back(&clone, "a..b", None, &web, PREFIX).unwrap_err().to_string().contains("can't name a ref"));

        git(&clone, &["checkout", "-q", "main"]);
        std::fs::write(clone.join(".git/objects/info/alternates"), format!("{}\n", web.join(".git/objects").display())).unwrap();
        assert!(format!("{:#}", clone_back(&clone, "web", None, &web, PREFIX).unwrap_err()).contains("alternates"));
        assert_eq!(all_refs(&web), landed);
        assert_ne!(landed, refs_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn landing_refuses_an_answer_it_cant_check() {
        let (dir, web, _, _) = placed("fetch-land");
        let main = git(&web, &["rev-parse", "main"]);
        let f = |refs: &[(&str, &str)]| Fetched {
            repo: "0".repeat(16),
            branch: "main".into(),
            refs: refs.iter().map(|(n, id)| (n.to_string(), id.to_string())).collect(),
            bundle: None,
        };
        let prefix = "refs/devsandbox/lap/web-2";
        let err = |fetched: &Fetched| format!("{:#}", land(&web, prefix, fetched, None).unwrap_err());
        assert!(err(&f(&[("refs/devsandbox/wip/x", &main)])).contains("no refs/heads/main"));
        assert!(err(&f(&[("refs/heads/main", &main), ("refs/heads/other", &main)])).contains("one WIP ref"));
        assert!(err(&f(&[("refs/heads/main", &main), ("refs/devsandbox/wip/x", &"1".repeat(40))])).contains("neither in the bundle"));
        assert_eq!(git(&web, &["for-each-ref", "refs/devsandbox"]), "", "nothing set");
        let ok = land(&web, prefix, &f(&[("refs/heads/main", &main), ("refs/devsandbox/wip/x", &main)]), None).unwrap();
        assert_eq!(ok.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
