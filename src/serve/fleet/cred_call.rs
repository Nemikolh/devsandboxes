//! `CRED`'s `call` and `open` ops (docs/architecture/daemon/fleet.md,
//! *CRED*): a placed instance's brokered logins, served by the member that
//! placed it, where the user and the credentials are.
//!
//! - **`call`** ([`CallFields`]: the upstream): one request to a claim's auth
//!   upstream, relayed by the worker's broker (`broker::placed`). The placer
//!   answers `{"ok":true}`, its broker serves the request that follows on
//!   the stream (`Service::serve_placed`) against [`Placed`], records built
//!   from its settled placements ([`record`]), and closes it.
//! - **`open`** ([`OpenFields`]: the URL): an authorize URL the instance
//!   opens. The placer records the flow and rewrites the URL
//!   (`open::broker_login` over the placement's claims) and answers it in an
//!   [`OpenAnswer`] line, which the worker routes as any open; a URL off
//!   those claims' authorize endpoints, or one it refuses, is the `ok: false`.
//!
//! The placer trusts only the stream's proven member key, which must be the
//! placement's `machine`'s in the membership log, and the id it minted,
//! once settled ([`authorize`]); a `call`'s upstream must be an auth
//! upstream of a claim the placement keeps ([`auth_upstream`]). Before its
//! broker is up it answers both ops retryable ([`NO_BROKER`]), which the
//! worker takes as a placer down. The worker's ends are [`relay`] and
//! [`open_on_placer`].

use std::io::Write;
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cred::{self, Request};
use super::identity::PublicKey;
use super::lent::Peer;
use super::placements::{self, Entry};
use crate::broker::logins::{self, Logins};
use crate::broker::placed::{self, Placement, Unrelayed};
use crate::broker::serve::Service;
use crate::credentials::claim::{self, Mode};
use crate::credentials::instance::{self, InstanceClaim};
use crate::devsbd::bridge::Caller;
use crate::serve::endpoint::Stream;
use crate::state::Instance;

/// The `call` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFields {
    /// The host the call goes to: an auth upstream of one of the placement's claims.
    pub upstream: String,
}

/// The `open` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFields {
    /// The URL the instance opens, on a claim's authorize endpoint.
    pub url: String,
}

/// The line after an `open`'s `{"ok":true}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAnswer {
    /// The URL to open where the user is, rewritten for a brokered login.
    pub url: String,
}

fn request_of(op: &str, placement: &str, fields: &impl Serialize) -> Request {
    let Ok(Value::Object(fields)) = serde_json::to_value(fields) else { unreachable!("an op's fields are an object") };
    Request { op: op.into(), placement: placement.into(), fields }
}

fn fields_of<T: DeserializeOwned>(request: &Request) -> Result<T, String> {
    serde_json::from_value(Value::Object(request.fields.clone())).map_err(|e| format!("bad {} request: {e}", request.op))
}

impl CallFields {
    pub fn request(&self, placement: &str) -> Request {
        request_of("call", placement, self)
    }
}

impl OpenFields {
    pub fn request(&self, placement: &str) -> Request {
        request_of("open", placement, self)
    }
}

impl OpenAnswer {
    pub fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("an open answer serializes");
        format!("{json}\n")
    }

    pub fn parse(line: &[u8]) -> Result<OpenAnswer, String> {
        serde_json::from_slice(line).map_err(|e| format!("bad open answer: {e}"))
    }
}

pub fn instance_key(entry: &Entry) -> String {
    format!("{}/{}", entry.machine, entry.instance)
}

pub fn claims(entry: &Entry) -> Vec<InstanceClaim> {
    entry
        .claims
        .iter()
        .map(|c| InstanceClaim {
            kind: c.kind.clone(),
            features: c.features.clone(),
            builtin: c.builtin,
            version: c.version.clone(),
            claim: c.claim.clone(),
            phantom: c.phantom.clone(),
            minted: c.minted.clone(),
            listeners: Vec::new(),
            files: Vec::new(),
            git_hosts: Vec::new(),
            state: None,
        })
        .collect()
}

pub fn record(entry: &Entry) -> Instance {
    Instance {
        sandbox: entry.sandbox.clone(),
        instance_id: entry.id.clone(),
        project: String::new(),
        container: String::new(),
        folder: entry.root.clone(),
        base_folder: entry.root.clone(),
        worktree: None,
        branch: None,
        branch_created: true,
        folders: Vec::new(),
        shell_history: None,
        workspace: String::new(),
        workspace_file: None,
        remote_env: Default::default(),
        remote_user: None,
        home: None,
        browser_sandbox: None,
        tool_env: Default::default(),
        ssh_auth_sock: None,
        devsbd_arch: None,
        devsbd_error: None,
        volumes: Vec::new(),
        bind_dirs: Vec::new(),
        dispatcher: None,
        profile: entry.profile.clone(),
        placement: None,
        config_dir: Some(entry.root.clone()),
        extra_env: Default::default(),
        forwarded_ports: Default::default(),
        done: None,
        incarnation: Some(entry.id.clone()),
        intercept: None,
        claims: claims(entry),
        endpoints: Vec::new(),
        github_repos: entry.github.clone(),
        resend: None,
        placer_access: None,
        build_notes: Vec::new(),
        git_env: Default::default(),
        progress: None,
        created_unix: 0,
    }
}

pub fn authorize<'a>(
    entries: &'a [Entry],
    id: &str,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
) -> Result<&'a Entry, String> {
    let entry = super::wiring::authorize(entries, id, key, key_of)?;
    if entry.instance.is_empty() {
        return Err(format!("`{id}` isn't settled: its run hasn't named its instance yet"));
    }
    Ok(entry)
}

pub fn auth_upstream(entry: &Entry, upstream: &str) -> bool {
    entry
        .claims
        .iter()
        .filter_map(|c| claim::from_canonical(&c.claim).ok())
        .any(|(_, p)| p.mode == Mode::Intercept && p.upstreams.iter().any(|u| u.host == upstream && u.auth))
}

pub struct Placed {
    path: PathBuf,
    caller: Caller,
}

impl Placed {
    pub fn new(placements: &Path, entry: &Entry) -> Placed {
        Placed { path: placements.to_path_buf(), caller: Caller { instance: instance_key(entry), instance_id: entry.id.clone() } }
    }
}

impl Placement for Placed {
    fn caller(&self) -> &Caller {
        &self.caller
    }

    fn records(&self) -> Result<Vec<(String, Instance)>> {
        let entries = placements::load(&self.path)?;
        Ok(super::cred_state::settled_with_claims(&entries).map(|e| (instance_key(e), record(e))).collect())
    }

    fn mint(&self, kind: &str, phantom: &str, minted: &[(&str, &str)]) -> Result<()> {
        let id = &self.caller.instance_id;
        placements::update(&self.path, |all| {
            let held = all.iter_mut().find(|e| e.id == *id).and_then(|e| e.claims.iter_mut().find(|c| c.kind == kind && c.phantom == phantom));
            let Some(held) = held else { bail!("placement `{id}` no longer holds this `{kind}` claim") };
            for (token, value) in minted {
                held.minted.insert(token.to_string(), value.to_string());
            }
            Ok(())
        })?
    }
}

pub struct Placer<'a> {
    pub placements: &'a Path,
    pub member: Option<&'a Path>,
}

fn key_of_in(member: Option<&Path>) -> impl Fn(&str) -> Option<PublicKey> {
    let stored = member.and_then(|m| super::membership_api::load(m).ok().flatten());
    move |name: &str| stored.as_ref()?.log.membership()?.key_of(name)
}

pub fn call(at: &Placer, key: &PublicKey, key_of: impl Fn(&str) -> Option<PublicKey>, request: &Request) -> Result<(Placed, String), String> {
    let CallFields { upstream } = fields_of(request)?;
    let entries = placements::load(at.placements).map_err(|e| format!("{e:#}"))?;
    let entry = authorize(&entries, &request.placement, key, key_of)?;
    if !auth_upstream(entry, &upstream) {
        return Err(format!("`{}` is no auth upstream of the claims `{}` keeps", crate::open::printable(&upstream), entry.id));
    }
    Ok((Placed::new(at.placements, entry), upstream))
}

pub const NO_BROKER: &str = "this daemon's credential broker isn't up";

fn refuse(stream: Stream, peer: &Peer, op: &str, answer: &cred::Answer, log: fn(&str)) {
    let why = answer.why.as_deref().unwrap_or_default();
    log(&format!("fleet: refused a CRED {op} from {}: {}", peer.name, why.escape_debug()));
    cred::refused_with(stream, answer);
}

pub fn serve_call(at: &Placer, broker: Option<&Service>, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let Some(broker) = broker else { return refuse(stream, peer, "call", &cred::Answer::retryable(NO_BROKER), log) };
    match call(at, &key, key_of_in(at.member), &request) {
        Ok((placed, upstream)) => {
            if let Err(e) = cred::write_answer(&stream, &cred::Answer::ok()) {
                return log(&format!("fleet: cannot answer a CRED call from {}: {e}", peer.name));
            }
            broker.serve_placed(&placed, &upstream, stream);
        }
        Err(why) => refuse(stream, peer, "call", &cred::Answer::refused(why), log),
    }
}

pub fn open(
    at: &Placer,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
    request: &Request,
    logins: &Logins,
    log: fn(&str),
) -> Result<String, String> {
    let OpenFields { url } = fields_of(request)?;
    if url.len() > crate::devsbd::notify::MAX_RECORD || crate::open::has_bad_chars(&url) {
        return Err("not a URL an instance opens".into());
    }
    let entries = placements::load(at.placements).map_err(|e| format!("{e:#}"))?;
    let entry = authorize(&entries, &request.placement, key, key_of)?;
    let claims = claims(entry);
    let (brokered, refused) = (instance::brokered(&claims), instance::browser_refused(&claims));
    if !logins::on_authorize(&url, &brokered, &refused) {
        return Err(format!("no authorize endpoint of the claims `{}` keeps takes this URL", entry.id));
    }
    crate::open::broker_login(&instance_key(entry), &entry.id, &url, &claims, logins, log)
}

pub fn serve_open(at: &Placer, logins: Option<&Logins>, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let Some(logins) = logins else { return refuse(stream, peer, "open", &cred::Answer::retryable(NO_BROKER), log) };
    match open(at, &key, key_of_in(at.member), &request, logins, log) {
        Ok(url) => {
            let lines = cred::Answer::ok().line() + &OpenAnswer { url }.line();
            if let Err(e) = (&stream).write_all(lines.as_bytes()) {
                log(&format!("fleet: cannot answer a CRED open from {}: {e}", peer.name));
            }
        }
        Err(why) => refuse(stream, peer, "open", &cred::Answer::refused(why), log),
    }
}

fn placer_of(data: &Path, inst: &Instance) -> Result<(String, String), String> {
    let placement = inst.placement.clone().ok_or("the instance carries no placement id")?;
    let member = super::packages::placer(data, inst).ok_or("its config isn't in the fleet root of the member that placed it")?;
    Ok((member, placement))
}

pub fn relay(data: PathBuf, socket_dir: PathBuf) -> placed::Relay {
    Arc::new(move |inst, upstream, bytes| {
        let (member, placement) = placer_of(&data, inst).map_err(Unrelayed::Unreachable)?;
        let stream = cred::open(&socket_dir, &member).map_err(|e| Unrelayed::Unreachable(format!("{e:#}")))?;
        let request = CallFields { upstream: upstream.to_string() }.request(&placement);
        let answer = cred::request_with(&stream, &request, bytes)
            .map_err(|e| Unrelayed::Unreachable(format!("the member `{member}` didn't take the call: {e:#}")))?;
        if !answer.ok {
            let why = answer.why.unwrap_or_else(|| "no reason given".into());
            return Err(match answer.retry {
                true => Unrelayed::Unreachable(format!("the member `{member}`: {why}")),
                false => Unrelayed::Refused(why),
            });
        }
        let _ = stream.shutdown(Shutdown::Write);
        Ok(stream)
    })
}

pub fn opener(data: PathBuf, socket_dir: PathBuf) -> impl Fn(&Instance, &str) -> Result<String, String> + Send + Sync {
    move |inst, url| open_on_placer(&data, &socket_dir, inst, url)
}

pub fn open_on_placer(data: &Path, socket_dir: &Path, inst: &Instance, url: &str) -> Result<String, String> {
    let (member, placement) = placer_of(data, inst)?;
    let unanswered = |e: String| format!("the member `{member}`, which placed this sandbox, didn't answer: {e}");
    let stream = cred::open(socket_dir, &member).map_err(|e| format!("{e:#}"))?;
    let answer = cred::request(&stream, &OpenFields { url: url.to_string() }.request(&placement)).map_err(|e| unanswered(format!("{e:#}")))?;
    if !answer.ok {
        let why = answer.why.unwrap_or_else(|| "no reason given".into());
        return Err(format!("the member `{member}`, which placed this sandbox, refused it: {why}"));
    }
    let _ = stream.set_read_timeout(Some(cred::WAIT));
    let line = cred::read_line(&mut &stream, "open answer").map_err(unanswered)?;
    let OpenAnswer { url } = OpenAnswer::parse(&line).map_err(unanswered)?;
    if url.len() > crate::devsbd::notify::MAX_RECORD || crate::open::has_bad_chars(&url) {
        return Err(unanswered("not a URL to open".into()));
    }
    Ok(url)
}

#[cfg(test)]
mod tests;
