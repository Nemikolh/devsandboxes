//! `CRED`'s `wire` op (docs/architecture/daemon/fleet.md, *CRED*): a placed
//! instance's worker sends its placer the claims `run` wires; the placer
//! checks them against its own home for the placement's profile, as a local
//! `run` would (`claims::check_credentials_for`), keeps them on the
//! placement (`placements::Entry::claims`) and answers each `granted` or
//! `none`, a granted one with its phantom files filled from the login it
//! holds (phantoms only, never a real token).
//!
//! The placer trusts only the stream's proven member key, which must be the
//! placement's `machine`'s in the membership log, and the id it minted.
//! Its own copy of the sandbox's config decides the claims ([`matched`]):
//! one the worker sends that its features don't wire byte for byte (kind,
//! canonical claim, features, phantom file templates), a base-URL claim,
//! or one whose phantoms aren't minted for it or are in use elsewhere is
//! answered `none` with why, so what's checked, recorded pending or kept is
//! always a claim the placer parsed itself. An unapproved version is
//! recorded pending with its origin and the whole wiring refused
//! ([`WireAnswer::refused`]). The worker takes an answer the same way at
//! `run` and when its daemon sends an unanswered wiring again ([`apply`]).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::cred::{self, Request};
use super::identity::PublicKey;
use super::lent::Peer;
use super::placements::{self, Entry, PlacedClaim};
use crate::commands::run::claims::{self, Asked, NeedsApproval, Unapproved};
use crate::commands::run::notes;
use crate::credentials::claim::{self, Mode};
use crate::credentials::home::{Origin, TooManyPending};
use crate::credentials::instance::{self, ClaimState, Held, InstanceClaim, Resend, Selected, Template};
use crate::serve::endpoint::Stream;

pub const ANSWER_WAIT: Duration = Duration::from_secs(120);

pub const MINTED_KINDS: [&str; 3] = [instance::REFRESH_TOKEN, instance::ID_TOKEN, instance::CLIENT_ID];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRequest {
    pub claims: Vec<WireClaim>,
    pub home: String,
    pub instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireClaim {
    pub kind: String,
    pub features: Vec<String>,
    pub claim: String,
    pub phantom: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minted: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Template>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAnswer {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub claims: Vec<ClaimAnswer>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refusal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimAnswer {
    pub kind: String,
    pub state: ClaimState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minted: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<Filled>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Filled {
    pub path: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub credential: String,
    pub why: String,
}

impl WireRequest {
    pub fn request(&self, placement: &str) -> Request {
        let Ok(Value::Object(fields)) = serde_json::to_value(self) else { unreachable!("a wire request is an object") };
        Request { op: "wire".into(), placement: placement.into(), fields }
    }

    pub fn of(request: &Request) -> Result<WireRequest, String> {
        serde_json::from_value(Value::Object(request.fields.clone())).map_err(|e| format!("bad wire request: {e}"))
    }
}

impl WireAnswer {
    pub fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("a wire answer serializes");
        format!("{json}\n")
    }

    pub fn parse(line: &[u8]) -> Result<WireAnswer, String> {
        serde_json::from_slice(line).map_err(|e| format!("bad wire answer: {e}"))
    }
}

impl ClaimAnswer {
    fn refused(kind: &str, why: String, sent: &WireClaim) -> ClaimAnswer {
        ClaimAnswer { kind: kind.to_string(), state: ClaimState::None, why: Some(why), minted: sent.minted.clone(), files: Vec::new() }
    }
}

pub fn authorize<'a>(
    entries: &'a [Entry],
    id: &str,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
) -> Result<&'a Entry, String> {
    if !placements::valid_id(id) {
        return Err("bad placement id".into());
    }
    let entry = entries.iter().find(|e| e.id == id).ok_or_else(|| format!("this member placed no `{id}`"))?;
    if key_of(&entry.machine).as_ref() != Some(key) {
        return Err(format!("`{id}` isn't placed on the member asking"));
    }
    Ok(entry)
}

pub fn matched(sent: &WireClaim, own: &[Selected], taken: &BTreeSet<String>, lfs: Option<u16>) -> Result<Selected, String> {
    let kind = &sent.kind;
    let s = own
        .iter()
        .find(|s| s.claim.kind == *kind)
        .ok_or_else(|| format!("no feature and no devsandbox wiring here wires the `{kind}` claim"))?;
    if s.claim.pinned.mode == Mode::BaseUrl {
        return Err(format!("the `{kind}` claim is a base-URL claim, which isn't brokered on a placed instance"));
    }
    if s.claim.pinned.lfs.is_some() && lfs.is_none() {
        return Err(format!(
            "the `{kind}` claim pins `lfs`, and the wiring names no LFS listener on the worker to keep its batches' credentials"
        ));
    }
    if sent.claim != s.claim.canonical() {
        return Err(match s.builtin {
            true => format!("the `{kind}` claim isn't the built-in one this devsandbox ships"),
            false => format!("the `{kind}` claim isn't the one the sandbox's features wire here"),
        });
    }
    if sent.features != s.features() {
        return Err(format!("the `{kind}` claim is wired by {} here", claims::features_label(&s.features(), kind)));
    }
    let own_files: Vec<(&str, &claim::PhantomFile)> =
        s.wirings.iter().flat_map(|(f, w)| w.phantom.files.iter().map(move |p| (f.as_str(), p))).collect();
    if let Some(t) = sent.files.iter().find(|t| !own_files.iter().any(|(f, p)| *f == t.feature && p.path == t.path && p.template == t.template)) {
        return Err(format!("the `{kind}` claim's phantom file `{}` isn't the one feature `{}` writes here", t.path, t.feature));
    }
    check_phantoms(s, sent, taken)?;
    let mut filtered = s.clone();
    for (feature, w) in &mut filtered.wirings {
        w.phantom.files.retain(|p| sent.files.iter().any(|t| t.feature == *feature && t.path == p.path));
    }
    Ok(filtered)
}

fn check_phantoms(s: &Selected, sent: &WireClaim, taken: &BTreeSet<String>) -> Result<(), String> {
    let kind = &sent.kind;
    if let Some(prefix) = s.claim.pinned.prefix.as_ref().or(s.claim.wiring.phantom.prefix.as_ref()) {
        claim::check_prefix(prefix).map_err(|e| format!("the `{kind}` claim: {e:#}"))?;
    }
    if let Some(k) = sent.minted.keys().find(|k| !MINTED_KINDS.contains(&k.as_str())) {
        return Err(format!("the `{kind}` claim's minted phantoms name `{k}`, not one of {}", MINTED_KINDS.join(", ")));
    }
    let head = instance::phantom_head(&s.claim);
    let mut seen = BTreeSet::new();
    for (what, value) in std::iter::once(("phantom", &sent.phantom)).chain(sent.minted.iter().map(|(k, v)| (k.as_str(), v))) {
        if value.is_empty() || !instance::minted_by(&head, value) {
            return Err(format!("the `{kind}` claim's {what} isn't a phantom minted for it"));
        }
        if taken.contains(value) || !seen.insert(value) {
            return Err(format!("the `{kind}` claim's {what} is another claim's"));
        }
    }
    Ok(())
}

fn phantoms_of(c: &WireClaim) -> impl Iterator<Item = String> + '_ {
    std::iter::once(c.phantom.clone()).chain(c.minted.values().cloned())
}

fn taken_phantoms(entries: &[Entry], placement: &str, state: &Path) -> Result<BTreeSet<String>, String> {
    let placed = entries.iter().filter(|e| e.id != placement).flat_map(|e| &e.claims);
    let mut taken: BTreeSet<String> =
        placed.flat_map(|c| std::iter::once(c.phantom.clone()).chain(c.minted.values().cloned())).collect();
    let local = crate::state::State::load_at(state).map_err(|e| format!("{e:#}"))?;
    taken.extend(local.instances.values().flat_map(|i| &i.claims).flat_map(|c| c.phantoms().map(str::to_string)));
    Ok(taken)
}

pub fn state_of(credential: Option<&str>) -> ClaimState {
    match credential {
        Some(_) => ClaimState::Granted,
        None => ClaimState::None,
    }
}

pub struct Placer<'a> {
    pub data: &'a Path,
    pub placements: &'a Path,
    pub state: &'a Path,
    pub name: &'a str,
}

pub fn answer(
    at: &Placer,
    key: &PublicKey,
    key_of: impl Fn(&str) -> Option<PublicKey>,
    placement: &str,
    wire: &WireRequest,
    now: u64,
) -> Result<WireAnswer, String> {
    let entries = placements::load(at.placements).map_err(|e| format!("{e:#}"))?;
    let entry = authorize(&entries, placement, key, key_of)?;
    let props = crate::config::Config::load(&entry.root)
        .and_then(|c| c.resolve_sandbox(&entry.sandbox))
        .map_err(|e| format!("{e:#}"))?
        .properties;
    let own = claims::found_at(&props, &entry.root).and_then(instance::select).map_err(|e| format!("{e:#}"))?;
    let mut taken = taken_phantoms(&entries, placement, at.state)?;
    let mut answers: Vec<Option<ClaimAnswer>> = vec![None; wire.claims.len()];
    let mut accepted: Vec<(usize, Selected)> = Vec::new();
    for (i, sent) in wire.claims.iter().enumerate() {
        let decided = match wire.claims[..i].iter().any(|c| c.kind == sent.kind) {
            true => Err(format!("the `{}` claim is sent twice", sent.kind)),
            false => matched(sent, &own, &taken, wire.lfs),
        };
        match decided {
            Ok(s) => {
                taken.extend(phantoms_of(sent));
                accepted.push((i, s));
            }
            Err(why) => answers[i] = Some(ClaimAnswer::refused(&sent.kind, why, sent)),
        }
    }
    let instance = match entry.instance.is_empty() {
        false => entry.instance.clone(),
        true if placements::valid_instance(&wire.instance) => wire.instance.clone(),
        true => "an unnamed instance".to_string(),
    };
    let origin = Origin { member: entry.machine.clone(), placement: placement.to_string(), instance };
    let selected: Vec<Selected> = accepted.iter().map(|(_, s)| s.clone()).collect();
    let capture = notes::Capture::start();
    let checked = claims::check_credentials_for(
        &crate::credentials::home::path(at.data),
        &props,
        entry.profile.as_deref(),
        &selected,
        Unapproved::FailOnAsk,
        None,
        &mut crate::commands::login::Stdio,
        Some(&Asked { placer: at.name, origin: &origin }),
    );
    let mut lines = capture.finish();
    let credentials = match checked {
        Ok(credentials) => credentials,
        Err(e) => return refusal(&e).map(|refused| WireAnswer { refused: Some(refused), ..WireAnswer::default() }),
    };
    let mut kept = Vec::new();
    for ((i, s), credential) in accepted.iter().zip(&credentials) {
        let sent = &wire.claims[*i];
        let mut record = InstanceClaim {
            kind: s.claim.kind.clone(),
            features: s.features(),
            builtin: s.builtin,
            native: s.native(),
            version: s.claim.version(),
            claim: s.claim.canonical(),
            phantom: sent.phantom.clone(),
            minted: sent.minted.clone(),
            agent_clients: Vec::new(),
            listeners: Vec::new(),
            files: Vec::new(),
            git_hosts: Vec::new(),
            state: None,
        };
        let held = match credential {
            Some(name) if instance::needs_login(s) => claims::held_in(at.data, name),
            _ => Held::Nothing,
        };
        if let Held::Login(login) = &held {
            instance::mint_file_phantoms(s, &mut record, login, &wire.home, &[], instance::mint_phantom)
                .map_err(|e| format!("{e:#}"))?;
        }
        let rendered = instance::render_files(s, &record, &wire.home, "", &[], &held, now);
        lines.extend(rendered.warnings.iter().map(|w| format!("warning: {w}")));
        lines.extend(rendered.unwritten.iter().map(|u| format!("note: {}: `{}` isn't written: {}", u.label(), u.path, u.why)));
        let state = state_of(credential.as_deref());
        let files = match state {
            ClaimState::Granted => rendered.files.into_iter().map(|f| Filled { path: f.path, content: f.content }).collect(),
            ClaimState::None => Vec::new(),
        };
        answers[*i] = Some(ClaimAnswer { kind: record.kind.clone(), state, why: None, minted: record.minted.clone(), files });
        kept.push(PlacedClaim {
            kind: record.kind,
            features: record.features,
            builtin: record.builtin,
            native: record.native,
            version: record.version,
            claim: record.claim,
            phantom: record.phantom,
            minted: record.minted,
            agent_clients: record.agent_clients,
        });
    }
    placements::update(at.placements, |all| {
        if let Some(e) = all.iter_mut().find(|e| e.id == placement) {
            for c in &mut kept {
                if let Some(before) = e.claims.iter().find(|b| b.kind == c.kind && b.phantom == c.phantom) {
                    c.agent_clients.clone_from(&before.agent_clients);
                }
            }
            e.claims = kept;
            e.lfs = wire.lfs;
            e.sent = None;
        }
    })
    .map_err(|e| format!("{e:#}"))?;
    Ok(WireAnswer { claims: answers.into_iter().flatten().collect(), notes: lines, refused: None })
}

fn refusal(e: &anyhow::Error) -> Result<Refusal, String> {
    if let Some(NeedsApproval(why)) = e.downcast_ref::<NeedsApproval>() {
        let (credential, _) = claims::parse_unapproved(why).ok_or_else(|| why.clone())?;
        return Ok(Refusal { credential, why: why.clone() });
    }
    if let Some(TooManyPending(why)) = e.downcast_ref::<TooManyPending>() {
        let credential = why.strip_prefix("credential `").and_then(|r| r.split_once('`')).map(|(c, _)| c.to_string());
        return Ok(Refusal { credential: credential.ok_or_else(|| why.clone())?, why: why.clone() });
    }
    Err(format!("{e:#}"))
}

pub fn serve(at: &Placer, member: Option<&Path>, peer: &Peer, key: PublicKey, request: Request, stream: Stream, log: fn(&str)) {
    let stored = member.and_then(|m| super::membership_api::load(m).ok().flatten());
    let key_of = |name: &str| stored.as_ref()?.log.membership()?.key_of(name);
    let answered = WireRequest::of(&request)
        .and_then(|wire| answer(at, &key, key_of, &request.placement, &wire, crate::state::Instance::now()));
    match answered {
        Ok(wired) => {
            for why in wired.claims.iter().filter_map(|c| c.why.as_deref()) {
                log(&format!("fleet: a CRED wire from {} wired a claim as none: {}", peer.name, why.escape_debug()));
            }
            let lines = cred::Answer::ok().line() + &wired.line();
            if let Err(e) = (&stream).write_all(lines.as_bytes()) {
                log(&format!("fleet: cannot answer a CRED wire from {}: {e}", peer.name));
            }
        }
        Err(why) => {
            log(&format!("fleet: refused a CRED wire from {}: {}", peer.name, why.escape_debug()));
            cred::refused(stream, &why);
        }
    }
}

#[derive(Debug)]
pub struct NotServed(pub String);

impl std::fmt::Display for NotServed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}

impl std::error::Error for NotServed {}

pub fn ask(dir: &Path, member: &str, placement: &str, wire: &WireRequest) -> Result<WireAnswer> {
    ask_on(&cred::open(dir, member)?, placement, wire)
}

pub fn ask_on(stream: &Stream, placement: &str, wire: &WireRequest) -> Result<WireAnswer> {
    let answer = cred::request(stream, &wire.request(placement))?;
    if !answer.ok {
        return Err(NotServed(answer.why.unwrap_or_else(|| "no reason given".into())).into());
    }
    stream.set_read_timeout(Some(ANSWER_WAIT)).context("cannot set a read timeout")?;
    let line = cred::read_line(&mut &*stream, "wire answer").map_err(anyhow::Error::msg)?;
    WireAnswer::parse(&line).map_err(anyhow::Error::msg)
}

pub fn apply(claims: &mut [InstanceClaim], sent: &WireRequest, answer: &WireAnswer, owner: &str) -> Vec<(String, instance::File)> {
    let mut written = Vec::new();
    for record in claims.iter_mut() {
        let answered = answer.claims.iter().find(|c| c.kind == record.kind);
        record.state = Some(answered.map_or(ClaimState::None, |c| c.state));
        record.drop_login_files();
        let Some(granted) = answered.filter(|c| c.state == ClaimState::Granted) else { continue };
        record.minted = granted.minted.clone();
        let templates = sent.claims.iter().filter(|c| c.kind == record.kind).flat_map(|c| &c.files);
        let asked: Vec<String> = templates.map(|t| format!("{}/{}", sent.home.trim_end_matches('/'), t.path)).collect();
        for f in granted.files.iter().filter(|f| asked.contains(&f.path)) {
            let file = instance::File { path: f.path.clone(), owner: owner.to_string(), content: f.content.clone(), from_login: true };
            written.push((record.phantom.clone(), file.clone()));
            record.files.push(file);
        }
    }
    written
}

pub fn resend_of(wire: &WireRequest, owner: &str) -> Resend {
    let files = wire.claims.iter().filter(|c| !c.files.is_empty()).map(|c| (c.kind.clone(), c.files.clone())).collect();
    Resend { home: wire.home.clone(), owner: owner.to_string(), files }
}

pub fn resend_request(key: &str, inst: &crate::state::Instance) -> Option<WireRequest> {
    let resend = inst.resend.as_ref()?;
    let claims = inst
        .claims
        .iter()
        .map(|c| WireClaim {
            kind: c.kind.clone(),
            features: c.features.clone(),
            claim: c.claim.clone(),
            phantom: c.phantom.clone(),
            minted: c.minted.clone(),
            files: resend.files.get(&c.kind).cloned().unwrap_or_default(),
        })
        .collect();
    let lfs = inst.intercept.as_ref().and_then(|i| i.lfs);
    Some(WireRequest { claims, home: resend.home.clone(), instance: key.to_string(), lfs })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::credentials::claim::Claim;
    use crate::credentials::home::{self, Entry as Credential, Home};
    use crate::serve::fleet::cred::tests::key;

    fn wire_of(found: Vec<(String, Claim)>) -> WireRequest {
        let kept = instance::select(found).unwrap();
        let planned = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap();
        let claims = kept
            .iter()
            .zip(planned.claims)
            .map(|(s, r)| WireClaim {
                kind: r.kind,
                features: r.features,
                claim: r.claim,
                phantom: r.phantom,
                minted: r.minted,
                files: instance::login_files(s, "/home/dev", &[])
                    .into_iter()
                    .map(|(feature, f)| Template { feature: feature.into(), path: f.path.clone(), template: f.template.clone() })
                    .collect(),
            })
            .collect();
        WireRequest { claims, home: "/home/dev".into(), instance: "web-2".into(), lfs: planned.lfs }
    }

    fn codex() -> Vec<(String, Claim)> {
        vec![("./codex".into(), instance::tests::codex())]
    }

    fn sentry() -> Vec<(String, Claim)> {
        vec![("./sentry".into(), crate::credentials::home::tests::sentry())]
    }

    struct Placed {
        data: PathBuf,
        placements: PathBuf,
        state: PathBuf,
        id: String,
    }

    impl Placed {
        fn new(tag: &str) -> Placed {
            let data = std::env::temp_dir().join(format!("dsv-wiring-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&data);
            let root = data.join("root");
            let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features");
            let mut features = String::new();
            for name in ["codex", "sentry", "sentry-cli"] {
                std::fs::create_dir_all(root.join(name)).unwrap();
                std::fs::copy(fixtures.join(name).join("devcontainer-feature.json"), root.join(name).join("devcontainer-feature.json")).unwrap();
                features.push_str(&format!("\"./{name}\" = {}\n", name != "sentry-cli"));
            }
            std::fs::write(root.join("devsandboxes.toml"), format!("[sandbox.web]\nimage = \"x\"\n[sandbox.web.features]\n{features}")).unwrap();
            let id = placements::fresh_id().unwrap();
            let placements = data.join("placements.json");
            placements::update(&placements, |all| placements::record(all, entry(&id, root))).unwrap();
            Placed { state: data.join("state.toml"), data, placements, id }
        }

        fn with_base_url(&self) {
            let root = self.data.join("root");
            let toml = std::fs::read_to_string(root.join("devsandboxes.toml")).unwrap().replace("\"./sentry\" = true", "\"./sentry\" = false").replace("\"./sentry-cli\" = false", "\"./sentry-cli\" = true");
            std::fs::write(root.join("devsandboxes.toml"), toml).unwrap();
        }

        fn answer(&self, wire: &WireRequest) -> Result<WireAnswer, String> {
            let at = Placer { data: &self.data, placements: &self.placements, state: &self.state, name: "lap" };
            answer(&at, &key(2), |name| (name == "box").then(|| key(2)), &self.id, wire, crate::credentials::instance::tests::NOW)
        }

        fn kept(&self) -> Vec<PlacedClaim> {
            placements::load(&self.placements).unwrap().iter().find(|e| e.id == self.id).unwrap().claims.clone()
        }
    }

    fn entry(id: &str, root: PathBuf) -> Entry {
        Entry {
            id: id.into(),
            machine: "box".into(),
            instance: String::new(),
            sandbox: "web".into(),
            root,
            profile: None,
            moved: None,
            remotes: Default::default(),
            github: Vec::new(),
            claims: Vec::new(),
            lfs: None,
            sent: None,
        }
    }

    impl Drop for Placed {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.data);
        }
    }

    #[track_caller]
    fn refused_claim(answer: &WireAnswer, i: usize) -> &str {
        let c = &answer.claims[i];
        assert_eq!((c.state, c.files.len()), (ClaimState::None, 0), "{c:?}");
        c.why.as_deref().unwrap_or_else(|| panic!("no reason: {c:?}"))
    }

    #[test]
    fn the_request_and_answer_round_trip_beside_op_and_placement() {
        let wire = WireRequest { lfs: Some(29003), ..wire_of(codex()) };
        let request = wire.request("P-0123456789AB");
        assert_eq!((request.op.as_str(), request.placement.as_str()), ("wire", "P-0123456789AB"));
        let back = Request::parse(request.line().trim_end().as_bytes()).unwrap();
        assert_eq!(WireRequest::of(&back).unwrap(), wire);
        assert!(WireRequest::of(&crate::serve::fleet::cred::tests::req("wire")).unwrap_err().starts_with("bad wire request: missing field `claims`"));

        let answer = WireAnswer {
            claims: vec![
                ClaimAnswer { kind: "chatgpt".into(), state: ClaimState::Granted, why: None, minted: BTreeMap::new(), files: vec![] },
                ClaimAnswer { kind: "sentry".into(), state: ClaimState::None, why: Some("w".into()), minted: BTreeMap::new(), files: vec![] },
            ],
            notes: vec!["note: x".into()],
            refused: None,
        };
        assert!(answer.line().contains("\"state\":\"granted\"") && answer.line().contains("\"state\":\"none\",\"why\":\"w\""), "{}", answer.line());
        assert_eq!(WireAnswer::parse(answer.line().trim_end().as_bytes()).unwrap(), answer);
        assert_eq!(WireAnswer::default().line(), "{}\n");
        assert!(WireAnswer::parse(b"nope").unwrap_err().starts_with("bad wire answer"));
        assert_eq!((state_of(Some("c")), state_of(None)), (ClaimState::Granted, ClaimState::None));
    }

    #[test]
    fn a_claim_pinning_lfs_is_none_when_the_wiring_names_no_lfs_listener() {
        let p = Placed::new("lfs");
        let root = p.data.join("root");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/github/devcontainer-feature.json");
        std::fs::create_dir_all(root.join("github")).unwrap();
        std::fs::copy(fixture, root.join("github/devcontainer-feature.json")).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n[sandbox.web.features]\n\"./github\" = true\n").unwrap();
        let wire = wire_of(vec![("./github".into(), home::tests::github())]);
        assert!(wire.lfs.is_some(), "planned with its listener");
        let unlistened = p.answer(&WireRequest { lfs: None, ..wire.clone() }).unwrap();
        let why = refused_claim(&unlistened, 0);
        assert_eq!(why, "the `github` claim pins `lfs`, and the wiring names no LFS listener on the worker to keep its batches' credentials");
        assert!(p.kept().is_empty(), "nothing kept for it");
        let listened = p.answer(&wire).unwrap();
        assert_eq!((listened.claims[0].why.as_deref(), p.kept().len()), (None, 1), "{listened:?}");
        let entries = placements::load(&p.placements).unwrap();
        assert_eq!(entries[0].lfs, wire.lfs);
    }

    #[test]
    fn only_the_member_the_placement_is_on_may_wire_it() {
        let p = Placed::new("key");
        let entries = placements::load(&p.placements).unwrap();
        let key_of = |name: &str| (name == "box").then(|| key(2));
        assert_eq!(authorize(&entries, &p.id, &key(2), key_of).unwrap().machine, "box");
        assert_eq!(authorize(&entries, &p.id, &key(3), key_of).unwrap_err(), format!("`{}` isn't placed on the member asking", p.id));
        assert_eq!(authorize(&entries, &p.id, &key(2), |_| None).unwrap_err(), format!("`{}` isn't placed on the member asking", p.id), "a machine not in the membership log");
        assert_eq!(authorize(&entries, "P-0000000000ZZ", &key(2), key_of).unwrap_err(), "this member placed no `P-0000000000ZZ`");
        assert_eq!(authorize(&entries, "../x", &key(2), key_of).unwrap_err(), "bad placement id");

        let at = Placer { data: &p.data, placements: &p.placements, state: &p.state, name: "lap" };
        let e = answer(&at, &key(3), key_of, &p.id, &wire_of(codex()), 0).unwrap_err();
        assert!(e.contains("isn't placed on the member asking"), "{e}");
        assert!(p.kept().is_empty(), "nothing kept for another member");
    }

    #[test]
    fn a_claim_is_granted_with_its_filled_files_only_when_the_store_holds_a_credential() {
        let p = Placed::new("granted");
        let wire = wire_of(codex());
        let none = p.answer(&wire).unwrap();
        assert_eq!(none.claims.len(), 1);
        assert_eq!((none.claims[0].state, none.claims[0].files.len(), &none.claims[0].why), (ClaimState::None, 0, &None));
        assert_eq!(
            none.notes,
            ["warning: feature `./codex`: no `chatgpt` credential on `lap`, which placed this sandbox: the claim is wired with none"],
            "named for the placed sandbox, no login hint while logins aren't relayed"
        );
        assert_eq!(p.kept()[0].phantom, wire.claims[0].phantom, "kept, granted or none");

        let login = crate::commands::run::claims::tests::chatgpt_logged_in(&p.data);
        let granted = p.answer(&wire).unwrap();
        let c = &granted.claims[0];
        assert_eq!(c.state, ClaimState::Granted);
        let [auth] = &c.files[..] else { panic!("{:?}", c.files) };
        assert_eq!(auth.path, "/home/dev/.codex/auth.json");
        assert!(!auth.content.contains("rt_REAL") && !auth.content.contains(&login.access), "phantoms only: {}", auth.content);
        assert!(auth.content.contains(&c.minted[instance::REFRESH_TOKEN]) && c.minted.contains_key(instance::ID_TOKEN), "{:?}", c.minted);
        let kept = p.kept();
        assert_eq!((kept[0].kind.as_str(), &kept[0].version, &kept[0].minted), ("chatgpt", &instance::tests::codex().version(), &c.minted));
        let entry = &home::load(&home::path(&p.data)).unwrap()["chatgpt"];
        assert!(entry.approved_claim(&kept[0].version).is_some(), "the built-in recorded approved");

        let again = p.answer(&WireRequest { claims: vec![WireClaim { minted: c.minted.clone(), ..wire.claims[0].clone() }], ..wire.clone() }).unwrap();
        assert_eq!(again.claims[0].minted, c.minted, "a rebuild's prior phantoms are kept");

        let mut registered = c.minted.clone();
        registered.insert(instance::CLIENT_ID.into(), instance::mint_phantom(&instance::tests::codex()).unwrap());
        let resent = p.answer(&WireRequest { claims: vec![WireClaim { minted: registered.clone(), ..wire.claims[0].clone() }], ..wire.clone() }).unwrap();
        assert_eq!((resent.claims[0].state, &resent.claims[0].why), (ClaimState::Granted, &None), "{resent:?}");
        assert_eq!((&resent.claims[0].minted, &p.kept()[0].minted), (&registered, &registered), "a phantom client resent at a rebuild is kept");

        let unwritten = instance::Rendered {
            unwritten: vec![instance::Unwritten { feature: "./codex".into(), kind: "chatgpt".into(), path: "/p".into(), why: "w".into() }],
            ..Default::default()
        };
        assert!(unwritten.notes()[0].contains("its tool logs in itself"), "the local wording, which the placer doesn't send");
    }

    #[test]
    fn a_rewiring_keeps_the_agent_clients_the_placement_remembered_for_the_same_phantom_only() {
        const CIMD: &str = "https://chatgpt.com/oauth/codex/client.json";
        let p = Placed::new("agent-clients");
        let wire = wire_of(codex());
        p.answer(&wire).unwrap();
        placements::update(&p.placements, |all| {
            let e = all.iter_mut().find(|e| e.id == p.id).unwrap();
            instance::remember_client(&mut e.claims[0].agent_clients, CIMD);
        })
        .unwrap();
        p.answer(&wire).unwrap();
        assert_eq!(p.kept()[0].agent_clients, [CIMD], "a rebuild's wiring, the same phantom: kept, though the worker never sends them");

        let fresh = wire_of(codex());
        assert_ne!(fresh.claims[0].phantom, wire.claims[0].phantom);
        p.answer(&fresh).unwrap();
        assert!(p.kept()[0].agent_clients.is_empty(), "a new phantom starts with none");
    }

    #[test]
    fn the_placers_own_config_decides_each_claim_and_a_mismatch_is_none_with_why() {
        let p = Placed::new("mismatch");
        let mut forged = instance::tests::codex();
        forged.pinned.never.clear();
        let mut unparseable = crate::credentials::home::tests::sentry();
        unparseable.pinned.upstreams[0].host = "Not A Host".into();
        let mut wire = wire_of(vec![("./codex".into(), forged), ("./sentry".into(), unparseable)]);
        let github = wire_of(vec![("./github".into(), crate::credentials::home::tests::github())]).claims.remove(0);
        wire.claims.push(github);
        let mut twice = wire_of(codex()).claims.remove(0);
        twice.phantom = instance::mint_phantom(&instance::tests::codex()).unwrap();
        wire.claims.push(twice.clone());
        let a = p.answer(&wire).unwrap();
        assert_eq!(refused_claim(&a, 0), "the `chatgpt` claim isn't the built-in one this devsandbox ships", "version skew: that claim only");
        assert_eq!(refused_claim(&a, 1), "the `sentry` claim isn't the one the sandbox's features wire here", "a claim failing parse never matches one parsed here");
        assert_eq!(refused_claim(&a, 2), "no feature and no devsandbox wiring here wires the `github` claim");
        assert_eq!(refused_claim(&a, 3), "the `chatgpt` claim is sent twice");
        assert!(p.kept().is_empty(), "a refused claim isn't kept");

        let mut renamed = wire_of(codex());
        renamed.claims[0].features = vec!["./other".into()];
        assert_eq!(refused_claim(&p.answer(&renamed).unwrap(), 0), "the `chatgpt` claim is wired by feature `./codex` here");
        let mut edited = wire_of(codex());
        edited.claims[0].files[0].template.push(' ');
        assert_eq!(refused_claim(&p.answer(&edited).unwrap(), 0), "the `chatgpt` claim's phantom file `.codex/auth.json` isn't the one feature `./codex` writes here");

        let ok = p.answer(&wire_of(vec![("./codex".into(), instance::tests::codex()), ("./sentry".into(), crate::credentials::home::tests::sentry())])).unwrap();
        assert!(ok.claims.iter().all(|c| c.why.is_none()), "{ok:?}");
        p.with_base_url();
        let base_url = wire_of(vec![("./sentry-cli".into(), crate::credentials::home::tests::sentry_cli())]);
        assert_eq!(refused_claim(&p.answer(&base_url).unwrap(), 0), "the `sentry` claim is a base-URL claim, which isn't brokered on a placed instance");
    }

    #[test]
    fn a_native_wiring_from_a_member_is_refused_and_a_features_wiring_of_the_kind_is_not() {
        use crate::credentials::builtin::tests::native_claim;
        let p = Placed::new("native");
        let native = || (instance::NATIVE_WIRING.to_string(), native_claim());
        let alone = p.answer(&wire_of(vec![native()])).unwrap();
        assert_eq!(refused_claim(&alone, 0), "no feature and no devsandbox wiring here wires the `native-test` claim", "a worker never wires natives on a placed instance");
        assert!(p.kept().is_empty());

        let root = p.data.join("root");
        std::fs::create_dir_all(root.join("agent")).unwrap();
        let feature = serde_json::json!({
            "id": "agent",
            "version": "1.0.0",
            "customizations": { "devsandbox": { "credentials": { "native-test": { "phantom": { "env": ["NATIVE_TOKEN"] } } } } },
        });
        std::fs::write(root.join("agent/devcontainer-feature.json"), feature.to_string()).unwrap();
        let toml = std::fs::read_to_string(root.join("devsandboxes.toml")).unwrap() + "\"./agent\" = true\n";
        std::fs::write(root.join("devsandboxes.toml"), toml).unwrap();
        let wired = claim::parse("native-test", &serde_json::json!({ "phantom": { "env": ["NATIVE_TOKEN"] } })).unwrap();
        let joined = p.answer(&wire_of(vec![("./agent".into(), wired.clone()), native()])).unwrap();
        assert_eq!(refused_claim(&joined, 0), "the `native-test` claim is wired by feature `./agent` here");
        assert_eq!(refused_claim(&p.answer(&wire_of(vec![native()])).unwrap(), 0), "the `native-test` claim is wired by feature `./agent` here");
        let feature_only = p.answer(&wire_of(vec![("./agent".into(), wired)])).unwrap();
        assert_eq!((feature_only.claims[0].state, &feature_only.claims[0].why), (ClaimState::None, &None), "{feature_only:?}");
        let kept = p.kept();
        assert!(!kept[0].native && kept[0].builtin && kept[0].features == ["./agent"], "{kept:?}");
    }

    #[test]
    fn phantoms_must_be_minted_for_the_claim_and_used_nowhere_else() {
        let p = Placed::new("phantoms");
        let base = wire_of(codex());
        let with = |f: &dyn Fn(&mut WireClaim)| {
            let mut w = base.clone();
            f(&mut w.claims[0]);
            w
        };
        let why = |w: &WireRequest| refused_claim(&p.answer(w).unwrap(), 0).to_string();
        assert_eq!(why(&with(&|c| c.phantom = String::new())), "the `chatgpt` claim's phantom isn't a phantom minted for it");
        assert_eq!(why(&with(&|c| c.phantom = "dsbx_chatgpt_short".into())), "the `chatgpt` claim's phantom isn't a phantom minted for it");
        assert_eq!(why(&with(&|c| c.phantom = instance::mint_phantom(&crate::credentials::home::tests::sentry()).unwrap())), "the `chatgpt` claim's phantom isn't a phantom minted for it", "another claim's head");
        let other = instance::mint_phantom(&instance::tests::codex()).unwrap();
        assert_eq!(why(&with(&|c| { c.minted.insert("access_token".into(), other.clone()); })), "the `chatgpt` claim's minted phantoms name `access_token`, not one of refresh_token, id_token, client_id");
        assert_eq!(why(&with(&|c| { c.minted.insert("refresh_token".into(), c.phantom.clone()); })), "the `chatgpt` claim's refresh_token is another claim's");

        let elsewhere = placements::fresh_id().unwrap();
        let mut theirs = entry(&elsewhere, p.data.join("root"));
        theirs.claims = vec![PlacedClaim {
            kind: "chatgpt".into(),
            features: Vec::new(),
            builtin: false,
            native: false,
            version: "v".into(),
            claim: String::new(),
            phantom: base.claims[0].phantom.clone(),
            minted: BTreeMap::new(),
            agent_clients: Vec::new(),
        }];
        placements::update(&p.placements, |all| placements::record(all, theirs)).unwrap();
        assert_eq!(why(&base), "the `chatgpt` claim's phantom is another claim's", "another placement's");
        placements::update(&p.placements, |all| all.retain(|e| e.id != elsewhere)).unwrap();

        let local = wire_of(codex());
        std::fs::write(
            &p.state,
            format!(
                "[instance.web-1]\ninstance_id = \"id-w\"\nsandbox = \"web\"\ncontainer = \"devsandbox-web-1\"\nfolder = \"/w\"\n\
                 workspace = \"/w\"\ncreated_unix = 1\n[[instance.web-1.claims]]\nkind = \"chatgpt\"\nfeatures = [\"./codex\"]\n\
                 version = \"v\"\nclaim = \"{{}}\"\nphantom = \"{}\"\n",
                local.claims[0].phantom
            ),
        )
        .unwrap();
        assert_eq!(why(&local), "the `chatgpt` claim's phantom is another claim's", "a local instance's");
        assert!(p.answer(&base).unwrap().claims[0].why.is_none(), "its own placement's phantoms are its own");
    }

    #[test]
    fn an_unapproved_feature_claim_version_is_recorded_pending_with_its_origin_and_refused() {
        let p = Placed::new("pending");
        let path = home::path(&p.data);
        let origin = Origin { member: "box".into(), placement: p.id.clone(), instance: "web-2".into() };
        home::update(&path, |h: &mut Home| {
            let mut e = Credential::new("sentry", None);
            for n in 0..home::MAX_WIRED_PENDING {
                let mut c = crate::credentials::home::tests::sentry();
                c.pinned.never.truncate(n);
                e.pending.push(home::Version { origin: Some(origin.clone()), ..home::Version::of(&c) });
            }
            Ok(h.insert("sentry-work".into(), e))
        })
        .unwrap();
        let refused = p.answer(&wire_of(sentry())).unwrap().refused.unwrap();
        assert_eq!(refused.credential, "sentry-work");
        assert!(refused.why.starts_with(&format!("credential `sentry-work` already has {} claim versions pending from placed sandboxes", home::MAX_WIRED_PENDING)), "{}", refused.why);
        assert_eq!(home::load(&path).unwrap()["sentry-work"].pending.len(), home::MAX_WIRED_PENDING, "the cap holds");

        home::update(&path, |h| {
            h.get_mut("sentry-work").unwrap().pending.clear();
            Ok(())
        })
        .unwrap();
        let refused = p.answer(&wire_of(sentry())).unwrap().refused.unwrap();
        assert_eq!(refused.credential, "sentry-work");
        assert!(refused.why.starts_with("credential `sentry-work` hasn't approved this version of feature `./sentry`'s `sentry` claim ("), "{}", refused.why);
        assert!(!refused.why.contains("access approve"), "the worker words what to run: {}", refused.why);
        let pending = &home::load(&path).unwrap()["sentry-work"].pending[0];
        assert_eq!(pending.version, crate::credentials::home::tests::sentry().version());
        assert_eq!(pending.origin.as_ref(), Some(&origin), "the worker's name for the instance while the entry has none");
        assert!(p.kept().is_empty(), "a refused wiring keeps nothing");
    }
}
