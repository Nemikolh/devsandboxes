//! `CRED`'s `call`, `lfs`, `open` and `wait` ops
//! (docs/architecture/daemon/fleet.md, *CRED*): a placed instance's
//! brokered logins, credentialed calls, LFS transfers and `devsbd access
//! wait`s, served by the member that placed it, where the user, the
//! credentials and the asks are.
//!
//! - **`call`** ([`CallFields`]: the upstream): one request to an upstream
//!   of a claim, relayed by the worker's broker (`broker::placed`). The
//!   placer answers `{"ok":true}`, its broker serves the request that
//!   follows on the stream (`Service::serve_placed`) against [`Placed`],
//!   records built from its settled placements ([`record`]), and closes it.
//! - **`lfs`** ([`LfsFields`]: the worker's LFS listener port, which must
//!   be the placement's `lfs`): one request on that listener, served the
//!   same way from the placer's LFS handles.
//! - **`wait`** ([`WaitFields`]: the request id and the timeout): an
//!   `access-wait` of the instance, run by the placer's `asks::serve_wait`
//!   under the placement id, at most [`MAX_WAITS_PER_PLACEMENT`] at once
//!   (past it a retryable refusal); its ping lines and response follow the
//!   `{"ok":true}`, and the worker passes them to the container
//!   ([`wait_on_placer`]), answering itself `no-host` when the placer can't
//!   be reached or refuses retryable, `denied` when it refuses, and
//!   `failed` when the instance names no placer it could ask.
//! - **`open`** ([`OpenFields`]: the URL): an authorize URL the instance
//!   opens. The placer records the flow and rewrites the URL
//!   (`open::broker_login` over the placement's claims) and answers it in an
//!   [`OpenAnswer`] line, which the worker routes as any open; a URL off
//!   those claims' authorize endpoints, or one it refuses, is the `ok: false`.
//!
//! The placer trusts only the stream's proven member key, which must be the
//! placement's `machine`'s in the membership log, and the id it minted,
//! once settled ([`authorize`]); a `call`'s upstream must be an upstream of
//! an intercept claim the placement keeps ([`claim_upstream`]). Before its
//! broker is up it answers every op retryable ([`NO_BROKER`]), which the
//! worker takes as a placer down. The worker's ends are [`relay`],
//! [`open_on_placer`] and [`wait_on_placer`].

use std::io::{BufRead, BufReader, Read, Write};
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
use crate::broker::asks::{self, Registry};
use crate::broker::logins::{self, Logins};
use crate::broker::placed::{self, Placement, To, Unrelayed};
use crate::broker::serve::Service;
use crate::credentials::claim::{self, Mode};
use crate::credentials::instance::{self, InstanceClaim, Intercept};
use crate::devsbd::bridge::{Caller, PlacedWait};
use crate::devsbd::control::{self, Response, Status};
use crate::serve::endpoint::Stream;
use crate::state::Instance;

/// The `call` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallFields {
    /// The host the call goes to: an upstream of one of the placement's claims.
    pub upstream: String,
}

/// The `open` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFields {
    /// The URL the instance opens, on a claim's authorize endpoint.
    pub url: String,
}

/// The `lfs` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LfsFields {
    /// The worker's LFS listener the stream came in on: the placement's `lfs`.
    pub port: u16,
}

/// The `wait` request's fields, beside `op` and `placement`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitFields {
    /// The permission request's id (`R-…`).
    pub id: String,
    /// How long to wait, in seconds, at most `control::MAX_WAIT`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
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

impl LfsFields {
    pub fn request(&self, placement: &str) -> Request {
        request_of("lfs", placement, self)
    }
}

impl WaitFields {
    pub fn request(&self, placement: &str) -> Request {
        request_of("wait", placement, self)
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
        checkout: None,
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
        intercept: entry.lfs.map(|lfs| Intercept {
            port: 0,
            hosts: Vec::new(),
            caches: Vec::new(),
            git: None,
            lfs: Some(lfs),
            proxy_env: Vec::new(),
            bundle: String::new(),
            installed: None,
        }),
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

pub fn claim_upstream(entry: &Entry, upstream: &str) -> bool {
    entry
        .claims
        .iter()
        .filter_map(|c| claim::from_canonical(&c.claim).ok())
        .any(|(_, p)| p.mode == Mode::Intercept && p.upstreams.iter().any(|u| u.host == upstream))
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
    if !claim_upstream(entry, &upstream) {
        return Err(format!("`{}` is no upstream of the claims `{}` keeps", crate::open::printable(&upstream), entry.id));
    }
    Ok((Placed::new(at.placements, entry), upstream))
}

pub fn lfs(at: &Placer, key: &PublicKey, key_of: impl Fn(&str) -> Option<PublicKey>, request: &Request) -> Result<(Placed, u16), String> {
    let LfsFields { port } = fields_of(request)?;
    let entries = placements::load(at.placements).map_err(|e| format!("{e:#}"))?;
    let entry = authorize(&entries, &request.placement, key, key_of)?;
    if entry.lfs != Some(port) {
        return Err(format!("port {port} is no LFS listener of `{}`", entry.id));
    }
    Ok((Placed::new(at.placements, entry), port))
}

pub fn wait(
    at: &Placer,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
    request: &Request,
) -> Result<(String, control::Request), String> {
    let WaitFields { id, timeout } = fields_of(request)?;
    let wait = control::Request { id: Some(id), timeout, ..control::Request::new(control::Op::AccessWait) };
    asks::wait_params(&wait)?;
    let entries = placements::load(at.placements).map_err(|e| format!("{e:#}"))?;
    let entry = authorize(&entries, &request.placement, key, key_of)?;
    Ok((entry.id.clone(), wait))
}

pub const NO_BROKER: &str = "this daemon's credential broker isn't up";

pub const MAX_WAITS_PER_PLACEMENT: usize = 8;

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
            broker.serve_placed(&placed, To::Call(&upstream), stream);
        }
        Err(why) => refuse(stream, peer, "call", &cred::Answer::refused(why), log),
    }
}

pub fn serve_lfs(at: &Placer, broker: Option<&Service>, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let Some(broker) = broker else { return refuse(stream, peer, "lfs", &cred::Answer::retryable(NO_BROKER), log) };
    match lfs(at, &key, key_of_in(at.member), &request) {
        Ok((placed, port)) => {
            if let Err(e) = cred::write_answer(&stream, &cred::Answer::ok()) {
                return log(&format!("fleet: cannot answer a CRED lfs from {}: {e}", peer.name));
            }
            broker.serve_placed(&placed, To::Lfs(port), stream);
        }
        Err(why) => refuse(stream, peer, "lfs", &cred::Answer::refused(why), log),
    }
}

pub fn serve_wait(at: &Placer, broker: Option<&Service>, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let Some(broker) = broker else { return refuse(stream, peer, "wait", &cred::Answer::retryable(NO_BROKER), log) };
    match wait(at, &key, key_of_in(at.member), &request) {
        Ok((id, wait)) => {
            let Some(_slot) = broker.wait_slot(&id, MAX_WAITS_PER_PLACEMENT) else {
                let why = format!("`{id}` already has {MAX_WAITS_PER_PLACEMENT} waits held here: wait again once one ends");
                return refuse(stream, peer, "wait", &cred::Answer::retryable(why), log);
            };
            let asks: &Registry = broker.asks();
            if let Err(e) = cred::write_answer(&stream, &cred::Answer::ok()) {
                return log(&format!("fleet: cannot answer a CRED wait from {}: {e}", peer.name));
            }
            let _ = stream.set_write_timeout(Some(control::FOLLOW_SILENCE));
            asks::serve_wait(Some(asks), &id, &wait, &mut &stream, control::FOLLOW_PING);
        }
        Err(why) => refuse(stream, peer, "wait", &cred::Answer::refused(why), log),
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
    Arc::new(move |inst, to| {
        let (member, placement) = placer_of(&data, inst).map_err(Unrelayed::Unreachable)?;
        let stream = cred::open(&socket_dir, &member).map_err(|e| Unrelayed::Unreachable(format!("{e:#}")))?;
        let request = match to {
            To::Call(upstream) => CallFields { upstream: upstream.to_string() }.request(&placement),
            To::Lfs(port) => LfsFields { port }.request(&placement),
        };
        let answer = cred::request(&stream, &request)
            .map_err(|e| Unrelayed::Unreachable(format!("the member `{member}` didn't take the call: {e:#}")))?;
        if !answer.ok {
            let why = answer.why.unwrap_or_else(|| "no reason given".into());
            return Err(match answer.retry {
                true => Unrelayed::Unreachable(format!("the member `{member}`: {why}")),
                false => Unrelayed::Refused(why),
            });
        }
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

pub fn waiter(data: PathBuf, socket_dir: PathBuf) -> PlacedWait {
    Arc::new(move |inst, req, out| wait_on_placer(&data, &socket_dir, inst, req, out))
}

pub fn wait_on_placer(data: &Path, socket_dir: &Path, inst: &Instance, req: &control::Request, out: &mut dyn Write) {
    match wait_stream(data, socket_dir, inst, req) {
        Ok((member, stream)) => relay_wait(&stream, &member, out),
        Err(resp) => {
            let _ = out.write_all(control::encode_response(&resp).as_bytes());
        }
    }
}

fn wait_stream(data: &Path, socket_dir: &Path, inst: &Instance, req: &control::Request) -> Result<(String, Stream), Response> {
    let (id, timeout) = asks::wait_params(req).map_err(|why| Response::new(Status::Usage, why))?;
    let (member, placement) = placer_of(data, inst).map_err(|why| Response::new(Status::Failed, why))?;
    let unreached = |why: String| Response::new(Status::NoHost, format!("the member `{member}`, which placed this sandbox, can't be reached: {why}"));
    let stream = cred::open(socket_dir, &member).map_err(|e| unreached(format!("{e:#}")))?;
    let fields = WaitFields { id: id.to_string(), timeout: Some(timeout.as_secs()) };
    let answer = cred::request(&stream, &fields.request(&placement)).map_err(|e| unreached(format!("{e:#}")))?;
    if !answer.ok {
        let why = answer.why.unwrap_or_else(|| "no reason given".into());
        return Err(match answer.retry {
            true => unreached(why),
            false => Response::new(Status::Denied, format!("the member `{member}`, which placed this sandbox, refused the wait: {why}")),
        });
    }
    Ok((member, stream))
}

pub fn relay_wait(stream: &Stream, member: &str, out: &mut dyn Write) {
    let _ = stream.set_read_timeout(Some(control::FOLLOW_SILENCE));
    let mut from = BufReader::new(stream).take(control::MAX_RESPONSE as u64);
    let cut = |why: String| Response::new(Status::NoHost, format!("the member `{member}`, which placed this sandbox, cut the wait: {why}"));
    let resp = loop {
        let mut line = String::new();
        match from.read_line(&mut line) {
            Ok(_) if line.trim_end() == control::FOLLOW_PING_LINE && line.ends_with('\n') => {
                if out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_err() {
                    return;
                }
            }
            Ok(_) if line.ends_with('\n') => {
                if let Err(e) = from.read_to_string(&mut line) {
                    break cut(e.to_string());
                }
                break control::decode_response(&line).unwrap_or_else(|e| cut(format!("a bad response: {e}")));
            }
            Ok(_) => break cut("the stream ended before its response".into()),
            Err(e) => break cut(e.to_string()),
        }
    };
    let _ = out.write_all(control::encode_response(&resp).as_bytes());
}

#[cfg(test)]
mod tests;
