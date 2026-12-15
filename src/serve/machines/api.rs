//! The `machines.*` methods (docs/architecture/daemon/machines.md,
//! *`devsandbox machine add|ls|set|upgrade|unlink|rm|…`*): `probe`, `add`,
//! `list`, `get`, `set`, `unlink`, `cycle` (a link redialed, for `machine
//! upgrade`), and `rm` (taking a machine out of the fleet, [`super::leave`]).
//! Connection-free like `serve::api`: a function of the method, its params
//! and a [`Ctx`] (the registry path and the [`Dial`]s), so tests run them
//! against a second test daemon standing in as the machine.
//!
//! `probe` and `add` open a fresh connection each (ssh at add time,
//! [`Ctx::probe`]: the hello, one or two calls) and drop it; the held link
//! per machine is `service`'s, which
//! `add`, `set`, `unlink` and `rm` tell to reload and `list` reads the live state of. `add`
//! checks the typed roots *on the machine* (`roots.list {paths}`): only it
//! can tell whether they exist, expand a quoted `~`, and canonicalize them.
//! It also applies the join rule ([`super::join`]) over this host's
//! `member.toml` and the machine's `member.get` and `machines.list`, asked
//! on the same probe, checks the machine's key is the one the user
//! confirmed (`key`), and plans both ends' membership logs
//! ([`join::logs`]) over this host's and the machine's `membership.get`:
//! every check first, then the machine's `member.set {name}`, its
//! `member.set {allow}` (the allowances `machine add` asked for), and its
//! membership (`membership.adopt`, or `membership.sign` of this host),
//! this host's registry entry, and this host's membership, whose adopt
//! writes its `control_plane`; on the authority, from a local client, this host's
//! configs signed (`changes::sign_configs`,
//! docs/architecture/daemon/decisions.md#signed-configs) before the links
//! reload, so the new entry isn't a push miss; then the proposal of
//! whichever end's introduction the add made, the machine's over the
//! still-open probe (`membership.propose`). A write that fails says what
//! was already written.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::inbound::{self, Neighbors};
use super::join::{self, Fleet, Logs};
use super::link::{self, Link};
use super::service::Handle;
use super::ssh::{self, Dial};
use super::{Entry, MachineKind, check_name};
use crate::serve::api::{ApiError, parse};
use crate::serve::capacity::Capacity;
use crate::serve::fleet::identity::{PublicKey, Signer};
use crate::serve::fleet::member::{self, AllowInfo, AllowPatch, ControlPlane, MemberInfo, Trust};
use crate::serve::fleet::membership::{Introduction, Stored, Wire};
use crate::serve::fleet::proposals::Change;
use crate::serve::fleet::membership_api::{self, MembershipInfo};
use crate::serve::fleet::{grants, proof};
use crate::serve::snapshots::LinkState;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);

type Answer = Result<Value, ApiError>;

pub struct Ctx {
    pub registry: PathBuf,
    pub probe: Dial,
    pub version: String,
    pub links: Option<Handle>,
    pub inbound: Arc<Neighbors>,
    pub member: Option<PathBuf>,
    pub hostname: String,
    pub home: Option<PathBuf>,
    pub control_plane_changed: Box<dyn Fn(ControlPlane) + Send + Sync>,
    pub key_rotated: Box<dyn Fn() + Send + Sync>,
    pub end_inbound: Box<dyn Fn(&str) + Send + Sync>,
    pub notify: Box<dyn Fn(&str) + Send + Sync>,
    pub exposed: Box<dyn Fn() -> std::collections::BTreeMap<String, Vec<String>> + Send + Sync>,
    pub agent_changed: Box<dyn Fn() + Send + Sync>,
    pub log_from: Box<dyn Fn(&str) -> Result<(), String> + Send + Sync>,
}

pub fn call(method: &str, params: Value, ctx: &Ctx, from_a_local_client_not_a_peer: bool) -> Option<Answer> {
    let answer = match method {
        "machines.probe" => parse(params).and_then(|p| probe(p, ctx)),
        "machines.add" => parse(params).and_then(|p| add(p, ctx, from_a_local_client_not_a_peer)),
        "machines.list" => list(ctx),
        "machines.get" => parse(params).and_then(|p| get(p, ctx)),
        "machines.set" => parse(params).and_then(|p| set(p, ctx)),
        "machines.unlink" => parse(params).and_then(|p| unlink(p, ctx)),
        "machines.cycle" => parse(params).and_then(|p| cycle(p, ctx)),
        "machines.rm" => super::leave::rm(params, ctx),
        _ => return None,
    };
    Some(answer)
}

/// `machines.probe`'s answer: the machine's devsandbox and its member key (what `machine add` shows the user to
/// confirm, then passes as `machines.add`'s `key`), its trust and allowances (what `machine add` shows before
/// asking what it lends).
#[derive(Debug, Serialize, Deserialize)]
pub struct Probed {
    pub version: String,
    pub protocol: u32,
    pub key: PublicKey,
    pub fingerprint: String,
    pub trust: Trust,
    pub allow: AllowInfo,
}

/// `machines.add`'s answer.
#[derive(Debug, Serialize, Deserialize)]
pub struct Added {
    pub name: String,
    /// The machine's devsandbox semver.
    pub version: String,
    /// Set when that semver differs from this daemon's (same protocol, so
    /// allowed).
    pub warning: Option<String>,
    /// The fleet both ends are in now, and who joined it.
    pub fleet: Fleet,
    /// When this host (not the authority) introduced the machine: that
    /// introduction proposed to the authority (`fleet.propose`, best
    /// effort), its id there or why not. When the machine (not the
    /// authority) introduced this host: that introduction, proposed by the
    /// machine (`membership.propose` over the probe, best effort).
    #[serde(default)]
    pub proposed: Option<super::changes::Proposed>,
    /// On the authority, from a local client: what signing this host's
    /// configs did (`changes::sign_configs` of `changes::add_roots`), as
    /// `note:` lines (`ConfigSigned::notes`). A failure is a note, never a
    /// failed add.
    #[serde(default)]
    pub configs: Vec<String>,
    /// The machine's allowances after the add's `allow` (its `member.set
    /// {allow}`'s answer); `None` when no `allow` was given.
    #[serde(default)]
    pub allow: Option<AllowInfo>,
}

/// One `machines.list` row: the registry entry, or an inbound neighbor up
/// now (`kind` `inbound`: no `target`), `roots` what its link's last
/// `roots.list` answered (`snapshots::Machine::roots`), and its held
/// link's live state (`error` the last failure while `unreachable`;
/// `version` from the last hello). Or a routed machine (`kind` `routed`,
/// `snapshots::Routed`): no `target` or `command`,
/// `roots`, `version` and `capacity` as the control plane's view has them,
/// `via` the first hop its streams take, `state` `connected` while this
/// host's link graph has a path to it starting with a link up here.
#[derive(Debug, Serialize, Deserialize)]
pub struct MachineRow {
    pub name: String,
    pub kind: MachineKind,
    /// `None` for an inbound neighbor.
    pub target: Option<String>,
    pub roots: Vec<PathBuf>,
    pub command: Option<String>,
    /// This host grants its agent to the member of this name, at its
    /// current key (`fleet::grants::granted_names`), whatever the kind.
    pub agent: bool,
    pub state: LinkState,
    pub error: Option<String>,
    pub version: Option<String>,
    /// Its host's capacity, from its last pushed snapshot
    /// (`snapshots::Machine::capacity`).
    #[serde(default)]
    pub capacity: Option<Capacity>,
    /// Who introduced it, while this host's membership holds it as an
    /// introduction, not in the log (capped: it introduces no one).
    #[serde(default)]
    pub introduced_by: Option<String>,
    /// A routed machine's first hop (or the control plane whose view lists it);
    /// `None` for a machine this host links to.
    #[serde(default)]
    pub via: Option<String>,
    /// While it's `worker` and exposed through another machine, as this
    /// host's link graph says (`fleet::graph::exposed_workers`): the chain
    /// from the control plane, its last but one dialing it. `None` otherwise.
    #[serde(default)]
    pub exposed_by: Option<Vec<String>>,
    /// While connected: why it is behind the fleet's pinned build (its
    /// link works; `fleet::update::peer_behind`), else `None`.
    #[serde(default)]
    pub behind: Option<String>,
    /// While connected: why this host is behind the fleet's pinned build,
    /// as its link to this machine decided, else `None`.
    #[serde(default)]
    pub behind_here: Option<String>,
}

pub fn introducer_of(stored: Option<&Stored>, name: &str) -> Option<String> {
    stored?.introductions.iter().find(|i| i.name == name).map(|i| i.introducer.clone())
}

#[derive(Deserialize)]
struct ProbeParams {
    target: String,
    #[serde(default)]
    command: Option<String>,
}

fn probe(p: ProbeParams, ctx: &Ctx) -> Answer {
    ssh::parse_target(&p.target).map_err(|e| ApiError::invalid(format!("{e:#}")))?;
    check_command(p.command.as_deref())?;
    let entry = Entry { command: p.command, ..Entry::ssh(p.target.clone(), p.target) };
    let mut link = connect(&entry, ctx)?;
    let member: MemberInfo = remote_call(&mut link, &entry.name, "member.get", json!({}))?;
    let remote = link.remote();
    to_value(Probed {
        version: remote.version.clone(),
        protocol: remote.protocol,
        key: member.key,
        fingerprint: member.fingerprint,
        trust: member.trust,
        allow: member.allow,
    })
}

#[derive(Deserialize)]
struct AddParams {
    target: String,
    #[serde(default)]
    name: Option<String>,
    control_plane: bool,
    key: PublicKey,
    #[serde(default)]
    agent: bool,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    allow: Option<AllowPatch>,
}

fn add(p: AddParams, ctx: &Ctx, from_a_local_client_not_a_peer: bool) -> Answer {
    let invalid = |e: anyhow::Error| ApiError::invalid(format!("{e:#}"));
    ssh::parse_target(&p.target).map_err(invalid)?;
    if let Some(name) = &p.name {
        check_name(name).map_err(invalid)?;
    }
    check_command(p.command.as_deref())?;
    if let Some(allow) = &p.allow {
        allow.check()?;
    }
    if let Some(name) = &p.name {
        check_free_before_the_ssh_to_fail_fast(ctx, name)?;
    }
    let (this_name, this_control_plane) = own_member(ctx)?;
    let member_toml = ctx.member.as_deref().expect("own_member checked it");

    let probe = Entry { command: p.command.clone(), ..Entry::ssh(p.target.clone(), p.target.clone()) };
    let mut link = connect(&probe, ctx)?;
    let target: MemberInfo = remote_call(&mut link, &p.target, "member.get", json!({}))?;
    if target.key != p.key {
        return Err(ApiError::denied(format!(
            "{}'s key fingerprint is {}, not the confirmed {}: nothing written",
            p.target,
            target.fingerprint,
            p.key.fingerprint()
        )));
    }
    let target_rows: Vec<MachineRow> = remote_call(&mut link, &p.target, "machines.list", Value::Null)?;
    let target_known: Vec<String> = target_rows.into_iter().map(|r| r.name).collect();
    let this_known: Vec<String> = machines(ctx)?.into_iter().map(|e| e.name).collect();
    let target_control_plane = ControlPlane::of(target.control_plane.as_deref().unwrap_or_default());
    let plan = join::plan(
        &join::This { name: &this_name, control_plane: &this_control_plane, known: &this_known },
        &join::Target { label: &p.target, name: target.name.as_deref(), control_plane: &target_control_plane, known: &target_known },
        p.name.as_deref(),
        p.control_plane,
    )?;
    check_free(ctx, &plan.name, plan.target_set.is_some())?;

    let entry = Entry { command: p.command, ..Entry::ssh(plan.name.clone(), p.target) };
    let version = link.remote().version.clone();

    let (_, signer) = membership_api::own(member_toml, &ctx.hostname)?;
    let ours = membership_api::load(member_toml)?.unwrap_or_default();
    let theirs: MembershipInfo = remote_call(&mut link, &entry.name, "membership.get", json!({}))?;
    let theirs = theirs
        .verified()
        .map_err(|e| ApiError::failed(format!("{}: membership.get: a log that doesn't verify: {e:#}", entry.name)))?;
    let this_side = join::Side { name: &this_name, key: signer.public_key(), stored: &ours };
    let target_side = join::Side { name: &plan.name, key: p.key, stored: &theirs };
    let logs = join::logs(&plan.fleet, &this_side, &signer, &target_side, &entry.name)?;

    let mut written: Vec<String> = Vec::new();
    if let Some(set) = &plan.target_set {
        let _: MemberInfo = remote_call(&mut link, &entry.name, "member.set", json!({ "name": set.name }))?;
        written.push(format!("{}'s member.toml (name `{}`)", entry.name, set.name));
    }
    let allow = match &p.allow {
        Some(patch) => {
            let info: MemberInfo =
                remote_call(&mut link, &entry.name, "member.set", json!({ "allow": patch })).map_err(|e| after(e, &written))?;
            written.push(format!("{}'s member.toml (allowances)", entry.name));
            Some(info.allow)
        }
        None => None,
    };
    let adopt_there = |link: &mut Link, stored: &Stored, written: &[String]| -> Result<(), ApiError> {
        let _: MembershipInfo =
            remote_call(link, &entry.name, "membership.adopt", to_value(stored.to_wire())?).map_err(|e| after(e, written))?;
        Ok(())
    };
    let signed_there = matches!(logs, Logs::Signed);
    let here: Stored = match logs {
        Logs::Both(next) => {
            adopt_there(&mut link, &next, &written)?;
            next
        }
        Logs::Exchange => {
            adopt_there(&mut link, &ours, &written)?;
            theirs
        }
        Logs::Signed => {
            let params = json!({ "name": this_name, "key": signer.public_key() });
            let signed: Wire = remote_call(&mut link, &entry.name, "membership.sign", params).map_err(|e| after(e, &written))?;
            Stored::from_wire(signed)
                .map_err(|e| after(ApiError::failed(format!("{}: membership.sign: a log that doesn't verify: {e:#}", entry.name)), &written))?
        }
    };
    written.push(format!("{}'s membership.json", entry.name));

    let saved = super::update(&ctx.registry, |entries| {
        if entries.iter().any(|e| e.name == entry.name) {
            return Err(taken(&entry.name, false));
        }
        if ctx.inbound.contains(&entry.name) {
            return Err(inbound::taken(&entry.name));
        }
        entries.push(entry.clone());
        Ok(())
    });
    saved.map_err(ApiError::internal).and_then(|r| r).map_err(|e| after(e, &written))?;
    written.push(format!("this host's machines.toml (`{}`)", entry.name));
    let taken = membership_api::adopt(member_toml, &ctx.hostname, &here).map_err(|e| after(e, &written))?;
    let control_plane = taken.control_plane;
    if taken.rotated {
        (ctx.key_rotated)();
    }
    (ctx.control_plane_changed)(control_plane);
    let configs = if from_a_local_client_not_a_peer { sign_configs(ctx, &entry.name) } else { Vec::new() };
    if let Some(links) = &ctx.links {
        links.reload();
    }
    if p.agent {
        let granted = grants::grant(member_toml, &entry.name, p.key).map_err(|e| after(ApiError::internal(e), &written))?;
        if granted {
            (ctx.agent_changed)();
        }
    }
    let proposed = introduced_here(&ours, &here, &this_name, &entry.name).map(|(authority, introduction)| {
        let name = introduction.name.clone();
        match super::changes::propose(ctx, &authority, Change::Add { introduction }) {
            Ok(id) => super::changes::Proposed { name, authority, id: Some(id), error: None },
            Err(e) => super::changes::Proposed { name, authority, id: None, error: Some(e.message) },
        }
    });
    let proposed = proposed.or_else(|| {
        let authority = signed_there.then(|| introduced_there(&here, &this_name, &signer.public_key())).flatten()?;
        let asked: Result<super::changes::Proposed, ApiError> =
            remote_call(&mut link, &entry.name, "membership.propose", json!({ "name": this_name }));
        Some(asked.unwrap_or_else(|e| super::changes::Proposed {
            name: this_name.clone(),
            authority,
            id: None,
            error: Some(e.message),
        }))
    });
    drop(link);
    let warning = (version != ctx.version)
        .then(|| format!("{} runs devsandbox {version}, this is {}", entry.name, ctx.version));
    to_value(Added { name: entry.name, version, warning, fleet: plan.fleet, proposed, configs, allow })
}

fn sign_configs(ctx: &Ctx, machine: &str) -> Vec<String> {
    let roots = super::changes::add_roots(ctx);
    let mut notes = Vec::new();
    for signed in super::changes::sign_configs(ctx, &roots) {
        for line in signed.log_lines() {
            crate::serve::daemon::log(&format!("machine add `{machine}`: {line}"));
        }
        notes.extend(signed.notes());
    }
    notes
}

fn introduced_here(before: &Stored, after: &Stored, me: &str, name: &str) -> Option<(String, Introduction)> {
    let i = after.introductions.iter().find(|i| i.name == name && i.introducer == me && !before.introductions.contains(i))?;
    let authority = after.log.membership()?.authority.0.clone();
    Some((authority, i.clone()))
}

fn introduced_there(here: &Stored, me: &str, key: &PublicKey) -> Option<String> {
    let m = here.log.membership()?;
    if m.key_of(me) == Some(*key) || !here.introductions.iter().any(|i| i.name == me && i.key == *key) {
        return None;
    }
    Some(m.authority.0.clone())
}

pub(super) fn own_member(ctx: &Ctx) -> Result<(String, ControlPlane), ApiError> {
    let Some(path) = &ctx.member else {
        return Err(ApiError::failed("this daemon has no member.toml (no data dir)"));
    };
    let own = member::load(path).map_err(ApiError::internal)?.unwrap_or_default();
    let name = own.name_or(&ctx.hostname).map_err(|e| ApiError::failed(format!("{e:#}")))?;
    Ok((name, own.control_plane()))
}

fn check_free_before_the_ssh_to_fail_fast(ctx: &Ctx, name: &str) -> Result<(), ApiError> {
    check_free(ctx, name, true)
}

fn check_free(ctx: &Ctx, name: &str, rename: bool) -> Result<(), ApiError> {
    if registered(ctx)?.iter().any(|e| e.name == name) {
        return Err(taken(name, rename));
    }
    if ctx.inbound.contains(name) {
        return Err(inbound::taken(name));
    }
    Ok(())
}

fn after(mut e: ApiError, written: &[String]) -> ApiError {
    if !written.is_empty() {
        e.message = format!("{} (already written: {})", e.message, written.join(", "));
    }
    e
}

fn list(ctx: &Ctx) -> Answer {
    let stored = ctx.member.as_deref().and_then(|m| membership_api::load(m).ok().flatten());
    let exposed = (ctx.exposed)();
    let granted = granted_here(ctx, stored.as_ref());
    let rows: Vec<MachineRow> = machines(ctx)?
        .into_iter()
        .map(|e| {
            let mut live = ctx.links.as_ref().and_then(|l| l.remotes().get(&e.name)).unwrap_or_default();
            let (kind, target) = e.kind.wire();
            let capacity = live.capacity();
            MachineRow {
                introduced_by: introducer_of(stored.as_ref(), &e.name),
                exposed_by: exposed.get(&e.name).cloned(),
                agent: granted.contains(&e.name),
                name: e.name,
                kind,
                target,
                roots: std::mem::take(&mut live.roots),
                command: e.command,
                capacity,
                state: live.state,
                error: live.error,
                version: live.version,
                via: None,
                behind: live.behind.peer,
                behind_here: live.behind.here,
            }
        })
        .collect();
    let mut rows = rows;
    let routed = ctx.links.as_ref().map(|l| l.routed()).unwrap_or_default();
    rows.extend(routed.into_iter().map(|r| MachineRow {
        introduced_by: introducer_of(stored.as_ref(), &r.name),
        exposed_by: exposed.get(&r.name).cloned(),
        agent: granted.contains(&r.name),
        name: r.name,
        kind: MachineKind::Routed,
        target: None,
        roots: r.roots,
        command: None,
        state: r.state,
        error: r.error,
        version: r.version,
        capacity: r.capacity,
        via: r.via,
        behind: None,
        behind_here: None,
    }));
    to_value(rows)
}

fn granted_here(ctx: &Ctx, stored: Option<&Stored>) -> BTreeSet<String> {
    let grants = ctx.member.as_deref().and_then(|m| member::load(m).ok().flatten()).map(|m| m.agent).unwrap_or_default();
    stored.map(|s| grants::granted_names(&grants, s)).unwrap_or_default()
}

pub(super) fn machines(ctx: &Ctx) -> Result<Vec<Entry>, ApiError> {
    let mut entries = registered(ctx)?;
    let inbound: Vec<Entry> = ctx
        .inbound
        .list()
        .into_iter()
        .filter(|n| !entries.iter().any(|e| e.name == n.name))
        .map(|n| Entry::inbound(n.name))
        .collect();
    entries.extend(inbound);
    Ok(entries)
}

/// `machines.get`'s answer: the machine's registry entry, or an inbound
/// neighbor's (what the CLI routes a command on it with, `machines::cli`).
/// No argv on the wire: a client wanting an ssh command builds it from
/// `target` and `command`. An inbound machine has no `target`: no ssh to
/// it.
#[derive(Debug, Serialize, Deserialize)]
pub struct MachineInfo {
    pub name: String,
    pub kind: MachineKind,
    pub target: Option<String>,
    pub command: Option<String>,
    pub roots: Vec<PathBuf>,
    /// The root a command on it with no root given takes
    /// (`super::default_root` of its listing; a routed machine's only
    /// root), `None` when there's none (`listed` says why).
    #[serde(default)]
    pub default_root: Option<PathBuf>,
    /// Its link has answered `roots.list` since this daemon started
    /// (always for a routed machine: its roots are the control plane's view's).
    #[serde(default)]
    pub listed: bool,
    /// As [`MachineRow::agent`].
    pub agent: bool,
}

#[derive(Deserialize)]
struct GetParams {
    name: String,
    #[serde(default)]
    agent: Option<PathBuf>,
}

fn get(p: GetParams, ctx: &Ctx) -> Answer {
    if let Some(agent) = &p.agent
        && !agent.is_absolute()
    {
        return Err(ApiError::invalid(format!("`agent` must be absolute, got `{}`", agent.display())));
    }
    let entry = machines(ctx)?.into_iter().find(|e| e.name == p.name);
    let routed = match (&entry, &ctx.links) {
        (None, Some(links)) => links.routed_one(&p.name),
        _ => None,
    };
    let stored = ctx.member.as_deref().and_then(|m| membership_api::load(m).ok().flatten());
    let agent = granted_here(ctx, stored.as_ref()).contains(&p.name);
    if routed.is_none() && entry.is_none() {
        return Err(ApiError::not_found(format!("no machine named `{}`", p.name)));
    }
    if let Some(caller) = p.agent {
        crate::devsbd::bridge::report_agent(caller);
    }
    if let Some(r) = routed {
        let default_root = match r.roots.as_slice() {
            [only] => Some(only.clone()),
            _ => None,
        };
        let (kind, roots) = (MachineKind::Routed, r.roots);
        return to_value(MachineInfo { name: r.name, kind, target: None, command: None, roots, default_root, listed: true, agent });
    }
    let entry = entry.ok_or_else(|| ApiError::not_found(format!("no machine named `{}`", p.name)))?;
    let (kind, target) = entry.kind.wire();
    let live = ctx.links.as_ref().and_then(|l| l.remotes().get(&entry.name)).unwrap_or_default();
    let (roots, default_root, listed) = (live.roots, live.default_root, live.listed);
    to_value(MachineInfo { name: entry.name, kind, target, command: entry.command, roots, default_root, listed, agent })
}

#[derive(Deserialize)]
struct SetParams {
    name: String,
    agent: bool,
}

fn set(p: SetParams, ctx: &Ctx) -> Answer {
    let Some(member_toml) = ctx.member.as_deref() else {
        return Err(ApiError::failed("this daemon has no member.toml (no data dir)"));
    };
    let stored = membership_api::load(member_toml)?;
    let key = stored.as_ref().and_then(|s| proof::resolve(s, &p.name)).map(|(key, _)| key);
    let changed = match (p.agent, key) {
        (true, Some(key)) => grants::grant(member_toml, &p.name, key).map_err(ApiError::internal)?,
        (false, _) if grants::withdraw(member_toml, &p.name).map_err(ApiError::internal)? => true,
        (false, Some(_)) => false,
        (_, None) => {
            let is_machine = machines(ctx)?.iter().any(|e| e.name == p.name) || ctx.links.as_ref().is_some_and(|l| l.routed_one(&p.name).is_some());
            if !is_machine {
                return Err(match &ctx.links {
                    Some(links) => links.unknown(&p.name),
                    None => ApiError::not_found(format!("no machine named `{}`", p.name)),
                });
            }
            if !p.agent {
                return Ok(json!({ "ok": true }));
            }
            return Err(ApiError::failed(match stored {
                None => format!("this host is in no fleet's membership log: no key to grant `{}` agent by", p.name),
                Some(_) => format!("`{}` isn't a member of this host's membership log nor a held introduction: no key to grant agent by", p.name),
            }));
        }
    };
    if changed {
        (ctx.agent_changed)();
    }
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct NameParams {
    name: String,
}

fn unlink(p: NameParams, ctx: &Ctx) -> Answer {
    let removed = super::update(&ctx.registry, |entries| {
        let before = entries.len();
        entries.retain(|e| e.name != p.name);
        entries.len() != before
    });
    if !removed.map_err(ApiError::internal)? {
        if ctx.inbound.contains(&p.name) {
            return Err(ApiError::denied(format!(
                "`{}` links to this host from its end (inbound): it goes with that link \
                 (`devsandbox machine unlink <this host>` run on `{}`)",
                p.name, p.name
            )));
        }
        return Err(ApiError::not_found(format!("no machine named `{}`", p.name)));
    }
    if let Some(links) = &ctx.links {
        links.reload();
    }
    Ok(json!({ "ok": true }))
}

fn cycle(p: NameParams, ctx: &Ctx) -> Answer {
    let Some(links) = &ctx.links else {
        return Err(ApiError::failed("this daemon holds no machine links"));
    };
    if links.cycle_one(&p.name) {
        return Ok(json!({ "ok": true }));
    }
    if ctx.inbound.contains(&p.name) {
        return Err(ApiError::denied(format!("`{}` links to this host from its end (inbound): its link is dialed from there", p.name)));
    }
    Err(ApiError::not_found(format!("no ssh machine named `{}`", p.name)))
}

fn registered(ctx: &Ctx) -> Result<Vec<Entry>, ApiError> {
    super::load(&ctx.registry).map_err(ApiError::internal)
}

fn check_command(command: Option<&str>) -> Result<(), ApiError> {
    match command {
        Some(c) if c.trim().is_empty() => Err(ApiError::invalid("empty `command`: omit it for `devsandbox`")),
        _ => Ok(()),
    }
}

fn taken(name: &str, rename: bool) -> ApiError {
    let hint = if rename { "; pass --name" } else { "" };
    ApiError::invalid(format!("a machine named `{name}` exists{hint}"))
}

fn connect(entry: &Entry, ctx: &Ctx) -> Result<Link, ApiError> {
    let duplex = (ctx.probe)(entry).map_err(|e| ApiError::failed(format!("{}: {e:#}", entry.name)))?;
    link::handshake(&entry.name, duplex, HANDSHAKE_TIMEOUT, link::Over::Ssh).map_err(|e| ApiError::failed(e.to_string()))
}

fn remote_call<T: DeserializeOwned>(link: &mut Link, machine: &str, method: &str, params: Value) -> Result<T, ApiError> {
    let r = link.conn.call(method, params).map_err(|e| ApiError::failed(format!("{machine}: {e:#}")))?;
    if let Some(e) = r.error {
        return Err(ApiError::failed(format!("{machine}: {method}: {} ({})", e.message, e.code)));
    }
    serde_json::from_value(r.result.unwrap_or(Value::Null))
        .map_err(|e| ApiError::failed(format!("{machine}: {method}: unexpected answer: {e}")))
}

fn to_value(x: impl Serialize) -> Answer {
    serde_json::to_value(x).map_err(|e| ApiError::internal(e.into()))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Instant;

    use super::*;
    use crate::serve::client::{self, Conn, Hello};
    use crate::serve::daemon::tests::{opts, scratch, spawn_daemon};
    use crate::serve::daemon::{Exit, Options};
    use crate::serve::endpoint;
    use crate::serve::fleet::identity::SigningKey;
    use crate::serve::fleet::member::Member;
    use crate::serve::fleet::membership_api::test_support::{self, fleet};
    use crate::serve::machines::ssh;
    use crate::serve::fleet::mesh;
    use crate::serve::proto::Version;

    fn client_at(dir: &Path) -> Conn {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(mut stream) = endpoint::connect(dir) {
                let older_than_any_daemon_so_never_a_handoff = Version { semver: "0.0.0".into(), build: 0 };
                match client::hello(&mut stream, &older_than_any_daemon_so_never_a_handoff, "test").unwrap() {
                    Hello::Ready(reply) => return Conn::new(stream, reply).unwrap(),
                    other => panic!("{other:?}"),
                }
            }
            assert!(Instant::now() < deadline, "daemon never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn remote_opts(base: &Path, semver: &str) -> Options {
        let mut o = opts(1, 1500);
        o.watch = Duration::from_millis(20);
        o.version.semver = semver.into();
        o.state = Some(base.join("remote-state.toml"));
        o.home = Some(base.join("remote-home"));
        o.member = Some(remote_member(base));
        o.machines = Some(base.join("remote-machines.toml"));
        o
    }

    fn remote_member(base: &Path) -> PathBuf {
        base.join("remote-data").join("member.toml")
    }

    fn local_opts(base: &Path, remote: Option<PathBuf>) -> Options {
        let mut o = opts(1, 1500);
        o.watch = Duration::from_millis(20);
        o.machines = Some(base.join("machines.toml"));
        o.member = Some(base.join("member.toml"));
        o.home = Some(base.join("local-home"));
        o.probe = Some(match remote {
            Some(remote) => Arc::new(move |_: &Entry| ssh::test_support::relayed(endpoint::connect(&remote)?)),
            None => Arc::new(|e: &Entry| anyhow::bail!("ssh: Could not resolve hostname {}", e.label())),
        });
        o
    }

    fn ok(conn: &mut Conn, method: &str, params: Value) -> Value {
        let r = conn.call(method, params).unwrap();
        assert!(r.error.is_none(), "{method}: {:?}", r.error);
        r.result.unwrap()
    }

    fn err(conn: &mut Conn, method: &str, params: Value) -> (String, String) {
        let e = conn.call(method, params).unwrap().error.unwrap_or_else(|| panic!("{method} succeeded"));
        (e.code, e.message)
    }

    fn own_config(base: &Path) -> PathBuf {
        let dot = base.join("local-home/.devsandboxes");
        std::fs::create_dir_all(&dot).unwrap();
        std::fs::write(dot.join(crate::config::CONFIG_FILE), "[sandbox.web]\nimage = \"a\"\n").unwrap();
        dot
    }

    fn assert_signed(base: &Path, dot: &Path, version: u64) {
        let stored = test_support::read(&base.join("member.toml")).unwrap();
        let (v, hash) = stored.log.membership().unwrap().config.get(".devsandboxes").copied().expect("a config entry");
        assert_eq!(v, version);
        assert!(mesh::bundle_path(base, &hash).is_file(), "the bundle stored");
        assert_eq!(mesh::bound_root(base, ".devsandboxes").unwrap(), Some(dot.canonicalize().unwrap()));
    }

    fn named(name: &str, control_plane: &str) -> Member {
        Member { name: name.into(), control_plane: control_plane.into(), ..Default::default() }
    }

    fn k_key() -> SigningKey {
        SigningKey::from_seed([7; 32])
    }

    fn capped_introduced_by_member_m_of_ks_fleet(name: &str, key: PublicKey) -> Stored {
        let m = SigningKey::from_seed([8; 32]);
        let s = fleet("k", &k_key(), "k", &[("m", m.public_key())]);
        membership_api::sign_into(&s, &membership_api::Own { name: "m", key: m.public_key(), next: None }, &m, name, &key).unwrap()
    }

    #[test]
    fn an_introduction_of_this_host_names_the_authority() {
        let key = SigningKey::from_seed([5; 32]).public_key();
        let capped = capped_introduced_by_member_m_of_ks_fleet;
        assert_eq!(introduced_there(&capped("lap", key), "lap", &key), Some("k".into()));
        assert_eq!(introduced_there(&capped("lap", key), "lap", &SigningKey::from_seed([6; 32]).public_key()), None, "by another key");
        assert_eq!(introduced_there(&capped("lap", key), "pi", &key), None, "under another name");
        assert_eq!(introduced_there(&fleet("k", &k_key(), "k", &[("lap", key)]), "lap", &key), None, "in the log");
        assert_eq!(introduced_there(&Stored::default(), "lap", &key), None, "in no log");
    }

    type Setup = Box<dyn FnOnce(&Path, &Path)>;

    struct Pair {
        base: PathBuf,
        local: Conn,
        remote_held_so_it_doesnt_idle_out_between_dials: Conn,
        daemons: Vec<std::thread::JoinHandle<anyhow::Result<Exit>>>,
    }

    impl Pair {
        fn new(tag: &str, remote_semver: &str) -> Self {
            Self::with(tag, remote_semver, |_| {})
        }

        fn with(tag: &str, remote_semver: &str, local: impl FnOnce(&mut Options)) -> Self {
            Self::members(tag, remote_semver, named("lap", ""), named("box", ""), local)
        }

        fn members(tag: &str, remote_semver: &str, this: Member, machine: Member, local: impl FnOnce(&mut Options)) -> Self {
            Self::build(tag, remote_semver, this, machine, Box::new(|_, _| {}), local)
        }

        fn fleets(tag: &str, this: Member, machine: Member, setup: impl FnOnce(&Path, &Path) + 'static) -> Self {
            Self::build(tag, "0.6.0", this, machine, Box::new(setup), |_| {})
        }

        fn build(tag: &str, remote_semver: &str, this: Member, machine: Member, setup: Setup, local: impl FnOnce(&mut Options)) -> Self {
            let base = scratch(tag);
            std::fs::create_dir_all(&base).unwrap();
            member::write_for_test(&base.join("member.toml"), &this);
            member::write_for_test(&remote_member(&base), &machine);
            setup(&base.join("member.toml"), &remote_member(&base));
            let home = base.join("remote-home");
            std::fs::create_dir_all(home.join(".devsandboxes")).unwrap();
            let cfg = crate::config::CONFIG_FILE;
            std::fs::write(home.join(".devsandboxes").join(cfg), "[sandbox.web]\nimage = \"a\"\n[sandbox.api]\nimage = \"a\"\n").unwrap();
            let remote = base.join("remote");
            let mut local_o = local_opts(&base, Some(remote.clone()));
            local(&mut local_o);
            let daemons =
                vec![spawn_daemon(&remote, remote_opts(&base, remote_semver)), spawn_daemon(&base.join("local"), local_o)];
            let up_before_the_dial = client_at(&base.join("remote"));
            let local = client_at(&base.join("local"));
            Pair { base, local, remote_held_so_it_doesnt_idle_out_between_dials: up_before_the_dial, daemons }
        }

        fn this(&self) -> Member {
            member::load(&self.base.join("member.toml")).unwrap().unwrap()
        }

        fn machine(&self) -> Member {
            member::load(&remote_member(&self.base)).unwrap().unwrap()
        }

        fn logs(&self) -> (Option<Stored>, Option<Stored>) {
            (test_support::read(&self.base.join("member.toml")), test_support::read(&remote_member(&self.base)))
        }

        fn this_key(&self) -> SigningKey {
            test_support::key_of(&self.base.join("member.toml"))
        }

        fn machine_key(&self) -> SigningKey {
            test_support::key_of(&remote_member(&self.base))
        }

        fn keyed(&self, mut params: Value) -> Value {
            params["key"] = json!(self.machine_key().public_key());
            params
        }

        fn add(&mut self, params: Value) -> Value {
            let params = self.keyed(params);
            ok(&mut self.local, "machines.add", params)
        }

        fn add_err(&mut self, params: Value) -> (String, String) {
            let params = self.keyed(params);
            err(&mut self.local, "machines.add", params)
        }

        fn registry(&self) -> Vec<Entry> {
            crate::serve::machines::load(&self.base.join("machines.toml")).unwrap()
        }

        fn finish(mut self) {
            for conn in [&mut self.local, &mut self.remote_held_so_it_doesnt_idle_out_between_dials] {
                assert!(conn.call("shutdown", json!({})).unwrap().error.is_none());
            }
            for d in self.daemons {
                assert_eq!(d.join().unwrap().unwrap(), Exit::Shutdown);
            }
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn probe_answers_the_machines_key() {
        let mut pair = Pair::new("mach-probe", "0.6.0");
        let r = ok(&mut pair.local, "machines.probe", json!({"target": "me@box"}));
        let key = pair.machine_key().public_key();
        assert_eq!(
            r,
            json!({
                "version": "0.6.0", "protocol": 1,
                "key": key, "fingerprint": key.fingerprint(),
                "trust": "worker", "allow": serde_json::to_value(AllowInfo::default()).unwrap(),
            })
        );
        assert_eq!(err(&mut pair.local, "machines.probe", json!({"target": "-oProxyCommand=x"})).0, "invalid");
        assert_eq!(err(&mut pair.local, "machines.probe", json!({})).0, "invalid");
        for empty in ["", "  "] {
            let (code, message) = err(&mut pair.local, "machines.probe", json!({"target": "me@box", "command": empty}));
            assert!(code == "invalid" && message.contains("`command`"), "{code}: {message}");
        }
        pair.finish();
    }

    #[test]
    fn a_failing_dial_is_failed_with_its_reason() {
        let base = scratch("mach-nodial");
        let daemon = spawn_daemon(&base.join("local"), Options { idle_timeout: Duration::from_millis(500), ..local_opts(&base, None) });
        let mut local = client_at(&base.join("local"));
        let (code, message) = err(&mut local, "machines.probe", json!({"target": "me@box"}));
        assert_eq!((code.as_str(), message.as_str()), ("failed", "me@box: ssh: Could not resolve hostname me@box"));
        let key = SigningKey::from_seed([2; 32]).public_key();
        let (code, _) = err(&mut local, "machines.add", json!({"control_plane": false, "target": "me@box", "key": key}));
        assert_eq!(code, "failed");
        let (code, _) = err(&mut local, "machines.add", json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(code, "invalid", "`key` is mandatory");
        assert!(!base.join("machines.toml").exists(), "nothing saved");
        drop(local);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Idle);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn add_joins_the_machine_then_saves() {
        let mut pair = Pair::new("mach-add", "0.6.0");
        let registry = pair.base.join("machines.toml");
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box", "command": " "}));
        assert!(code == "invalid" && message.contains("`command`"), "{code}: {message}");
        assert!(!registry.exists(), "nothing saved");

        assert_eq!((pair.this(), pair.machine()), (named("lap", ""), named("box", "")), "nothing written");
        assert_eq!(pair.logs(), (None, None), "no log");

        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        let fleet = json!({"control_plane": "lap", "joined": "new"});
        assert_eq!(
            r,
            json!({"name": "box", "version": "0.6.0", "warning": null, "fleet": fleet, "proposed": null, "configs": [], "allow": null}),
            "neither in a fleet: a fleet of two, this host the control plane"
        );
        assert_eq!(pair.registry(), vec![Entry::ssh("box", "me@box")], "the default name is the machine's member name; no roots saved");
        assert_eq!((pair.this(), pair.machine()), (named("lap", "self"), named("box", "lap")));
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(here, there, "one log on both ends");
        let m = here.log.membership().unwrap();
        assert_eq!(
            (&m.authority, m.control_plane.as_str(), m.head.len),
            (&("lap".to_string(), pair.this_key().public_key()), "lap", 2),
            "signed here: `lap` the authority and the control plane, `box` added by it"
        );
        assert_eq!(m.key_of("box"), Some(pair.machine_key().public_key()));
        assert!(here.introductions.is_empty());

        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "ssh://box:2200"}));
        assert_eq!((code.as_str(), message.as_str()), ("invalid", "a machine named `box` exists"), "taken, whatever the target");
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "ssh://box:2200", "name": "box2"}));
        assert_eq!(code, "invalid");
        assert_eq!(message, "ssh://box:2200 is in `lap`'s fleet as `box`: pass --name box, or no --name");
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "x", "name": "box"}));
        assert_eq!((code.as_str(), message.as_str()), ("invalid", "a machine named `box` exists; pass --name"), "fast, before the ssh");
        let (code, _) = pair.add_err(json!({"control_plane": false, "target": "x", "name": "a/b"}));
        assert_eq!(code, "invalid");

        assert_eq!(ok(&mut pair.local, "machines.unlink", json!({"name": "box"})), json!({"ok": true}));
        let cmd = "~/.local/bin/devsandbox";
        let allow = json!({"gpus": true, "binds_add": ["/srv/data"]});
        let r = pair.add(json!({"control_plane": false, "target": "ssh://box:2200", "name": "box", "agent": true, "command": cmd, "allow": allow}));
        assert_eq!(
            (&r["name"], &r["fleet"]),
            (&json!("box"), &json!({"control_plane": "lap", "joined": "same"})),
            "unlinked (the fleet stays), added again: an extra link in the same fleet"
        );
        let lent = member::Allow { gpus: true, binds: vec!["/srv/data".into()], ..Default::default() };
        assert_eq!(r["allow"], serde_json::to_value(AllowInfo::from(&lent)).unwrap(), "set on the machine, its resulting allowances answered");
        let grant_by_the_confirmed_key = member::Grant { name: "box".into(), key: pair.machine_key().public_key() };
        let machine = Member { allow: lent, ..named("box", "lap") };
        assert_eq!((pair.this(), pair.machine()), (Member { agent: vec![grant_by_the_confirmed_key], ..named("lap", "self") }, machine));
        assert_eq!(pair.logs(), (Some(here.clone()), Some(here)), "the logs exchanged (the same), nothing written but the entry");
        let saved = &pair.registry()[0];
        assert!(!std::fs::read_to_string(&registry).unwrap().contains("agent"), "not the registry's");
        assert_eq!(saved.command.as_deref(), Some(cmd), "`command` saved");
        assert!(std::fs::read_to_string(&registry).unwrap().contains("command = \"~/.local/bin/devsandbox\""));

        let mut rows = ok(&mut pair.local, "machines.list", Value::Null);
        for row in rows.as_array_mut().unwrap() {
            let row = row.as_object_mut().unwrap();
            assert_ne!(row.remove("state").unwrap(), "connected", "a test daemon's transport fails");
            let _state_and_error_are_the_transports = row.remove("error");
            let _exposed_by_timing_of_this_hosts_own_report = row.remove("exposed_by");
        }
        assert_eq!(
            rows,
            json!([
                {"name": "box", "kind": "ssh", "target": "ssh://box:2200", "roots": [], "command": cmd, "agent": true, "version": null, "capacity": null, "introduced_by": null, "via": null, "behind": null, "behind_here": null},
            ])
        );
        let info = ok(&mut pair.local, "machines.get", json!({"name": "box"}));
        let unlisted = json!({"name": "box", "kind": "ssh", "target": "ssh://box:2200", "command": cmd, "roots": [], "default_root": null, "listed": false, "agent": true});
        assert_eq!(info, unlisted, "no link: nothing listed");
        assert_eq!(err(&mut pair.local, "machines.get", json!({"name": "nope"})).0, "not-found");
        assert_eq!(ok(&mut pair.local, "machines.cycle", json!({"name": "box"})), json!({"ok": true}));
        assert_eq!(err(&mut pair.local, "machines.cycle", json!({"name": "nope"})).0, "not-found");
        assert_eq!(ok(&mut pair.local, "machines.unlink", json!({"name": "box"})), json!({"ok": true}));
        assert_eq!(err(&mut pair.local, "machines.cycle", json!({"name": "box"})).0, "not-found");
        let (code, _) = err(&mut pair.local, "machines.unlink", json!({"name": "box"}));
        assert_eq!(code, "not-found");
        assert_eq!(ok(&mut pair.local, "machines.list", Value::Null).as_array().unwrap().len(), 0);
        pair.finish();
    }

    #[test]
    fn add_control_plane_makes_the_machine_the_control_plane() {
        let mut pair = Pair::new("mach-add-cp", "0.6.0");
        let (code, _) = pair.add_err(json!({"target": "me@box"}));
        assert_eq!(code, "invalid", "`control_plane` is mandatory");
        assert!(!pair.base.join("machines.toml").exists(), "nothing saved");
        let dot = own_config(&pair.base);
        let r = pair.add(json!({"control_plane": true, "target": "me@box"}));
        assert_eq!((&r["name"], &r["fleet"]), (&json!("box"), &json!({"control_plane": "box", "joined": "new"})));
        assert_eq!(r["configs"], json!(["note: signed config `.devsandboxes` v1"]), "the fleet's log exists here only since the adopt: signed after it");
        assert_signed(&pair.base, &dot, 1);
        assert_eq!((pair.this(), pair.machine()), (named("lap", "box"), named("box", "self")));
        assert_eq!(ok(&mut pair.local, "member.get", Value::Null)["control_plane"], "box");
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(&here.log.entries()[..2], there.log.entries(), "the machine's log is the one before the sign: its link-up brings the config entry");
        let m = here.log.membership().unwrap();
        assert_eq!(
            (m.authority.0.as_str(), m.control_plane.as_str(), m.members.len()),
            ("lap", "box", 2),
            "the laptop that made the fleet is its authority, the machine it added the control plane"
        );
        pair.finish();
    }

    #[test]
    fn add_control_plane_in_a_fleet_is_refused_unless_the_machine_is_its_control_plane() {
        let (this, machine) = (named("lap", "self"), named("box", ""));
        let mut pair = Pair::members("mach-add-cp-fleet", "0.6.0", this.clone(), machine.clone(), |_| {});
        let (code, message) = pair.add_err(json!({"control_plane": true, "target": "me@box"}));
        assert_eq!(code, "denied");
        assert!(message.starts_with("--control-plane: this host is in `lap`'s fleet and me@box isn't its control plane"), "{message}");
        assert_eq!((pair.this(), pair.machine()), (this, machine), "nothing written");
        assert!(!pair.base.join("machines.toml").exists(), "no entry");
        pair.finish();
        let mut pair = Pair::fleets("mach-add-cp-is", named("lap", ""), named("box", "self"), |_, machine| {
            test_support::write(machine, &fleet("box", &test_support::key_of(machine), "box", &[]));
        });
        let r = pair.add(json!({"control_plane": true, "target": "me@box"}));
        assert_eq!(r["fleet"], json!({"control_plane": "box", "joined": "this"}), "the machine is the control plane already: this host joins, as without it");
        assert_eq!((pair.this(), pair.machine()), (named("lap", "box"), named("box", "self")));
        pair.finish();
    }

    #[test]
    fn the_machine_joins_this_hosts_fleet_under_its_name() {
        let mut pair = Pair::fleets("mach-join-target", named("lap", "k"), named("box", ""), |this, _| {
            test_support::write(this, &fleet("k", &k_key(), "k", &[("lap", test_support::key_of(this).public_key())]));
        });
        let r = pair.add(json!({"control_plane": false, "target": "me@box", "name": "b2"}));
        assert_eq!((&r["name"], &r["fleet"]), (&json!("b2"), &json!({"control_plane": "k", "joined": "target"})));
        assert_eq!(pair.machine(), named("b2", "k"), "renamed as it joined; its control plane from the log");
        assert_eq!(pair.this(), named("lap", "k"), "this host unchanged");
        assert_eq!(pair.registry()[0].name, "b2");
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(here, there);
        assert_eq!(here.log.head().len, 2, "the log as it was: only `k` signs it");
        let i = &here.introductions[0];
        assert_eq!((i.name.as_str(), i.key, i.introducer.as_str()), ("b2", pair.machine_key().public_key(), "lap"));
        let proposed = &r["proposed"];
        assert_eq!((&proposed["name"], &proposed["authority"], &proposed["id"]), (&json!("b2"), &json!("k"), &Value::Null));
        assert!(
            proposed["error"].as_str().unwrap().starts_with("the fleet's authority `k`: "),
            "not proposed to `k`, which this host has no path to: the answer says why: {proposed}"
        );
        pair.finish();
    }

    #[test]
    fn the_authority_adds_the_machine_by_an_add_entry() {
        let mut pair = Pair::fleets("mach-join-auth", named("lap", "self"), named("box", ""), |this, _| {
            test_support::write(this, &fleet("lap", &test_support::key_of(this), "lap", &[]));
        });
        let dot = own_config(&pair.base);
        let picked = pair.base.join("picked");
        std::fs::create_dir_all(&picked).unwrap();
        std::fs::write(picked.join(crate::config::CONFIG_FILE), "[sandbox.api]\nimage = \"a\"\n").unwrap();
        member::write_for_test(
            &pair.base.join("member.toml"),
            &Member { roots: vec![picked.clone(), dot.clone()], ..named("lap", "self") },
        );
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(r["fleet"], json!({"control_plane": "lap", "joined": "target"}));
        assert_eq!(r["proposed"], Value::Null, "signed here: nothing to propose");
        assert_eq!(
            r["configs"],
            json!(["note: signed config `.devsandboxes` v1", "note: signed config `picked` v1"]),
            "a picked root too, and one that is `~/.devsandboxes` again: signed once"
        );
        assert_signed(&pair.base, &dot, 1);
        crate::serve::dts::assert_matches("MachineAdded", &r);
        let this = Member { roots: vec![picked, dot.clone()], ..named("lap", "self") };
        assert_eq!((pair.this(), pair.machine()), (this, named("box", "lap")));
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(here.log.membership().unwrap().config.get("picked").map(|c| c.0), Some(1));
        assert_eq!(there.log.membership().unwrap().members, here.log.membership().unwrap().members);
        assert!(there.log.membership().unwrap().config.is_empty(), "the machine took the log before the signs: it gets them at its first link-up");
        assert_eq!(here.log.membership().unwrap().key_of("box"), Some(pair.machine_key().public_key()));

        assert_eq!(ok(&mut pair.local, "machines.unlink", json!({"name": "box"})), json!({"ok": true}));
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(r["fleet"], json!({"control_plane": "lap", "joined": "same"}));
        assert_signed(&pair.base, &dot, 1);
        assert_eq!(pair.logs().0.unwrap().log, here.log, "added again, the roots unchanged: nothing signed");
        pair.finish();
    }

    #[test]
    fn a_member_that_isnt_the_authority_signs_nothing_and_says_nothing_of_it() {
        let mut pair = Pair::fleets("mach-join-member", named("lap", "self"), named("box", ""), |this, _| {
            test_support::write(this, &fleet("k", &k_key(), "lap", &[("lap", test_support::key_of(this).public_key())]));
        });
        own_config(&pair.base);
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(r["configs"], json!([]));
        let (Some(here), _) = pair.logs() else { panic!("no log") };
        assert!(here.log.membership().unwrap().config.is_empty());
        assert!(!mesh::roots_path(&pair.base).exists(), "nothing bound");
        pair.finish();
    }

    #[test]
    fn a_capped_member_adds_no_one_refused_before_anything_is_written() {
        let mut pair = Pair::fleets("mach-join-capped", named("lap", "k"), named("box", ""), |this, _| {
            test_support::write(this, &capped_introduced_by_member_m_of_ks_fleet("lap", test_support::key_of(this).public_key()));
        });
        let before = pair.logs();
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert!(code == "denied" && message.contains("capped"), "{code}: {message}");
        assert_eq!(pair.logs(), before, "nothing written");
        assert_eq!(pair.machine(), named("box", ""));
        assert!(!pair.base.join("machines.toml").exists());
        pair.finish();
    }

    #[test]
    fn this_host_joins_the_machines_fleet_signed_there_over_the_probe() {
        let mut pair = Pair::fleets("mach-join-this", named("lap", ""), named("box", "self"), |_, machine| {
            test_support::write(machine, &fleet("box", &test_support::key_of(machine), "box", &[]));
        });
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!((&r["name"], &r["fleet"]), (&json!("box"), &json!({"control_plane": "box", "joined": "this"})));
        assert_eq!((pair.this(), pair.machine()), (named("lap", "box"), named("box", "self")));
        assert_eq!(ok(&mut pair.local, "member.get", Value::Null)["control_plane"], "box");
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(here, there);
        let m = here.log.membership().unwrap();
        assert_eq!((m.authority.0.as_str(), m.key_of("lap")), ("box", Some(pair.this_key().public_key())));
        pair.finish();
    }

    #[test]
    fn this_host_is_introduced_by_the_machine_unless_it_is_capped() {
        let mut pair = Pair::fleets("mach-join-intro", named("lap", ""), named("box", "k"), |_, machine| {
            test_support::write(machine, &fleet("k", &k_key(), "k", &[("box", test_support::key_of(machine).public_key())]));
        });
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(r["fleet"], json!({"control_plane": "k", "joined": "this"}));
        assert_eq!((pair.this(), pair.machine()), (named("lap", "k"), named("box", "k")));
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!(here, there);
        assert_eq!((here.introductions[0].name.as_str(), here.introductions[0].introducer.as_str()), ("lap", "box"));
        let proposed = &r["proposed"];
        assert_eq!((&proposed["name"], &proposed["authority"], &proposed["id"]), (&json!("lap"), &json!("k"), &Value::Null));
        let error = proposed["error"].as_str().unwrap();
        assert!(
            error.starts_with("box: membership.propose: the fleet's authority `k`: "),
            "the machine proposes it; it has no path to `k`: the answer says why, the add stands: {proposed}"
        );
        pair.finish();

        let mut pair = Pair::fleets("mach-join-intro-capped", named("lap", ""), named("box", "k"), |_, machine| {
            test_support::write(machine, &capped_introduced_by_member_m_of_ks_fleet("box", test_support::key_of(machine).public_key()));
        });
        let before = pair.logs();
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert!(code == "denied" && message.starts_with("box: ") && message.contains("capped"), "{code}: {message}");
        assert_eq!(pair.logs(), before, "nothing written");
        assert_eq!(pair.this(), named("lap", ""));
        pair.finish();
    }

    #[test]
    fn another_key_than_the_confirmed_one_is_refused_naming_both() {
        let mut pair = Pair::new("mach-add-key", "0.6.0");
        let wrong = SigningKey::from_seed([9; 32]).public_key();
        let params = json!({"control_plane": false, "target": "me@box", "key": wrong});
        let (code, message) = err(&mut pair.local, "machines.add", params);
        assert_eq!(code, "denied");
        let theirs = pair.machine_key().public_key().fingerprint();
        assert!(message.contains(&theirs) && message.contains(&wrong.fingerprint()), "{message}");
        assert_eq!((pair.this(), pair.machine()), (named("lap", ""), named("box", "")));
        assert_eq!(pair.logs(), (None, None));
        assert!(!pair.base.join("machines.toml").exists());
        pair.finish();
    }

    #[test]
    fn an_extra_link_needs_one_fleet_both_known() {
        let mut pair = Pair::fleets("mach-same-fork", named("lap", "self"), named("box", "lap"), |this, machine| {
            let (lap, box_key) = (test_support::key_of(this), test_support::key_of(machine).public_key());
            test_support::write(this, &fleet("lap", &lap, "lap", &[("box", box_key)]));
            test_support::write(machine, &fleet("lap", &lap, "lap", &[("box", box_key)]));
        });
        let before = pair.logs();
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert!(code == "denied" && message.contains("another fleet"), "the same control plane by name, another fleet by its log: {code}: {message}");
        assert_eq!(pair.logs(), before, "nothing written");
        assert!(!pair.base.join("machines.toml").exists());
        pair.finish();

        let mut pair = Pair::fleets("mach-same-unknown", named("lap", "self"), named("box", "lap"), |this, machine| {
            let s = fleet("lap", &test_support::key_of(this), "lap", &[]);
            test_support::write(this, &s);
            test_support::write(machine, &s);
        });
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert!(code == "denied" && message.contains("doesn't list this host"), "not each other's: {code}: {message}");
        assert!(!pair.base.join("machines.toml").exists());
        let s = pair.logs().0.unwrap();
        let mut machine = client_at(&pair.base.join("remote"));
        let (code, message) = err(&mut machine, "membership.adopt", serde_json::to_value(s.to_wire()).unwrap());
        assert!(code == "denied" && message.contains("doesn't list this host"), "asked directly, the machine refuses that log too: {code}: {message}");
        drop(machine);
        pair.finish();

        let mut pair = Pair::members("mach-same-nolog", "0.6.0", named("lap", "self"), named("box", "lap"), |_| {});
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert!(code == "failed" && message.contains("no membership log"), "a fleet made before member keys: {code}: {message}");
        pair.finish();
    }

    #[test]
    fn an_extra_link_brings_the_end_behind_up() {
        let mut pair = Pair::fleets("mach-same-behind", named("lap", "self"), named("box", "lap"), |this, machine| {
            let lap = test_support::key_of(this);
            let s = fleet("lap", &lap, "lap", &[("box", test_support::key_of(machine).public_key())]);
            let mut longer = s.clone();
            longer.log.append(crate::serve::fleet::membership::Op::Add { name: "pi".into(), key: k_key().public_key() }, "lap", &lap).unwrap();
            test_support::write(this, &longer);
            test_support::write(machine, &s);
        });
        let r = pair.add(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(r["fleet"], json!({"control_plane": "lap", "joined": "same"}));
        let (Some(here), Some(there)) = pair.logs() else { panic!("no logs") };
        assert_eq!((here.log.head().len, there), (3, here.clone()));
        pair.finish();
    }

    #[test]
    fn two_control_planes_are_refused_and_nothing_written() {
        let (this, machine) = (named("lap", "self"), named("box", "k"));
        let mut pair = Pair::members("mach-two-control planes", "0.6.0", this.clone(), machine.clone(), |_| {});
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box", "allow": {"gpus": true}}));
        assert_eq!(code, "denied");
        assert_eq!(message, "this host is in `lap`'s fleet, me@box in `k`'s: a machine is in one fleet only");
        assert_eq!((pair.this(), pair.machine()), (this, machine.clone()));
        assert!(!pair.base.join("machines.toml").exists(), "no entry");
        for bad in [json!({"binds_add": ["rel"]}), json!({"local_env_add": ["A=B"]}), json!({"nope": true})] {
            let (code, _) = pair.add_err(json!({"control_plane": false, "target": "me@box", "allow": bad}));
            assert_eq!(code, "invalid", "a bad `allow` is refused before the ssh: {bad}");
        }
        assert_eq!(pair.machine(), machine);
        pair.finish();
    }

    #[test]
    fn a_name_already_in_the_fleet_is_refused() {
        for (tag, this, machine, says) in [
            ("mach-name-this", named("lap", "self"), named("lap", ""), "me@box's member name `lap` is this host's too: pass --name"),
            ("mach-name-cp", named("lap", "k"), named("k", ""), "`k` (me@box) is already a member of `k`'s fleet: pass --name"),
        ] {
            let mut pair = Pair::members(tag, "0.6.0", this.clone(), machine.clone(), |_| {});
            let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
            assert_eq!((code.as_str(), message.as_str()), ("invalid", says));
            assert_eq!((pair.this(), pair.machine()), (this, machine), "nothing written");
            assert!(!pair.base.join("machines.toml").exists());
            pair.finish();
        }
        let mut pair = Pair::members("mach-name-known", "0.6.0", named("lap", ""), named("box", "self"), |_| {});
        let theirs = Entry::ssh("lap", "me@other");
        crate::serve::machines::update(&pair.base.join("remote-machines.toml"), |e| e.push(theirs)).unwrap();
        let (code, message) = pair.add_err(json!({"control_plane": false, "target": "me@box"}));
        assert_eq!(code, "invalid");
        assert!(message.starts_with("this host's member name `lap` is already in `box`'s fleet"), "this host joining under a name the fleet knows: {message}");
        assert_eq!(pair.this(), named("lap", ""), "nothing written");
        pair.finish();
    }

    #[test]
    fn probe_and_add_dial_with_the_command() {
        let dialed: Arc<std::sync::Mutex<Vec<Option<String>>>> = Arc::default();
        let log = dialed.clone();
        let mut pair = Pair::with("mach-cmd", "0.6.0", move |o| {
            let inner = o.probe.take().unwrap();
            o.probe = Some(Arc::new(move |e: &Entry| {
                log.lock().unwrap().push(e.command.clone());
                inner(e)
            }));
        });
        let cmd = "~/.local/bin/devsandbox";
        ok(&mut pair.local, "machines.probe", json!({"target": "me@box", "command": cmd}));
        ok(&mut pair.local, "machines.probe", json!({"target": "me@box"}));
        pair.add(json!({"control_plane": false, "target": "me@box", "command": cmd}));
        assert_eq!(*dialed.lock().unwrap(), [Some(cmd.to_string()), None, Some(cmd.to_string())]);
        pair.finish();
    }

    #[test]
    fn set_grants_and_withdraws_agent_in_member_toml() {
        let base = scratch("mach-set");
        let registry = base.join("machines.toml");
        let member_toml = base.join("member.toml");
        let entry = Entry::ssh("box", "me@box");
        crate::serve::machines::update(&registry, |e| e.push(entry.clone())).unwrap();
        let daemon = spawn_daemon(&base.join("local"), local_opts(&base, None));
        let mut local = client_at(&base.join("local"));
        let (code, message) = err(&mut local, "machines.set", json!({"name": "box", "agent": true}));
        assert!(code == "failed" && message.contains("no fleet's membership log"), "{code}: {message}");
        let box_key = SigningKey::from_seed([2; 32]).public_key();
        test_support::write(&member_toml, &fleet("lap", &test_support::key_of(&member_toml), "lap", &[("box", box_key)]));
        let grants = || member::load(&member_toml).unwrap().unwrap_or_default().agent;
        assert_eq!(ok(&mut local, "machines.set", json!({"name": "box", "agent": true})), json!({"ok": true}));
        assert_eq!(grants(), [member::Grant { name: "box".into(), key: box_key }]);
        assert_eq!(ok(&mut local, "machines.get", json!({"name": "box"}))["agent"], true);
        assert_eq!(ok(&mut local, "machines.list", Value::Null)[0]["agent"], true);
        let again_is_a_no_op_not_an_error = ok(&mut local, "machines.set", json!({"name": "box", "agent": true}));
        assert_eq!(again_is_a_no_op_not_an_error, json!({"ok": true}));
        assert_eq!(ok(&mut local, "machines.set", json!({"name": "box", "agent": false})), json!({"ok": true}));
        assert!(grants().is_empty());
        assert_eq!(ok(&mut local, "machines.get", json!({"name": "box"}))["agent"], false);
        let (code, message) = err(&mut local, "machines.set", json!({"name": "nope", "agent": true}));
        assert_eq!((code.as_str(), message.as_str()), ("not-found", "no machine named `nope`"));
        assert_eq!(err(&mut local, "machines.set", json!({"name": "box"})).0, "invalid");
        assert_eq!(crate::serve::machines::load(&registry).unwrap(), vec![entry], "the registry untouched");
        assert!(local.call("shutdown", json!({})).unwrap().error.is_none(), "a registered machine's link holds the daemon up");
        drop(local);
        assert_eq!(daemon.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn another_semver_is_a_warning() {
        let mut pair = Pair::new("mach-skew", "0.5.0");
        let r = pair.add(json!({"control_plane": false, "target": "box"}));
        assert_eq!(r["warning"], "box runs devsandbox 0.5.0, this is 0.6.0");
        pair.finish();
    }

    #[test]
    fn npm_typings_match() {
        use crate::serve::dts::{assert_matches, prop_type, union_members};
        let key = SigningKey::from_seed([1; 32]).public_key();
        let allow = AllowInfo { gpus: true, ..Default::default() };
        let probed = Probed { version: "0.6.0".into(), protocol: 1, key, fingerprint: key.fingerprint(), trust: Trust::Worker, allow: allow.clone() };
        let probed = to_value(probed).unwrap();
        assert_matches("MachineProbe", &probed);
        assert_matches("MemberAllow", &probed["allow"]);
        let fleet = Fleet { control_plane: "k".into(), joined: join::Joined::Target };
        let proposed = super::super::changes::Proposed { name: "m".into(), authority: "lap".into(), id: Some(1), error: None };
        let added = Added {
            name: "m".into(),
            version: "0.6.0".into(),
            warning: None,
            fleet,
            proposed: Some(proposed),
            configs: vec!["note: signed config `cfg` v1".into()],
            allow: Some(allow),
        };
        let added = to_value(added).unwrap();
        assert_matches("MachineAdded", &added);
        assert_matches("MemberAllow", &added["allow"]);
        assert_matches("FleetProposed", &added["proposed"]);
        assert_matches("MachineFleet", &added["fleet"]);
        assert_eq!(union_members("FleetJoined"), ["'target'", "'this'", "'new'", "'same'"]);
        for joined in [join::Joined::Target, join::Joined::This, join::Joined::New, join::Joined::Same] {
            let wire = to_value(joined).unwrap();
            assert!(union_members("FleetJoined").contains(&format!("'{}'", wire.as_str().unwrap())));
        }
        let row = MachineRow {
            name: "m".into(),
            kind: MachineKind::Inbound,
            target: None,
            roots: vec![],
            command: None,
            agent: false,
            state: LinkState::Idle,
            error: None,
            version: None,
            capacity: Some(Capacity::default()),
            introduced_by: Some("lap".into()),
            via: Some("k".into()),
            exposed_by: Some(vec!["k".into(), "m".into()]),
            behind: Some("dev build: not taken".into()),
            behind_here: Some("dev build: can't run on macos/aarch64".into()),
        };
        let row = to_value(row).unwrap();
        assert_matches("MachineRow", &row);
        assert_matches("Capacity", &row["capacity"]);
        let (roots, default_root) = (vec![PathBuf::from("/r")], Some(PathBuf::from("/r")));
        let info = MachineInfo { name: "m".into(), kind: MachineKind::Ssh, target: Some("m".into()), command: None, roots, default_root, listed: true, agent: false };
        assert_matches("MachineInfo", &to_value(info).unwrap());
        assert_eq!(union_members("MachineKind"), ["'ssh'", "'inbound'", "'routed'"]);
        use super::super::leave::{Heard, Left, Missed, Removed, RmAnswer};
        use crate::serve::dts::assert_variant;
        let missed = Missed { name: "x".into(), error: "no link to it".into() };
        assert_matches("FleetMissed", &to_value(missed.clone()).unwrap());
        let removed = Removed {
            name: "m".into(),
            control_plane: "k".into(),
            leave: Heard::Unreachable,
            error: Some("down".into()),
            forgot: vec!["y".into()],
            missed: vec![missed],
        };
        assert_matches("FleetRemoved", &to_value(removed.clone()).unwrap());
        use super::super::changes::{Approved, Proposed, Signed};
        let signed = Signed {
            name: "m".into(),
            change: "revoke `m`".into(),
            pushed: vec!["k".into()],
            unpushed: vec![Missed { name: "w".into(), error: "down".into() }],
            removed: Some(removed.clone()),
            error: None,
        };
        assert_variant("MachineRmRevoked", &to_value(RmAnswer::Revoked(signed.clone())).unwrap());
        assert_matches("FleetSigned", &to_value(signed.clone()).unwrap());
        assert_matches("MembershipApproved", &to_value(Approved { id: 2, signed }).unwrap());
        let proposed = Proposed { name: "m".into(), authority: "lap".into(), id: Some(2), error: None };
        assert_variant("MachineRmProposed", &to_value(RmAnswer::Proposed(proposed.clone())).unwrap());
        let left = Left { name: "lap".into(), control_plane: "k".into(), removed: Some(removed), error: None, dropped: vec!["k".into()], proposed: Some(proposed) };
        assert_variant("MachineRmLeft", &to_value(RmAnswer::Left(left)).unwrap());
        assert_eq!(union_members("MachineRmResult"), ["MachineRmRevoked", "MachineRmProposed", "MachineRmLeft"]);
        use crate::serve::fleet::proposals::{Change, Proposal};
        let p = Proposal { id: 2, from: "box".into(), op: Change::Revoke { name: "m".into() }, at: 1 };
        let p = to_value(p).unwrap();
        assert_matches("FleetProposal", &p);
        assert_variant_kind("FleetChangeRevoke", &p["op"]);
        let s = crate::serve::fleet::membership_api::test_support::fleet("lap", &SigningKey::from_seed([1; 32]), "lap", &[]);
        let g = s.log.membership().unwrap().genesis;
        let i = crate::serve::fleet::membership::Introduction::sign(&g, "new", key, "lap", &SigningKey::from_seed([1; 32]));
        assert_variant_kind("FleetChangeAdd", &to_value(Change::Add { introduction: i }).unwrap());
        let old = SigningKey::from_seed([1; 32]);
        let by_old = crate::serve::fleet::membership::countersign_rotate(&g, "lap", &key, &old);
        assert_variant_kind("FleetChangeRotate", &to_value(Change::Rotate { name: "lap".into(), old: old.public_key(), new: key, by_old }).unwrap());
        assert_variant_kind("FleetChangeControlPlane", &to_value(Change::ControlPlane { name: "lap".into() }).unwrap());
        assert_eq!(union_members("FleetChange"), ["FleetChangeAdd", "FleetChangeRevoke", "FleetChangeRotate", "FleetChangeControlPlane"]);
        use super::super::changes::{RotateProposed, Rotated, Rotation};
        let signed = Signed { name: "lap".into(), change: "rotate `lap`'s key".into(), pushed: vec![], unpushed: vec![], removed: None, error: None };
        let rotated = Rotation::Rotated(Rotated { key, fingerprint: key.fingerprint(), signed });
        assert_variant("MembershipRotated", &to_value(&rotated).unwrap());
        let proposed = Proposed { name: "pi".into(), authority: "lap".into(), id: Some(3), error: None };
        let rp = Rotation::Proposed(RotateProposed { key, fingerprint: key.fingerprint(), proposed });
        assert_variant("MembershipRotateProposed", &to_value(&rp).unwrap());
        for r in [rotated, rp] {
            assert_eq!(serde_json::from_value::<Rotation>(to_value(&r).unwrap()).unwrap(), r, "round trip");
        }
        assert_eq!(union_members("MembershipRotateResult"), ["MembershipRotated", "MembershipRotateProposed"]);
        use super::super::changes::ControlPlaneMove;
        let signed = Signed { name: "lap".into(), change: "control plane `lap`".into(), pushed: vec!["box".into()], unpushed: vec![], removed: None, error: None };
        let proposed = Proposed { name: "box".into(), authority: "lap".into(), id: Some(4), error: None };
        for (r, iface) in [(ControlPlaneMove::Signed(signed), "MembershipControlPlaneSigned"), (ControlPlaneMove::Proposed(proposed), "MembershipControlPlaneProposed")] {
            assert_variant(iface, &to_value(&r).unwrap());
            assert_eq!(serde_json::from_value::<ControlPlaneMove>(to_value(&r).unwrap()).unwrap(), r, "round trip");
        }
        assert_eq!(union_members("MembershipControlPlaneResult"), ["MembershipControlPlaneSigned", "MembershipControlPlaneProposed"]);
        let synced = super::super::changes::Synced { changed: true, head: s.log.head(), install_error: None };
        assert_matches("FleetSynced", &to_value(synced).unwrap());
        let synced = super::super::changes::Synced { changed: false, head: s.log.head(), install_error: Some("config `cfg` v1: x".into()) };
        assert_matches("FleetSynced", &to_value(synced).unwrap());
        assert_matches("FleetQueued", &to_value(super::super::changes::Queued { id: 1, pending: true }).unwrap());
        assert_eq!(union_members("FleetHeard"), ["'told'", "'leaving'", "'unreachable'"]);
        for heard in [Heard::Told, Heard::Leaving, Heard::Unreachable] {
            let wire = to_value(heard).unwrap();
            assert!(union_members("FleetHeard").contains(&format!("'{}'", wire.as_str().unwrap())));
        }
        assert_eq!(union_members("LinkState"), ["'idle'", "'connecting'", "'connected'", "'unreachable'"]);
        for (method, result) in [
            ("machines.probe", "MachineProbe"),
            ("machines.add", "MachineAdded"),
            ("machines.list", "MachineRow[]"),
            ("machines.unlink", "OkResult"),
            ("machines.cycle", "OkResult"),
            ("machines.rm", "MachineRmResult"),
            ("fleet.rm", "FleetRemoved"),
            ("fleet.place", "FleetPlaced"),
            ("fleet.leave", "OkResult"),
            ("fleet.forget", "OkResult"),
            ("fleet.propose", "FleetQueued"),
            ("fleet.sync", "FleetSynced"),
            ("membership.pending", "FleetProposal[]"),
            ("membership.approve", "MembershipApproved"),
            ("membership.deny", "OkResult"),
            ("membership.rotate", "MembershipRotateResult"),
            ("membership.controlPlane", "MembershipControlPlaneResult"),
            ("machines.set", "OkResult"),
            ("machines.get", "MachineInfo"),
        ] {
            let ty = prop_type("ApiMethods", method).unwrap_or_else(|| panic!("ApiMethods lacks `{method}`"));
            assert!(ty.contains(&format!("result: {result} ")), "{method}: {ty}");
        }
    }

    fn assert_variant_kind(iface: &str, value: &Value) {
        crate::serve::dts::assert_matches(iface, value);
        let tag = value["kind"].as_str().unwrap();
        assert_eq!(crate::serve::dts::prop_type(iface, "kind"), Some(format!("'{tag}'")), "{iface}");
    }
}
