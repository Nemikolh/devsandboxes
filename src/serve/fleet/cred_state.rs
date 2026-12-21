//! `CRED`'s `state` op (docs/architecture/daemon/fleet.md, *CRED*): the
//! placer sends a placed instance's worker each claim the placement keeps,
//! `granted` or `none` as it resolves now ([`claim_states`]), with its
//! minted phantoms (a brokered login on the placer mints new ones) and the
//! sandbox's `access` table from its own config, which the worker's broker
//! reads in place of its copy's (`Instance::placer_access`). The worker
//! adopts the minted phantoms into its record ([`apply`]), so a `rebuild`
//! sends them again and its broker knows them.
//!
//! The state is bounded ([`BYTES_LIMIT`]), as an `access` table has no
//! bound of its own: a bigger one is never sent, nor read. The worker
//! trusts only the stream's proven member key, which must be the member its
//! instance's fleet root names (`packages::placer`) in the membership log,
//! and the id that instance carries; a claim the state doesn't name is
//! `none`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cred::{self, Request};
use super::identity::PublicKey;
use super::lent::Peer;
use super::placements::{self, Entry, PlacedClaim};
use crate::config::Access;
use crate::credentials::home::{self, Home};
use crate::credentials::instance::ClaimState;
use crate::serve::endpoint::Stream;
use crate::state::{Instance, State};

pub const BYTES_LIMIT: u64 = 4 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateLength {
    pub length: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StateRequest {
    pub claims: BTreeMap<String, ClaimState>,
    #[serde(default)]
    pub access: BTreeMap<String, Access>,
    #[serde(default)]
    pub minted: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug)]
pub struct TooLarge(pub u64);

impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the claims' state is {} bytes (at most {BYTES_LIMIT})", self.0)
    }
}

impl std::error::Error for TooLarge {}

impl StateRequest {
    pub fn encode(&self, placement: &str) -> Result<(Request, Vec<u8>), TooLarge> {
        let bytes = serde_json::to_vec(self).expect("a state request serializes");
        let length = bytes.len() as u64;
        if length > BYTES_LIMIT {
            return Err(TooLarge(length));
        }
        let Ok(Value::Object(fields)) = serde_json::to_value(StateLength { length }) else { unreachable!("a length is an object") };
        Ok((Request { op: "state".into(), placement: placement.into(), fields }, bytes))
    }

    pub fn read(request: &Request, from: &mut impl Read) -> Result<StateRequest, String> {
        let StateLength { length } = serde_json::from_value(Value::Object(request.fields.clone()))
            .map_err(|e| format!("bad state request: {e}"))?;
        if length > BYTES_LIMIT {
            return Err(TooLarge(length).to_string());
        }
        let mut bytes = Vec::new();
        from.take(length).read_to_end(&mut bytes).map_err(|e| format!("reading the claims' state: {e}"))?;
        if bytes.len() as u64 != length {
            return Err(format!("the stream ended {} bytes into a {length}-byte claims' state", bytes.len()));
        }
        serde_json::from_slice(&bytes).map_err(|e| format!("bad claims' state: {e}"))
    }
}

pub fn digest(state: &StateRequest) -> String {
    use sha2::{Digest, Sha256};
    let json = serde_json::to_vec(state).expect("a state request serializes");
    Sha256::digest(json).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn claim_states(
    home: &Home,
    access: &BTreeMap<String, Access>,
    profile: Option<&str>,
    claims: &[PlacedClaim],
) -> BTreeMap<String, ClaimState> {
    let state = |c: &PlacedClaim| {
        let named = access.get(&c.kind).and_then(|a| a.credential.as_deref());
        match home::resolve(home, &c.kind, named, profile) {
            Ok(Some(r)) if r.entry.approved_claim(&c.version).is_some() => ClaimState::Granted,
            _ => ClaimState::None,
        }
    };
    claims.iter().map(|c| (c.kind.clone(), state(c))).collect()
}

pub fn current(home: &Home, entry: &Entry) -> Result<StateRequest> {
    let resolved = crate::config::Config::load(&entry.root)?.resolve_sandbox(&entry.sandbox)?;
    let access = resolved.properties.access.unwrap_or_default();
    let minted = entry.claims.iter().map(|c| (c.kind.clone(), c.minted.clone())).collect();
    Ok(StateRequest { claims: claim_states(home, &access, entry.profile.as_deref(), &entry.claims), access, minted })
}

pub fn settled_with_claims(entries: &[Entry]) -> impl Iterator<Item = &Entry> {
    entries.iter().filter(|e| !e.claims.is_empty() && !e.instance.is_empty())
}

pub fn send(stream: &Stream, placement: &str, state: &StateRequest) -> Result<()> {
    let (request, bytes) = state.encode(placement)?;
    let answer = cred::request_with(stream, &request, &bytes)?;
    if !answer.ok {
        return Err(super::wiring::NotServed(answer.why.unwrap_or_else(|| "no reason given".into())).into());
    }
    Ok(())
}

pub fn mark_sent(path: &Path, placement: &str, digest: &str) -> Result<()> {
    placements::update(path, |all| {
        if let Some(e) = all.iter_mut().find(|e| e.id == placement) {
            e.sent = Some(digest.to_string());
        }
    })
}

pub fn authorize(
    state: &State,
    data: &Path,
    placement: &str,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
) -> Result<String, String> {
    if !placements::valid_id(placement) {
        return Err("bad placement id".into());
    }
    let mut placed = state.instances.iter().filter(|(_, i)| i.placement.as_deref() == Some(placement));
    let Some((name, inst)) = placed.next() else {
        return Err(format!("no instance here is placement `{placement}`"));
    };
    let placer = super::packages::placer(data, inst);
    if placer.as_deref().and_then(&key_of).as_ref() != Some(key) {
        return Err(format!("`{placement}` wasn't placed here by the member asking"));
    }
    Ok(name.clone())
}

pub fn apply(inst: &mut Instance, state: &StateRequest) {
    for c in &mut inst.claims {
        c.state = Some(state.claims.get(&c.kind).copied().unwrap_or(ClaimState::None));
        let Some(minted) = state.minted.get(&c.kind) else { continue };
        let minted: BTreeMap<String, String> =
            minted.iter().filter(|(k, _)| super::wiring::MINTED_KINDS.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        if minted != c.minted {
            c.minted = minted;
            c.drop_login_files();
        }
    }
    inst.placer_access = Some(state.access.clone());
}

pub struct Worker<'a> {
    pub data: &'a Path,
    pub state: &'a Path,
    pub member: Option<&'a Path>,
}

pub fn take(at: &Worker, key: &PublicKey, placement: &str, sent: &StateRequest) -> Result<String, String> {
    let stored = at.member.and_then(|m| super::membership_api::load(m).ok().flatten());
    let key_of = |name: &str| stored.as_ref()?.log.membership()?.key_of(name);
    let saved = State::update_at(at.state, |state| {
        let name = match authorize(state, at.data, placement, key, key_of) {
            Ok(name) => name,
            Err(why) => bail!(why),
        };
        let inst = state.instances.get_mut(&name).expect("authorized on this state");
        apply(inst, sent);
        Ok(name)
    });
    saved.map_err(|e| format!("{e:#}"))
}

pub fn serve(at: &Worker, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let _ = stream.set_read_timeout(Some(cred::WAIT));
    let taken = StateRequest::read(&request, &mut &stream).and_then(|sent| take(at, &key, &request.placement, &sent));
    match taken {
        Ok(name) => {
            log(&format!("fleet: {} sent the claims' state of {name}", peer.name));
            if let Err(e) = cred::write_answer(&stream, &cred::Answer::ok()) {
                log(&format!("fleet: cannot answer a CRED state from {}: {e}", peer.name));
            }
        }
        Err(why) => {
            log(&format!("fleet: refused a CRED state from {}: {}", peer.name, why.escape_debug()));
            cred::refused(stream, &why);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::credentials::home::tests::sentry;
    use crate::serve::fleet::cred::tests::key;

    fn kept(version: &str) -> Vec<PlacedClaim> {
        vec![PlacedClaim {
            kind: "sentry".into(),
            features: Vec::new(),
            builtin: false,
            native: false,
            version: version.into(),
            claim: String::new(),
            phantom: "sntrys_x".into(),
            minted: BTreeMap::new(),
            agent_clients: Vec::new(),
        }]
    }

    fn approved(profiles: Option<Vec<String>>) -> home::Entry {
        let mut e = home::Entry::new("sentry", profiles);
        e.approve(home::Version::of(&sentry()));
        e
    }

    fn access(credential: Option<&str>) -> BTreeMap<String, Access> {
        let a = Access { scopes: vec!["project:read".into()], credential: credential.map(str::to_string), ..Access::default() };
        BTreeMap::from([("sentry".to_string(), a)])
    }

    #[test]
    fn the_state_follows_the_request_line_as_its_length_in_bytes() {
        let minted = BTreeMap::from([("sentry".to_string(), BTreeMap::from([("refresh_token".to_string(), "sntrys_r".to_string())]))]);
        let state = StateRequest { claims: BTreeMap::from([("sentry".into(), ClaimState::Granted)]), access: access(Some("sentry-work")), minted };
        let (request, bytes) = state.encode("P-0123456789AB").unwrap();
        assert_eq!((request.op.as_str(), request.placement.as_str()), ("state", "P-0123456789AB"));
        let line = request.line();
        assert_eq!(line, format!("{{\"op\":\"state\",\"placement\":\"P-0123456789AB\",\"length\":{}}}\n", bytes.len()));
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("\"claims\":{\"sentry\":\"granted\"}") && text.contains("\"as\":null"), "{text}");
        assert!(text.contains("\"minted\":{\"sentry\":{\"refresh_token\":\"sntrys_r\"}}"), "{text}");
        let back = Request::parse(line.trim_end().as_bytes()).unwrap();
        let mut wire = [&bytes[..], b"NEXT"].concat();
        let mut rest = &wire[..];
        assert_eq!(StateRequest::read(&back, &mut rest).unwrap(), state);
        assert_eq!(rest, b"NEXT", "nothing past its length is read");
        wire.truncate(bytes.len() - 1);
        let short = StateRequest::read(&back, &mut &wire[..]).unwrap_err();
        assert_eq!(short, format!("the stream ended {} bytes into a {}-byte claims' state", bytes.len() - 1, bytes.len()));
        assert!(StateRequest::read(&crate::serve::fleet::cred::tests::req("state"), &mut &b""[..]).unwrap_err().starts_with("bad state request: missing field `length`"));
    }

    #[test]
    fn a_state_over_the_limit_is_never_sent_nor_read() {
        let huge = Access { repos: (0..400_000).map(|n| format!("o/repo-{n}")).collect(), ..Access::default() };
        let state = StateRequest { access: BTreeMap::from([("github".to_string(), huge)]), ..StateRequest::default() };
        let TooLarge(length) = state.encode("P-0123456789AB").unwrap_err();
        assert!(length > BYTES_LIMIT);
        let mut over = crate::serve::fleet::cred::tests::req("state");
        over.fields.insert("length".into(), Value::from(BYTES_LIMIT + 1));
        assert_eq!(StateRequest::read(&over, &mut &b""[..]).unwrap_err(), TooLarge(BYTES_LIMIT + 1).to_string());
    }

    #[test]
    fn the_digest_moves_with_a_claims_state_its_minted_phantoms_or_the_access_table_only() {
        let granted = StateRequest { claims: BTreeMap::from([("sentry".into(), ClaimState::Granted)]), access: access(None), ..StateRequest::default() };
        assert_eq!(digest(&granted), digest(&granted.clone()));
        assert_eq!(digest(&granted).len(), 64);
        let none = StateRequest { claims: BTreeMap::from([("sentry".into(), ClaimState::None)]), ..granted.clone() };
        let edited = StateRequest { access: access(Some("sentry-work")), ..granted.clone() };
        let logged_in = StateRequest { minted: BTreeMap::from([("sentry".into(), BTreeMap::from([("refresh_token".into(), "sntrys_r".into())]))]), ..granted.clone() };
        assert_ne!(digest(&granted), digest(&none));
        assert_ne!(digest(&granted), digest(&edited));
        assert_ne!(digest(&granted), digest(&logged_in), "a login's minted phantoms");
    }

    #[test]
    fn a_claim_is_granted_while_a_credential_resolves_for_the_profile_with_its_version_approved() {
        let version = sentry().version();
        let at = |h: &Home, access: &BTreeMap<String, Access>, profile| claim_states(h, access, profile, &kept(&version))["sentry"];
        let none = BTreeMap::new();
        let home = Home::from([("sentry-work".to_string(), approved(Some(vec!["work".into()])))]);
        assert_eq!(at(&home, &none, Some("work")), ClaimState::Granted);
        assert_eq!(at(&home, &none, None), ClaimState::None, "not granted to no profile");
        assert_eq!(at(&home, &access(Some("sentry-work")), Some("work")), ClaimState::Granted, "named in `access`");
        assert_eq!(at(&home, &access(Some("sentry-work")), None), ClaimState::None, "named, not granted to no profile");
        assert_eq!(at(&home, &access(Some("other")), Some("work")), ClaimState::None, "named, absent");
        assert_eq!(at(&Home::new(), &none, Some("work")), ClaimState::None, "logged out");
        let unapproved = Home::from([("sentry-work".to_string(), home::Entry::new("sentry", None))]);
        assert_eq!(at(&unapproved, &none, None), ClaimState::None, "its version revoked");
        let two = Home::from([("a".to_string(), approved(None)), ("b".to_string(), approved(None))]);
        assert_eq!(at(&two, &none, None), ClaimState::None, "ambiguous");
    }

    struct Worker {
        data: PathBuf,
        state: PathBuf,
        id: String,
    }

    impl Worker {
        fn new(tag: &str) -> Worker {
            let data = std::env::temp_dir().join(format!("dsv-cred-state-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&data);
            let root = data.join("fleet/lap/roots/0123456789abcdef/cfg");
            std::fs::create_dir_all(&root).unwrap();
            let id = placements::fresh_id().unwrap();
            let state = data.join("state.toml");
            std::fs::write(
                &state,
                format!(
                    "[instance.web-2]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-web-2\"\nfolder = \"/w\"\n\
                     workspace = \"/w\"\ncreated_unix = 1\nplacement = \"{id}\"\nconfig_dir = {:?}\n\
                     [[instance.web-2.claims]]\nkind = \"sentry\"\nfeatures = [\"./sentry\"]\nversion = \"v\"\nclaim = \"{{}}\"\n\
                     phantom = \"sntrys_x\"\nstate = \"none\"\n\
                     [[instance.web-2.claims]]\nkind = \"github\"\nfeatures = [\"./github\"]\nversion = \"v\"\nclaim = \"{{}}\"\n\
                     phantom = \"dsbx_github_x\"\nstate = \"granted\"\n",
                    root.to_str().unwrap()
                ),
            )
            .unwrap();
            Worker { data, state, id }
        }

        fn take(&self, asking: &PublicKey, placement: &str, sent: &StateRequest) -> Result<String, String> {
            let member = self.data.join("member.toml");
            let lap = crate::serve::fleet::identity::SigningKey::from_seed([2; 32]);
            let stored = crate::serve::fleet::membership_api::test_support::fleet("lap", &lap, "lap", &[("box", key(3))]);
            crate::serve::fleet::membership_api::test_support::write(&member, &stored);
            let at = super::Worker { data: &self.data, state: &self.state, member: Some(&member) };
            take(&at, asking, placement, sent)
        }

        fn inst(&self) -> Instance {
            State::load_at(&self.state).unwrap().instances["web-2"].clone()
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.data);
        }
    }

    #[test]
    fn the_worker_takes_a_state_only_from_its_instances_placer_for_its_placement() {
        let w = Worker::new("authorize");
        let state = StateRequest { claims: BTreeMap::from([("sentry".into(), ClaimState::Granted)]), access: access(None), ..StateRequest::default() };
        assert_eq!(w.take(&key(3), &w.id, &state).unwrap_err(), format!("`{}` wasn't placed here by the member asking", w.id));
        assert_eq!(w.take(&key(2), "P-0000000000ZZ", &state).unwrap_err(), "no instance here is placement `P-0000000000ZZ`");
        assert_eq!(w.take(&key(2), "../x", &state).unwrap_err(), "bad placement id");
        assert_eq!(w.inst().placer_access, None, "nothing taken");

        assert_eq!(w.take(&key(2), &w.id, &state).unwrap(), "web-2");
        let inst = w.inst();
        let states: Vec<(&str, Option<ClaimState>)> = inst.claims.iter().map(|c| (c.kind.as_str(), c.state)).collect();
        assert_eq!(states, [("sentry", Some(ClaimState::Granted)), ("github", Some(ClaimState::None))], "a claim the state doesn't name is none");
        assert_eq!(inst.placer_access, Some(access(None)));
    }

    #[test]
    fn the_worker_adopts_the_minted_phantoms_its_placer_sends_and_drops_files_filled_from_the_old_login() {
        use crate::credentials::instance::File;
        let w = Worker::new("minted");
        let file = |path: &str, from_login| File { path: path.into(), owner: "dev".into(), content: "x".into(), from_login };
        State::update_at(&w.state, |s| {
            let sentry = &mut s.instances.get_mut("web-2").unwrap().claims[0];
            sentry.minted.insert("refresh_token".into(), "sntrys_old".into());
            sentry.files = vec![file("/home/dev/login.json", true), file("/home/dev/own.json", false)];
            Ok(())
        })
        .unwrap();
        let sent = BTreeMap::from([("refresh_token".to_string(), "sntrys_new".to_string()), ("access_token".to_string(), "sntrys_x".to_string())]);
        let state = StateRequest { minted: BTreeMap::from([("sentry".to_string(), sent)]), ..StateRequest::default() };
        w.take(&key(2), &w.id, &state).unwrap();
        let inst = w.inst();
        assert_eq!(inst.claims[0].minted, BTreeMap::from([("refresh_token".to_string(), "sntrys_new".to_string())]), "only minted kinds");
        assert_eq!(inst.claims[0].files, [file("/home/dev/own.json", false)], "the tool keeps its own after a login");
        assert!(inst.claims[1].minted.is_empty(), "a claim the state names no minted phantoms of keeps its own");

        State::update_at(&w.state, |s| {
            s.instances.get_mut("web-2").unwrap().claims[0].files.push(file("/home/dev/login.json", true));
            Ok(())
        })
        .unwrap();
        w.take(&key(2), &w.id, &state).unwrap();
        assert_eq!(w.inst().claims[0].files.len(), 2, "the same phantoms again: nothing dropped");
    }

    #[test]
    fn the_placers_phantom_client_is_pushed_and_adopted_with_the_logins_minted_phantoms() {
        use crate::credentials::instance::{CLIENT_ID, REFRESH_TOKEN};
        let w = Worker::new("client");
        let mut placed = kept("v1");
        placed[0].minted = BTreeMap::from([(REFRESH_TOKEN.to_string(), "sntrys_r".to_string()), (CLIENT_ID.to_string(), "sntrys_client".to_string())]);
        let minted = placed.iter().map(|c| (c.kind.clone(), c.minted.clone())).collect();
        let state = StateRequest { minted, ..StateRequest::default() };
        let (request, bytes) = state.encode(&w.id).unwrap();
        let back = Request::parse(request.line().trim_end().as_bytes()).unwrap();
        let pushed = StateRequest::read(&back, &mut &bytes[..]).unwrap();
        assert!(String::from_utf8(bytes).unwrap().contains("\"client_id\":\"sntrys_client\""));
        w.take(&key(2), &w.id, &pushed).unwrap();
        assert_eq!(w.inst().claims[0].minted, placed[0].minted, "a minted kind: adopted, so the worker's leak check knows it");
    }

    #[test]
    fn an_instance_outside_a_fleet_root_has_no_placer_to_take_a_state_from() {
        let w = Worker::new("own");
        let text = std::fs::read_to_string(&w.state).unwrap().replace("fleet/lap/roots/0123456789abcdef/cfg", "own");
        std::fs::create_dir_all(w.data.join("own")).unwrap();
        std::fs::write(&w.state, text).unwrap();
        let e = w.take(&key(2), &w.id, &StateRequest::default()).unwrap_err();
        assert_eq!(e, format!("`{}` wasn't placed here by the member asking", w.id));
    }
}
