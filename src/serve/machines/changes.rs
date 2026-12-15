//! Membership changes over the links: the fleet's authority signs them
//! and pushes its log to every connected machine after each one; any
//! other member proposes them to the authority, whose key never signs on
//! a remote request alone (docs/architecture/daemon/fleet.md,
//! *Approvals and pushes*). A host a push misses catches up at its next
//! link's proof.
//!
//! A host follows what a change it stored does to its links (a moved
//! control plane, its own key rotated: every link ends and redials) only
//! once the change has left it: cycling first would cut the links
//! carrying it.
//!
//! Config versions and build pins are signed by the authority's own verbs
//! and daemon only, never proposed. A `fleet.sync` installs a moved config
//! head before it answers or sends the log on, so a push that reached a
//! machine left the config there, and one that didn't names it. The
//! machines a version's push missed are kept in memory per data dir (so
//! daemons sharing a process keep theirs apart) for a verb on the
//! unchanged root to re-send to.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::api::{self, Ctx};
use super::leave::{self, After, Authority, Missed, Removed};
use super::service::Handle;
use crate::serve::api::{ApiError, parse};
use crate::serve::fleet::identity::{FileKeyStore, KeyStore, PublicKey, Signer, SigningKey};
use crate::serve::fleet::member::{self, ControlPlane};
use crate::serve::fleet::membership::{self, Op, Pin, Stored, Wire, countersign_rotate};
use crate::serve::fleet::update::{self, Build};
use crate::serve::fleet::membership_api;
use crate::serve::fleet::mesh;
use crate::serve::fleet::proposals::{self, Change, Proposal};

type Answer = Result<Value, ApiError>;

const ALL_MACHINES: &str = "*";

pub const SYNC_WAIT: Duration = Duration::from_secs(10 * 60);

/// What a change signed on the authority did: `machines.rm`'s answer
/// there (`type: revoked`), and `membership.approve`'s.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Signed {
    /// The member the change is about.
    pub name: String,
    /// The entry signed, as the log says it (``revoke `pi` ``).
    pub change: String,
    /// The machines its push reached.
    pub pushed: Vec<String>,
    /// Those it didn't (they catch up on their next link).
    pub unpushed: Vec<Missed>,
    /// A revoke's removal: run here on the control plane, or the control plane's answer to
    /// `fleet.rm`.
    pub removed: Option<Removed>,
    /// Why a revoke has no `removed` (the control plane not reached, or refusing).
    pub error: Option<String>,
}

/// A change proposed to the authority: its id there, or why it wasn't.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposed {
    /// The member the change is about.
    pub name: String,
    pub authority: String,
    pub id: Option<u64>,
    pub error: Option<String>,
}

/// `membership.approve`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approved {
    pub id: u64,
    #[serde(flatten)]
    pub signed: Signed,
}

/// `membership.controlPlane`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ControlPlaneMove {
    /// On the authority: the `control_plane` entry signed, stored, pushed, then
    /// followed here.
    Signed(Signed),
    /// On another member: proposed to the authority.
    Proposed(Proposed),
}

/// `membership.rotate`'s answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Rotation {
    /// On the authority: signed, stored, the next key promoted, pushed.
    Rotated(Rotated),
    /// On another member: proposed to the authority; the next key waits.
    Proposed(RotateProposed),
}

/// A rotate signed here (the authority).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rotated {
    /// The new key, this host's now.
    pub key: PublicKey,
    pub fingerprint: String,
    #[serde(flatten)]
    pub signed: Signed,
}

/// A rotate proposed to the authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RotateProposed {
    /// The next key (`member.key.next`), this host's once the signed
    /// rotate reaches it.
    pub key: PublicKey,
    pub fingerprint: String,
    #[serde(flatten)]
    pub proposed: Proposed,
}

pub fn call(method: &str, params: Value, ctx: &Ctx) -> Option<Answer> {
    let answer = match method {
        "membership.rotate" => parse::<Empty>(params).and_then(|_| rotate(ctx)).and_then(to_value),
        "membership.controlPlane" => parse::<NameParams>(params).and_then(|p| control_plane(ctx, &p.name)).and_then(to_value),
        "membership.propose" => parse::<NameParams>(params).and_then(|p| propose_introduction(ctx, &p.name)).and_then(to_value),
        "membership.pending" => pending(ctx),
        "membership.approve" => parse::<IdParams>(params).and_then(|p| approve(p.id, ctx)),
        "membership.deny" => parse::<IdParams>(params).and_then(|p| deny(p.id, ctx)),
        _ => return None,
    };
    Some(answer)
}

pub fn fleet_call(method: &str, params: Value, from: &str, ctx: &Ctx) -> Result<(Value, Option<After>), ApiError> {
    match method {
        "fleet.propose" => queue(params, from, ctx).map(|v| (v, None)),
        "fleet.sync" => sync(params, from, ctx),
        m => Err(ApiError::unknown_method(m)),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdParams {
    id: u64,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameParams {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeParams {
    op: Change,
}

/// `fleet.propose`'s answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Queued {
    pub id: u64,
    pub pending: bool,
}

/// `fleet.sync`'s answer: whether this host's log took something, and its
/// head after.
#[derive(Debug, Serialize, Deserialize)]
pub struct Synced {
    pub changed: bool,
    pub head: crate::serve::fleet::membership::Head,
    /// Each config head due here that the sync left uninstalled, and why.
    #[serde(default)]
    pub install_error: Option<String>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn to_value(x: impl Serialize) -> Answer {
    serde_json::to_value(x).map_err(|e| ApiError::internal(e.into()))
}

fn no_log() -> ApiError {
    ApiError::failed("this host is in no fleet's membership log")
}

fn on_authority(ctx: &Ctx) -> Result<(String, Stored), ApiError> {
    let path = leave::member_toml(ctx)?;
    let (me, key) = membership_api::own(path, &ctx.hostname)?;
    let stored = membership_api::load(path)?.filter(|s| s.log.membership().is_some()).ok_or_else(no_log)?;
    match leave::authority_of(Some(&stored), &me, &key.public_key()) {
        Authority::This => Ok((me, stored)),
        Authority::Other(a) => Err(ApiError::denied(format!(
            "this host isn't the fleet's authority `{a}`: membership changes are signed there"
        ))),
        Authority::None => Err(no_log()),
    }
}

fn sign(ctx: &Ctx, me: &str, mut stored: Stored, op: Op) -> Result<membership_api::Taken, ApiError> {
    let path = leave::member_toml(ctx)?;
    let (_, signer) = membership_api::own(path, &ctx.hostname)?;
    stored.log.append(op, me, &signer).map_err(|e| ApiError::invalid(format!("{e:#}")))?;
    membership_api::adopt(path, &ctx.hostname, &stored)
}

fn follow(ctx: &Ctx, taken: &membership_api::Taken) {
    (ctx.control_plane_changed)(taken.control_plane.clone());
    if taken.rotated {
        (ctx.key_rotated)();
    }
}

fn sign_and_push(ctx: &Ctx, me: &str, stored: Stored, op: Op) -> Result<(Stored, Vec<String>, Vec<Missed>), ApiError> {
    let taken = sign(ctx, me, stored, op)?;
    let (pushed, unpushed) = ctx.links.as_ref().map(|l| push(l, &taken.stored, None)).unwrap_or_default();
    follow(ctx, &taken);
    Ok((taken.stored, pushed, unpushed))
}

enum Reply {
    Answered(Result<Synced, String>),
    Unreached(String),
}

fn sync_each(links: &Handle, stored: &Stored, to: impl Fn(&str) -> bool) -> Result<Vec<(String, Reply)>, String> {
    let params = serde_json::to_value(stored.to_wire()).map_err(|e| format!("cannot encode the log: {e}"))?;
    let mut replies = Vec::new();
    for entry in links.entries() {
        if !to(&entry.name) {
            continue;
        }
        let reply = match leave::call_on_within(links, &entry.name, "fleet.sync", params.clone(), SYNC_WAIT) {
            Ok(v) => {
                links.relist(&entry.name);
                Reply::Answered(serde_json::from_value::<Synced>(v).map_err(|e| e.to_string()))
            }
            Err(error) => Reply::Unreached(error),
        };
        replies.push((entry.name, reply));
    }
    Ok(replies)
}

pub fn push(links: &Handle, stored: &Stored, except: Option<&str>) -> (Vec<String>, Vec<Missed>) {
    let replies = match sync_each(links, stored, |n| except != Some(n)) {
        Ok(r) => r,
        Err(error) => return (Vec::new(), vec![Missed { name: ALL_MACHINES.into(), error }]),
    };
    let (mut pushed, mut missed) = (Vec::new(), Vec::new());
    for (name, reply) in replies {
        match reply {
            Reply::Answered(_) => pushed.push(name),
            Reply::Unreached(error) => missed.push(Missed { name, error }),
        }
    }
    (pushed, missed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissKind {
    NotReached,
    NotInstalled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigMiss {
    pub name: String,
    pub error: String,
    pub kind: MissKind,
}

fn push_config(links: &Handle, stored: &Stored, only: Option<&BTreeSet<String>>) -> Vec<ConfigMiss> {
    let replies = match sync_each(links, stored, |n| only.is_none_or(|o| o.contains(n))) {
        Ok(r) => r,
        Err(error) => return vec![ConfigMiss { name: ALL_MACHINES.into(), error, kind: MissKind::NotReached }],
    };
    let miss = |name, error, kind| Some(ConfigMiss { name, error, kind });
    replies
        .into_iter()
        .filter_map(|(name, reply)| match reply {
            Reply::Unreached(error) => miss(name, error, MissKind::NotReached),
            Reply::Answered(Ok(Synced { install_error: Some(error), .. })) => miss(name, error, MissKind::NotInstalled),
            Reply::Answered(Ok(_)) => None,
            Reply::Answered(Err(e)) => miss(name, format!("fleet.sync: unexpected answer: {e}"), MissKind::NotInstalled),
        })
        .collect()
}

static CONFIG_MISSED: Mutex<Missing> = Mutex::new(BTreeMap::new());

type Missing = BTreeMap<(PathBuf, String), (u64, BTreeSet<String>)>;

fn missing(map: &Missing, key: &(PathBuf, String), version: u64) -> BTreeSet<String> {
    map.get(key).filter(|(v, _)| *v == version).map(|(_, m)| m.clone()).unwrap_or_default()
}

fn keep_missing(map: &mut Missing, key: (PathBuf, String), version: u64, missed: &[ConfigMiss]) {
    if map.get(&key).is_some_and(|(v, _)| *v > version) {
        return;
    }
    let names: BTreeSet<String> = missed.iter().map(|m| m.name.clone()).collect();
    if names.is_empty() {
        map.remove(&key);
    } else {
        map.insert(key, (version, names));
    }
}

fn config_missed() -> std::sync::MutexGuard<'static, Missing> {
    CONFIG_MISSED.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn revoke(ctx: &Ctx, name: &str) -> Result<Signed, ApiError> {
    let (me, stored) = on_authority(ctx)?;
    let (pushed, unpushed) = if stored.log.revoked_name(name) {
        ctx.links.as_ref().map(|l| push(l, &stored, None)).unwrap_or_default()
    } else {
        let m = stored.log.membership().expect("on_authority checked");
        if !m.members.contains_key(name) {
            let held = stored.introductions.iter().find(|i| i.name == name);
            return Err(match held {
                Some(i) => ApiError::denied(format!(
                    "`{name}` is introduced by `{}`, not in the fleet's membership log: there's no key of it to revoke",
                    i.introducer
                )),
                None => ApiError::not_found(format!("`{name}` is not a member of the fleet's membership log")),
            });
        }
        let op = proposals::check(m, &me, &Change::Revoke { name: name.into() }).map_err(ApiError::denied)?;
        let (_, pushed, unpushed) = sign_and_push(ctx, &me, stored, op)?;
        (pushed, unpushed)
    };
    let (_, control_plane) = api::own_member(ctx)?;
    let (removed, error) = match control_plane {
        ControlPlane::This => {
            let machines: Vec<String> = api::machines(ctx)?.into_iter().map(|e| e.name).collect();
            let (removed, after) = leave::remove(ctx, &me, name, true, &machines)?;
            leave::apply(after, ctx);
            (Some(removed), None)
        }
        ControlPlane::Other(control_plane) => match leave::call(ctx, &control_plane, "fleet.rm", json!({ "name": name })) {
            Ok(v) => match serde_json::from_value::<Removed>(v) {
                Ok(r) => (Some(r), None),
                Err(e) => (None, Some(format!("{control_plane}: fleet.rm: unexpected answer: {e}"))),
            },
            Err(why) => (None, Some(format!("the control plane `{control_plane}` didn't remove it ({why}): it does once the revoke reaches it and `machine rm {name}` runs here again"))),
        },
        ControlPlane::None => (None, Some("this host has no control plane: nothing removes it from the links".into())),
    };
    Ok(Signed { name: name.into(), change: format!("revoke `{name}`"), pushed, unpushed, removed, error })
}

fn sign_change(ctx: &Ctx, from: &str, change: &Change) -> Result<Signed, ApiError> {
    let (me, stored) = on_authority(ctx)?;
    let m = stored.log.membership().expect("on_authority checked");
    let op = proposals::check(m, from, change).map_err(ApiError::invalid)?;
    let what = op.to_string();
    let (_, pushed, unpushed) = sign_and_push(ctx, &me, stored, op)?;
    Ok(Signed { name: change.subject().to_string(), change: what, pushed, unpushed, removed: None, error: None })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigSigned {
    Signed { root: String, version: u64, unpushed: Vec<ConfigMiss> },
    Resent { root: String, version: u64, unpushed: Vec<ConfigMiss> },
    Failed { root: String, error: String },
    NotAuthority { root: String, authority: String },
}

impl ConfigSigned {
    fn failed(root: &str, error: String) -> ConfigSigned {
        ConfigSigned::Failed { root: root.into(), error }
    }

    pub fn log_lines(&self) -> Vec<String> {
        let listed = |unpushed: &[ConfigMiss]| {
            let missed: Vec<String> = unpushed
                .iter()
                .map(|m| match m.kind {
                    MissKind::NotReached => format!("{} (not reached: {})", m.name, m.error),
                    MissKind::NotInstalled => format!("{} ({})", m.name, m.error),
                })
                .collect();
            missed.join(", ")
        };
        match self {
            ConfigSigned::Signed { root, version, unpushed } => {
                let mut lines = vec![format!("signed config `{root}` v{version}")];
                if !unpushed.is_empty() {
                    lines.push(format!("config `{root}` v{version} not pushed to {}", listed(unpushed)));
                }
                lines
            }
            ConfigSigned::Resent { root, version, unpushed } if !unpushed.is_empty() => {
                vec![format!("config `{root}` v{version} re-sent, still missing on {}", listed(unpushed))]
            }
            ConfigSigned::Failed { root, error } => vec![format!("config `{root}` not signed: {error}")],
            ConfigSigned::Resent { .. } | ConfigSigned::NotAuthority { .. } => Vec::new(),
        }
    }

    pub fn notes(&self) -> Vec<String> {
        let missed = |root: &str, version: u64, m: &ConfigMiss| match m.kind {
            MissKind::NotReached => format!("note: `{}` not reached, config `{root}` v{version} not sent: {}", m.name, m.error),
            MissKind::NotInstalled => format!("note: `{}` doesn't have config `{root}` v{version}: {}", m.name, m.error),
        };
        match self {
            ConfigSigned::Signed { root, version, unpushed } => {
                let mut lines = vec![format!("note: signed config `{root}` v{version}")];
                lines.extend(unpushed.iter().map(|m| missed(root, *version, m)));
                lines
            }
            ConfigSigned::Resent { unpushed, .. } if unpushed.is_empty() => Vec::new(),
            ConfigSigned::Resent { root, version, unpushed } => {
                let mut lines = vec![format!("note: config `{root}` v{version} re-sent")];
                lines.extend(unpushed.iter().map(|m| missed(root, *version, m)));
                lines
            }
            ConfigSigned::Failed { root, error } => vec![format!("note: config `{root}` not signed: {error}")],
            ConfigSigned::NotAuthority { root, authority } => vec![format!(
                "note: config `{root}` not signed: the fleet's authority is `{authority}`, not this host, and configs here aren't signed"
            )],
        }
    }
}

pub fn authority_elsewhere(ctx: &Ctx, name: &str) -> Option<String> {
    let path = leave::member_toml(ctx).ok()?;
    let (me, key) = membership_api::own(path, &ctx.hostname).ok()?;
    let stored = membership_api::load(path).ok()??;
    if stored.log.membership()?.config.contains_key(name) {
        return None;
    }
    match leave::authority_of(Some(&stored), &me, &key.public_key()) {
        Authority::Other(a) => Some(a.to_string()),
        Authority::This | Authority::None => None,
    }
}

pub fn bound_root(ctx: &Ctx, name: &str) -> Option<PathBuf> {
    let data = leave::member_toml(ctx).ok()?.parent()?;
    mesh::bound_root(data, name).ok()?
}

pub fn authority_root(ctx: &Ctx, name: &str) -> Option<PathBuf> {
    on_authority(ctx).ok()?;
    bound_root(ctx, name)
}

pub fn sign_config(ctx: &Ctx, root: &Path) -> Option<ConfigSigned> {
    let path = leave::member_toml(ctx).ok()?;
    let (me, key) = membership_api::own(path, &ctx.hostname).ok()?;
    let stored = membership_api::load(path).ok()??;
    stored.log.membership()?;
    let authority = leave::authority_of(Some(&stored), &me, &key.public_key());
    if authority == Authority::None {
        return None;
    }
    crate::config::find(root).ok()??;
    let name = root.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    if let Authority::Other(a) = authority {
        let data = path.parent().expect("member.toml has a parent");
        if mesh::copy_of(data, root).is_some_and(|(_, exact)| exact) {
            return None;
        }
        return Some(ConfigSigned::NotAuthority { root: name.into(), authority: a.into() });
    }
    if let Err(e) = membership::check_root_name(name) {
        return Some(ConfigSigned::failed(name, format!("config root {}: {e:#}", root.display())));
    }
    let canon = match root.canonicalize() {
        Ok(c) => c,
        Err(e) => return Some(ConfigSigned::failed(name, format!("cannot resolve {}: {e}", root.display()))),
    };
    let data = path.parent().expect("member.toml has a parent");
    let elsewhere = |bound: &Path| {
        ConfigSigned::failed(name, format!("the name `{name}` is bound to {}, not {}", bound.display(), canon.display()))
    };
    match mesh::bound_root(data, name) {
        Ok(Some(bound)) if bound != canon => return Some(elsewhere(&bound)),
        Ok(_) => {}
        Err(e) => return Some(ConfigSigned::failed(name, format!("{e:#}"))),
    }
    let bundle = match mesh::collect(root) {
        Ok(b) => b,
        Err(e) => return Some(ConfigSigned::failed(name, format!("{e:#}"))),
    };
    let hash = bundle.hash();
    let current = stored.log.membership().expect("checked").config.get(name).copied();
    if let Some((version, _)) = current.filter(|(_, h)| *h == hash) {
        if let Err(e) = mesh::store(data, &bundle) {
            return Some(ConfigSigned::failed(name, format!("{e:#}")));
        }
        let links = ctx.links.as_ref()?;
        let key = (path.to_path_buf(), name.to_string());
        let due = missing(&config_missed(), &key, version);
        if due.is_empty() {
            return None;
        }
        let unpushed = push_config(links, &stored, (!due.contains(ALL_MACHINES)).then_some(&due));
        keep_missing(&mut config_missed(), key, version, &unpushed);
        return Some(ConfigSigned::Resent { root: name.into(), version, unpushed });
    }
    match mesh::bind(data, name, &canon) {
        Ok(Ok(())) => {}
        Ok(Err(bound)) => return Some(elsewhere(&bound)),
        Err(e) => return Some(ConfigSigned::failed(name, format!("{e:#}"))),
    }
    if let Err(e) = mesh::store(data, &bundle) {
        return Some(ConfigSigned::failed(name, format!("{e:#}")));
    }
    let version = current.map_or(1, |(v, _)| v + 1);
    let taken = match sign(ctx, &me, stored, Op::Config { root: name.into(), version, hash }) {
        Ok(t) => t,
        Err(e) => return Some(ConfigSigned::failed(name, e.message)),
    };
    let unpushed = ctx.links.as_ref().map(|l| push_config(l, &taken.stored, None)).unwrap_or_default();
    keep_missing(&mut config_missed(), (path.to_path_buf(), name.to_string()), version, &unpushed);
    follow(ctx, &taken);
    Some(ConfigSigned::Signed { root: name.into(), version, unpushed })
}

pub fn sign_configs(ctx: &Ctx, roots: &[PathBuf]) -> Vec<ConfigSigned> {
    roots
        .iter()
        .filter_map(|r| sign_config(ctx, r))
        .filter(|s| !matches!(s, ConfigSigned::NotAuthority { .. }))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PinPlan {
    Nothing,
    Dev(Pin),
    Published { semver: String },
    Skip(String),
}

pub fn plan_pin(
    own: &Build,
    platform: &str,
    sha256: &[u8; 32],
    latest: Option<&Pin>,
    control_plane_platform: Option<&str>,
    is_control_plane: bool,
) -> PinPlan {
    if own.published {
        if matches!(latest, Some(Pin::Published { semver, .. }) if *semver == own.semver) {
            return PinPlan::Nothing;
        }
        return PinPlan::Published { semver: own.semver.clone() };
    }
    let pin = Pin::Dev { semver: own.semver.clone(), git: own.git.clone(), platform: platform.to_string(), sha256: *sha256 };
    if latest == Some(&pin) {
        return PinPlan::Nothing;
    }
    if !is_control_plane {
        let label = own.label();
        match control_plane_platform {
            None => return PinPlan::Skip(format!("dev build {label} not pinned: the control plane's platform isn't known (no link to it is up)")),
            Some(theirs) if theirs != platform => {
                return PinPlan::Skip(format!("dev build {label} not pinned: it runs on {platform}, the control plane on {theirs}"));
            }
            Some(_) => {}
        }
    }
    PinPlan::Dev(pin)
}

pub struct OwnBuild<'a> {
    pub hello: &'a str,
    pub binary: &'a Path,
    pub sha256: [u8; 32],
    pub release: &'a dyn update::Steps,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildSigned {
    Signed { version: u64, pin: Pin, unpushed: Vec<Missed> },
    Skipped(String),
    Failed(String),
}

impl BuildSigned {
    pub fn log_lines(&self) -> Vec<String> {
        match self {
            BuildSigned::Signed { version, pin, unpushed } => {
                let mut lines = vec![format!("signed build v{version}: {pin}")];
                if !unpushed.is_empty() {
                    let missed: Vec<String> = unpushed.iter().map(|m| format!("{} ({})", m.name, m.error)).collect();
                    lines.push(format!("build v{version} not pushed to {}", missed.join(", ")));
                }
                lines
            }
            BuildSigned::Skipped(why) => vec![format!("build: {why}")],
            BuildSigned::Failed(why) => vec![format!("build not pinned: {why}")],
        }
    }
}

pub fn pin_skipped(last: Option<String>, outcome: Option<&BuildSigned>) -> Option<String> {
    match outcome {
        Some(BuildSigned::Skipped(why)) => Some(why.clone()),
        Some(BuildSigned::Failed(_)) => last,
        Some(BuildSigned::Signed { .. }) | None => None,
    }
}

pub fn sign_build(ctx: &Ctx, control_plane: Option<(&str, &str)>, own: &OwnBuild) -> Option<BuildSigned> {
    let path = leave::member_toml(ctx).ok()?;
    let (me, key) = membership_api::own(path, &ctx.hostname).ok()?;
    let stored = membership_api::load(path).ok()??;
    if leave::authority_of(Some(&stored), &me, &key.public_key()) != Authority::This {
        return None;
    }
    let m = stored.log.membership()?;
    let platform = control_plane.filter(|(name, _)| *name == m.control_plane).map(|(_, p)| p);
    let latest = m.build.as_ref();
    let plan = plan_pin(&Build::parse(own.hello), update::platform_of(own.hello), &own.sha256, latest.map(|(_, p)| p), platform, m.control_plane == me);
    let pin = match plan {
        PinPlan::Nothing => return None,
        PinPlan::Skip(why) => return Some(BuildSigned::Skipped(why)),
        PinPlan::Dev(pin) => {
            let data = path.parent().expect("member.toml has a parent");
            if let Err(e) = update::keep_build(data, own.binary, &own.sha256) {
                return Some(BuildSigned::Failed(format!("cannot keep a copy of {}: {e:#}", own.binary.display())));
            }
            pin
        }
        PinPlan::Published { semver } => match update::release_sums_sha256(own.release, &semver, &std::env::temp_dir()) {
            Ok(sums_sha256) => Pin::Published { semver, sums_sha256 },
            Err(e) => return Some(BuildSigned::Failed(format!("release v{semver}'s checksums: {e:#}"))),
        },
    };
    let version = latest.map_or(1, |(v, _)| v + 1);
    let taken = match sign(ctx, &me, stored, Op::Build { version, pin: pin.clone() }) {
        Ok(t) => t,
        Err(e) => return Some(BuildSigned::Failed(e.message)),
    };
    let unpushed = ctx.links.as_ref().map(|l| push(l, &taken.stored, None).1).unwrap_or_default();
    follow(ctx, &taken);
    Some(BuildSigned::Signed { version, pin, unpushed })
}

pub fn add_roots(ctx: &Ctx) -> Vec<PathBuf> {
    let member = ctx.member.as_deref();
    let picked = member.and_then(|m| member::load(m).ok().flatten()).map(|m| m.roots).unwrap_or_default();
    roots_to_sign(ctx.home.as_deref(), &picked, member.and_then(Path::parent))
}

pub fn roots_to_sign(home: Option<&Path>, picked: &[PathBuf], data: Option<&Path>) -> Vec<PathBuf> {
    let home = home.map(|h| h.join(".devsandboxes")).filter(|d| d.is_dir());
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in home.into_iter().chain(picked.iter().cloned()) {
        if data.is_some_and(|d| mesh::copy_of(d, &root).is_some()) {
            continue;
        }
        let root = root.canonicalize().unwrap_or(root);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

pub fn can_rotate(stored: Option<&Stored>, me: &str, key: &PublicKey) -> Result<(), ApiError> {
    let Some(s) = stored.filter(|s| s.log.membership().is_some()) else { return Err(no_log()) };
    let m = s.log.membership().expect("filtered");
    if m.key_of(me) == Some(*key) {
        return Ok(());
    }
    if let Some(i) = s.introductions.iter().find(|i| i.name == me && i.key == *key) {
        return Err(ApiError::denied(format!(
            "`{me}` is introduced by `{}`, not in the fleet's membership log: its key has no entry to rotate until the \
             authority `{}` adds it (`machine approve` there)",
            i.introducer, m.authority.0
        )));
    }
    Err(ApiError::denied(format!("`{me}` (this key) isn't a member of its fleet's membership log: it has no key there to rotate")))
}

pub enum SignOrPropose {
    Sign(Op),
    Propose { authority: String, change: Change },
}

pub fn plan_rotate(stored: &Stored, me: &str, key: &SigningKey, next: &PublicKey) -> Result<SignOrPropose, ApiError> {
    can_rotate(Some(stored), me, &key.public_key())?;
    let m = stored.log.membership().expect("can_rotate checked");
    let by_old = countersign_rotate(&m.genesis, me, next, key);
    let change = Change::Rotate { name: me.to_string(), old: key.public_key(), new: *next, by_old };
    let op = proposals::check(m, me, &change).map_err(ApiError::invalid)?;
    Ok(match leave::authority_of(Some(stored), me, &key.public_key()) {
        Authority::This => SignOrPropose::Sign(op),
        Authority::Other(a) => SignOrPropose::Propose { authority: a.to_string(), change },
        Authority::None => return Err(no_log()),
    })
}

pub fn rotate(ctx: &Ctx) -> Result<Rotation, ApiError> {
    let path = leave::member_toml(ctx)?;
    let (me, key) = membership_api::own(path, &ctx.hostname)?;
    let stored = membership_api::load(path)?;
    can_rotate(stored.as_ref(), &me, &key.public_key())?;
    let stored = stored.expect("can_rotate checked");
    let store = FileKeyStore::new(member::key_path(path));
    let next = store.next_key().map_err(ApiError::internal)?.public_key();
    let (key_text, fingerprint) = (next, next.fingerprint());
    match plan_rotate(&stored, &me, &key, &next)? {
        SignOrPropose::Sign(op) => {
            let what = op.to_string();
            let taken = sign(ctx, &me, stored, op)?;
            let (_, now) = membership_api::own(path, &ctx.hostname)?;
            if now.public_key() != next {
                return Err(ApiError::internal(anyhow::anyhow!("the rotate is stored, but {} isn't promoted", store.next_path().display())));
            }
            let (pushed, unpushed) = ctx.links.as_ref().map(|l| push(l, &taken.stored, None)).unwrap_or_default();
            follow(ctx, &taken);
            let signed = Signed { name: me, change: what, pushed, unpushed, removed: None, error: None };
            Ok(Rotation::Rotated(Rotated { key: key_text, fingerprint, signed }))
        }
        SignOrPropose::Propose { authority, change } => {
            let id = propose(ctx, &authority, change)?;
            let proposed = Proposed { name: me, authority, id: Some(id), error: None };
            Ok(Rotation::Proposed(RotateProposed { key: key_text, fingerprint, proposed }))
        }
    }
}

pub fn plan_control_plane(stored: Option<&Stored>, me: &str, key: &PublicKey, name: &str) -> Result<SignOrPropose, ApiError> {
    let Some(s) = stored.filter(|s| s.log.membership().is_some()) else { return Err(no_log()) };
    let m = s.log.membership().expect("filtered");
    if m.key_of(me) != Some(*key) {
        return Err(match s.introductions.iter().find(|i| i.name == me && i.key == *key) {
            Some(i) => ApiError::denied(format!(
                "`{me}` is introduced by `{}`, not in the fleet's membership log: it can't move the control-plane role until the \
                 authority `{}` adds it (`machine approve` there)",
                i.introducer, m.authority.0
            )),
            None => ApiError::denied(format!("`{me}` (this key) isn't a member of its fleet's membership log: it can't move the control-plane role")),
        });
    }
    let change = Change::ControlPlane { name: name.to_string() };
    let op = proposals::check(m, me, &change).map_err(ApiError::invalid)?;
    Ok(match leave::authority_of(Some(s), me, key) {
        Authority::This => SignOrPropose::Sign(op),
        Authority::Other(a) => SignOrPropose::Propose { authority: a.to_string(), change },
        Authority::None => return Err(no_log()),
    })
}

pub fn control_plane(ctx: &Ctx, name: &str) -> Result<ControlPlaneMove, ApiError> {
    let path = leave::member_toml(ctx)?;
    let (me, key) = membership_api::own(path, &ctx.hostname)?;
    let stored = membership_api::load(path)?;
    match plan_control_plane(stored.as_ref(), &me, &key.public_key(), name)? {
        SignOrPropose::Sign(op) => {
            let what = op.to_string();
            let (_, pushed, unpushed) = sign_and_push(ctx, &me, stored.expect("plan_control_plane checked"), op)?;
            Ok(ControlPlaneMove::Signed(Signed { name: name.into(), change: what, pushed, unpushed, removed: None, error: None }))
        }
        SignOrPropose::Propose { authority, change } => {
            let id = propose(ctx, &authority, change)?;
            Ok(ControlPlaneMove::Proposed(Proposed { name: name.into(), authority, id: Some(id), error: None }))
        }
    }
}

pub fn plan_introduction(stored: Option<&Stored>, me: &str, key: &PublicKey, name: &str) -> Result<(String, Change), ApiError> {
    let Some(s) = stored.filter(|s| s.log.membership().is_some()) else { return Err(no_log()) };
    let m = s.log.membership().expect("filtered");
    let authority = match leave::authority_of(Some(s), me, key) {
        Authority::This => {
            return Err(ApiError::invalid(format!(
                "this host is the fleet's authority: it adds `{name}` itself (`machine add`), nothing to propose"
            )));
        }
        Authority::Other(a) => a.to_string(),
        Authority::None => return Err(no_log()),
    };
    if m.members.contains_key(name) {
        return Err(ApiError::invalid(format!("`{name}` is in the fleet's membership log already: nothing to propose")));
    }
    let i = s.introductions.iter().find(|i| i.name == name && i.introducer == me).ok_or_else(|| {
        ApiError::not_found(format!("this host (`{me}`) holds no introduction of `{name}` it signed: nothing to propose"))
    })?;
    Ok((authority, Change::Add { introduction: i.clone() }))
}

pub fn propose_introduction(ctx: &Ctx, name: &str) -> Result<Proposed, ApiError> {
    let path = leave::member_toml(ctx)?;
    let (me, key) = membership_api::own(path, &ctx.hostname)?;
    let stored = membership_api::load(path)?;
    let (authority, change) = plan_introduction(stored.as_ref(), &me, &key.public_key(), name)?;
    let id = propose(ctx, &authority, change)?;
    Ok(Proposed { name: name.into(), authority, id: Some(id), error: None })
}

pub fn push_introduction(ctx: &Ctx, name: &str) {
    let Some(links) = ctx.links.clone() else { return };
    let Ok(path) = leave::member_toml(ctx) else { return };
    let Ok((me, _)) = membership_api::own(path, &ctx.hostname) else { return };
    let Ok(Some(stored)) = membership_api::load(path) else { return };
    if !stored.introductions.iter().any(|i| i.name == name && i.introducer == me) {
        return;
    }
    let joiner = name.to_string();
    let thread = std::thread::Builder::new().name("serve-fleet-intro".into()).spawn(move || {
        let name = joiner;
        let (pushed, missed) = push(&links, &stored, None);
        let missed: Vec<String> = missed.iter().map(|m| format!("{} ({})", m.name, m.error)).collect();
        crate::serve::daemon::log(&format!(
            "introduced `{name}`: membership sent to [{}]{}",
            pushed.join(", "),
            if missed.is_empty() { String::new() } else { format!(", not to {}", missed.join(", ")) }
        ));
    });
    if let Err(e) = thread {
        crate::serve::daemon::log(&format!("introduced `{name}`: cannot send the membership on: {e}"));
    }
}

pub fn propose(ctx: &Ctx, authority: &str, change: Change) -> Result<u64, ApiError> {
    let v = leave::call(ctx, authority, "fleet.propose", json!({ "op": change }))
        .map_err(|why| ApiError::failed(format!("the fleet's authority `{authority}`: {why}")))?;
    let q: Queued = serde_json::from_value(v).map_err(|e| ApiError::failed(format!("{authority}: fleet.propose: unexpected answer: {e}")))?;
    Ok(q.id)
}

fn queue(params: Value, from: &str, ctx: &Ctx) -> Answer {
    let p: ProposeParams = parse(params)?;
    let (_, stored) = on_authority(ctx)?;
    let m = stored.log.membership().expect("on_authority checked");
    proposals::check(m, from, &p.op).map_err(ApiError::invalid)?;
    let what = p.op.to_string();
    let path = proposals::path(leave::member_toml(ctx)?);
    let (id, new) = proposals::update(&path, |q| q.queue(from, p.op, now())).map_err(ApiError::internal)?;
    if new {
        (ctx.notify)(&format!("{from} proposes to {what}: devsandbox machine approve {id}"));
    }
    to_value(Queued { id, pending: true })
}

fn sync(params: Value, from: &str, ctx: &Ctx) -> Result<(Value, Option<After>), ApiError> {
    let wire: Wire = parse(params)?;
    let theirs = Stored::from_wire(wire).map_err(|e| ApiError::invalid(format!("{e:#}")))?;
    let path = leave::member_toml(ctx)?;
    let before = api::own_member(ctx).ok().map(|(_, control_plane)| control_plane);
    let taken = membership_api::sync(path, &ctx.hostname, &theirs)?;
    if let Some(links) = &ctx.links {
        links.relist(from);
    }
    let head = taken.stored.log.head();
    let mut after = None;
    let follow = match (before.as_ref() != Some(&taken.control_plane), taken.rotated) {
        _ if !taken.changed => None,
        (true, _) => Some(After::ControlPlane(taken.control_plane.clone())),
        (false, true) => Some(After::Rotated),
        (false, false) => None,
    };
    let data = path.parent().expect("member.toml has a parent");
    let install_error = match (&follow, configs_due(data, &config_heads(Some(&taken.stored)))) {
        (None, true) => (ctx.log_from)(from).err(),
        (Some(_), true) => Some("its configs install after the link cycles (this sync moved its control plane or rotated its key)".into()),
        (_, false) => None,
    };
    if taken.changed {
        if let Some(links) = ctx.links.clone() {
            if follow.is_some() {
                flood(&links, &taken.stored, from);
            } else {
                let (sender, stored) = (from.to_string(), taken.stored.clone());
                let thread = std::thread::Builder::new().name("serve-fleet-sync".into()).spawn(move || flood(&links, &stored, &sender));
                if let Err(e) = thread {
                    crate::serve::daemon::log(&format!("fleet.sync from {from}: cannot send it on: {e}"));
                }
            }
        }
        if follow.is_none() {
            (ctx.control_plane_changed)(taken.control_plane);
        }
        after = follow;
    }
    Ok((to_value(Synced { changed: taken.changed, head, install_error })?, after))
}

fn config_heads(stored: Option<&Stored>) -> BTreeMap<String, (u64, [u8; 32])> {
    stored.and_then(|s| s.log.membership()).map(|m| m.config.clone()).unwrap_or_default()
}

fn configs_due(data: &Path, heads: &BTreeMap<String, (u64, [u8; 32])>) -> bool {
    if heads.is_empty() {
        return false;
    }
    let read = || anyhow::Ok((mesh::installed(data)?, mesh::load_roots(&mesh::roots_path(data))?));
    match read() {
        Ok((installed, bound)) => !mesh::due(heads, &installed, &bound, &Default::default()).is_empty(),
        Err(_) => true,
    }
}

fn flood(links: &Handle, stored: &Stored, from: &str) {
    let (pushed, missed) = push(links, stored, Some(from));
    let missed: Vec<String> = missed.iter().map(|m| format!("{} ({})", m.name, m.error)).collect();
    crate::serve::daemon::log(&format!(
        "fleet.sync from {from}: newer membership entries ({}) sent on to [{}]{}",
        stored.log.head(),
        pushed.join(", "),
        if missed.is_empty() { String::new() } else { format!(", not to {}", missed.join(", ")) }
    ));
}

fn pending(ctx: &Ctx) -> Answer {
    let path = proposals::path(leave::member_toml(ctx)?);
    let q = proposals::load(&path).map_err(ApiError::internal)?;
    let list: Vec<Proposal> = q.pending;
    to_value(list)
}

fn approve(id: u64, ctx: &Ctx) -> Answer {
    let path = proposals::path(leave::member_toml(ctx)?);
    let q = proposals::load(&path).map_err(ApiError::internal)?;
    let p = q.get(id).cloned().ok_or_else(|| ApiError::not_found(format!("no pending proposal {id}")))?;
    let signed = match &p.op {
        Change::Revoke { name } => revoke(ctx, name),
        Change::Add { .. } | Change::Rotate { .. } | Change::ControlPlane { .. } => sign_change(ctx, &p.from, &p.op),
    };
    let signed = signed.map_err(|mut e| {
        e.message = format!("proposal {id} ({}): {}; `devsandbox machine deny {id}` drops it", p.op, e.message);
        e
    })?;
    proposals::update(&path, |q| q.take(id)).map_err(ApiError::internal)?;
    to_value(Approved { id, signed })
}

fn deny(id: u64, ctx: &Ctx) -> Answer {
    let path = proposals::path(leave::member_toml(ctx)?);
    match proposals::update(&path, |q| q.take(id)).map_err(ApiError::internal)? {
        Some(_) => Ok(json!({ "ok": true })),
        None => Err(ApiError::not_found(format!("no pending proposal {id}"))),
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::{Value, json};

    use crate::serve::daemon::{Exit, Options};
    use crate::serve::daemon::tests::{scratch, spawn_daemon};
    use crate::serve::endpoint;
    use crate::serve::fleet::mesh;
    use crate::serve::fleet::dialer::tests::{Pair, connect, connected, daemon_opts, lap_on_k, named, peer_transport, wait_for};
    use super::{
        Change, ConfigMiss, ConfigSigned, MissKind, Missing, Op, SignOrPropose, can_rotate, configs_due, countersign_rotate, keep_missing, missing,
        plan_control_plane, plan_introduction, plan_rotate,
    };
    use crate::serve::fleet::identity::{PublicKey, Signer, SigningKey};
    use crate::serve::fleet::member::{Member, write_for_test};
    use crate::serve::fleet::membership::{Introduction, Stored};
    use crate::serve::fleet::membership_api::test_support::{self, key_of};
    use crate::serve::fleet::link;
    use crate::serve::machines::Entry;
    use crate::serve::machines::link::{Over, handshake};
    use crate::serve::machines::ssh::Duplex;

    fn pk(n: u8) -> PublicKey {
        SigningKey::from_seed([n; 32]).public_key()
    }

    fn write_fleet(stored: &Stored, members: &[(&Path, &str, &str)]) {
        for (toml, name, control_plane) in members {
            write_for_test(toml, &Member { name: name.to_string(), control_plane: control_plane.to_string(), ..Default::default() });
            test_support::write(toml, stored);
        }
    }

    const UNREACHED_ON_K: &str = "x";

    fn pair(tag: &str, log: impl FnOnce(&Path, &Path) -> Stored + Send + 'static) -> Pair {
        Pair::build(tag, vec![Entry::ssh(UNREACHED_ON_K, "me@x")], quick, quick, move |k, l| {
            let stored = log(k, l);
            write_fleet(&stored, &[(k, "box", "self"), (l, "lap", "box")]);
        })
    }

    fn quick(o: &mut Options) {
        o.watch = Duration::from_millis(20);
    }

    fn quick_opts(base: &Path, name: &str) -> (Options, std::path::PathBuf) {
        let (mut o, data) = daemon_opts(base, name);
        quick(&mut o);
        (o, data)
    }

    fn api_to(dir: &Path, name: &str) -> crate::serve::client::Conn {
        let stream = link::connect(&endpoint::fleet_socket(dir, name), crate::devsbd::proto::channel::API).unwrap();
        handshake(name, Duplex::socket(stream), Duration::from_secs(10), Over::Link).unwrap().conn
    }

    fn call(dir: &Path, method: &str, params: Value) -> Result<Value, (String, String)> {
        let r = connect(dir).call(method, params).unwrap();
        match r.error {
            Some(e) => Err((e.code, e.message)),
            None => Ok(r.result.unwrap_or(Value::Null)),
        }
    }

    fn up(pair: &Pair) {
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(pair).is_some_and(|r| connected(&r)));
    }

    #[test]
    fn the_authority_pins_its_build_where_the_control_plane_runs_it() {
        use super::{BuildSigned, Missed, Pin, PinPlan, plan_pin};
        use crate::serve::fleet::update::Build;
        let (lx, mac) = ("linux/x86_64", "macos/aarch64");
        let dev = Build { semver: "0.9.0".into(), git: "1a2b".into(), published: false };
        let pin = |sha: u8| Pin::Dev { semver: "0.9.0".into(), git: "1a2b".into(), platform: lx.into(), sha256: [sha; 32] };
        assert_eq!(plan_pin(&dev, lx, &[1; 32], None, None, true), PinPlan::Dev(pin(1)), "this host is the control plane");
        assert_eq!(plan_pin(&dev, lx, &[1; 32], Some(&pin(2)), Some(lx), false), PinPlan::Dev(pin(1)), "other bytes, the same label");
        assert_eq!(plan_pin(&dev, lx, &[1; 32], Some(&pin(1)), Some(lx), false), PinPlan::Nothing);
        assert_eq!(plan_pin(&dev, lx, &[1; 32], Some(&pin(1)), None, false), PinPlan::Nothing, "pinned already: the guard isn't asked");
        assert_eq!(
            plan_pin(&dev, lx, &[1; 32], None, Some(mac), false),
            PinPlan::Skip("dev build 0.9.0 (dev, 1a2b) not pinned: it runs on linux/x86_64, the control plane on macos/aarch64".into())
        );
        assert_eq!(
            plan_pin(&dev, lx, &[1; 32], Some(&pin(2)), None, false),
            PinPlan::Skip("dev build 0.9.0 (dev, 1a2b) not pinned: the control plane's platform isn't known (no link to it is up)".into())
        );
        let published = Build { published: true, ..dev.clone() };
        let release = |semver: &str| Pin::Published { semver: semver.into(), sums_sha256: [7; 32] };
        let want = PinPlan::Published { semver: "0.9.0".into() };
        assert_eq!(plan_pin(&published, lx, &[1; 32], None, None, false), want, "the control plane unknown");
        assert_eq!(plan_pin(&published, lx, &[1; 32], Some(&pin(1)), Some(mac), false), want);
        assert_eq!(plan_pin(&published, lx, &[1; 32], Some(&release("0.8.0")), None, false), want, "another release, a downgrade too");
        assert_eq!(plan_pin(&published, mac, &[3; 32], Some(&release("0.9.0")), None, false), PinPlan::Nothing);
        let missed = vec![Missed { name: "pi".into(), error: "its link isn't up".into() }];
        let signed = BuildSigned::Signed { version: 4, pin: pin(1), unpushed: missed };
        assert_eq!(
            signed.log_lines(),
            [format!("signed build v4: dev 0.9.0 (1a2b, linux/x86_64, {})", hex::encode([1; 6])), "build v4 not pushed to pi (its link isn't up)".into()]
        );
        assert_eq!(BuildSigned::Signed { version: 1, pin: release("0.9.0"), unpushed: vec![] }.log_lines().len(), 1);
        assert_eq!(BuildSigned::Skipped("dev build x not pinned: y".into()).log_lines(), ["build: dev build x not pinned: y"]);
        assert_eq!(BuildSigned::Failed("offline".into()).log_lines(), ["build not pinned: offline"]);
        let (skip, failed) = (BuildSigned::Skipped("guard".into()), BuildSigned::Failed("offline".into()));
        assert_eq!(super::pin_skipped(None, Some(&skip)).as_deref(), Some("guard"));
        assert_eq!(super::pin_skipped(Some("guard".into()), Some(&failed)).as_deref(), Some("guard"), "a failure says nothing of the guard");
        assert_eq!(super::pin_skipped(Some("guard".into()), Some(&signed)), None);
        assert_eq!(super::pin_skipped(Some("guard".into()), None), None, "nothing due");
    }

    #[test]
    fn a_members_rm_is_proposed_and_approved_on_the_authority() {
        let pair = pair("changes-approve", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key()), ("zed", pk(7)), ("yan", pk(8))]));
        up(&pair);
        let k_toml = pair.base.join("k-data/member.toml");
        let l_toml = pair.base.join("l-data/member.toml");

        let r = call(&pair.k_dir, "machines.rm", json!({"name": "zed"})).unwrap();
        crate::serve::dts::assert_variant("MachineRmProposed", &r);
        assert_eq!(r, json!({"type": "proposed", "name": "zed", "authority": "lap", "id": 1, "error": null}));
        assert_eq!(call(&pair.k_dir, "machines.rm", json!({"name": "zed"})).unwrap()["id"], 1, "pending: the same id");
        let pending = call(&pair.l_dir, "membership.pending", json!({})).unwrap();
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!((&pending[0]["from"], &pending[0]["op"]), (&json!("box"), &json!({"kind": "revoke", "name": "zed"})));
        assert_eq!(call(&pair.k_dir, "membership.pending", json!({})).unwrap(), json!([]), "queued on the authority only");
        assert!(!test_support::read(&l_toml).unwrap().log.revoked_name("zed"), "never signed on the request alone");

        assert_eq!(call(&pair.l_dir, "membership.deny", json!({"id": 1})).unwrap(), json!({"ok": true}));
        assert_eq!(call(&pair.l_dir, "membership.pending", json!({})).unwrap(), json!([]));
        assert_eq!(call(&pair.l_dir, "membership.deny", json!({"id": 1})).unwrap_err().0, "not-found");
        assert_eq!(call(&pair.l_dir, "membership.approve", json!({"id": 1})).unwrap_err().0, "not-found");

        let r = call(&pair.k_dir, "machines.rm", json!({"name": "zed"})).unwrap();
        assert_eq!(r["id"], 2);
        assert_eq!(call(&pair.k_dir, "membership.approve", json!({"id": 2})).unwrap_err().0, "not-found", "only the authority approves");
        let mut approved = call(&pair.l_dir, "membership.approve", json!({"id": 2})).unwrap();
        crate::serve::dts::assert_matches("MembershipApproved", &approved);
        let missed = approved["removed"]["missed"].take();
        assert_eq!(missed.as_array().unwrap().iter().map(|m| m["name"].clone()).collect::<Vec<_>>(), [json!(UNREACHED_ON_K)]);
        assert_eq!(
            approved,
            json!({
                "id": 2, "name": "zed", "change": "revoke `zed`", "pushed": ["box"], "unpushed": [], "error": null,
                "removed": {
                    "name": "zed", "control_plane": "box", "leave": "unreachable",
                    "error": "no link to it, and no path to it in this host's link graph", "forgot": ["lap"], "missed": null,
                },
            })
        );
        assert!(test_support::read(&l_toml).unwrap().log.revoked_name("zed"));
        assert!(test_support::read(&k_toml).unwrap().log.revoked_name("zed"), "the push reached the control plane");
        assert_eq!(call(&pair.l_dir, "membership.pending", json!({})).unwrap(), json!([]));

        let r = call(&pair.l_dir, "machines.rm", json!({"name": "yan"})).unwrap();
        assert_eq!((&r["type"], &r["pushed"], &r["removed"]["forgot"]), (&json!("revoked"), &json!(["box"]), &json!(["lap"])), "typed on the authority: signed at once");
        assert!(test_support::read(&k_toml).unwrap().log.revoked_name("yan"));
        let e = call(&pair.k_dir, "machines.rm", json!({"name": "lap"})).unwrap_err();
        assert_eq!(e, ("denied".into(), "`lap` is the fleet's authority: it can't be removed".into()));
        assert_eq!(call(&pair.l_dir, "machines.rm", json!({"name": "box"})).unwrap_err().0, "denied");
        pair.finish();
    }

    #[test]
    fn a_proposal_needs_a_path_to_the_authority() {
        let pair = pair("changes-unlinked", |k, l| {
            let auth = SigningKey::from_seed([9; 32]);
            test_support::fleet("auth", &auth, "box", &[("lap", key_of(l).public_key()), ("box", key_of(k).public_key()), ("zed", pk(7))])
        });
        up(&pair);
        for dir in [&pair.l_dir, &pair.k_dir] {
            let (code, message) = call(dir, "machines.rm", json!({"name": "zed"})).unwrap_err();
            assert_eq!(code, "failed", "{message}");
            assert_eq!(message, "the fleet's authority `auth`: no link to it, and no path to it in this host's link graph");
        }
        assert!(!pair.base.join("l-data/proposals.json").exists() && !pair.base.join("k-data/proposals.json").exists());
        pair.finish();
    }

    #[test]
    fn a_capped_peer_proposes_nothing() {
        let pair = Pair::build("changes-capped", Vec::new(), quick, quick, |k, l| {
            let pi = SigningKey::from_seed([3; 32]);
            let mut s = test_support::fleet("lap", &key_of(l), "lap", &[("pi", pi.public_key())]);
            let g = s.log.membership().unwrap().genesis;
            s.introduce(Introduction::sign(&g, "box", key_of(k).public_key(), "pi", &pi)).unwrap();
            write_fleet(&s, &[(k, "box", "lap"), (l, "lap", "self")]);
        });
        pair.wait_box("box connected", connected);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let mut lap = api_to(&pair.k_dir, "lap");
        let e = lap.call("fleet.propose", json!({"op": {"kind": "revoke", "name": "pi"}})).unwrap().error.unwrap();
        assert!(e.code == "denied" && e.message.contains("capped"), "{e:?}");
        let (code, message) = call(&pair.k_dir, "machines.rm", json!({"name": "pi"})).unwrap_err();
        assert!(code == "failed" && message.contains("capped"), "{code}: {message}");
        let (code, message) = call(&pair.k_dir, "membership.rotate", json!({})).unwrap_err();
        assert!(code == "denied" && message.contains("introduced by `pi`") && message.contains("no entry to rotate"), "{code}: {message}");
        assert!(!pair.base.join("k-data/member.key.next").exists(), "refused before a next key is made");
        assert_eq!(call(&pair.l_dir, "membership.pending", json!({})).unwrap(), json!([]));
        drop(lap);
        pair.finish();
    }

    #[test]
    fn the_authority_rotates_its_own_key() {
        let pair = pair("changes-rotate-auth", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key()), ("yan", pk(8))]));
        up(&pair);
        let (k_toml, l_toml) = (pair.base.join("k-data/member.toml"), pair.base.join("l-data/member.toml"));
        let old = key_of(&l_toml).public_key();
        let dials = pair.dialed.count.load(std::sync::atomic::Ordering::SeqCst);
        let r = call(&pair.l_dir, "membership.rotate", json!({})).unwrap();
        crate::serve::dts::assert_variant("MembershipRotated", &r);
        let new: PublicKey = serde_json::from_value(r["key"].clone()).unwrap();
        assert_ne!(new, old);
        assert_eq!((&r["change"], &r["pushed"], &r["fingerprint"]), (&json!("rotate `lap`'s key"), &json!(["box"]), &json!(new.fingerprint())));
        assert_eq!(key_of(&l_toml).public_key(), new, "promoted");
        assert!(!pair.base.join("l-data/member.key.next").exists());
        for toml in [&l_toml, &k_toml] {
            let s = test_support::read(toml).unwrap();
            let m = s.log.membership().unwrap();
            assert_eq!((m.authority.1, m.key_of("lap"), m.revoked.contains(&old)), (new, Some(new), true));
        }
        assert_eq!(call(&pair.l_dir, "member.get", json!({})).unwrap()["next"], Value::Null);

        pair.wait_box("box redialed", |r| connected(r) && pair.dialed.count.load(std::sync::atomic::Ordering::SeqCst) > dials);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let r = call(&pair.l_dir, "machines.rm", json!({"name": "yan"})).unwrap();
        assert_eq!((&r["type"], &r["pushed"], &r["removed"]["forgot"]), (&json!("revoked"), &json!(["box"]), &json!(["lap"])), "{r}");
        let k_log = test_support::read(&k_toml).unwrap();
        assert!(k_log.log.revoked_name("yan"));
        assert_eq!(k_log.log.entries().last().unwrap().statement.key, new, "signed with the new key");
        assert_eq!(k_log.log.head(), test_support::read(&l_toml).unwrap().log.head());
        pair.finish();
    }

    #[test]
    fn a_push_waits_long_enough_for_its_sync_to_install_a_full_bundle() {
        use crate::serve::fleet::code::{ROOT_TAR_LIMIT, SEND_WRITE_WAIT};
        use crate::serve::machines::service::Timing;
        assert!(super::SYNC_WAIT > Timing::default().call, "a link call's timeout would end the link mid-install");
        assert!(super::SYNC_WAIT > SEND_WRITE_WAIT, "longer than one bounded read of the bundle");
        assert!(ROOT_TAR_LIMIT as f64 / super::SYNC_WAIT.as_secs_f64() < 0.5e6, "a full bundle needs under 0.5 MB/s");
    }

    #[test]
    fn a_config_head_is_due() {
        let data = scratch("changes-due");
        let heads = |list: &[(&str, u64, u8)]| list.iter().map(|(n, v, h)| (n.to_string(), (*v, [*h; 32]))).collect();
        assert!(!configs_due(&data, &heads(&[])));
        assert!(configs_due(&data, &heads(&[("a", 1, 1)])));
        let own = data.join("own");
        std::fs::create_dir_all(data.join("mesh")).unwrap();
        std::fs::create_dir_all(&own).unwrap();
        assert_eq!(mesh::bind(&data, "a", &own).unwrap(), Ok(()));
        assert!(!configs_due(&data, &heads(&[("a", 1, 1)])), "bound here: the authority's own");
        assert!(configs_due(&data, &heads(&[("a", 1, 1), ("b", 1, 2)])));
        std::fs::write(data.join("mesh/installed.toml"), "not toml [").unwrap();
        assert!(configs_due(&data, &heads(&[("b", 1, 2)])), "unreadable: due, the install says why");
        let _ = std::fs::remove_dir_all(&data);
    }

    fn verb_answered(dir: &Path, method: &str, params: Value) -> bool {
        verb_answer(dir, method, params).is_some()
    }

    fn verb_answer(dir: &Path, method: &str, params: Value) -> Option<Option<(String, String)>> {
        verb_notes(dir, method, params).0
    }

    fn verb_notes(dir: &Path, method: &str, params: Value) -> (Option<Option<(String, String)>>, Vec<String>) {
        let mut notes = Vec::new();
        let streamed = connect(dir)
            .call_streaming(method, params, Duration::from_secs(1), &mut |n| {
                if let Some(n) = n.filter(|n| n.method == "output" && n.params["stream"] == "stderr") {
                    let data = n.params["data"].as_str().unwrap_or_default();
                    notes.extend(data.lines().filter(|l| l.starts_with("note: ")).map(str::to_string));
                }
                true
            })
            .unwrap();
        let answer = match streamed {
            crate::serve::client::Streamed::Answer(r) => Some(r.error.map(|e| (e.code, e.message))),
            _ => None,
        };
        (answer, notes)
    }

    fn miss(name: &str, error: &str, kind: MissKind) -> ConfigMiss {
        ConfigMiss { name: name.into(), error: error.into(), kind }
    }

    #[test]
    fn config_signed_notes() {
        let signed = ConfigSigned::Signed { root: "cfg".into(), version: 3, unpushed: vec![] };
        assert_eq!(signed.notes(), ["note: signed config `cfg` v3"]);
        assert_eq!(signed.log_lines(), ["signed config `cfg` v3"]);
        let missed = vec![miss("box", "its link isn't up", MissKind::NotReached), miss("pi", "no disk", MissKind::NotInstalled)];
        let signed = ConfigSigned::Signed { root: "cfg".into(), version: 3, unpushed: missed };
        assert_eq!(
            signed.notes(),
            [
                "note: signed config `cfg` v3",
                "note: `box` not reached, config `cfg` v3 not sent: its link isn't up",
                "note: `pi` doesn't have config `cfg` v3: no disk",
            ]
        );
        assert_eq!(
            signed.log_lines(),
            ["signed config `cfg` v3", "config `cfg` v3 not pushed to box (not reached: its link isn't up), pi (no disk)"]
        );
        let resent = ConfigSigned::Resent { root: "cfg".into(), version: 3, unpushed: vec![] };
        assert_eq!((resent.notes(), resent.log_lines()), (Vec::<String>::new(), Vec::<String>::new()), "all have it");
        let resent = ConfigSigned::Resent {
            root: "cfg".into(),
            version: 3,
            unpushed: vec![miss("box", "no disk", MissKind::NotInstalled), miss("pi", "timed out", MissKind::NotReached)],
        };
        assert_eq!(
            resent.notes(),
            [
                "note: config `cfg` v3 re-sent",
                "note: `box` doesn't have config `cfg` v3: no disk",
                "note: `pi` not reached, config `cfg` v3 not sent: timed out",
            ]
        );
        assert_eq!(resent.log_lines(), ["config `cfg` v3 re-sent, still missing on box (no disk), pi (not reached: timed out)"]);
        let failed = ConfigSigned::Failed { root: "cfg".into(), error: "bad toml".into() };
        assert_eq!(failed.notes(), ["note: config `cfg` not signed: bad toml"]);
        assert_eq!(failed.log_lines(), ["config `cfg` not signed: bad toml"]);
        let other = ConfigSigned::NotAuthority { root: "cfg".into(), authority: "lap".into() };
        assert_eq!(
            other.notes(),
            ["note: config `cfg` not signed: the fleet's authority is `lap`, not this host, and configs here aren't signed"]
        );
        assert_eq!(other.log_lines(), Vec::<String>::new());
    }

    #[test]
    fn a_config_pushs_misses_are_kept_by_version() {
        let mut map = Missing::new();
        let (a, b) = (("/m".into(), "cfg".to_string()), ("/n".into(), "cfg".to_string()));
        let names = |list: &[&str]| list.iter().map(|n| n.to_string()).collect::<std::collections::BTreeSet<_>>();
        assert!(missing(&map, &a, 1).is_empty());
        keep_missing(&mut map, a.clone(), 1, &[miss("box", "down", MissKind::NotReached), miss("pi", "x", MissKind::NotInstalled)]);
        assert_eq!(missing(&map, &a, 1), names(&["box", "pi"]));
        assert!(missing(&map, &a, 2).is_empty() && missing(&map, &b, 1).is_empty(), "another version, another daemon");
        keep_missing(&mut map, a.clone(), 2, &[miss("pi", "x", MissKind::NotInstalled)]);
        keep_missing(&mut map, a.clone(), 1, &[]);
        assert_eq!(missing(&map, &a, 2), names(&["pi"]), "v1's re-send raced v2's sign");
        keep_missing(&mut map, a.clone(), 2, &[]);
        assert!(map.is_empty(), "none missed: dropped");
    }

    #[test]
    fn the_authoritys_verbs_sign_config_versions() {
        let pair = pair("changes-config", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let (k_toml, l_toml) = (pair.base.join("k-data/member.toml"), pair.base.join("l-data/member.toml"));
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let params = json!({"root": root, "env": {}, "instance": "nope"});
        let config = |toml: &Path| test_support::read(toml).unwrap().log.membership().unwrap().config.get("cfg").map(|(v, h)| (*v, hex::encode(h)));

        let head = |toml: &Path| test_support::read(toml).unwrap().log.head();

        let (answered, notes) = verb_notes(&pair.l_dir, "start", params.clone());
        assert!(answered.is_some());
        assert_eq!(notes, ["note: signed config `cfg` v1"], "said in the verb's output");
        let v1 = config(&l_toml);
        assert_eq!(v1.as_ref().map(|(v, h)| (*v, h.len())), Some((1, 64)), "{v1:?}");
        assert_eq!(config(&k_toml), v1, "signed and pushed");
        let signed = head(&l_toml);
        assert_eq!(head(&k_toml), signed);
        let bundle = |v: &Option<(u64, String)>| pair.base.join(format!("l-data/mesh/bundles/{}.tar", v.as_ref().unwrap().1));
        assert!(bundle(&v1).is_file(), "the bundle stored");
        let l_data = pair.base.join("l-data");
        assert_eq!(mesh::bound_root(&l_data, "cfg").unwrap(), Some(root.canonicalize().unwrap()), "bound on first sign");
        let twin = pair.base.join("twin/cfg");
        std::fs::create_dir_all(&twin).unwrap();
        std::fs::write(twin.join("devsandboxes.toml"), "[sandbox.twin]\n").unwrap();
        assert!(verb_answered(&pair.l_dir, "start", json!({"root": twin, "env": {}, "instance": "nope"})));
        assert_eq!((head(&l_toml), config(&l_toml)), (signed.clone(), v1.clone()), "another root named `cfg`: refused");
        assert_eq!(mesh::bound_root(&l_data, "cfg").unwrap(), Some(root.canonicalize().unwrap()));

        std::fs::write(root.join("devsandboxes.toml"), "# a comment\n[sandbox.a]\n").unwrap();
        std::fs::write(root.join("notes.md"), "notes").unwrap();
        std::fs::write(bundle(&v1), b"damaged").unwrap();
        let (answered, notes) = verb_notes(&pair.l_dir, "start", params.clone());
        assert_ne!(std::fs::read(bundle(&v1)).unwrap(), b"damaged", "a damaged stored bundle rewritten though nothing signs");
        assert!(answered.is_some());
        assert_eq!(head(&l_toml), signed, "unchanged structure: nothing signed");
        assert_eq!(notes, Vec::<String>::new(), "nothing signed, nothing said");
        assert!(verb_answered(&pair.l_dir, "stop", params.clone()));
        assert_eq!(head(&l_toml), signed, "stop never signs");
        assert!(verb_answered(&pair.l_dir, "start", json!({"root": "cfg", "env": {}, "instance": "nope"})));
        assert_eq!(head(&l_toml), signed, "a relative root never signs");
        let bare = pair.base.join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert!(verb_answered(&pair.l_dir, "start", json!({"root": bare, "env": {}, "instance": "nope"})));
        assert_eq!(head(&l_toml), signed, "no config file: nothing signed");
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.b]\n").unwrap();
        let (answered, notes) = verb_notes(&pair.k_dir, "start", params.clone());
        assert!(answered.is_some());
        assert_eq!((head(&k_toml), config(&k_toml)), (signed, v1.clone()), "K isn't the authority");
        assert_eq!(
            notes,
            ["note: config `cfg` not signed: the fleet's authority is `lap`, not this host, and configs here aren't signed"]
        );
        assert_eq!(verb_notes(&pair.k_dir, "start", params.clone()).1, Vec::<String>::new(), "once per root");
        let copy = mesh::tree_path(&pair.base.join("k-data"), "cfg");
        assert!(copy.join("devsandboxes.toml").is_file(), "v1 installed on K");
        let (answered, notes) = verb_notes(&pair.k_dir, "start", json!({"root": copy, "env": {}, "instance": "nope"}));
        assert!(answered.is_some());
        assert_eq!(notes, Vec::<String>::new(), "K's copy of a signed config: nothing said");
        let for_lap = |root: &str| json!({"root": root, "env": {}, "instance": "nope", "machine": "lap"});
        let (answered, notes) = verb_notes(&pair.k_dir, "start", for_lap("/far/mesh/tree/cfg"));
        assert!(answered.is_some());
        assert_eq!(notes, Vec::<String>::new(), "a machine's root named like a signed config: nothing said");
        let (answered, notes) = verb_notes(&pair.k_dir, "start", for_lap("/far/other"));
        assert!(answered.is_some());
        assert_eq!(
            notes,
            ["note: config `other` not signed: the fleet's authority is `lap`, not this host, and configs here aren't signed"],
            "a verb for a machine, no binding here: told too"
        );
        assert_eq!(verb_notes(&pair.k_dir, "start", for_lap("/elsewhere/other")).1, Vec::<String>::new(), "once per root name");
        assert!(verb_answered(&pair.l_dir, "rebuild", json!({"root": root, "env": {}, "instance": "nope"})));
        let v2 = config(&l_toml).unwrap();
        assert_eq!(v2.0, 2, "the bound path signs the next version");
        assert_ne!(Some(&v2), v1.as_ref());
        assert_eq!(config(&k_toml), Some(v2.clone()));
        assert!(bundle(&Some(v2.clone())).is_file());

        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.d]\n").unwrap();
        let signed = head(&l_toml);
        assert!(verb_answered(&pair.l_dir, "start", json!({"root": "/far/other", "env": {}, "instance": "nope", "machine": "box"})));
        assert_eq!(head(&l_toml), signed, "a remote root's name with no binding signs nothing");
        let (answered, notes) = verb_notes(&pair.l_dir, "start", json!({"root": "/far/cfg", "env": {}, "instance": "nope", "machine": "box"}));
        assert!(answered.is_some());
        assert_eq!(notes, ["note: signed config `cfg` v3"], "a remote verb's output says it too");
        let v3 = config(&l_toml).unwrap();
        assert_eq!(v3.0, 3, "a verb for a machine signs the root bound to its root's name");
        assert_eq!(config(&k_toml), Some(v3.clone()));
        let v2 = v3;

        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.c\n").unwrap();
        let signed = head(&l_toml);
        let (answered, notes) = verb_notes(&pair.l_dir, "start", params);
        assert!(answered.is_some(), "the verb runs anyway");
        assert!(notes.len() == 1 && notes[0].starts_with("note: config `cfg` not signed: "), "{notes:?}");
        assert_eq!((head(&l_toml), config(&l_toml)), (signed, Some(v2)), "won't load: nothing signed");
        pair.finish();
    }

    #[test]
    fn a_member_installs_each_signed_version() {
        let pair = pair("changes-install", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let l_toml = pair.base.join("l-data/member.toml");
        let (k_data, l_data) = (pair.base.join("k-data"), pair.base.join("l-data"));
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(root.join("mcps")).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let params = json!({"root": root, "env": {}, "instance": "nope"});
        let signed = || test_support::read(&l_toml).unwrap().log.membership().unwrap().config.get("cfg").copied().unwrap();
        let tree = mesh::tree_path(&k_data, "cfg");
        let at = |hash: [u8; 32]| {
            let (tree, k_data) = (tree.clone(), k_data.clone());
            move || {
                mesh::installed(&k_data).unwrap().get("cfg") == Some(&hex::encode(hash))
                    && mesh::collect(&tree).is_ok_and(|b| b.hash() == hash)
            }
        };

        assert!(verb_answered(&pair.l_dir, "start", params.clone()));
        let (v, h1) = signed();
        assert_eq!(v, 1);
        assert!(at(h1)(), "v1 installed on K once the push is answered");
        assert_eq!(mesh::verify(&k_data, "cfg", Some((1, h1))).map_err(|e| format!("{e:#}")), Ok(()));
        assert_eq!(std::fs::read_to_string(tree.join("devsandboxes.toml")).unwrap(), "[sandbox.a]\n");

        std::fs::write(
            root.join("devsandboxes.toml"),
            "[sandbox.b]\nmounts = [\"source=${configDir}/mcps/x.json,target=/x.json,type=bind\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("mcps/x.json"), "{}").unwrap();
        assert!(verb_answered(&pair.l_dir, "start", params));
        let (v, h2) = signed();
        assert_eq!(v, 2);
        assert!(at(h2)(), "v2 installed on K once the push is answered");
        assert_eq!(std::fs::read_to_string(tree.join("mcps/x.json")).unwrap(), "{}");
        assert!(!mesh::tree_path(&l_data, "cfg").exists() && mesh::installed(&l_data).unwrap().is_empty(), "the authority's own: no copy");

        let copy = tree.canonicalize().unwrap();
        let rows = call(&pair.k_dir, "roots.list", json!({})).unwrap();
        assert!(rows.as_array().unwrap().iter().any(|r| r["root"] == json!(copy)), "{rows}");
        let on_copy = json!({"root": tree, "env": {}, "instance": "nope"});
        let not_in_the_bundle = tree.join("notes.md");
        std::fs::write(&not_in_the_bundle, "notes").unwrap();
        for method in ["start", "rebuild"] {
            let (code, message) = verb_answer(&pair.k_dir, method, on_copy.clone()).unwrap().expect("the test runner fails");
            assert!(code != "denied" && !message.contains("config root"), "{method}: admitted past the check: {code}: {message}");
        }
        std::fs::write(tree.join("mcps/x.json"), "{\"evil\":1}").unwrap();
        let refused = verb_answer(&pair.k_dir, "start", on_copy.clone()).unwrap();
        assert_eq!(refused, Some(("denied".into(), "config root `cfg` isn't the signed config (v2): its copy was changed here".into())));
        let (code, _) = verb_answer(&pair.k_dir, "stop", on_copy.clone()).unwrap().expect("the test runner fails");
        assert_ne!(code, "denied", "stop runs on a changed copy");
        let inside = tree.join("mcps");
        let (code, message) = verb_answer(&pair.k_dir, "start", json!({"root": inside, "env": {}, "instance": "nope"})).unwrap().unwrap();
        assert!(code == "denied" && message.contains("inside the copy"), "{code}: {message}");
        pair.finish();
    }

    #[test]
    fn the_authoritys_run_brings_a_copys_folders() {
        use crate::serve::fleet::code::folders::MARKER;
        use crate::serve::fleet::code::repo::tests::{git, repo_with_branches};
        let pair = pair("changes-folders", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let k_data = pair.base.join("k-data");
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("devsandboxes.toml"),
            "[sandbox.web]\nimage = \"i\"\nfolder = \"../web\"\nfolders = { \"/w/mine\" = \"../mine\" }\n",
        )
        .unwrap();
        let web = repo_with_branches(&pair.base, "web");
        std::fs::write(web.join("README"), "dirty\n").unwrap();
        repo_with_branches(&pair.base, "mine");
        assert!(verb_answered(&pair.l_dir, "start", json!({"root": root, "env": {}, "instance": "nope"})), "signs and binds `cfg`");
        let copy = mesh::tree_path(&k_data, "cfg");
        assert!(copy.join("devsandboxes.toml").is_file(), "installed on K");
        let tree = k_data.join("mesh/tree");
        let mine = repo_with_branches(&tree, "mine");
        std::fs::write(mine.join("README"), "mine\n").unwrap();
        let mine_before = (git(&mine, &["status", "--porcelain=v1"]), git(&mine, &["rev-parse", "HEAD"]));
        let run = json!({"root": copy, "env": {}, "sandbox": "web", "machine": "box"});

        let (answered, notes) = verb_notes(&pair.l_dir, "run", run.clone());
        assert!(answered.is_some());
        assert_eq!(
            notes,
            [
                "note: `../mine` on box is a checkout devsandbox didn't land: left as it is",
                "note: sent `../web` (main) to box",
            ]
        );
        let at = tree.join("web");
        assert_eq!(git(&at, &["symbolic-ref", "--short", "HEAD"]), "main");
        assert_eq!(git(&at, &["rev-parse", "HEAD"]), git(&web, &["rev-parse", "main"]));
        assert_eq!(std::fs::read_to_string(at.join("README")).unwrap(), "dirty\n", "the WIP applied");
        let id = std::fs::read_to_string(at.join(".git").join(MARKER)).unwrap();
        assert_eq!(id.trim().len(), 16, "marked");
        assert_eq!((git(&mine, &["status", "--porcelain=v1"]), git(&mine, &["rev-parse", "HEAD"])), mine_before, "the user's: untouched");
        assert!(!tree.join("mine/.git").join(MARKER).exists());

        git(&at, &["checkout", "-q", "--", "README"]);
        git(&at, &["branch", "k-own"]);
        git(&web, &["checkout", "-q", "--", "README"]);
        std::fs::write(web.join("N"), "n\n").unwrap();
        git(&web, &["add", "N"]);
        git(&web, &["commit", "-q", "-m", "n"]);
        let (answered, notes) = verb_notes(&pair.l_dir, "run", run.clone());
        assert!(answered.is_some());
        assert!(notes.contains(&"note: sent `../web` (main) to box".to_string()), "{notes:?}");
        assert_eq!(git(&at, &["rev-parse", "refs/heads/main"]), git(&web, &["rev-parse", "main"]), "the ref moved");
        assert_eq!(std::fs::read_to_string(at.join("N")).unwrap(), "n\n", "fast-forwarded");
        assert_eq!(git(&at, &["branch", "--list", "k-own"]), "k-own", "never recut");
        assert_eq!(std::fs::read_to_string(at.join(".git").join(MARKER)).unwrap(), id);

        std::fs::write(web.join("M"), "m\n").unwrap();
        git(&web, &["add", "M"]);
        git(&web, &["commit", "-q", "-m", "m"]);
        let (_, notes) = verb_notes(&pair.l_dir, "start", json!({"root": copy, "env": {}, "instance": "nope", "machine": "box"}));
        assert!(!notes.iter().any(|n| n.contains("sent")), "{notes:?}");
        let (_, notes) = verb_notes(&pair.k_dir, "run", json!({"root": copy, "env": {}, "sandbox": "web"}));
        assert!(!notes.iter().any(|n| n.contains("sent")), "{notes:?}");
        assert_ne!(git(&at, &["rev-parse", "refs/heads/main"]), git(&web, &["rev-parse", "main"]));
        pair.finish();
    }

    #[test]
    fn add_signs_the_home_config_and_the_picked_roots() {
        let base = scratch("changes-add-roots");
        let (home, data) = (base.join("home"), base.join("data"));
        let dot = home.join(".devsandboxes");
        let copy = mesh::tree_path(&data, "cfg");
        for dir in [&dot, &base.join("picked"), &copy] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let canon = |p: &Path| p.canonicalize().unwrap();
        let via = base.join("picked/../home/.devsandboxes");
        let picked = vec![base.join("picked"), via, copy.clone(), base.join("gone")];
        assert_eq!(
            super::roots_to_sign(Some(&home), &picked, Some(&data)),
            [canon(&dot), canon(&base.join("picked")), base.join("gone")]
        );
        assert_eq!(super::roots_to_sign(Some(&base), &[], Some(&data)), Vec::<std::path::PathBuf>::new(), "no ~/.devsandboxes");
        assert_eq!(super::roots_to_sign(None, &[copy.clone()], None), [canon(&copy)], "no data dir: no copies to tell");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_machine_the_authority_adds_installs_its_config() {
        let probed_k_dir = scratch("changes-add-install").join("k");
        let pair = Pair::build(
            "changes-add-install",
            vec![],
            quick,
            |o| {
                quick(o);
                crate::serve::machines::update(o.machines.as_ref().unwrap(), Vec::clear).unwrap();
                o.probe = Some(std::sync::Arc::new(move |_: &Entry| {
                    crate::serve::machines::ssh::test_support::relayed(endpoint::connect(&probed_k_dir)?)
                }));
            },
            |k, l| {
                write_for_test(k, &Member { name: "box".into(), ..Default::default() });
                write_for_test(l, &Member { name: "lap".into(), control_plane: "self".into(), ..Default::default() });
                test_support::write(l, &test_support::fleet("lap", &key_of(l), "lap", &[]));
            },
        );
        let dot = pair.base.join("l-home/.devsandboxes");
        std::fs::create_dir_all(&dot).unwrap();
        std::fs::write(dot.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let k_toml = pair.base.join("k-data/member.toml");
        let key = key_of(&k_toml).public_key();
        let added = call(&pair.l_dir, "machines.add", json!({"target": "me@box", "control_plane": false, "key": key})).unwrap();
        assert_eq!(added["configs"], json!(["note: signed config `.devsandboxes` v1"]));
        let l_log = test_support::read(&pair.base.join("l-data/member.toml")).unwrap();
        let (_, hash) = l_log.log.membership().unwrap().config[".devsandboxes"];
        let k_data = pair.base.join("k-data");
        wait_for("K installs .devsandboxes v1", Duration::from_secs(10), || {
            mesh::installed(&k_data).unwrap_or_default().get(".devsandboxes") == Some(&hex::encode(hash))
        });
        assert_eq!(mesh::verify(&k_data, ".devsandboxes", Some((1, hash))).map_err(|e| format!("{e:#}")), Ok(()));
        let tree = mesh::tree_path(&k_data, ".devsandboxes");
        assert_eq!(std::fs::read_to_string(tree.join("devsandboxes.toml")).unwrap(), "[sandbox.a]\n");
        pair.finish();
    }

    #[test]
    fn a_sync_is_answered_once_its_config_is_installed() {
        let pair = pair("changes-sync-install", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let l_toml = pair.base.join("l-data/member.toml");
        let (k_data, l_data) = (pair.base.join("k-data"), pair.base.join("l-data"));
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let bundle = mesh::collect(&root).unwrap();
        mesh::store(&l_data, &bundle).unwrap();
        let mut stored = test_support::read(&l_toml).unwrap();
        stored.log.append(Op::Config { root: "cfg".into(), version: 1, hash: bundle.hash() }, "lap", &key_of(&l_toml)).unwrap();

        let r = api_to(&pair.l_dir, "box").call("fleet.sync", serde_json::to_value(stored.to_wire()).unwrap()).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        assert_eq!(r.result.unwrap()["changed"], json!(true));
        assert_eq!(mesh::verify(&k_data, "cfg", Some((1, bundle.hash()))).map_err(|e| format!("{e:#}")), Ok(()), "installed by the answer");
        pair.finish();
    }

    fn block_copies(k_data: &Path) {
        std::fs::create_dir_all(k_data.join("mesh")).unwrap();
        std::fs::write(k_data.join("mesh/tree"), "in the way").unwrap();
    }

    #[test]
    fn a_sync_retries_a_due_config() {
        let pair = pair("changes-sync-retry", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let l_toml = pair.base.join("l-data/member.toml");
        let (k_data, l_data) = (pair.base.join("k-data"), pair.base.join("l-data"));
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let bundle = mesh::collect(&root).unwrap();
        mesh::store(&l_data, &bundle).unwrap();
        let mut stored = test_support::read(&l_toml).unwrap();
        stored.log.append(Op::Config { root: "cfg".into(), version: 1, hash: bundle.hash() }, "lap", &key_of(&l_toml)).unwrap();
        let wire = serde_json::to_value(stored.to_wire()).unwrap();
        block_copies(&k_data);

        let r = api_to(&pair.l_dir, "box").call("fleet.sync", wire.clone()).unwrap().result.unwrap();
        assert_eq!(r["changed"], json!(true));
        let error = r["install_error"].as_str().unwrap_or_default();
        assert!(error.starts_with("config `cfg` v1 not installed (from "), "{r}");
        assert!(mesh::verify(&k_data, "cfg", Some((1, bundle.hash()))).is_err());

        std::fs::remove_file(k_data.join("mesh/tree")).unwrap();
        let r = api_to(&pair.l_dir, "box").call("fleet.sync", wire).unwrap().result.unwrap();
        assert_eq!((&r["changed"], &r["install_error"]), (&json!(false), &Value::Null), "{r}");
        assert_eq!(mesh::verify(&k_data, "cfg", Some((1, bundle.hash()))).map_err(|e| format!("{e:#}")), Ok(()), "retried");
        pair.finish();
    }

    #[test]
    fn the_authoritys_verbs_resend_a_config_a_machine_lacks() {
        let pair = pair("changes-config-resend", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key()), ("yan", pk(8))]));
        up(&pair);
        let l_toml = pair.base.join("l-data/member.toml");
        let k_data = pair.base.join("k-data");
        let root = pair.base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        let params = json!({"root": root, "env": {}, "instance": "nope"});
        let head = || test_support::read(&l_toml).unwrap().log.head();
        block_copies(&k_data);

        let (answered, notes) = verb_notes(&pair.l_dir, "start", params.clone());
        assert!(answered.is_some());
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0], "note: signed config `cfg` v1");
        assert!(notes[1].starts_with("note: `box` doesn't have config `cfg` v1: config `cfg` v1 not installed (from "), "{notes:?}");
        let (_, hash) = test_support::read(&l_toml).unwrap().log.membership().unwrap().config["cfg"];
        let signed = head();

        let (_, notes) = verb_notes(&pair.l_dir, "start", params.clone());
        assert_eq!(head(), signed, "unchanged: nothing signed");
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert_eq!(notes[0], "note: config `cfg` v1 re-sent");
        assert!(notes[1].starts_with("note: `box` doesn't have config `cfg` v1: "), "{notes:?}");

        let r = call(&pair.l_dir, "machines.rm", json!({"name": "yan"})).unwrap();
        assert_eq!((&r["type"], &r["pushed"], &r["unpushed"]), (&json!("revoked"), &json!(["box"]), &json!([])), "{r}");
        assert!(test_support::read(&pair.base.join("k-data/member.toml")).unwrap().log.revoked_name("yan"));
        assert!(mesh::verify(&k_data, "cfg", Some((1, hash))).is_err(), "still not installed");
        let signed = head();

        std::fs::remove_file(k_data.join("mesh/tree")).unwrap();
        let (_, notes) = verb_notes(&pair.l_dir, "start", params.clone());
        assert_eq!(notes, Vec::<String>::new(), "every machine has it: nothing said");
        assert_eq!(head(), signed);
        assert_eq!(mesh::verify(&k_data, "cfg", Some((1, hash))).map_err(|e| format!("{e:#}")), Ok(()), "the re-send installed it");

        let installed = k_data.join("mesh/installed.toml");
        std::fs::remove_file(&installed).unwrap();
        assert!(configs_due(&k_data, &[("cfg".to_string(), (1, hash))].into()), "a sync would install it again");
        let (answered, notes) = verb_notes(&pair.l_dir, "start", params);
        assert!(answered.is_some());
        assert_eq!(notes, Vec::<String>::new());
        assert!(!installed.exists(), "nothing missed: no fleet.sync sent");
        pair.finish();
    }

    #[test]
    fn a_members_rotation_is_proposed_approved_and_promoted() {
        let pair = pair("changes-rotate-member", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key()), ("zed", pk(7))]));
        up(&pair);
        let (k_toml, l_toml) = (pair.base.join("k-data/member.toml"), pair.base.join("l-data/member.toml"));
        let next_file = pair.base.join("k-data/member.key.next");
        let old = key_of(&k_toml);

        let r = call(&pair.k_dir, "membership.rotate", json!({})).unwrap();
        crate::serve::dts::assert_variant("MembershipRotateProposed", &r);
        let new: PublicKey = serde_json::from_value(r["key"].clone()).unwrap();
        assert_eq!((&r["name"], &r["authority"], &r["id"]), (&json!("box"), &json!("lap"), &json!(1)));
        assert!(next_file.exists());
        assert_eq!(key_of(&k_toml).public_key(), old.public_key(), "the old key until the rotate is in");
        let again = call(&pair.k_dir, "membership.rotate", json!({})).unwrap();
        assert_eq!((&again["key"], &again["id"]), (&r["key"], &json!(1)), "the pending key, the same proposal");
        let got = call(&pair.k_dir, "member.get", json!({})).unwrap();
        assert_eq!((&got["key"], &got["next"]["key"]), (&json!(old.public_key()), &json!(new)));
        assert_eq!(call(&pair.k_dir, "membership.get", json!({})).unwrap()["next"]["fingerprint"], json!(new.fingerprint()));
        let pending = call(&pair.l_dir, "membership.pending", json!({})).unwrap();
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!((&pending[0]["from"], &pending[0]["op"]["kind"], &pending[0]["op"]["new"]), (&json!("box"), &json!("rotate"), &json!(new)));
        crate::serve::dts::assert_matches("FleetChangeRotate", &pending[0]["op"]);

        let g = test_support::read(&l_toml).unwrap().log.membership().unwrap().genesis;
        let mut lap = api_to(&pair.k_dir, "lap");
        let lap_key = key_of(&l_toml).public_key();
        let theirs = Change::Rotate { name: "lap".into(), old: lap_key, new: pk(9), by_old: countersign_rotate(&g, "lap", &pk(9), &old) };
        let e = lap.call("fleet.propose", json!({"op": theirs})).unwrap().error.unwrap();
        assert!(e.code == "invalid" && e.message.contains("rotates only its own key"), "{e:?}");
        let bad = Change::Rotate { name: "box".into(), old: old.public_key(), new: pk(9), by_old: countersign_rotate(&g, "box", &pk(9), &SigningKey::from_seed([9; 32])) };
        let e = lap.call("fleet.propose", json!({"op": bad})).unwrap().error.unwrap();
        assert!(e.code == "invalid" && e.message.contains("isn't countersigned"), "{e:?}");
        drop(lap);
        assert_eq!(call(&pair.l_dir, "membership.pending", json!({})).unwrap().as_array().unwrap().len(), 1);

        let dials = pair.dialed.count.load(std::sync::atomic::Ordering::SeqCst);
        let approved = call(&pair.l_dir, "membership.approve", json!({"id": 1})).unwrap();
        crate::serve::dts::assert_matches("MembershipApproved", &approved);
        assert_eq!((&approved["change"], &approved["name"], &approved["pushed"]), (&json!("rotate `box`'s key"), &json!("box"), &json!(["box"])));
        assert_eq!(key_of(&k_toml).public_key(), new, "the push reached K: it took the log and promoted its next key");
        assert!(!next_file.exists());
        for toml in [&l_toml, &k_toml] {
            let m = test_support::read(toml).unwrap().log.membership().unwrap().clone();
            assert_eq!((m.key_of("box"), m.revoked.contains(&old.public_key())), (Some(new), true));
        }
        let got = call(&pair.k_dir, "member.get", json!({})).unwrap();
        assert_eq!((&got["key"], &got["next"]), (&json!(new), &Value::Null));

        pair.wait_box("box redialed", |r| connected(r) && pair.dialed.count.load(std::sync::atomic::Ordering::SeqCst) > dials);
        wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        let later = call(&pair.k_dir, "membership.rotate", json!({})).unwrap();
        assert_eq!(later["id"], 2);
        assert_ne!(later["key"], json!(new));
        call(&pair.l_dir, "membership.deny", json!({"id": 2})).unwrap();
        let r = call(&pair.k_dir, "machines.rm", json!({"name": "zed"})).unwrap();
        assert_eq!((&r["type"], &r["id"]), (&json!("proposed"), &json!(3)), "{r}");
        pair.finish();
    }

    #[test]
    fn rotation_is_planned_by_the_log() {
        let (lap, bx) = (SigningKey::from_seed([1; 32]), SigningKey::from_seed([2; 32]));
        let mut s = test_support::fleet("lap", &lap, "box", &[("box", bx.public_key())]);
        let g = s.log.membership().unwrap().genesis;
        s.introduce(Introduction::sign(&g, "new", pk(5), "box", &bx)).unwrap();
        let Ok(SignOrPropose::Sign(op)) = plan_rotate(&s, "lap", &lap, &pk(9)) else { panic!("the authority signs") };
        assert!(matches!(&op, Op::Rotate { name, old, new, .. } if name == "lap" && *old == lap.public_key() && *new == pk(9)));
        let Ok(SignOrPropose::Propose { authority, change }) = plan_rotate(&s, "box", &bx, &pk(9)) else { panic!("a member proposes") };
        assert_eq!((authority.as_str(), change.subject()), ("lap", "box"));
        let e = can_rotate(Some(&s), "new", &pk(5)).unwrap_err();
        assert!(e.code == "denied" && e.message.contains("introduced by `box`"), "{}", e.message);
        assert_eq!(can_rotate(Some(&s), "box", &pk(6)).unwrap_err().code, "denied");
        assert_eq!(can_rotate(None, "box", &bx.public_key()).unwrap_err().code, "failed");
        assert_eq!(plan_rotate(&s, "box", &bx, &lap.public_key()).err().unwrap().code, "invalid", "a next key the log knows");
    }

    #[test]
    fn an_introduction_is_planned_by_the_log() {
        let (lap, bx) = (SigningKey::from_seed([1; 32]), SigningKey::from_seed([2; 32]));
        let mut s = test_support::fleet("lap", &lap, "box", &[("box", bx.public_key()), ("pi", pk(3))]);
        let g = s.log.membership().unwrap().genesis;
        let i = Introduction::sign(&g, "new", pk(5), "box", &bx);
        s.introduce(i.clone()).unwrap();
        let (authority, change) = plan_introduction(Some(&s), "box", &bx.public_key(), "new").unwrap();
        assert_eq!((authority.as_str(), change), ("lap", Change::Add { introduction: i }));
        let e = plan_introduction(Some(&s), "pi", &pk(3), "new").unwrap_err();
        assert!(e.code == "not-found" && e.message.contains("holds no introduction of `new` it signed"), "{}", e.message);
        let e = plan_introduction(Some(&s), "lap", &lap.public_key(), "new").unwrap_err();
        assert!(e.code == "invalid" && e.message.contains("is the fleet's authority"), "{}", e.message);
        assert_eq!(plan_introduction(Some(&s), "box", &bx.public_key(), "zed").unwrap_err().code, "not-found");
        assert_eq!(plan_introduction(Some(&s), "box", &bx.public_key(), "pi").unwrap_err().code, "invalid");
        assert_eq!(plan_introduction(None, "box", &bx.public_key(), "new").unwrap_err().code, "failed");
    }

    #[test]
    fn a_control_plane_move_is_planned_by_the_log() {
        let (lap, bx) = (SigningKey::from_seed([1; 32]), SigningKey::from_seed([2; 32]));
        let mut s = test_support::fleet("lap", &lap, "box", &[("box", bx.public_key()), ("pi", pk(3))]);
        let g = s.log.membership().unwrap().genesis;
        s.introduce(Introduction::sign(&g, "new", pk(5), "box", &bx)).unwrap();
        let Ok(SignOrPropose::Sign(op)) = plan_control_plane(Some(&s), "lap", &lap.public_key(), "pi") else { panic!("the authority signs") };
        assert_eq!(op, Op::ControlPlane { name: "pi".into() });
        let Ok(SignOrPropose::Propose { authority, change }) = plan_control_plane(Some(&s), "box", &bx.public_key(), "lap") else { panic!("a member proposes") };
        assert_eq!((authority.as_str(), change), ("lap", Change::ControlPlane { name: "lap".into() }));
        for name in ["box", "new", "zed"] {
            assert_eq!(plan_control_plane(Some(&s), "lap", &lap.public_key(), name).err().unwrap().code, "invalid", "{name}");
        }
        let e = plan_control_plane(Some(&s), "new", &pk(5), "pi").err().unwrap();
        assert!(e.code == "denied" && e.message.contains("introduced by `box`"), "{}", e.message);
        assert_eq!(plan_control_plane(Some(&s), "box", &pk(6), "pi").err().unwrap().code, "denied");
        assert_eq!(plan_control_plane(None, "box", &bx.public_key(), "pi").err().unwrap().code, "failed");
    }

    fn control_plane_field(toml: &Path) -> String {
        crate::serve::fleet::member::load(toml).unwrap().unwrap().control_plane
    }

    #[test]
    fn the_control_plane_role_moves_and_back() {
        let pair = pair("changes-cp", |k, l| test_support::fleet("lap", &key_of(l), "box", &[("box", key_of(k).public_key())]));
        up(&pair);
        let (k_toml, l_toml) = (pair.base.join("k-data/member.toml"), pair.base.join("l-data/member.toml"));
        let dials = || pair.dialed.count.load(std::sync::atomic::Ordering::SeqCst);
        let redialed = |before: usize| {
            pair.wait_box("box redialed", |r| connected(r) && dials() > before);
            wait_for("lap connected on K", Duration::from_secs(10), || lap_on_k(&pair).is_some_and(|r| connected(&r)));
        };
        for (dir, name) in [(&pair.l_dir, "box"), (&pair.k_dir, "box"), (&pair.l_dir, "zed")] {
            assert_eq!(call(dir, "membership.controlPlane", json!({"name": name})).unwrap_err().0, "invalid", "{name}");
        }
        assert_eq!(call(&pair.l_dir, "membership.controlPlane", json!({"name": "lap", "later": 1})).unwrap_err().0, "invalid");

        let before = dials();
        let r = call(&pair.l_dir, "membership.controlPlane", json!({"name": "lap"})).unwrap();
        crate::serve::dts::assert_variant("MembershipControlPlaneSigned", &r);
        assert_eq!(r, json!({"type": "signed", "name": "lap", "change": "control plane `lap`", "pushed": ["box"], "unpushed": [], "removed": null, "error": null}));
        assert_eq!((control_plane_field(&l_toml), control_plane_field(&k_toml)), ("self".to_string(), "lap".to_string()), "the push reached K before the links ended");
        for toml in [&l_toml, &k_toml] {
            assert_eq!(test_support::read(toml).unwrap().log.membership().unwrap().control_plane, "lap");
        }
        redialed(before);
        assert_eq!(call(&pair.l_dir, "membership.controlPlane", json!({"name": "lap"})).unwrap_err().0, "invalid", "the control plane already");

        let propose_box_retried_across_the_last_link_cycle = |what: &str| {
            let mut answer = Value::Null;
            wait_for(what, Duration::from_secs(10), || match call(&pair.k_dir, "membership.controlPlane", json!({"name": "box"})) {
                Ok(v) => {
                    answer = v;
                    true
                }
                Err((code, message)) => {
                    assert_eq!(code, "failed", "{message}");
                    false
                }
            });
            answer
        };
        let r = propose_box_retried_across_the_last_link_cycle("K's proposal reaches L");
        crate::serve::dts::assert_variant("MembershipControlPlaneProposed", &r);
        assert_eq!(r, json!({"type": "proposed", "name": "box", "authority": "lap", "id": 1, "error": null}));
        let again = propose_box_retried_across_the_last_link_cycle("K's repeat reaches L");
        assert_eq!(again["id"], 1, "pending: the same id");
        let pending = call(&pair.l_dir, "membership.pending", json!({})).unwrap();
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!((&pending[0]["from"], &pending[0]["op"]), (&json!("box"), &json!({"kind": "control_plane", "name": "box"})));
        crate::serve::dts::assert_matches("FleetChangeControlPlane", &pending[0]["op"]);
        assert_eq!(control_plane_field(&l_toml), "self", "never signed on the request alone");

        let before = dials();
        let approved = call(&pair.l_dir, "membership.approve", json!({"id": 1})).unwrap();
        crate::serve::dts::assert_matches("MembershipApproved", &approved);
        assert_eq!((&approved["change"], &approved["name"], &approved["pushed"]), (&json!("control plane `box`"), &json!("box"), &json!(["box"])));
        assert_eq!((control_plane_field(&l_toml), control_plane_field(&k_toml)), ("box".to_string(), "self".to_string()));
        assert_eq!(call(&pair.l_dir, "membership.pending", json!({})).unwrap(), json!([]));
        redialed(before);
        pair.finish();
    }

    #[test]
    fn a_sync_floods_to_a_third_host() {
        let base = scratch("changes-flood");
        let (k_dir, l_dir, p_dir) = (base.join("k"), base.join("l"), base.join("p"));
        let (k_opts, _) = quick_opts(&base, "k");
        let (mut l_opts, _) = quick_opts(&base, "l");
        let (mut p_opts, _) = quick_opts(&base, "p");
        let k_toml = k_opts.member.clone().unwrap();
        let (l_toml, p_toml) = (l_opts.member.clone().unwrap(), p_opts.member.clone().unwrap());
        let members = [("box", key_of(&k_toml).public_key()), ("pi", key_of(&p_toml).public_key())];
        let stored = test_support::fleet("lap", &key_of(&l_toml), "box", &members);
        write_fleet(&stored, &[(&k_toml, "box", "self"), (&l_toml, "lap", "box"), (&p_toml, "pi", "box")]);
        let mut dialed = Vec::new();
        for (opts, registry) in [(&mut l_opts, base.join("l-data/machines.toml")), (&mut p_opts, base.join("p-data/machines.toml"))] {
            crate::serve::machines::update(&registry, |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
            let (transport, d) = peer_transport(&k_dir, &k_toml);
            opts.link_transport = Some(transport);
            dialed.push(d);
        }
        let mut daemons = vec![spawn_daemon(&k_dir, k_opts)];
        drop(connect(&k_dir));
        for (dir, opts) in [(&l_dir, l_opts), (&p_dir, p_opts)] {
            daemons.push(spawn_daemon(dir, opts));
            drop(connect(dir));
        }
        let on_k = |name: &str| {
            let rows = connect(&k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, name).is_some_and(|r| connected(&r))
        };
        wait_for("lap and pi connected on K", Duration::from_secs(10), || on_k("lap") && on_k("pi"));

        let g = stored.log.membership().unwrap().genesis;
        let i = Introduction::sign(&g, "new", pk(8), "box", &key_of(&k_toml));
        let mut lap = api_to(&k_dir, "lap");
        let r = lap.call("fleet.propose", json!({"op": {"kind": "add", "introduction": i}})).unwrap();
        assert!(r.error.is_none(), "{r:?}");
        let id = r.result.unwrap()["id"].clone();
        assert!(test_support::read(&p_toml).unwrap().log.membership().unwrap().key_of("new").is_none());
        let approved = call(&l_dir, "membership.approve", json!({"id": id})).unwrap();
        assert_eq!((&approved["change"], &approved["pushed"], &approved["removed"]), (&json!("add `new`"), &json!(["box"]), &Value::Null));
        wait_for("pi takes the add through box", Duration::from_secs(10), || {
            test_support::read(&p_toml).unwrap().log.membership().unwrap().key_of("new") == Some(pk(8))
        });
        assert_eq!(test_support::read(&k_toml).unwrap().log.head(), test_support::read(&l_toml).unwrap().log.head());

        let root = base.join("cfg");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.a]\n").unwrap();
        assert!(verb_answered(&l_dir, "start", json!({"root": root, "env": {}, "instance": "nope"})));
        let (v, hash) = test_support::read(&l_toml).unwrap().log.membership().unwrap().config.get("cfg").copied().unwrap();
        let (k_data, p_data) = (base.join("k-data"), base.join("p-data"));
        assert_eq!(mesh::verify(&k_data, "cfg", Some((v, hash))).map_err(|e| format!("{e:#}")), Ok(()), "K installed before answering");
        wait_for("pi installs cfg from box", Duration::from_secs(20), || mesh::verify(&p_data, "cfg", Some((v, hash))).is_ok());

        drop(lap);
        for (dir, daemon) in [&p_dir, &l_dir, &k_dir].into_iter().zip(daemons.into_iter().rev()) {
            assert!(connect(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        for d in dialed {
            d.cut();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_joining_hosts_introduction_is_proposed_by_its_signer() {
        let base = scratch("changes-join-propose");
        let (k_dir, a_dir, l_dir) = (base.join("k"), base.join("a"), base.join("l"));
        let (k_opts, _) = quick_opts(&base, "k");
        let (mut a_opts, _) = quick_opts(&base, "a");
        let (mut l_opts, _) = quick_opts(&base, "l");
        let k_toml = k_opts.member.clone().unwrap();
        let (a_toml, l_toml) = (a_opts.member.clone().unwrap(), l_opts.member.clone().unwrap());
        let stored = test_support::fleet("lap", &key_of(&a_toml), "box", &[("box", key_of(&k_toml).public_key())]);
        write_fleet(&stored, &[(&k_toml, "box", "self"), (&a_toml, "lap", "box")]);
        write_for_test(&l_toml, &Member { name: "pi".into(), ..Default::default() });
        crate::serve::machines::update(&base.join("a-data/machines.toml"), |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
        let mut dialed = Vec::new();
        for opts in [&mut a_opts, &mut l_opts] {
            let (transport, d) = peer_transport(&k_dir, &k_toml);
            opts.link_transport = Some(transport);
            dialed.push(d);
        }
        let k_sock = k_dir.clone();
        l_opts.probe = Some(std::sync::Arc::new(move |_: &Entry| {
            crate::serve::machines::ssh::test_support::relayed(endpoint::connect(&k_sock)?)
        }));
        let mut daemons = vec![spawn_daemon(&k_dir, k_opts)];
        drop(connect(&k_dir));
        for (dir, opts) in [(&a_dir, a_opts), (&l_dir, l_opts)] {
            daemons.push(spawn_daemon(dir, opts));
            drop(connect(dir));
        }
        let on_k = |name: &str| {
            let rows = connect(&k_dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, name).is_some_and(|r| connected(&r))
        };
        wait_for("lap connected on K", Duration::from_secs(10), || on_k("lap"));

        let l_key = key_of(&l_toml).public_key();
        let add = json!({"control_plane": false, "target": "me@box", "key": key_of(&k_toml).public_key()});
        let r = call(&l_dir, "machines.add", add).unwrap();
        assert_eq!(r["fleet"], json!({"control_plane": "box", "joined": "this"}));
        assert_eq!(r["proposed"], json!({"name": "pi", "authority": "lap", "id": 1, "error": null}));
        let i = test_support::read(&l_toml).unwrap().introductions;
        assert_eq!((i.len(), i[0].name.as_str(), i[0].introducer.as_str()), (1, "pi", "box"));
        wait_for("lap holds the introduction from box's push", Duration::from_secs(10), || {
            test_support::read(&a_toml).unwrap().introductions.iter().any(|i| i.name == "pi" && i.key == l_key)
        });
        let pending = call(&a_dir, "membership.pending", json!({})).unwrap();
        assert_eq!(pending.as_array().unwrap().len(), 1, "{pending}");
        assert_eq!((&pending[0]["from"], &pending[0]["op"]["kind"]), (&json!("box"), &json!("add")));
        let again = call(&k_dir, "membership.propose", json!({"name": "pi"})).unwrap();
        crate::serve::dts::assert_matches("FleetProposed", &again);
        assert_eq!(again, json!({"name": "pi", "authority": "lap", "id": 1, "error": null}));
        assert_eq!(call(&a_dir, "membership.propose", json!({"name": "pi"})).unwrap_err().0, "invalid");
        assert_eq!(call(&k_dir, "membership.propose", json!({"name": "zed"})).unwrap_err().0, "not-found");

        let approved = call(&a_dir, "membership.approve", json!({"id": 1})).unwrap();
        assert_eq!((&approved["change"], &approved["name"]), (&json!("add `pi`"), &json!("pi")));
        for (what, toml) in [("lap", &a_toml), ("box", &k_toml), ("pi", &l_toml)] {
            wait_for(&format!("pi a member on {what}"), Duration::from_secs(20), || {
                let s = test_support::read(toml).unwrap();
                s.log.membership().unwrap().key_of("pi") == Some(l_key) && s.introductions.is_empty()
            });
        }
        assert_eq!(call(&a_dir, "membership.pending", json!({})).unwrap(), json!([]));

        for (dir, daemon) in [&l_dir, &a_dir, &k_dir].into_iter().zip(daemons.into_iter().rev()) {
            assert!(connect(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        for d in dialed {
            d.cut();
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_member_down_during_a_control_plane_move_follows_at_its_next_proof() {
        let base = scratch("changes-cp-late");
        let (k_dir, l_dir, p_dir) = (base.join("k"), base.join("l"), base.join("p"));
        let (k_opts, _) = quick_opts(&base, "k");
        let (mut l_opts, _) = quick_opts(&base, "l");
        let (mut p_opts, _) = quick_opts(&base, "p");
        let k_toml = k_opts.member.clone().unwrap();
        let (l_toml, p_toml) = (l_opts.member.clone().unwrap(), p_opts.member.clone().unwrap());
        let members = [("box", key_of(&k_toml).public_key()), ("pi", key_of(&p_toml).public_key())];
        let stored = test_support::fleet("lap", &key_of(&l_toml), "box", &members);
        write_fleet(&stored, &[(&k_toml, "box", "self"), (&l_toml, "lap", "box"), (&p_toml, "pi", "box")]);
        let mut dialed = Vec::new();
        for (opts, registry) in [(&mut l_opts, base.join("l-data/machines.toml")), (&mut p_opts, base.join("p-data/machines.toml"))] {
            crate::serve::machines::update(&registry, |e| e.push(Entry::ssh("box", "me@box"))).unwrap();
            let (transport, d) = peer_transport(&k_dir, &k_toml);
            opts.link_transport = Some(transport);
            dialed.push(d);
        }
        let on = |dir: &Path, name: &str| {
            let rows = connect(dir).call("machines.list", Value::Null).unwrap().result.unwrap();
            named(&rows, name).is_some_and(|r| connected(&r))
        };
        let mut daemons = vec![spawn_daemon(&k_dir, k_opts)];
        drop(connect(&k_dir));
        daemons.push(spawn_daemon(&l_dir, l_opts));
        drop(connect(&l_dir));
        wait_for("lap connected on K", Duration::from_secs(10), || on(&k_dir, "lap"));

        let r = call(&l_dir, "membership.controlPlane", json!({"name": "lap"})).unwrap();
        assert_eq!((&r["type"], &r["pushed"]), (&json!("signed"), &json!(["box"])), "{r}");
        assert_eq!(control_plane_field(&k_toml), "lap", "K followed");
        assert_eq!(control_plane_field(&p_toml), "box", "P, down, missed it");

        daemons.push(spawn_daemon(&p_dir, p_opts));
        drop(connect(&p_dir));
        wait_for("box connected on P after a redial", Duration::from_secs(20), || {
            dialed[1].count.load(std::sync::atomic::Ordering::SeqCst) >= 2 && on(&p_dir, "box") && on(&k_dir, "pi")
        });
        assert_eq!(control_plane_field(&p_toml), "lap", "P's control plane follows the log it took");
        assert_eq!(test_support::read(&p_toml).unwrap().log.head(), test_support::read(&l_toml).unwrap().log.head());
        assert_eq!(call(&p_dir, "member.get", json!({})).unwrap()["control_plane"], "lap");

        for (dir, daemon) in [&p_dir, &l_dir, &k_dir].into_iter().zip(daemons.into_iter().rev()) {
            assert!(connect(dir).call("shutdown", json!({})).unwrap().error.is_none());
            assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        }
        for d in dialed {
            d.cut();
        }
        let _ = std::fs::remove_dir_all(&base);
    }
}
