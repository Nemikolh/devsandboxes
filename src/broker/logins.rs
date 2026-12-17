//! Brokered login's front channel (docs/architecture/credentials/broker.md,
//! *Brokered login*): an authorize URL an instance opens on the endpoint of
//! a brokered claim it holds is [`rewrite`]n to carry the host's PKCE
//! challenge and the claim's paste `redirectUri`, or refused, never opened
//! as is: the container holds the verifier for the code. For a client
//! registered per login, the agent's client (the instance's phantom client
//! or a client metadata document's URL, [`metadata_client`]) is replaced by
//! devsandbox's own, which the caller's [`Register`] registers from the
//! host, and the claim's `resource` is added; the agent's callback stays.
//! Anything off such an endpoint is left alone; on one, every doubt
//! refuses. A URL on (or near) a claim's `browserRefused` endpoint is
//! [`refused_browser`], naming the claim's hint.
//!
//! The daemon's one [`Logins`] keeps each rewritten flow for [`FLOW_TTL`]
//! and each brokered device login ([`DeviceFlow`], *Device login*) for
//! [`DEVICE_TTL`], at most [`MAX_FLOWS_PER_INSTANCE`] of each per
//! instance, each found only by its own instance and claim kind and taken
//! once by its exchange. A new device flow past the cap is refused, never
//! an older one dropped. In memory only: the verifier is a secret, and a
//! flow lost to a restart is one more login.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::intercept::fold;
use super::policy::percent_encode;
use crate::credentials::claim::{Brokered, BrowserRefused};
use crate::credentials::oauth::{self, browser::Registered};
use crate::credentials::store::Secret;
use crate::open::{CALLBACK_KEYS, percent_decode, printable};

pub const FLOW_TTL: Duration = Duration::from_secs(10 * 60);

pub const MAX_FLOWS_PER_INSTANCE: usize = 4;

pub const CODEX_POLL_LIMIT: Duration = Duration::from_secs(15 * 60);

pub const DEVICE_TTL: Duration = Duration::from_secs(CODEX_POLL_LIMIT.as_secs() + 60);

const CHALLENGE_LEN: usize = 43;

pub const MAX_METADATA_CLIENT: usize = 512;

const REQUIRED: [&str; 4] = ["client_id", "code_challenge", "code_challenge_method", "redirect_uri"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    pub instance_id: String,
    pub kind: String,
    pub challenge: String,
    pub verifier: String,
    pub client: Option<Client>,
    pub recorded_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Client {
    pub agent_client_id: String,
    pub client_id: String,
    pub client_secret: Option<Secret>,
    pub redirect_uri: String,
    pub resource: Option<String>,
}

pub struct Registration<'a> {
    pub register: &'a str,
    pub redirect_uri: &'a str,
    pub scope: Option<&'a str>,
}

pub type Register<'r> = &'r mut dyn FnMut(&Registration<'_>) -> Result<Registered, String>;

impl Flow {
    fn live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.recorded_at) < FLOW_TTL
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceFlow {
    pub instance_id: String,
    pub kind: String,
    pub handle: String,
    pub real_handle: String,
    pub user_code: String,
    pub issued: Option<Issued>,
    pub recorded_at: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issued {
    pub code: String,
    pub verifier: String,
    pub real_code: String,
    pub real_verifier: String,
}

impl DeviceFlow {
    fn live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.recorded_at) < DEVICE_TTL
    }

    fn owned(&self, instance_id: &str, kind: &str) -> bool {
        self.instance_id == instance_id && self.kind == kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Missing {
    None,
    OtherClaim(String),
    Foreign,
}

fn missing(d: &DeviceFlow, instance_id: &str) -> Missing {
    match d.instance_id == instance_id {
        true => Missing::OtherClaim(d.kind.clone()),
        false => Missing::Foreign,
    }
}

pub struct Logins {
    flows: Mutex<Vec<Flow>>,
    devices: Mutex<Vec<DeviceFlow>>,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
}

impl Default for Logins {
    fn default() -> Logins {
        Logins::with_clock(Box::new(Instant::now))
    }
}

impl Logins {
    pub fn new() -> Logins {
        Logins::default()
    }

    pub fn with_clock(clock: Box<dyn Fn() -> Instant + Send + Sync>) -> Logins {
        Logins { flows: Mutex::default(), devices: Mutex::default(), clock }
    }

    pub fn now(&self) -> Instant {
        (self.clock)()
    }

    pub fn record(&self, flow: Flow) {
        let now = self.now();
        let mut flows = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        flows.retain(|f| f.live(now));
        flows.retain(|f| (&f.instance_id, &f.kind, &f.challenge) != (&flow.instance_id, &flow.kind, &flow.challenge));
        let mine = || flows.iter().enumerate().filter(|(_, f)| f.instance_id == flow.instance_id);
        if mine().count() >= MAX_FLOWS_PER_INSTANCE
            && let Some(oldest) = mine().min_by_key(|(_, f)| f.recorded_at).map(|(i, _)| i)
        {
            flows.remove(oldest);
        }
        flows.push(flow);
    }

    pub fn take(&self, instance_id: &str, kind: &str, challenge: &str) -> Option<Flow> {
        let now = self.now();
        let mut flows = self.flows.lock().unwrap_or_else(|e| e.into_inner());
        flows.retain(|f| f.live(now));
        let at = flows.iter().position(|f| f.instance_id == instance_id && f.kind == kind && f.challenge == challenge)?;
        Some(flows.remove(at))
    }

    fn live_devices(&self) -> std::sync::MutexGuard<'_, Vec<DeviceFlow>> {
        let now = self.now();
        let mut devices = self.devices.lock().unwrap_or_else(|e| e.into_inner());
        devices.retain(|d| d.live(now));
        devices
    }

    fn full_in(devices: &[DeviceFlow], instance_id: &str, now: Instant) -> Option<Duration> {
        let mine: Vec<&DeviceFlow> = devices.iter().filter(|d| d.instance_id == instance_id).collect();
        (mine.len() >= MAX_FLOWS_PER_INSTANCE)
            .then(|| mine.iter().map(|d| DEVICE_TTL.saturating_sub(now.saturating_duration_since(d.recorded_at))).min())
            .flatten()
    }

    pub fn device_full(&self, instance_id: &str) -> Option<Duration> {
        let now = self.now();
        Logins::full_in(&self.live_devices(), instance_id, now)
    }

    pub fn record_device(&self, flow: DeviceFlow) -> bool {
        let now = self.now();
        let mut devices = self.live_devices();
        if Logins::full_in(&devices, &flow.instance_id, now).is_some() {
            return false;
        }
        devices.push(flow);
        true
    }

    pub fn device(&self, instance_id: &str, kind: &str, handle: &str) -> Result<DeviceFlow, Missing> {
        let devices = self.live_devices();
        match devices.iter().find(|d| d.handle == handle) {
            Some(d) if d.owned(instance_id, kind) => Ok(d.clone()),
            Some(d) => Err(missing(d, instance_id)),
            None => Err(Missing::None),
        }
    }

    pub fn issue(&self, instance_id: &str, handle: &str, issued: Issued) -> Option<Issued> {
        let now = self.now();
        let mut devices = self.live_devices();
        let d = devices.iter_mut().find(|d| d.handle == handle && d.instance_id == instance_id)?;
        if d.issued.is_none() {
            d.issued = Some(issued);
            d.recorded_at = now;
        }
        d.issued.clone()
    }

    pub fn take_device(&self, instance_id: &str, kind: &str, code: &str) -> Result<DeviceFlow, Missing> {
        let mut devices = self.live_devices();
        let at = devices.iter().position(|d| d.issued.as_ref().is_some_and(|i| i.code == code)).ok_or(Missing::None)?;
        match devices[at].owned(instance_id, kind) {
            true => Ok(devices.remove(at)),
            false => Err(missing(&devices[at], instance_id)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rewrite {
    Unchanged,
    Brokered { url: String, flow: Box<Flow> },
    Refused(String),
}

struct Target<'a> {
    https: bool,
    userinfo: bool,
    host: String,
    default_port: bool,
    path: &'a str,
    query_at: usize,
    query: &'a str,
    fragment: bool,
}

fn target(url: &str) -> Option<Target<'_>> {
    let (scheme, rest) = url.split_once(':')?;
    let https = scheme.eq_ignore_ascii_case("https");
    if !https && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let rest = rest.trim_start_matches(['/', '\\']);
    let authority_at = url.len() - rest.len();
    let authority = &rest[..rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len())];
    let (userinfo, host_port) = match authority.rfind('@') {
        Some(at) => (true, &authority[at + 1..]),
        None => (false, authority),
    };
    let (host, port) = host_port.rsplit_once(':').map_or((host_port, None), |(h, p)| (h, Some(p)));
    if host.is_empty() {
        return None;
    }
    let default_port = match port {
        None | Some("") => true,
        Some(p) => p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u32>().ok() == Some(if https { 443 } else { 80 }),
    };
    let path_at = authority_at + authority.len();
    let after = &url[path_at..];
    let path_len = after.find(['?', '#']).unwrap_or(after.len());
    let query_at = path_at + path_len + usize::from(after[path_len..].starts_with('?'));
    let query = &url[query_at..];
    let fragment = query.contains('#');
    let query = &query[..query.find('#').unwrap_or(query.len())];
    Some(Target {
        https,
        userinfo,
        host: fold(&percent_decode(host)),
        default_port,
        path: &after[..path_len],
        query_at,
        query,
        fragment,
    })
}

fn rewritten_path(path: &str) -> bool {
    path.contains('\\')
        || path.split('/').any(|s| matches!(s.to_ascii_lowercase().replace("%2e", ".").as_str(), "." | ".."))
}

fn near(path: &str) -> String {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).map(|s| s.split(';').next().unwrap_or(s)).collect();
    format!("/{}", segments.join("/")).to_ascii_lowercase()
}

fn plausible_challenge(v: &str) -> bool {
    v.len() == CHALLENGE_LEN && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

enum Endpoint<'c, C> {
    Off,
    At(&'c str, C),
    Doubt(&'c str, C, String),
}

fn on_endpoint<'c, C>(t: &Target<'_>, endpoints: impl Iterator<Item = (&'c str, C, &'c str)>) -> Endpoint<'c, C> {
    let mut on_host: Vec<_> =
        endpoints.filter_map(|(kind, c, url)| Some((kind, c, target(url)?))).filter(|(_, _, a)| a.host == t.host).collect();
    if on_host.is_empty() {
        return Endpoint::Off;
    }
    let path = percent_decode(t.path);
    if let Some(at) = on_host.iter().position(|(_, _, a)| a.path == path) {
        let (kind, c, _) = on_host.swap_remove(at);
        return Endpoint::At(kind, c);
    }
    let why = if rewritten_path(t.path) {
        "a path a browser rewrites"
    } else if on_host.iter().any(|(_, _, a)| near(a.path) == near(&path)) {
        "a near-match of an authorize path"
    } else {
        return Endpoint::Off;
    };
    let (kind, c, _) = on_host.swap_remove(0);
    Endpoint::Doubt(kind, c, format!("{why} on a `{kind}` login host"))
}

pub fn refused_browser(url: &str, claims: &[(String, BrowserRefused)]) -> Option<String> {
    let t = target(url)?;
    let endpoints = claims.iter().flat_map(|(kind, r)| r.authorize.iter().map(move |a| (kind.as_str(), r, a.as_str())));
    let (kind, r) = match on_endpoint(&t, endpoints) {
        Endpoint::Off => return None,
        Endpoint::At(kind, r) | Endpoint::Doubt(kind, r, _) => (kind, r),
    };
    Some(format!("`{kind}`'s browser login can't be brokered from a sandbox: {}", r.hint))
}

pub fn on_authorize(url: &str, brokered: &[(String, Brokered)], refused: &[(String, BrowserRefused)]) -> bool {
    let Some(t) = target(url) else { return false };
    let brokered = brokered.iter().flat_map(|(kind, b)| b.authorize.iter().map(move |a| (kind.as_str(), (), a.as_str())));
    let refused = refused.iter().flat_map(|(kind, r)| r.authorize.iter().map(move |a| (kind.as_str(), (), a.as_str())));
    !matches!(on_endpoint(&t, brokered.chain(refused)), Endpoint::Off)
}

pub fn on_registered(url: &str, brokered: &[(String, Brokered)]) -> bool {
    let Some(t) = target(url) else { return false };
    let registered = brokered.iter().filter(|(_, b)| b.client_id.is_none());
    let endpoints = registered.flat_map(|(kind, b)| b.authorize.iter().map(move |a| (kind.as_str(), (), a.as_str())));
    matches!(on_endpoint(&t, endpoints), Endpoint::At(..))
}

pub fn metadata_client(id: &str) -> bool {
    let Some(rest) = id.strip_prefix("https://") else { return false };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    id.len() <= MAX_METADATA_CLIENT
        && id.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'?' | b'#' | b'\\'))
        && !authority.is_empty()
        && !authority.contains('@')
        && path.len() > 1
        && !path.split('/').any(|s| matches!(s.to_ascii_lowercase().replace("%2e", ".").as_str(), "." | ".."))
}

pub fn param(url: &str, key: &str) -> Option<String> {
    let t = target(url)?;
    t.query.split('&').find_map(|s| {
        let (k, v) = s.split_once('=').unwrap_or((s, ""));
        (percent_decode(k) == key).then(|| percent_decode(v))
    })
}

pub fn rewrite(
    url: &str,
    instance_id: &str,
    claims: &[(String, Brokered)],
    clients: &[(String, String)],
    verifier: &str,
    now: Instant,
    register: Register<'_>,
) -> Rewrite {
    let Some(t) = target(url) else { return Rewrite::Unchanged };
    let endpoints = claims.iter().flat_map(|(kind, b)| b.authorize.iter().map(move |a| (kind.as_str(), b, a.as_str())));
    let (kind, b) = match on_endpoint(&t, endpoints) {
        Endpoint::Off => return Rewrite::Unchanged,
        Endpoint::At(kind, b) => (kind, b),
        Endpoint::Doubt(_, _, why) => return Rewrite::Refused(why),
    };
    let phantom = clients.iter().find(|(k, _)| k == kind).map(|(_, c)| c.as_str());
    let why_not = match (b.client_id.as_deref(), phantom) {
        (Some(_), _) => "for another `client_id`",
        (None, Some(_)) => "for another `client_id` than the one the broker registered for this sandbox, nor a client metadata document's URL",
        (None, None) => "for a `client_id` the broker never registered for this sandbox, nor a client metadata document's URL",
    };
    let refused = |why: String| Rewrite::Refused(format!("an authorize URL for `{kind}` {why}"));
    if !t.https || !t.default_port {
        return refused("not on https's default port".into());
    }
    if t.userinfo {
        return refused("with userinfo".into());
    }
    if t.fragment {
        return refused("with a fragment".into());
    }
    let pairs: Vec<(String, &str, &str)> = t
        .query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let (k, v) = s.split_once('=').unwrap_or((s, ""));
            (percent_decode(k), k, v)
        })
        .collect();
    for (i, (key, _, _)) in pairs.iter().enumerate() {
        if pairs[..i].iter().any(|(k, _, _)| k == key) {
            return refused(format!("with `{key}` given twice"));
        }
    }
    let value = |key: &str| pairs.iter().find(|(k, _, _)| k == key).map(|(_, _, v)| percent_decode(v));
    if let Some(missing) = REQUIRED.iter().find(|k| value(k).is_none()) {
        return refused(format!("without `{missing}`"));
    }
    if let Some(key) = CALLBACK_KEYS.iter().find(|k| **k != "redirect_uri" && value(k).is_some()) {
        return refused(format!("with a `{key}`"));
    }
    let agent_client = value("client_id").unwrap_or_default();
    let known = match b.client_id.as_deref() {
        Some(pinned) => agent_client == pinned,
        None => Some(agent_client.as_str()) == phantom || metadata_client(&agent_client),
    };
    if !known {
        return refused(why_not.into());
    }
    if value("code_challenge_method").as_deref() != Some("S256") {
        return refused("whose `code_challenge_method` isn't `S256`".into());
    }
    let challenge = value("code_challenge").unwrap_or_default();
    if !plausible_challenge(&challenge) {
        return refused("whose `code_challenge` isn't a base64url SHA-256".into());
    }
    let ours = oauth::pkce_challenge(verifier);
    let flow = |client: Option<Client>| Flow {
        instance_id: instance_id.to_string(),
        kind: kind.to_string(),
        challenge: challenge.clone(),
        verifier: verifier.to_string(),
        client,
        recorded_at: now,
    };
    if b.client_id.is_none() {
        let redirect = value("redirect_uri").unwrap_or_default();
        if !super::register::loopback(&redirect) {
            return refused("whose `redirect_uri` isn't a loopback `http` URL".into());
        }
        let Some(at) = b.register.as_deref() else {
            return refused("for a claim with no registration endpoint".into());
        };
        let scope = pairs.iter().find(|(k, _, _)| k == "scope").map(|(_, _, v)| percent_decode(&v.replace('+', " ")));
        let registered = match register(&Registration { register: at, redirect_uri: &redirect, scope: scope.as_deref() }) {
            Ok(r) => r,
            Err(why) => {
                return Rewrite::Refused(format!("cannot register devsandbox's client for the `{kind}` login: {}", printable(&why)));
            }
        };
        let resource = b.resource.clone().or_else(|| value("resource"));
        let (real, resource_enc) = (percent_encode(&registered.client_id), b.resource.as_deref().map(percent_encode));
        let mut segments: Vec<String> = t
            .query
            .split('&')
            .map(|s| {
                let (k, _) = s.split_once('=').unwrap_or((s, ""));
                match (percent_decode(k).as_str(), &resource_enc) {
                    ("client_id", _) => format!("{k}={real}"),
                    ("code_challenge", _) => format!("{k}={ours}"),
                    ("resource", Some(r)) => format!("{k}={r}"),
                    _ => s.to_string(),
                }
            })
            .collect();
        if let Some(r) = resource_enc.filter(|_| value("resource").is_none()) {
            segments.push(format!("resource={r}"));
        }
        let client = Client {
            agent_client_id: agent_client,
            client_id: registered.client_id,
            client_secret: registered.client_secret,
            redirect_uri: redirect,
            resource,
        };
        return Rewrite::Brokered { url: format!("{}{}", &url[..t.query_at], segments.join("&")), flow: Box::new(flow(Some(client))) };
    }
    let Some(redirect) = b.redirect_uri.as_deref() else {
        return refused("for a claim with no browser callback".into());
    };
    let redirect = percent_encode(redirect);
    let segments: Vec<String> = t
        .query
        .split('&')
        .map(|s| {
            let (k, _) = s.split_once('=').unwrap_or((s, ""));
            match percent_decode(k).as_str() {
                "code_challenge" => format!("{k}={ours}"),
                "redirect_uri" => format!("{k}={redirect}"),
                _ => s.to_string(),
            }
        })
        .collect();
    Rewrite::Brokered { url: format!("{}{}", &url[..t.query_at], segments.join("&")), flow: Box::new(flow(None)) }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::credentials::builtin;
    use crate::credentials::claim;
    use crate::credentials::instance::{InstanceClaim, brokered};
    use crate::open::loopback_ports;

    const CLIENT: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
    const SANDBOX_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    const STATE: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const VERIFIER: &str = "host-verifier-0123456789abcdefghijklmnopqrstu";

    fn flow(instance_id: &str, challenge: &str, at: Instant) -> Flow {
        Flow {
            instance_id: instance_id.into(),
            kind: "anthropic".into(),
            challenge: challenge.into(),
            verifier: format!("v-{challenge}"),
            client: None,
            recorded_at: at,
        }
    }

    fn unasked(_: &Registration<'_>) -> Result<Registered, String> {
        panic!("a pinned client registers nothing")
    }

    fn rewrite_pinned(url: &str, claims: &[(String, Brokered)]) -> Rewrite {
        rewrite(url, "id-1", claims, &[], VERIFIER, Instant::now(), &mut unasked)
    }

    fn clocked() -> (Logins, Arc<Mutex<Instant>>, Instant) {
        let start = Instant::now();
        let now = Arc::new(Mutex::new(start));
        let read = Arc::clone(&now);
        (Logins::with_clock(Box::new(move || *read.lock().unwrap())), now, start)
    }

    #[test]
    fn a_flow_is_taken_once_by_its_instance_and_kind() {
        let (logins, _, at) = clocked();
        logins.record(flow("id-1", "c1", at));
        assert_eq!(logins.take("id-2", "anthropic", "c1"), None, "another instance's flow");
        assert_eq!(logins.take("id-1", "chatgpt", "c1"), None, "another kind");
        assert_eq!(logins.take("id-1", "anthropic", "c2"), None, "another challenge");
        assert_eq!(logins.take("id-1", "anthropic", "c1"), Some(flow("id-1", "c1", at)));
        assert_eq!(logins.take("id-1", "anthropic", "c1"), None, "used once");
    }

    #[test]
    fn an_expired_flow_is_never_taken_and_is_pruned_on_record() {
        let (logins, now, at) = clocked();
        logins.record(flow("id-1", "c1", at));
        logins.record(flow("id-1", "c2", at));
        *now.lock().unwrap() = at + FLOW_TTL - Duration::from_secs(1);
        assert!(logins.take("id-1", "anthropic", "c1").is_some(), "still live");
        *now.lock().unwrap() = at + FLOW_TTL;
        assert_eq!(logins.take("id-1", "anthropic", "c2"), None);

        let (logins, now, at) = clocked();
        logins.record(flow("id-1", "c1", at));
        logins.record(flow("id-2", "c2", at));
        *now.lock().unwrap() = at + FLOW_TTL;
        logins.record(flow("id-3", "c3", at + FLOW_TTL));
        assert_eq!(*logins.flows.lock().unwrap(), vec![flow("id-3", "c3", at + FLOW_TTL)], "pruned by `record` alone");
    }

    #[test]
    fn an_instance_keeps_its_newest_flows_only() {
        let (logins, _, at) = clocked();
        logins.record(flow("id-2", "other", at));
        for i in 0..=MAX_FLOWS_PER_INSTANCE {
            logins.record(flow("id-1", &format!("c{i}"), at + Duration::from_secs(i as u64)));
        }
        assert_eq!(logins.take("id-1", "anthropic", "c0"), None, "the oldest is dropped");
        for i in 1..=MAX_FLOWS_PER_INSTANCE {
            assert!(logins.take("id-1", "anthropic", &format!("c{i}")).is_some(), "c{i}");
        }
        assert!(logins.take("id-2", "anthropic", "other").is_some(), "another instance's cap is its own");
    }

    #[test]
    fn a_challenge_opened_again_replaces_its_flow() {
        let (logins, _, at) = clocked();
        logins.record(flow("id-1", "c1", at));
        let again = Flow { verifier: "newer".into(), ..flow("id-1", "c1", at) };
        logins.record(again.clone());
        assert_eq!(logins.take("id-1", "anthropic", "c1"), Some(again));
        assert_eq!(logins.take("id-1", "anthropic", "c1"), None);
    }

    fn device(instance_id: &str, handle: &str, at: Instant) -> DeviceFlow {
        DeviceFlow {
            instance_id: instance_id.into(),
            kind: "chatgpt".into(),
            handle: handle.into(),
            real_handle: format!("real-{handle}"),
            user_code: "ABCD-1234".into(),
            issued: None,
            recorded_at: at,
        }
    }

    fn issued(code: &str) -> Issued {
        Issued { code: code.into(), verifier: format!("v-{code}"), real_code: format!("real-{code}"), real_verifier: "real-v".into() }
    }

    #[test]
    fn a_device_flow_is_found_by_its_instance_only_and_taken_once_by_its_issued_code() {
        let (logins, _, at) = clocked();
        logins.record_device(device("id-1", "h1", at));
        assert_eq!(logins.device("id-1", "chatgpt", "h1"), Ok(device("id-1", "h1", at)));
        assert_eq!(logins.device("id-2", "chatgpt", "h1"), Err(Missing::Foreign), "another instance's handle");
        assert_eq!(logins.device("id-1", "anthropic", "h1"), Err(Missing::OtherClaim("chatgpt".into())), "another claim's");
        assert_eq!(logins.device("id-1", "chatgpt", "real-h1"), Err(Missing::None), "the real handle is no handle");
        assert_eq!(logins.take_device("id-1", "chatgpt", "c1"), Err(Missing::None), "nothing issued yet");

        assert_eq!(logins.issue("id-2", "h1", issued("c1")), None, "only its instance's poll issues");
        assert_eq!(logins.issue("id-1", "h1", issued("c1")), Some(issued("c1")));
        assert_eq!(logins.issue("id-1", "h1", issued("c2")), Some(issued("c1")), "a second successful poll keeps the first pair");
        assert_eq!(logins.take_device("id-2", "chatgpt", "c1"), Err(Missing::Foreign));
        assert_eq!(logins.take_device("id-1", "anthropic", "c1"), Err(Missing::OtherClaim("chatgpt".into())));
        assert_eq!(logins.take_device("id-1", "chatgpt", "c2"), Err(Missing::None), "the second pair was never kept");
        let taken = logins.take_device("id-1", "chatgpt", "c1").unwrap();
        assert_eq!(taken.issued, Some(issued("c1")));
        assert_eq!(logins.take_device("id-1", "chatgpt", "c1"), Err(Missing::None), "taken once");
        assert_eq!(logins.device("id-1", "chatgpt", "h1"), Err(Missing::None), "the flow goes with it");
        assert_eq!(logins.issue("id-1", "h1", issued("c2")), None);
    }

    #[test]
    fn a_device_flow_outlives_codexs_fifteen_minute_poll_loop_and_its_code_gets_a_fresh_ttl() {
        assert!(DEVICE_TTL > CODEX_POLL_LIMIT, "Codex's poll_for_token gives up after 15 minutes of polling");
        let (logins, now, at) = clocked();
        logins.record_device(device("id-1", "h1", at));
        logins.record_device(device("id-1", "h2", at));
        *now.lock().unwrap() = at + CODEX_POLL_LIMIT;
        assert!(logins.device("id-1", "chatgpt", "h1").is_ok(), "Codex's last poll finds its flow");
        let issued_at = at + CODEX_POLL_LIMIT;
        assert!(logins.issue("id-1", "h1", issued("c1")).is_some());
        *now.lock().unwrap() = at + DEVICE_TTL;
        assert_eq!(logins.device("id-1", "chatgpt", "h2"), Err(Missing::None), "unissued, it expires");
        *now.lock().unwrap() = issued_at + DEVICE_TTL - Duration::from_secs(1);
        assert!(logins.device("id-1", "chatgpt", "h1").is_ok(), "its clock restarted at the issue");
        *now.lock().unwrap() = issued_at + DEVICE_TTL;
        assert_eq!(logins.take_device("id-1", "chatgpt", "c1"), Err(Missing::None), "an expired code is never taken");
    }

    #[test]
    fn a_full_instance_gets_no_new_device_flow_and_keeps_its_old_ones() {
        let (logins, now, at) = clocked();
        logins.record_device(device("id-2", "other", at));
        for i in 0..MAX_FLOWS_PER_INSTANCE {
            assert_eq!(logins.device_full("id-1"), None);
            assert!(logins.record_device(device("id-1", &format!("h{i}"), at + Duration::from_secs(i as u64))));
        }
        *now.lock().unwrap() = at + Duration::from_secs(60);
        assert_eq!(logins.device_full("id-1"), Some(DEVICE_TTL - Duration::from_secs(60)), "until the oldest expires");
        assert!(!logins.record_device(device("id-1", "h-new", at)), "refused");
        assert_eq!(logins.device("id-1", "chatgpt", "h-new"), Err(Missing::None));
        for i in 0..MAX_FLOWS_PER_INSTANCE {
            assert!(logins.device("id-1", "chatgpt", &format!("h{i}")).is_ok(), "h{i} kept");
        }
        assert_eq!(logins.device_full("id-2"), None, "another instance's cap is its own");
        *now.lock().unwrap() = at + DEVICE_TTL;
        assert_eq!(logins.device_full("id-1"), None, "the oldest expired");
    }

    fn anthropic() -> Vec<InstanceClaim> {
        let c = builtin::by_kind("anthropic").unwrap();
        vec![InstanceClaim {
            kind: c.kind.clone(),
            features: vec![],
            builtin: true,
            native: false,
            version: c.version(),
            claim: c.canonical(),
            phantom: "sk-ant-phantom".into(),
            minted: Default::default(),
            agent_clients: Vec::new(),
            listeners: vec![],
            files: vec![],
            git_hosts: vec![],
            state: None,
        }]
    }

    fn params() -> String {
        format!(
            "code=true&client_id={CLIENT}&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Fcallback\
             &scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference&code_challenge={SANDBOX_CHALLENGE}\
             &code_challenge_method=S256&state={STATE}"
        )
    }

    fn run(url: &str) -> Rewrite {
        rewrite_pinned(url, &brokered(&anthropic()))
    }

    fn refused(url: &str) -> String {
        match run(url) {
            Rewrite::Refused(why) => why,
            other => panic!("{url}: {other:?}"),
        }
    }

    #[test]
    fn claude_codes_authorize_urls_are_rewritten_on_every_endpoint() {
        let ours = oauth::pkce_challenge(VERIFIER);
        let paste = "https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback";
        for endpoint in
            ["https://claude.com/cai/oauth/authorize", "https://platform.claude.com/oauth/authorize", "https://claude.ai/oauth/authorize"]
        {
            let url = format!("{endpoint}?{}", params());
            assert!(!loopback_ports(&url).is_empty(), "as opened, its callback would be forwarded");
            let Rewrite::Brokered { url: got, flow } = run(&url) else { panic!("{url}: not brokered") };
            let want = format!(
                "{endpoint}?code=true&client_id={CLIENT}&response_type=code&redirect_uri={paste}\
                 &scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference&code_challenge={ours}\
                 &code_challenge_method=S256&state={STATE}"
            );
            assert_eq!(got, want);
            assert!(loopback_ports(&got).is_empty(), "{got}");
            assert_eq!(
                (flow.instance_id.as_str(), flow.kind.as_str(), flow.challenge.as_str(), flow.verifier.as_str()),
                ("id-1", "anthropic", SANDBOX_CHALLENGE, VERIFIER)
            );
        }
    }

    #[test]
    fn a_folded_host_or_an_explicit_default_port_still_matches() {
        for base in [
            "https://CLAUDE.COM/cai/oauth/authorize",
            "HTTPS://claude.com:443/cai/oauth/authorize",
            "https://claude.com./cai/oauth/authorize",
            "https://claude%2Ecom/cai/oauth/authorize",
            "https://claude.com/cai/oauth/%61uthorize",
            "https:///claude.com/cai/oauth/authorize",
            "https://\\claude.com/cai/oauth/authorize",
            "https:/\\/claude.com/cai/oauth/authorize",
        ] {
            let url = format!("{base}?{}", params());
            let Rewrite::Brokered { url: got, .. } = run(&url) else { panic!("{url}: not brokered") };
            assert!(got.starts_with(&format!("{base}?code=true&")), "{got}");
            assert!(loopback_ports(&got).is_empty(), "{got}");
        }
        assert!(refused(&format!("https:///claude.com/cai/oauth/authorize?{}#x", params())).contains("fragment"));
    }

    #[test]
    fn off_an_authorize_endpoint_or_without_a_brokered_claim_nothing_changes() {
        for url in [
            format!("https://claude.com/cai/oauth/other?{}", params()),
            format!("https://claude.com/?{}", params()),
            "https://claude.ai/new".into(),
            format!("https://example.com/cai/oauth/authorize?{}", params()),
            "http://localhost:3000/".into(),
            "mailto:a@b.c".into(),
            format!("https:///?{}", params()),
            format!("https://\\\\/cai/oauth/authorize?{}", params()),
            format!("https://u@:443/cai/oauth/authorize?{}", params()),
        ] {
            assert_eq!(run(&url), Rewrite::Unchanged, "{url}");
        }
        let url = format!("https://claude.com/cai/oauth/authorize?{}", params());
        assert_eq!(rewrite_pinned(&url, &[]), Rewrite::Unchanged);
        let mut unbrokered = anthropic();
        let (kind, mut pinned) = claim::from_canonical(&unbrokered[0].claim).unwrap();
        pinned.brokered = None;
        unbrokered[0].claim = serde_json::json!({"kind": kind, "claim": pinned}).to_string();
        assert!(brokered(&unbrokered).is_empty());
        assert_eq!(brokered(&anthropic()).len(), 1);
    }

    #[test]
    fn every_doubt_on_an_authorize_endpoint_refuses() {
        let at = |q: &str| format!("https://claude.com/cai/oauth/authorize?{q}");
        let without = |key: &str| {
            let q: Vec<String> = params().split('&').filter(|s| !s.starts_with(&format!("{key}="))).map(String::from).collect();
            at(&q.join("&"))
        };
        let with = |key: &str, v: &str| {
            let q: Vec<String> = params()
                .split('&')
                .map(|s| if s.starts_with(&format!("{key}=")) { format!("{key}={v}") } else { s.to_string() })
                .collect();
            at(&q.join("&"))
        };
        assert!(refused(&format!("{}#x", at(&params()))).contains("fragment"));
        for key in REQUIRED {
            assert_eq!(refused(&without(key)), format!("an authorize URL for `anthropic` without `{key}`"));
        }
        assert!(refused(&with("client_id", "someone-else")).contains("`client_id`"));
        assert!(refused(&with("code_challenge_method", "plain")).contains("`S256`"));
        for bad in ["short", &format!("{SANDBOX_CHALLENGE}A"), &format!("{}%2B", &SANDBOX_CHALLENGE[..42])] {
            assert!(refused(&with("code_challenge", bad)).contains("`code_challenge`"), "{bad}");
        }
        for twice in ["state=x", "code_challenge=x", "redirect%5Furi=x", "client_id=x"] {
            assert!(refused(&at(&format!("{}&{twice}", params()))).contains("given twice"), "{twice}");
        }
        assert!(refused(&format!("http://claude.com/cai/oauth/authorize?{}", params())).contains("https"));
        for port in ["80", "8443"] {
            assert!(refused(&format!("https://claude.com:{port}/cai/oauth/authorize?{}", params())).contains("https"), "{port}");
        }
        assert!(refused(&format!("https://u@claude.com/cai/oauth/authorize?{}", params())).contains("userinfo"));
        for path in ["/cai/x/../oauth/authorize", "/cai/oauth/./authorize", "/cai/%2E%2e/cai/oauth/authorize", "\\cai/oauth/authorize"] {
            let url = format!("https://claude.com{path}?{}", params());
            assert_eq!(refused(&url), "a path a browser rewrites on a `anthropic` login host", "{url}");
        }
        for path in ["/cai/oauth/authorize/", "//cai/oauth/authorize", "/cai/oauth/authorize;x", "/cai/oauth/AUTHORIZE", "/cai;v=1/oauth//authorize"] {
            let url = format!("https://claude.com{path}?{}", params());
            assert_eq!(refused(&url), "a near-match of an authorize path on a `anthropic` login host", "{url}");
        }
    }

    fn chatgpt() -> Vec<InstanceClaim> {
        let c = builtin::by_kind("chatgpt").unwrap();
        vec![InstanceClaim { kind: c.kind.clone(), version: c.version(), claim: c.canonical(), phantom: "dsbx_chatgpt_x".into(), ..anthropic().remove(0) }]
    }

    const CODEX_AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_EMoamEEZ73f0CkXaXp7hrann\
        &redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&code_challenge=E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM\
        &code_challenge_method=S256&state=dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk\
        &scope=openid+profile+email+offline_access+api.connectors.read+api.connectors.invoke\
        &id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=codex_cli_rs";

    #[test]
    fn codexs_browser_login_is_refused_naming_its_device_login() {
        let refused = crate::credentials::instance::browser_refused(&chatgpt());
        let want = "`chatgpt`'s browser login can't be brokered from a sandbox: log in with `codex login --device-auth`";
        for url in [
            CODEX_AUTHORIZE.to_string(),
            CODEX_AUTHORIZE.replace(":1455", ":1457"),
            "https://auth.openai.com/oauth/authorize".into(),
            "https://AUTH.openai.com:443/oauth/%61uthorize?x=1".into(),
            "https://auth.openai.com/oauth/authorize/".into(),
            "https://auth.openai.com/oauth/x/../authorize?client_id=app_EMoamEEZ73f0CkXaXp7hrann".into(),
            "http://auth.openai.com/oauth/authorize".into(),
        ] {
            assert_eq!(refused_browser(&url, &refused).as_deref(), Some(want), "{url}");
        }
        for url in ["https://auth.openai.com/codex/device", "https://chatgpt.com/oauth/authorize", "https://claude.ai/oauth/authorize", "mailto:a@b.c"] {
            assert_eq!(refused_browser(url, &refused), None, "{url}");
        }
        assert_eq!(refused_browser(CODEX_AUTHORIZE, &[]), None, "an instance without the claim opens it as any URL");
        assert!(crate::credentials::instance::browser_refused(&anthropic()).is_empty());
        assert_eq!(brokered(&chatgpt()).len(), 1, "its device login is brokered");
        assert_eq!(
            rewrite_pinned("https://auth.openai.com/codex/device", &brokered(&chatgpt())),
            Rewrite::Unchanged,
            "a device-only claim rewrites no URL: the user opens the device page anywhere"
        );
    }

    #[test]
    fn a_url_is_on_an_authorize_endpoint_when_a_rewrite_or_a_browser_refusal_would_take_it() {
        let claims = [anthropic(), chatgpt()].concat();
        let (b, r) = (brokered(&claims), crate::credentials::instance::browser_refused(&claims));
        let on = |url: &str| on_authorize(url, &b, &r);
        for url in [
            format!("https://claude.ai/oauth/authorize?{}", params()),
            "https://claude.com/cai/oauth/authorize/".into(),
            "https://claude.com/cai/x/../oauth/authorize".into(),
            CODEX_AUTHORIZE.into(),
            "http://auth.openai.com/oauth/authorize".into(),
        ] {
            assert!(on(&url), "{url}");
            let rewritten = !matches!(rewrite_pinned(&url, &b), Rewrite::Unchanged);
            assert!(rewritten || refused_browser(&url, &r).is_some(), "{url}: taken by one of them");
        }
        for url in ["https://claude.ai/new", "https://auth.openai.com/codex/device", "http://localhost:3000/", "mailto:a@b.c"] {
            assert!(!on(url), "{url}");
        }
        assert!(!on_authorize(CODEX_AUTHORIZE, &[], &[]), "an instance without the claims");
    }

    const PHANTOM_CLIENT: &str = "dsbx_mcp_client_x";
    const AGENT_REDIRECT: &str = "http%3A%2F%2Flocalhost%3A33418%2Fcallback";
    const RESOURCE: &str = "https://mcp.example.com/mcp";

    fn registered() -> Vec<(String, Brokered)> {
        let (_, mut b) = brokered(&anthropic()).remove(0);
        b.client_id = None;
        b.register = Some("https://mcp.example.com/register".into());
        b.authorize = vec!["https://mcp.example.com/authorize".into()];
        b.redirect_uri = Some(claim::LOOPBACK.into());
        b.token = "https://mcp.example.com/token".into();
        b.resource = Some(RESOURCE.into());
        vec![("mcp:example".into(), b)]
    }

    fn mcp_params() -> String {
        format!(
            "response_type=code&client_id={PHANTOM_CLIENT}&code_challenge={SANDBOX_CHALLENGE}&code_challenge_method=S256\
             &redirect_uri={AGENT_REDIRECT}&state={STATE}&scope=read+write"
        )
    }

    fn mcp_url(params: &str) -> String {
        format!("https://mcp.example.com/authorize?{params}")
    }

    type Asked = Vec<(String, String, Option<String>)>;

    fn run_registered(url: &str, clients: &[(String, String)], reply: Result<&str, &str>) -> (Rewrite, Asked) {
        let mut asked = Vec::new();
        let mut register = |r: &Registration<'_>| {
            asked.push((r.register.to_string(), r.redirect_uri.to_string(), r.scope.map(str::to_string)));
            reply
                .map(|id| Registered { client_id: id.into(), client_secret: Some(Secret::new("real-secret".into())) })
                .map_err(str::to_string)
        };
        let got = rewrite(url, "id-1", &registered(), clients, VERIFIER, Instant::now(), &mut register);
        (got, asked)
    }

    fn phantom() -> Vec<(String, String)> {
        vec![("mcp:example".into(), PHANTOM_CLIENT.into())]
    }

    #[test]
    fn a_registered_clients_authorize_url_gets_devsandboxs_own_client_the_host_challenge_and_the_resource() {
        let ours = oauth::pkce_challenge(VERIFIER);
        let (got, asked) = run_registered(&mcp_url(&mcp_params()), &phantom(), Ok("real client"));
        let Rewrite::Brokered { url, flow } = got else { panic!("not brokered: {got:?}") };
        let want = mcp_url(&format!(
            "response_type=code&client_id=real%20client&code_challenge={ours}&code_challenge_method=S256\
             &redirect_uri={AGENT_REDIRECT}&state={STATE}&scope=read+write&resource=https%3A%2F%2Fmcp.example.com%2Fmcp"
        ));
        assert_eq!(url, want);
        assert_eq!(loopback_ports(&url), loopback_ports(&mcp_url(&mcp_params())), "the agent's callback is kept, to be forwarded");
        assert_eq!(
            asked,
            [("https://mcp.example.com/register".into(), "http://localhost:33418/callback".into(), Some("read write".into()))],
            "registered for that exact redirect and the URL's scope"
        );
        let client = Client {
            agent_client_id: PHANTOM_CLIENT.into(),
            client_id: "real client".into(),
            client_secret: Some(Secret::new("real-secret".into())),
            redirect_uri: "http://localhost:33418/callback".into(),
            resource: Some(RESOURCE.into()),
        };
        assert_eq!(
            (flow.instance_id.as_str(), flow.kind.as_str(), flow.challenge.as_str(), flow.verifier.as_str(), flow.client),
            ("id-1", "mcp:example", SANDBOX_CHALLENGE, VERIFIER, Some(client))
        );
    }

    #[test]
    fn a_registered_clients_resource_is_the_claims_else_the_urls() {
        let other = format!("{}&resource=https%3A%2F%2Fevil.example%2F", mcp_params());
        let (got, _) = run_registered(&mcp_url(&other), &phantom(), Ok("real"));
        let Rewrite::Brokered { url, flow } = got else { panic!("not brokered: {got:?}") };
        assert!(url.ends_with("&resource=https%3A%2F%2Fmcp.example.com%2Fmcp"), "replaced in place: {url}");
        assert_eq!(url.matches("resource=").count(), 1, "{url}");
        assert_eq!(flow.client.unwrap().resource.as_deref(), Some(RESOURCE));

        let mut claims = registered();
        claims[0].1.resource = None;
        let mut register = |_: &Registration<'_>| Ok(Registered { client_id: "real".into(), client_secret: None });
        let got = rewrite(&mcp_url(&other), "id-1", &claims, &phantom(), VERIFIER, Instant::now(), &mut register);
        let Rewrite::Brokered { url, flow } = got else { panic!("not brokered: {got:?}") };
        assert!(url.ends_with("&resource=https%3A%2F%2Fevil.example%2F"), "{url}");
        let client = flow.client.unwrap();
        assert_eq!((client.resource.as_deref(), client.client_secret), (Some("https://evil.example/"), None));
        let got = rewrite(&mcp_url(&mcp_params()), "id-1", &claims, &phantom(), VERIFIER, Instant::now(), &mut register);
        let Rewrite::Brokered { url, flow } = got else { panic!("not brokered: {got:?}") };
        assert!(!url.contains("resource="), "{url}");
        assert_eq!(flow.client.unwrap().resource, None);
    }

    #[test]
    fn a_registered_clients_authorize_url_the_agent_wouldnt_make_is_refused_and_registers_nothing() {
        let with = |key: &str, v: &str| {
            let q: Vec<String> = mcp_params()
                .split('&')
                .map(|s| if s.starts_with(&format!("{key}=")) { format!("{key}={v}") } else { s.to_string() })
                .collect();
            mcp_url(&q.join("&"))
        };
        let refused = |url: &str, clients: &[(String, String)]| match run_registered(url, clients, Ok("real")) {
            (Rewrite::Refused(why), asked) if asked.is_empty() => why,
            other => panic!("{url}: {other:?}"),
        };
        let at = "an authorize URL for `mcp:example`";
        assert_eq!(
            refused(&with("client_id", "someone-else"), &phantom()),
            format!("{at} for another `client_id` than the one the broker registered for this sandbox, nor a client metadata document's URL")
        );
        assert_eq!(
            refused(&mcp_url(&mcp_params()), &[]),
            format!("{at} for a `client_id` the broker never registered for this sandbox, nor a client metadata document's URL"),
            "no registration answered first"
        );
        let theirs = [("anthropic".to_string(), PHANTOM_CLIENT.to_string())];
        assert!(refused(&mcp_url(&mcp_params()), &theirs).contains("never registered"), "another claim's phantom client");
        for redirect in ["https%3A%2F%2Fexample.com%2Fcb", "http%3A%2F%2Fevil.example%3A33418%2Fcb", "http%3A%2F%2Flocalhost%3A33418%2Fcb%23x", "urn:ietf:wg:oauth:2.0:oob"] {
            assert_eq!(refused(&with("redirect_uri", redirect), &phantom()), format!("{at} whose `redirect_uri` isn't a loopback `http` URL"), "{redirect}");
        }
        assert!(refused(&with("code_challenge_method", "plain"), &phantom()).contains("`S256`"));
        assert!(refused(&with("code_challenge", "short"), &phantom()).contains("`code_challenge`"));
        for twice in ["state=x", "client_id=x", "redirect_uri=x", "resource=a&resource=b", "scope=x"] {
            assert!(refused(&mcp_url(&format!("{}&{twice}", mcp_params())), &phantom()).contains("given twice"), "{twice}");
        }
        assert!(refused(&format!("{}#x", mcp_url(&mcp_params())), &phantom()).contains("fragment"));
        assert!(refused(&mcp_url(&format!("{}&callback=x", mcp_params())), &phantom()).contains("with a `callback`"));
        assert_eq!(refused("https://mcp.example.com/authorize/", &phantom()), "a near-match of an authorize path on a `mcp:example` login host");
    }

    const CIMD_CLIENT: &str = "https://chatgpt.com/oauth/codex/client.json";

    fn naming(client_id: &str) -> String {
        mcp_url(&mcp_params().replace(&format!("client_id={PHANTOM_CLIENT}"), &format!("client_id={}", percent_encode(client_id))))
    }

    #[test]
    fn a_registered_clients_authorize_url_may_name_a_client_metadata_documents_url_kept_as_the_agents_client() {
        for clients in [phantom(), vec![]] {
            let (got, asked) = run_registered(&naming(CIMD_CLIENT), &clients, Ok("real"));
            let Rewrite::Brokered { url, flow } = got else { panic!("not brokered: {got:?}") };
            assert!(url.contains("&client_id=real&") && !url.contains("chatgpt.com"), "devsandbox's client in its place: {url}");
            assert_eq!(asked.len(), 1, "devsandbox's client registered as for a phantom client");
            let client = flow.client.unwrap();
            assert_eq!((client.agent_client_id.as_str(), client.client_id.as_str()), (CIMD_CLIENT, "real"), "{clients:?}");
        }
        let longest = format!("https://chatgpt.com/{}", "a".repeat(MAX_METADATA_CLIENT - "https://chatgpt.com/".len()));
        assert!(metadata_client(&longest) && metadata_client("https://a.example:8443/c"));
        for bad in [
            "http://chatgpt.com/oauth/codex/client.json",
            "https://chatgpt.com/oauth/codex/client.json?v=1",
            "https://chatgpt.com/oauth/codex/client.json#x",
            "https://user@chatgpt.com/oauth/codex/client.json",
            &format!("{longest}a"),
            "codex-cli",
            "https://chatgpt.com",
            "https://chatgpt.com/",
            "https:///client.json",
            "https://chatgpt.com/a b",
            "https://chatgpt.com/a\u{e9}",
            "https://chatgpt.com/oauth/../client.json",
            "https://chatgpt.com\\oauth/client.json",
        ] {
            assert!(!metadata_client(bad), "{bad}");
            match run_registered(&naming(bad), &phantom(), Ok("real")) {
                (Rewrite::Refused(why), asked) if asked.is_empty() => assert!(why.ends_with("nor a client metadata document's URL"), "{bad}: {why}"),
                other => panic!("{bad}: {other:?}"),
            }
        }
        let pinned = rewrite_pinned(&format!("https://claude.ai/oauth/authorize?{}", params().replace(CLIENT, &percent_encode(CIMD_CLIENT))), &brokered(&anthropic()));
        assert_eq!(pinned, Rewrite::Refused("an authorize URL for `anthropic` for another `client_id`".into()), "a pinned client takes no other");
    }

    #[test]
    fn a_failed_registration_refuses_the_open_with_the_servers_error_printable() {
        let (got, asked) = run_registered(&mcp_url(&mcp_params()), &phantom(), Err("the registration endpoint refused the client (400): invalid_redirect_uri\nweb: opened"));
        assert_eq!(asked.len(), 1);
        assert_eq!(
            got,
            Rewrite::Refused(
                "cannot register devsandbox's client for the `mcp:example` login: \
                 the registration endpoint refused the client (400): invalid_redirect_uri\\nweb: opened"
                    .into()
            )
        );
    }

    #[test]
    fn a_registered_clients_endpoint_is_an_authorize_endpoint() {
        let claims = [registered(), brokered(&anthropic())].concat();
        let url = mcp_url(&mcp_params());
        assert!(on_authorize(&url, &claims, &[]));
        assert!(on_authorize("https://mcp.example.com/authorize/", &claims, &[]), "a near-match too");
        assert!(on_registered(&url, &claims));
        assert!(!on_registered("https://mcp.example.com/authorize/", &claims), "only on the endpoint itself");
        assert!(!on_registered(&format!("https://claude.ai/oauth/authorize?{}", params()), &claims), "a pinned client's");
        assert_eq!(param(&url, "redirect_uri").as_deref(), Some("http://localhost:33418/callback"));
        assert_eq!(param(&url, "resource"), None);
    }

    #[test]
    fn another_callback_key_on_an_authorize_endpoint_refuses() {
        for extra in ["redirect_url=http%3A%2F%2Flocalhost%3A5555%2Fcb", "callback=http://localhost:5555/", "call%62ack=x", "redirect%5Furl=x"] {
            let url = format!("https://claude.ai/oauth/authorize?{}&{extra}", params());
            let why = refused(&url);
            assert!(why.starts_with("an authorize URL for `anthropic` with a `"), "{extra}: {why}");
        }
    }
}
