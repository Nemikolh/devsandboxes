//! What an instance carries for its credential claims
//! (docs/architecture/instances/images-and-features.md, *Credential
//! claims*): per claim its phantom and those minted
//! for its other tokens (`minted`: a brokered login's, or `run`'s for a
//! phantom file naming them; kept with the phantom), the agent clients its
//! brokered logins named (`agent_clients`: public, never phantoms), its
//! loopback listeners (base-URL claims) and its phantom files, plus, with intercept
//! claims or package cache hosts, the shared proxy port and git's own
//! ([`Intercept`]), made at `run`, kept by
//! `rebuild`, saved on the `Instance` in `state.toml` and gone with it at
//! `rm`. A placed instance's claim also keeps its [`ClaimState`], as its
//! placer last sent it, and a wiring the placer didn't answer what the
//! worker's daemon sends again ([`Resend`]). Pure: `run` (`commands::run::claims`) does the I/O.
//!
//! The broker reads these per call: the bridge names the instance, its
//! claims give the phantom table ([`by_phantom`]) and each listener's
//! upstream ([`by_port`]); the claim's `version` selects the home's approved
//! copy. Which home entry serves a claim isn't kept: profiles and config
//! change, so it's resolved per call (`credentials::home::resolve`).

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::claim::{self, Claim, Mode, Wiring};
use super::jwt;
use crate::devsbd::brokerfile::{self, BrokerSpec};

pub const PORTS: RangeInclusive<u16> = 29000..=29999;

pub type Found = Vec<(String, Claim)>;

pub const NATIVE_WIRING: &str = "devsandbox";

pub fn wiring_label(label: &str, kind: &str) -> String {
    match label == NATIVE_WIRING {
        true => format!("devsandbox's `{kind}` wiring"),
        false => format!("feature `{label}`"),
    }
}

const PHANTOM_RANDOM: usize = 24;
const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BASE62_UNBIASED_BELOW: u8 = (256 / BASE62.len() * BASE62.len()) as u8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceClaim {
    pub kind: String,
    pub features: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub builtin: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native: bool,
    pub version: String,
    pub claim: String,
    pub phantom: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minted: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agent_clients: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub listeners: Vec<Listener>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<File>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub git_hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<ClaimState>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaimState {
    Granted,
    None,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resend {
    pub home: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, Vec<Template>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub feature: String,
    pub path: String,
    pub template: String,
}

pub const REFRESH_TOKEN: &str = "refresh_token";

pub const ID_TOKEN: &str = "id_token";

pub const CLIENT_ID: &str = "client_id";

pub const MAX_AGENT_CLIENTS: usize = 4;

pub fn remember_client(clients: &mut Vec<String>, client: &str) {
    clients.retain(|c| c != client);
    clients.push(client.to_string());
    let over = clients.len().saturating_sub(MAX_AGENT_CLIENTS);
    clients.drain(..over);
}

impl InstanceClaim {
    pub fn phantoms(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.phantom.as_str()).chain(self.minted.values().map(String::as_str))
    }

    pub fn minted_kind(&self, value: &str) -> Option<&str> {
        let marker = jwt::marker(value);
        self.minted.iter().find(|(_, v)| *v == marker).map(|(k, _)| k.as_str())
    }

    pub fn drop_login_files(&mut self) {
        self.files.retain(|f| !f.from_login);
    }
}

pub fn git_hosts(claims: &[InstanceClaim]) -> Vec<String> {
    claims.iter().flat_map(|c| c.git_hosts.iter().cloned()).collect()
}

pub fn brokered(claims: &[InstanceClaim]) -> Vec<(String, claim::Brokered)> {
    claims
        .iter()
        .filter_map(|c| Some((c.kind.clone(), claim::from_canonical(&c.claim).ok()?.1.brokered?)))
        .collect()
}

pub fn phantom_clients(claims: &[InstanceClaim]) -> Vec<(String, String)> {
    claims.iter().filter_map(|c| Some((c.kind.clone(), c.minted.get(CLIENT_ID)?.clone()))).collect()
}

pub fn browser_refused(claims: &[InstanceClaim]) -> Vec<(String, claim::BrowserRefused)> {
    claims
        .iter()
        .filter_map(|c| Some((c.kind.clone(), claim::from_canonical(&c.claim).ok()?.1.browser_refused?)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Listener {
    pub port: u16,
    pub upstream: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intercept {
    pub port: u16,
    pub hosts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caches: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<ProxyPort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub proxy_env: Vec<(String, String)>,
    pub bundle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

impl Intercept {
    pub fn bound_hosts(&self) -> Vec<String> {
        let git = self.git.iter().flat_map(|g| g.hosts.iter());
        self.hosts.iter().chain(git).cloned().collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProxyPort {
    pub port: u16,
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub claims: Vec<InstanceClaim>,
    pub proxy: Option<ProxyPort>,
    pub caches: Vec<String>,
    pub git: Option<ProxyPort>,
    pub lfs: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    pub path: String,
    pub owner: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub from_login: bool,
}

pub fn by_phantom<'a>(claims: &'a [InstanceClaim], phantom: &str) -> Option<&'a InstanceClaim> {
    let marker = jwt::marker(phantom);
    claims.iter().find(|c| c.phantoms().any(|p| p == marker))
}

pub fn by_port(claims: &[InstanceClaim], port: u16) -> Option<(&InstanceClaim, &str)> {
    claims
        .iter()
        .find_map(|c| c.listeners.iter().find(|l| l.port == port).map(|l| (c, l.upstream.as_str())))
}

pub fn ports<'a>(claims: &'a [InstanceClaim], intercept: Option<&'a Intercept>) -> impl Iterator<Item = u16> + 'a {
    let proxies =
        intercept.into_iter().flat_map(|i| std::iter::once(i.port).chain(i.git.as_ref().map(|g| g.port)).chain(i.lfs));
    claims.iter().flat_map(|c| c.listeners.iter().map(|l| l.port)).chain(proxies)
}

pub fn forward_refusal(claims: &[InstanceClaim], intercept: Option<&Intercept>, key: &str, port: u16) -> Option<String> {
    if intercept.is_some_and(|i| i.port == port) {
        return Some(format!(
            "port {port} of `{key}` is its credential broker proxy port, which only the sandbox itself may reach"
        ));
    }
    if intercept.and_then(|i| i.git.as_ref()).is_some_and(|g| g.port == port) {
        return Some(format!(
            "port {port} of `{key}` is git's credential broker proxy port, which only the sandbox itself may reach"
        ));
    }
    if intercept.and_then(|i| i.lfs) == Some(port) {
        return Some(format!(
            "port {port} of `{key}` is its credential broker LFS listener, which only the sandbox itself may reach"
        ));
    }
    let (claim, _) = by_port(claims, port)?;
    Some(format!(
        "port {port} of `{key}` is its `{}` credential broker listener, which only the sandbox itself may reach",
        claim.kind
    ))
}

pub fn broker_spec(claims: &[InstanceClaim], intercept: Option<&Intercept>) -> Option<BrokerSpec> {
    if claims.is_empty() && intercept.is_none() {
        return None;
    }
    let lfs = intercept.and_then(|i| i.lfs).map(|port| brokerfile::Listener { port, mode: brokerfile::Mode::Lfs });
    let listeners = claims
        .iter()
        .flat_map(|c| &c.listeners)
        .map(|l| brokerfile::Listener {
            port: l.port,
            mode: brokerfile::Mode::BaseUrl { upstream: l.upstream.clone() },
        })
        .chain(lfs)
        .collect();
    let files = claims
        .iter()
        .flat_map(|c| c.files.iter().map(move |f| (c, f)))
        .map(|(c, f)| brokerfile::PhantomFile {
            owner: f.owner.clone(),
            path: f.path.clone(),
            phantom: c.phantom.clone(),
            content: f.content.clone(),
        })
        .collect();
    let (proxy_listeners, proxy_env) = match intercept {
        Some(i) => {
            let shared = brokerfile::ProxyListener { port: i.port, hosts: i.hosts.clone(), fallback: i.caches.clone() };
            let git = i
                .git
                .iter()
                .map(|g| brokerfile::ProxyListener { port: g.port, hosts: g.hosts.clone(), fallback: Vec::new() });
            (std::iter::once(shared).chain(git).collect(), i.proxy_env.clone())
        }
        None => (Vec::new(), Vec::new()),
    };
    let credentials = claims
        .iter()
        .flat_map(|c| c.git_hosts.iter().map(move |h| brokerfile::Credential { host: h.clone(), phantom: c.phantom.clone() }))
        .collect();
    Some(BrokerSpec { listeners, proxy_listeners, files, proxy_env, credentials })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Selected {
    pub claim: Claim,
    pub builtin: bool,
    pub wirings: Vec<(String, Wiring)>,
}

impl Selected {
    pub fn of(feature: &str, claim: Claim) -> Selected {
        let builtin = super::builtin::is_builtin(&claim.kind);
        let wiring = claim.wiring.clone();
        Selected { claim, builtin, wirings: vec![(feature.to_string(), wiring)] }
    }

    pub fn features(&self) -> Vec<String> {
        self.wirings.iter().map(|(f, _)| f.clone()).collect()
    }

    pub fn native(&self) -> bool {
        self.wirings.iter().any(|(f, _)| f == NATIVE_WIRING)
    }

    pub fn wired_by_feature(&self) -> bool {
        self.wirings.iter().any(|(f, _)| f != NATIVE_WIRING)
    }

    pub fn git_hosts(&self) -> Vec<String> {
        let mut hosts: Vec<String> = Vec::new();
        for h in self.wirings.iter().flat_map(|(_, w)| w.git.iter().flat_map(|g| &g.hosts)) {
            if !hosts.contains(h) {
                hosts.push(h.clone());
            }
        }
        hosts
    }

    pub fn ca_envs(&self) -> impl Iterator<Item = &str> {
        self.wirings.iter().filter_map(|(_, w)| w.ca.as_ref()).map(|ca| ca.env.as_str())
    }

    fn join(&mut self, feature: &str, wiring: Wiring) -> Result<()> {
        let kind = &self.claim.kind;
        for (first, w) in &self.wirings {
            let names = |w: &Wiring| -> Vec<String> {
                let ca = w.ca.iter().map(|c| c.env.clone());
                w.phantom.env.iter().cloned().chain(ca).collect()
            };
            let (first, second) = (wiring_label(first, kind), wiring_label(feature, kind));
            if let Some(name) = names(&wiring).into_iter().find(|n| names(w).contains(n)) {
                bail!("{first} and {second} both wire `{name}` for the `{kind}` claim: one sets it");
            }
            if let Some(f) = wiring.phantom.files.iter().find(|f| w.phantom.files.iter().any(|o| o.path == f.path)) {
                bail!("{first} and {second} both write `{}` for the `{kind}` claim: one writes it", f.path);
            }
        }
        self.wirings.push((feature.to_string(), wiring));
        Ok(())
    }
}

#[cfg(test)]
pub(crate) fn sel(found: &[(String, Claim)]) -> Vec<Selected> {
    found.iter().map(|(f, c)| Selected::of(f, c.clone())).collect()
}

pub fn select(found: Found) -> Result<Vec<Selected>> {
    let mut out: Vec<Selected> = Vec::new();
    let mut intercepted: BTreeMap<String, String> = BTreeMap::new();
    for (feature, claim) in found {
        let label = wiring_label(&feature, &claim.kind);
        if let Some(same) = out.iter_mut().find(|s| s.claim.kind == claim.kind) {
            if !same.builtin {
                let first = &same.wirings[0].0;
                bail!(
                    "features `{first}` and `{feature}` both claim the `{}` credential: one feature per sandbox may",
                    claim.kind
                );
            }
            same.join(&feature, claim.wiring)?;
            continue;
        }
        if claim.pinned.mode == Mode::Intercept {
            for u in &claim.pinned.upstreams {
                if let Some(first) = intercepted.insert(u.host.clone(), label.clone()) {
                    bail!("{first} and {label} both intercept `{}`: one intercept claim per upstream in a sandbox", u.host);
                }
            }
        }
        out.push(Selected::of(&feature, claim));
    }
    Ok(out)
}

pub fn phantom_head(claim: &Claim) -> String {
    head(claim.pinned.prefix.as_ref().or(claim.wiring.phantom.prefix.as_ref()), &claim.kind)
}

fn head(prefix: Option<&String>, kind: &str) -> String {
    match prefix {
        Some(prefix) => prefix.clone(),
        None => format!("dsbx_{}_", kind.replace(':', "_")),
    }
}

pub fn mint_phantom(claim: &Claim) -> Result<String> {
    Ok(format!("{}{}", phantom_head(claim), random_base62(PHANTOM_RANDOM)?))
}

pub fn mint_brokered(kind: &str, prefix: Option<&String>) -> Result<String> {
    Ok(format!("{}{}", head(prefix, kind), random_base62(PHANTOM_RANDOM)?))
}

pub fn looks_like_phantom(value: &str, heads: &[String], known: &[String]) -> bool {
    let value = jwt::marker(value);
    let minted = |head: &str| minted_by(head, value);
    let builtin = super::builtin::all().iter().filter_map(|c| c.pinned.prefix.as_deref()).any(|p| value.starts_with(p));
    let default = value.strip_prefix("dsbx_").and_then(|rest| rest.rsplit_once('_')).is_some_and(|(kind, _)| {
        claim::check_kind(&kind.replacen('_', ":", 1)).is_ok() && minted(&format!("dsbx_{kind}_"))
    });
    builtin || default || known.iter().any(|k| k == value) || heads.iter().any(|h| !h.is_empty() && minted(h))
}

pub fn minted_by(head: &str, value: &str) -> bool {
    value.strip_prefix(head).is_some_and(|random| random.len() == PHANTOM_RANDOM && random.bytes().all(|b| BASE62.contains(&b)))
}

pub fn mint_incarnation() -> Result<String> {
    random_base62(PHANTOM_RANDOM)
}

pub(crate) fn random_base62(len: usize) -> Result<String> {
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    while out.len() < len {
        getrandom::fill(&mut buf).map_err(|e| anyhow::anyhow!("cannot read the OS random source: {e}"))?;
        for b in buf.iter().filter(|&&b| b < BASE62_UNBIASED_BELOW) {
            if out.len() == len {
                break;
            }
            out.push(BASE62[(b % BASE62.len() as u8) as usize] as char);
        }
    }
    Ok(out)
}

pub fn plan(
    selected: &[Selected],
    prior: &[InstanceClaim],
    prior_port: Option<u16>,
    prior_git_port: Option<u16>,
    prior_lfs_port: Option<u16>,
    cache_hosts: &[String],
    mut mint: impl FnMut(&Claim) -> Result<String>,
) -> Result<Planned> {
    let mut taken: BTreeSet<u16> = BTreeSet::new();
    let mut out = Vec::new();
    for s in selected {
        let claim = &s.claim;
        let before = prior.iter().find(|p| p.kind == claim.kind);
        let head = phantom_head(claim);
        let (phantom, minted, agent_clients) = match before.filter(|p| p.phantom.starts_with(&head)) {
            Some(p) => {
                let minted = p.minted.iter().filter(|(_, v)| v.starts_with(&head)).map(|(k, v)| (k.clone(), v.clone()));
                (p.phantom.clone(), minted.collect(), p.agent_clients.clone())
            }
            None => (mint(claim)?, BTreeMap::new(), Vec::new()),
        };
        let listened = if claim.pinned.mode == Mode::BaseUrl { claim.pinned.upstreams.as_slice() } else { &[] };
        let listeners = listened
            .iter()
            .map(|u| {
                let kept = before.and_then(|p| p.listeners.iter().find(|l| l.upstream == u.host)).map(|l| l.port);
                let port = kept.filter(|p| taken.insert(*p)).unwrap_or(0);
                Listener { port, upstream: u.host.clone() }
            })
            .collect();
        out.push(InstanceClaim {
            kind: claim.kind.clone(),
            features: s.features(),
            builtin: s.builtin,
            native: s.native(),
            version: claim.version(),
            claim: claim.canonical(),
            phantom,
            minted,
            agent_clients,
            listeners,
            files: Vec::new(),
            git_hosts: s.git_hosts(),
            state: None,
        });
    }
    let intercepting: Vec<&Selected> = selected.iter().filter(|s| s.claim.pinned.mode == Mode::Intercept).collect();
    let mut hosts: BTreeSet<String> = intercepting
        .iter()
        .flat_map(|s| {
            let git = s.git_hosts();
            s.claim.pinned.upstreams.iter().filter(move |u| !git.contains(&u.host)).map(|u| u.host.clone())
        })
        .collect();
    let git_hosts: BTreeSet<String> = intercepting.iter().flat_map(|s| s.git_hosts()).collect();
    let claimed = |h: &String| intercepting.iter().any(|s| s.claim.pinned.upstreams.iter().any(|u| u.host == *h));
    let caches: BTreeSet<String> = cache_hosts.iter().filter(|h| !claimed(h)).cloned().collect();
    hosts.extend(caches.iter().cloned());
    let shared = !intercepting.is_empty() || !caches.is_empty();
    let kept_port = prior_port.filter(|p| shared && PORTS.contains(p) && taken.insert(*p));
    let kept_git = prior_git_port.filter(|p| !git_hosts.is_empty() && PORTS.contains(p) && taken.insert(*p));
    let lfs_wanted = intercepting.iter().any(|s| s.claim.pinned.lfs.is_some());
    let kept_lfs = prior_lfs_port.filter(|p| lfs_wanted && PORTS.contains(p) && taken.insert(*p));
    let mut free = || -> Result<u16> {
        let port = PORTS.clone().find(|p| !taken.contains(p)).context("out of credential broker ports")?;
        taken.insert(port);
        Ok(port)
    };
    for l in out.iter_mut().flat_map(|c| c.listeners.iter_mut()).filter(|l| l.port == 0) {
        l.port = free()?;
    }
    let proxy = match (shared, kept_port) {
        (false, _) => None,
        (true, Some(port)) => Some(ProxyPort { port, hosts: hosts.into_iter().collect() }),
        (true, None) => Some(ProxyPort { port: free()?, hosts: hosts.into_iter().collect() }),
    };
    let git = match (git_hosts.is_empty(), kept_git) {
        (true, _) => None,
        (false, Some(port)) => Some(ProxyPort { port, hosts: git_hosts.into_iter().collect() }),
        (false, None) => Some(ProxyPort { port: free()?, hosts: git_hosts.into_iter().collect() }),
    };
    let lfs = match (lfs_wanted, kept_lfs) {
        (false, _) => None,
        (true, Some(port)) => Some(port),
        (true, None) => Some(free()?),
    };
    Ok(Planned { claims: out, proxy, caches: caches.into_iter().collect(), git, lfs })
}

pub fn keep_minted(claims: &mut [InstanceClaim], recorded: &[InstanceClaim]) {
    for c in claims {
        if let Some(r) = recorded.iter().find(|r| r.kind == c.kind && r.phantom == c.phantom) {
            let mut relogged = false;
            for (k, v) in &r.minted {
                relogged |= c.minted.insert(k.clone(), v.clone()).as_ref() != Some(v);
            }
            for client in &r.agent_clients {
                remember_client(&mut c.agent_clients, client);
            }
            if relogged {
                c.drop_login_files();
            }
        }
    }
}

pub fn keep_placer_state(claims: &mut [InstanceClaim], recorded: &[InstanceClaim]) {
    for c in claims.iter_mut().filter(|c| c.state.is_some()) {
        if let Some(r) = recorded.iter().find(|r| r.kind == c.kind && r.phantom == c.phantom && r.state.is_some()) {
            c.state = r.state;
        }
    }
}

pub const PROXY_VARS: [&str; 8] =
    ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"];

pub const CA_VARS: [&str; 4] = ["NODE_EXTRA_CA_CERTS", "DENO_CERT", "REQUESTS_CA_BUNDLE", "AWS_CA_BUNDLE"];

const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

pub fn original_proxy_env<'a>(layers: impl IntoIterator<Item = (&'a String, &'a String)>) -> Vec<(String, String)> {
    let mut last: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in layers {
        if let Some(var) = PROXY_VARS.iter().find(|var| **var == k.as_str()) {
            last.insert(var, v);
        }
    }
    PROXY_VARS.iter().filter_map(|var| last.get(var).map(|v| (var.to_string(), v.to_string()))).collect()
}

pub fn no_proxy(original: &[(String, String)], bound: &[String], aliases: &[String]) -> String {
    let theirs = original
        .iter()
        .filter(|(k, _)| k == "NO_PROXY" || k == "no_proxy")
        .flat_map(|(_, v)| v.split(','))
        .map(str::trim);
    let mut out: Vec<&str> = Vec::new();
    for entry in LOOPBACK.into_iter().chain(aliases.iter().map(String::as_str)).chain(theirs) {
        if !entry.is_empty() && !out.contains(&entry) && !bound.iter().any(|h| exempts(entry, h)) {
            out.push(entry);
        }
    }
    out.join(",")
}

pub fn exempted(no_proxy: &str, host: &str) -> bool {
    no_proxy.split(',').map(str::trim).any(|entry| !entry.is_empty() && exempts(entry, host))
}

fn exempts(entry: &str, host: &str) -> bool {
    let entry = entry.to_ascii_lowercase();
    let name = match entry.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => entry.as_str(),
    };
    let name = name.trim_start_matches('*').trim_start_matches('.').trim_end_matches('.');
    name.is_empty() || host == name || host.strip_suffix(name).is_some_and(|rest| rest.ends_with('.'))
}

pub fn intercept_env(intercept: &Intercept, aliases: &[String]) -> Vec<(String, String)> {
    let proxy = format!("http://127.0.0.1:{}", intercept.port);
    let no_proxy = no_proxy(&intercept.proxy_env, &intercept.hosts, aliases);
    let mut out = vec![
        ("HTTPS_PROXY".to_string(), proxy.clone()),
        ("https_proxy".to_string(), proxy),
        ("NO_PROXY".to_string(), no_proxy.clone()),
        ("no_proxy".to_string(), no_proxy),
        ("NODE_USE_ENV_PROXY".to_string(), "1".to_string()),
    ];
    out.extend(CA_VARS.iter().map(|v| (v.to_string(), intercept.bundle.clone())));
    out
}

pub fn proxy_overrides<'a>(keys: impl IntoIterator<Item = &'a String>) -> Vec<&'a str> {
    let routed = ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy"];
    keys.into_iter().map(String::as_str).filter(|k| routed.contains(k)).collect()
}

fn base_url(wiring: &Wiring, record: &InstanceClaim) -> Option<String> {
    let wanted = &wiring.base_url.as_ref()?.upstream;
    let l = record.listeners.iter().find(|l| l.upstream == *wanted)?;
    Some(format!("http://127.0.0.1:{}", l.port))
}

pub fn env(selected: &Selected, record: &InstanceClaim) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (_, w) in &selected.wirings {
        out.extend(w.phantom.env.iter().map(|name| (name.clone(), record.phantom.clone())));
        if let (Some(b), Some(url)) = (&w.base_url, base_url(w, record)) {
            out.push((b.env.clone(), url));
        }
    }
    out
}

#[derive(Clone)]
pub struct Login {
    pub credential: String,
    pub access: String,
    pub expires_at: Option<u64>,
    pub refresh: bool,
    pub id: Option<(String, String)>,
}

pub enum Held {
    Nothing,
    Unusable(String),
    Login(Login),
}

#[derive(Debug, Default)]
pub struct Rendered {
    pub files: Vec<File>,
    pub warnings: Vec<String>,
    pub unwritten: Vec<Unwritten>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unwritten {
    pub feature: String,
    pub kind: String,
    pub path: String,
    pub why: String,
}

impl Unwritten {
    pub fn label(&self) -> String {
        wiring_label(&self.feature, &self.kind)
    }
}

impl Rendered {
    pub fn notes(&self) -> Vec<String> {
        self.unwritten
            .iter()
            .map(|u| format!("{}: `{}` isn't written, so its tool logs in itself: {}", u.label(), u.path, u.why))
            .collect()
    }
}

pub fn needs_login(selected: &Selected) -> bool {
    selected.wirings.iter().flat_map(|(_, w)| &w.phantom.files).any(uses_login)
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only a placed instance's wiring, unix-only, sends its login files"))]
pub fn login_files<'a>(selected: &'a Selected, home: &str, targets: &[Mount]) -> Vec<(&'a str, &'a claim::PhantomFile)> {
    selected
        .wirings
        .iter()
        .flat_map(|(feature, w)| w.phantom.files.iter().map(move |f| (feature.as_str(), f)))
        .filter(|(_, f)| uses_login(f) && shared_cover(targets, &file_path(home, f)).is_none())
        .collect()
}

pub fn file_path(home: &str, f: &claim::PhantomFile) -> String {
    format!("{}/{}", home.trim_end_matches('/'), f.path)
}

fn uses_login(f: &claim::PhantomFile) -> bool {
    claim::JSON_VARS.iter().any(|v| f.template.contains(v))
}

pub fn mint_file_phantoms(
    selected: &Selected,
    record: &mut InstanceClaim,
    login: &Login,
    home: &str,
    targets: &[Mount],
    mut mint: impl FnMut(&Claim) -> Result<String>,
) -> Result<()> {
    let written = selected.wirings.iter().flat_map(|(_, w)| &w.phantom.files).filter(|f| {
        uses_login(f)
            && shared_cover(targets, &file_path(home, f)).is_none()
            && unfillable(&selected.claim, login, &f.template).is_none()
    });
    let wanted: BTreeSet<&str> = written
        .flat_map(|f| [(REFRESH_TOKEN, claim::REFRESH_PHANTOM), (ID_TOKEN, claim::ID_JWT)].into_iter().filter(|(_, var)| f.template.contains(var)))
        .map(|(kind, _)| kind)
        .collect();
    for kind in wanted {
        if !record.minted.contains_key(kind) {
            record.minted.insert(kind.to_string(), mint(&selected.claim)?);
        }
    }
    Ok(())
}

fn unfillable(claim: &Claim, login: &Login, template: &str) -> Option<String> {
    let name = &login.credential;
    let holds = |var: &str| template.contains(var);
    let id_parses = login.id.as_ref().is_some_and(|(header, claims)| jwt::id_phantom(header, claims, "x", 0, 0).is_some());
    if holds(claim::ACCESS_JWT) && jwt::parse(&login.access).is_err() {
        Some(format!("credential `{name}`'s access token isn't a JWT"))
    } else if holds(claim::ID_JWT) && !id_parses {
        Some(format!("credential `{name}` holds no id token"))
    } else if holds(claim::REFRESH_PHANTOM) && !login.refresh {
        Some(format!("credential `{name}` holds no refresh token"))
    } else if holds(claim::ACCOUNT_ID) && account_id(claim, login).is_none() {
        Some(format!("credential `{name}`'s id token names no account"))
    } else {
        None
    }
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only an instance on the host, unix-only, asks before it is wired"))]
pub fn cannot_fill(selected: &Selected, login: &Login) -> Option<String> {
    let files = selected.wirings.iter().flat_map(|(_, w)| &w.phantom.files);
    files.into_iter().find_map(|f| unfillable(&selected.claim, login, &f.template))
}

fn json_escaped(value: &str) -> String {
    let quoted = serde_json::Value::String(value.to_string()).to_string();
    quoted[1..quoted.len() - 1].to_string()
}

fn login_vars(
    claim: &Claim,
    record: &InstanceClaim,
    login: &Login,
    template: &str,
    now: u64,
) -> Result<Vec<(&'static str, String)>, String> {
    if let Some(why) = unfillable(claim, login, template) {
        return Err(why);
    }
    let unminted = |kind: &str| format!("the instance has no `{kind}` phantom");
    let expires_in = login.expires_at.map(|at| at.saturating_sub(now));
    let mut out = Vec::new();
    for var in claim::JSON_VARS.into_iter().filter(|v| template.contains(v)) {
        let value = match var {
            claim::ACCESS_JWT => {
                jwt::access_phantom(&login.access, &record.phantom, now, expires_in).ok_or_else(|| unminted("access"))?
            }
            claim::ID_JWT => {
                let life = jwt::access_life(&login.access, now, expires_in);
                login
                    .id
                    .as_ref()
                    .zip(record.minted.get(ID_TOKEN))
                    .and_then(|((header, claims), marker)| jwt::id_phantom(header, claims, marker, now, life))
                    .ok_or_else(|| unminted(ID_TOKEN))?
            }
            claim::REFRESH_PHANTOM => record.minted.get(REFRESH_TOKEN).cloned().ok_or_else(|| unminted(REFRESH_TOKEN))?,
            claim::ACCOUNT_ID => account_id(claim, login).unwrap_or_default(),
            _ => crate::inbox::rfc3339(now),
        };
        out.push((var, json_escaped(&value)));
    }
    Ok(out)
}

fn account_id(claim: &Claim, login: &Login) -> Option<String> {
    let path = claim.pinned.brokered.as_ref()?.account_id.as_ref()?;
    let claims: serde_json::Value = serde_json::from_str(&login.id.as_ref()?.1).ok()?;
    let at = path.iter().try_fold(&claims, |at, key| at.get(key))?;
    at.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn substitute(template: &str, vars: &[(&str, String)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('{') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match vars.iter().find(|(name, _)| rest.starts_with(name)) {
            Some((name, value)) => {
                out.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn render_files(
    selected: &Selected,
    record: &InstanceClaim,
    home: &str,
    owner: &str,
    targets: &[Mount],
    held: &Held,
    now: u64,
) -> Rendered {
    let mut out = Rendered::default();
    for (feature, w) in &selected.wirings {
        let base_url = base_url(w, record).unwrap_or_default();
        for f in &w.phantom.files {
            let path = file_path(home, f);
            if let Some(target) = shared_cover(targets, &path) {
                let env = match w.phantom.env.as_slice() {
                    [] => String::new(),
                    vars => format!(
                        "; {} still holds the phantom, so a tool reading it first goes through the broker anyway",
                        vars.iter().map(|v| format!("`{v}`")).collect::<Vec<_>>().join(", ")
                    ),
                };
                out.warnings.push(format!(
                    "{}: `{path}` is under mount `{target}`, which isn't this instance's own: the `{}` phantom file is \
                     skipped{env}",
                    wiring_label(feature, &record.kind),
                    record.kind
                ));
                continue;
            }
            let mut vars = vec![(claim::BASE_URL, base_url.clone()), (claim::PHANTOM, record.phantom.clone())];
            let from_login = uses_login(f);
            if from_login {
                let filled = match held {
                    Held::Login(login) => login_vars(&selected.claim, record, login, &f.template, now),
                    Held::Unusable(why) => Err(why.clone()),
                    Held::Nothing => continue,
                };
                match filled {
                    Ok(more) => vars.extend(more),
                    Err(why) => {
                        out.unwritten.push(Unwritten { feature: feature.clone(), kind: record.kind.clone(), path: path.clone(), why });
                        continue;
                    }
                }
            }
            out.files.push(File { path, owner: owner.to_string(), content: substitute(&f.template, &vars), from_login });
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    pub target: String,
    pub per_instance: bool,
}

fn shared_cover(mounts: &[Mount], path: &str) -> Option<String> {
    let Some(path) = normalize(path) else { return Some(path.to_string()) };
    let mut innermost: Option<(usize, &Mount)> = None;
    for m in mounts {
        let Some(target) = normalize(&m.target) else { return Some(m.target.clone()) };
        if covers(&target, &path) && innermost.is_none_or(|(len, _)| target.len() >= len) {
            innermost = Some((target.len(), m));
        }
    }
    innermost.filter(|(_, m)| !m.per_instance).map(|(_, m)| m.target.clone())
}

fn normalize(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            seg => parts.push(seg),
        }
    }
    Some(format!("/{}", parts.join("/")))
}

fn covers(target: &str, path: &str) -> bool {
    target == "/" || path == target || path.strip_prefix(target).is_some_and(|rest| rest.starts_with('/'))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn shared(target: &str) -> Mount {
        Mount { target: target.into(), per_instance: false }
    }

    fn plain_files(selected: &Selected, record: &InstanceClaim, home: &str, owner: &str, targets: &[Mount]) -> (Vec<File>, Vec<String>) {
        let out = render_files(selected, record, home, owner, targets, &Held::Nothing, 0);
        assert!(out.unwritten.is_empty(), "{:?}", out.unwritten);
        (out.files, out.warnings)
    }

    fn one_of(claim: &Claim, rec: &InstanceClaim) -> Selected {
        Selected::of(&rec.features[0], claim.clone())
    }
    use crate::credentials::home::tests::{sentry, sentry_cli};


    fn intercept(kind: &str) -> Claim {
        intercept_of(kind, serde_json::json!(["api.github.com"]), None)
    }

    fn intercept_of(kind: &str, upstreams: serde_json::Value, git: Option<serde_json::Value>) -> Claim {
        let mut v = serde_json::json!({
            "upstreams": upstreams,
            "mode": "intercept",
            "inject": [{ "header": "Authorization", "format": "token {token}" }],
            "phantom": { "env": [format!("{}_TOKEN", kind.to_uppercase())] },
            "login": [{ "method": "paste" }],
        });
        if let Some(git) = git {
            v["git"] = git;
        }
        claim::parse(kind, &v).unwrap()
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn counter() -> impl FnMut(&Claim) -> Result<String> {
        let mut n = 0;
        move |c| {
            n += 1;
            Ok(format!("{}{n}", phantom_head(c)))
        }
    }

    fn claude_code() -> Claim {
        let path = format!("{}/tests/fixtures/features/claude-code/devcontainer-feature.json", env!("CARGO_MANIFEST_DIR"));
        let feature: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        claim::from_customizations("./claude-code", feature.get("customizations")).unwrap().remove(0)
    }

    fn wires(v: serde_json::Value) -> Claim {
        claim::parse("anthropic", &v).unwrap()
    }

    #[test]
    fn features_wiring_a_builtin_share_one_claim_and_one_phantom() {
        let zidane = wires(serde_json::json!({
            "phantom": { "env": ["ZIDANE_TOKEN"], "files": [{ "path": ".config/zidane/token", "template": "{phantom}\n" }] },
            "ca": { "env": "ZIDANE_CA" },
        }));
        let found = vec![("./claude-code".to_string(), claude_code()), ("./zidane".into(), zidane), ("./s".into(), sentry())];
        let selected = select(found).unwrap();
        assert_eq!(selected.len(), 2, "one claim for both wirings");
        let anthropic = &selected[0];
        assert!(anthropic.builtin && !selected[1].builtin);
        assert_eq!(anthropic.features(), ["./claude-code", "./zidane"]);
        assert_eq!(anthropic.claim.pinned, crate::credentials::builtin::by_kind("anthropic").unwrap().pinned);
        assert_eq!(anthropic.ca_envs().collect::<Vec<_>>(), ["ZIDANE_CA"]);

        let mut minted = 0;
        let planned = plan(&selected, &[], None, None, None, &[], |c| {
            minted += 1;
            mint_phantom(c)
        })
        .unwrap();
        assert_eq!(minted, 2, "one phantom per claim");
        let rec = &planned.claims[0];
        assert_eq!((rec.kind.as_str(), rec.builtin, rec.features.clone()), ("anthropic", true, vec!["./claude-code".to_string(), "./zidane".into()]));
        assert!(rec.phantom.starts_with("sk-ant-oat01-dsbx_"), "the built-in's prefix: {}", rec.phantom);
        assert_eq!(rec.version, crate::credentials::builtin::by_kind("anthropic").unwrap().version());
        let proxied = planned.proxy.as_ref().unwrap();
        assert!(["api.anthropic.com", "platform.claude.com", "claude.com", "claude.ai"].iter().all(|h| proxied.hosts.contains(&h.to_string())));
        let env = env(anthropic, rec);
        assert_eq!(env, [("CLAUDE_CODE_OAUTH_TOKEN".to_string(), rec.phantom.clone()), ("ZIDANE_TOKEN".into(), rec.phantom.clone())]);
        let (files, warnings) = plain_files(anthropic, rec, "/home/dev", "dev", &[shared("/home/dev/.config/zidane")]);
        assert!(files.is_empty());
        assert!(warnings[0].starts_with("feature `./zidane`: `/home/dev/.config/zidane/token` is under mount"), "{warnings:?}");
        let (files, _) = plain_files(anthropic, rec, "/home/dev", "dev", &[]);
        assert_eq!(files[0].content, format!("{}\n", rec.phantom));

        #[derive(Serialize, Deserialize)]
        struct Saved {
            claims: Vec<InstanceClaim>,
        }
        let text = toml::to_string(&Saved { claims: planned.claims.clone() }).unwrap();
        assert!(text.contains("features = [\"./claude-code\", \"./zidane\"]") && text.contains("builtin = true"), "{text}");
        assert!(!text.contains("builtin = false"), "a feature's own claim leaves it out: {text}");
        assert_eq!(toml::from_str::<Saved>(&text).unwrap().claims, planned.claims, "features and builtin round-trip through state.toml");

        let again = plan(&selected, &planned.claims, None, None, None, &[], |_| panic!("kept")).unwrap();
        assert_eq!(again.claims[0].phantom, rec.phantom, "a rebuild keeps the phantom");
    }

    #[test]
    fn a_builtin_wired_without_a_phantom_still_gets_one_and_sets_only_its_ca() {
        let path = format!("{}/tests/fixtures/features/codex/devcontainer-feature.json", env!("CARGO_MANIFEST_DIR"));
        let feature: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let codex = claim::from_customizations("./codex", feature.get("customizations")).unwrap().remove(0);
        let selected = select(vec![("./codex".to_string(), codex), ("./claude-code".into(), claude_code())]).unwrap();
        let chatgpt = selected.iter().find(|s| s.claim.kind == "chatgpt").unwrap();
        assert!(chatgpt.builtin);
        assert_eq!(chatgpt.ca_envs().collect::<Vec<_>>(), ["CODEX_CA_CERTIFICATE"]);

        let planned = plan(&selected, &[], None, None, None, &[], mint_phantom).unwrap();
        let rec = planned.claims.iter().find(|c| c.kind == "chatgpt").unwrap();
        assert!(rec.phantom.starts_with("dsbx_chatgpt_") && looks_like_phantom(&rec.phantom, &[], &[]), "{}", rec.phantom);
        assert_eq!(rec.version, crate::credentials::builtin::by_kind("chatgpt").unwrap().version());
        let proxied = &planned.proxy.as_ref().unwrap().hosts;
        assert!(["chatgpt.com", "auth.openai.com", "api.anthropic.com"].iter().all(|h| proxied.contains(&h.to_string())), "{proxied:?}");
        assert!(env(chatgpt, rec).is_empty(), "no phantom env");
        let (files, warnings) = plain_files(chatgpt, rec, "/home/dev", "dev", &[]);
        assert!(files.is_empty() && warnings.is_empty());
    }

    #[test]
    fn a_phantom_file_is_written_under_a_per_instance_mount_and_the_innermost_mount_decides() {
        let zidane = wires(serde_json::json!({
            "phantom": { "files": [
                { "path": ".config/zidane/credentials.json", "template": "{\"token\":\"{phantom}\"}" },
                { "path": ".config/zidane/shared/token", "template": "{phantom}" },
            ] },
        }));
        let selected = select(vec![("./zidane".into(), zidane)]).unwrap();
        let rec = plan(&selected, &[], None, None, None, &[], counter()).unwrap().claims.remove(0);
        let own = |target: &str| Mount { target: target.into(), per_instance: true };
        let render = |mounts: &[Mount]| {
            let (files, warnings) = plain_files(&selected[0], &rec, "/home/dev", "dev", mounts);
            (files.into_iter().map(|f| f.path).collect::<Vec<_>>(), warnings)
        };
        let both = ["/home/dev/.config/zidane/credentials.json", "/home/dev/.config/zidane/shared/token"];

        let (files, warnings) = render(&[own("/home/dev/.config/zidane")]);
        assert_eq!((files, warnings.len()), (both.map(String::from).to_vec(), 0), "a per-instance mount takes its phantom files");
        assert_eq!(plain_files(&selected[0], &rec, "/home/dev", "dev", &[own("/home/dev")]).0[0].content, format!("{{\"token\":\"{}\"}}", rec.phantom));

        let (files, warnings) = render(&[own("/home/dev/.config/zidane"), shared("/home/dev/.config/zidane/shared")]);
        assert_eq!(files, [both[0]], "a shared mount inside a per-instance one");
        assert!(warnings[0].contains("`/home/dev/.config/zidane/shared/token` is under mount `/home/dev/.config/zidane/shared`, which isn't this instance's own"), "{warnings:?}");

        let (files, warnings) = render(&[shared("/home/dev/.config/zidane/"), own("/home/dev/.config/zidane/shared")]);
        assert_eq!(files, [both[1]], "a per-instance mount inside a shared one");
        assert!(warnings[0].contains("credentials.json` is under mount `/home/dev/.config/zidane/`"), "{warnings:?}");

        let (files, warnings) = render(&[shared("/home/dev/.config/zid"), shared("/workspaces/x")]);
        assert_eq!((files, warnings.len()), (both.map(String::from).to_vec(), 0), "a sibling with a common prefix covers nothing");
    }

    #[test]
    fn mount_targets_and_paths_match_normalized_and_an_unplaceable_one_skips() {
        let own = |target: &str| Mount { target: target.into(), per_instance: true };
        let path = "/home/dev/.claude/.credentials.json";
        for target in ["/home/dev//.claude", "/home/dev/./.claude/", "//home/dev/.claude"] {
            assert_eq!(shared_cover(&[shared(target)], path), Some(target.to_string()), "{target}");
            assert_eq!(shared_cover(&[shared("/home"), own(target)], path), None, "{target} is the innermost");
        }
        assert_eq!(shared_cover(&[shared("/home/dev/.claude")], "/home/dev//./.claude/.credentials.json"), Some("/home/dev/.claude".into()));
        assert_eq!(shared_cover(&[shared("/home/dev/.cla")], path), None);
        assert_eq!(shared_cover(&[own("/home/dev/.claude"), shared("/home/x/../dev")], path), Some("/home/x/../dev".into()), "a target with `..` can't be placed: skipped");
        assert_eq!(shared_cover(&[own("/home/dev")], "/home/dev/../root/x"), Some("/home/dev/../root/x".into()));
        assert_eq!(shared_cover(&[own("/home/dev"), shared("/")], path), None, "`/` covers, the deeper mount decides");
        assert_eq!(shared_cover(&[shared("/"), own("/")], path), None, "the same target twice: the last one listed decides");
        assert_eq!(shared_cover(&[], path), None);
    }

    #[test]
    fn two_wirings_setting_one_env_or_file_are_refused_naming_both() {
        let one = |v: serde_json::Value| ("./other".to_string(), wires(v));
        let err = select(vec![("./claude-code".into(), claude_code()), one(serde_json::json!({ "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"] } }))])
            .unwrap_err()
            .to_string();
        assert!(err.contains("feature `./claude-code` and feature `./other` both wire `CLAUDE_CODE_OAUTH_TOKEN` for the `anthropic` claim"), "{err}");
        let file = |env: &str| serde_json::json!({ "phantom": { "env": [env], "files": [{ "path": ".t", "template": "{phantom}" }] } });
        let err = select(vec![("./a".into(), wires(file("A"))), ("./b".into(), wires(file("B")))]).unwrap_err().to_string();
        assert!(err.contains("feature `./a` and feature `./b` both write `.t` for the `anthropic` claim"), "{err}");
        let ca = |env: &str, ca: &str| serde_json::json!({ "phantom": { "env": [env] }, "ca": { "env": ca } });
        let err = select(vec![("./a".into(), wires(ca("A", "X"))), ("./b".into(), wires(ca("B", "X")))]).unwrap_err().to_string();
        assert!(err.contains("both wire `X`"), "{err}");
    }

    #[test]
    fn select_refuses_a_second_claim_and_a_shared_intercepted_upstream() {
        let found = vec![("./a".to_string(), sentry_cli()), ("./b".to_string(), sentry_cli())];
        let err = select(found).unwrap_err().to_string();
        assert!(err.contains("features `./a` and `./b` both claim the `sentry` credential"), "{err}");

        let kept = select(vec![("./s".into(), sentry_cli()), ("./gh".into(), intercept("github"))]).unwrap();
        assert_eq!(kept.iter().flat_map(Selected::features).collect::<Vec<_>>(), ["./s", "./gh"]);

        let other = intercept_of("ghe", serde_json::json!(["example.com", "api.github.com"]), None);
        let err = select(vec![("./gh".into(), intercept("github")), ("./ghe".into(), other)]).unwrap_err().to_string();
        assert!(err.contains("feature `./gh` and feature `./ghe` both intercept `api.github.com`"), "{err}");
        let base = sentry_cli();
        let shared = intercept_of("x", serde_json::json!([base.pinned.upstreams[0].host.clone()]), None);
        select(vec![("./s".into(), base), ("./x".into(), shared)]).unwrap();

        let mut own = intercept_of("own", serde_json::json!(["own.example.com"]), None);
        own.pinned.upstreams[0].host = "native.example.com".into();
        let native = crate::credentials::builtin::tests::native_claim();
        let err = select(vec![("./own".into(), own), (NATIVE_WIRING.into(), native)]).unwrap_err().to_string();
        assert!(err.contains("feature `./own` and devsandbox's `native-test` wiring both intercept `native.example.com`"), "{err}");
    }

    #[test]
    fn a_wiring_label_names_a_feature_or_devsandboxs_own_wiring() {
        assert_eq!(wiring_label("./zidane", "anthropic"), "feature `./zidane`");
        assert_eq!(wiring_label("ghcr.io/x/f/claude-code:1", "anthropic"), "feature `ghcr.io/x/f/claude-code:1`");
        assert_eq!(wiring_label(NATIVE_WIRING, "native-test"), "devsandbox's `native-test` wiring");
    }

    #[test]
    fn the_native_wiring_label_is_no_feature_reference() {
        assert!(!NATIVE_WIRING.contains('/'), "every feature reference, OCI or local, holds a `/`");
        assert!(crate::features::FeatureSource::parse(NATIVE_WIRING).is_err());
        assert!(crate::features::FeatureRef::parse(NATIVE_WIRING).is_err());
    }

    #[test]
    fn a_native_claim_joins_a_features_wiring_and_is_recorded_native() {
        let native = crate::credentials::builtin::tests::native_claim();
        let wired = claim::parse("native-test", &serde_json::json!({ "phantom": { "env": ["NATIVE_TOKEN"] } })).unwrap();
        let selected = select(vec![("./agent".into(), wired), (NATIVE_WIRING.into(), native.clone())]).unwrap();
        let [s] = &selected[..] else { panic!("one claim for both wirings: {selected:?}") };
        assert!(s.builtin && s.native() && s.wired_by_feature());
        assert_eq!(s.features(), ["./agent", NATIVE_WIRING]);
        let planned = plan(&selected, &[], None, None, None, &[], counter()).unwrap();
        let rec = &planned.claims[0];
        assert!(rec.native && rec.builtin, "{rec:?}");
        assert_eq!(env(s, rec), [("NATIVE_TOKEN".to_string(), rec.phantom.clone())]);
        assert_eq!(planned.proxy.unwrap().hosts, ["native.example.com"]);

        let alone = select(vec![(NATIVE_WIRING.into(), native)]).unwrap();
        assert!(alone[0].native() && !alone[0].wired_by_feature());
        let planned = plan(&alone, &[], None, None, None, &[], counter()).unwrap();
        assert!(planned.claims[0].native && env(&alone[0], &planned.claims[0]).is_empty(), "no wiring: a phantom written nowhere");

        #[derive(Serialize, Deserialize)]
        struct Saved {
            claims: Vec<InstanceClaim>,
        }
        let text = toml::to_string(&Saved { claims: planned.claims.clone() }).unwrap();
        assert!(text.contains("native = true"), "{text}");
        assert_eq!(toml::from_str::<Saved>(&text).unwrap().claims, planned.claims);
        let feature = select(vec![("./s".into(), sentry())]).unwrap();
        let text = toml::to_string(&Saved { claims: plan(&feature, &[], None, None, None, &[], counter()).unwrap().claims }).unwrap();
        assert!(!text.contains("native"), "a feature's claim leaves it out: {text}");
    }

    #[test]
    fn plan_allocates_ports_and_rebuild_keeps_phantoms_and_ports() {
        let selected = vec![("./s".to_string(), sentry_cli())];
        let planned = plan(&sel(&selected), &[], None, None, None, &[], counter()).unwrap();
        assert_eq!(planned.proxy, None);
        let first = planned.claims;
        let c = &first[0];
        assert_eq!((c.kind.as_str(), c.phantom.as_str()), ("sentry", "sntrys_1"));
        assert_eq!(c.version, sentry_cli().version());
        let got: Vec<(u16, &str)> = c.listeners.iter().map(|l| (l.port, l.upstream.as_str())).collect();
        assert_eq!(got, [(29000, "sentry.io"), (29001, "us.sentry.io"), (29002, "de.sentry.io")]);

        let again = plan(&sel(&selected), &first, None, None, None, &[], |_| panic!("kept")).unwrap().claims;
        assert_eq!(again, first);

        let mut prior = first.clone();
        prior[0].listeners.retain(|l| l.upstream != "us.sentry.io");
        let next = plan(&sel(&selected), &prior, None, None, None, &[], counter()).unwrap().claims;
        let got: Vec<(u16, &str)> = next[0].listeners.iter().map(|l| (l.port, l.upstream.as_str())).collect();
        assert_eq!(got, [(29000, "sentry.io"), (29001, "us.sentry.io"), (29002, "de.sentry.io")]);
        assert_eq!(next[0].phantom, "sntrys_1");

        let mut odd = first.clone();
        odd[0].phantom = "other_x".into();
        assert_eq!(plan(&sel(&selected), &odd, None, None, None, &[], counter()).unwrap().claims[0].phantom, "sntrys_1");
    }

    #[test]
    fn a_rebuild_keeps_the_minted_phantoms_with_the_claims_phantom() {
        let selected = sel(&[("./s".to_string(), sentry_cli())]);
        let mut first = plan(&selected, &[], None, None, None, &[], counter()).unwrap().claims;
        first[0].minted.insert(REFRESH_TOKEN.into(), "sntrys_refresh".into());
        let again = plan(&selected, &first, None, None, None, &[], |_| panic!("kept")).unwrap().claims;
        assert_eq!(again[0].minted, first[0].minted);

        let mut odd = first.clone();
        odd[0].phantom = "other_x".into();
        assert!(plan(&selected, &odd, None, None, None, &[], counter()).unwrap().claims[0].minted.is_empty(), "a new phantom, no minted ones");
        let mut stray = first.clone();
        stray[0].minted.insert(REFRESH_TOKEN.into(), "other_refresh".into());
        assert!(plan(&selected, &stray, None, None, None, &[], counter()).unwrap().claims[0].minted.is_empty(), "not the claim's head");
        let other = sel(&[("./gh".to_string(), intercept("github"))]);
        assert!(plan(&other, &first, None, None, None, &[], counter()).unwrap().claims[0].minted.is_empty(), "another kind");
    }

    #[test]
    fn a_phantom_minted_during_a_rebuild_is_kept_by_its_final_write() {
        let selected = sel(&[("./s".to_string(), sentry_cli()), ("./gh".to_string(), intercept("github"))]);
        let planned = plan(&selected, &[], None, None, None, &[], counter()).unwrap().claims;
        let mut on_disk = planned.clone();
        on_disk[0].minted.insert(REFRESH_TOKEN.into(), "sntrys_refresh".into());
        on_disk[1].minted.insert(REFRESH_TOKEN.into(), "dsbx_github_refresh".into());
        let mut written = planned.clone();
        written[1].phantom = "dsbx_github_new".into();
        keep_minted(&mut written, &on_disk);
        assert_eq!(written[0].minted, on_disk[0].minted, "same kind and phantom: the broker's newer record kept");
        assert!(written[1].minted.is_empty(), "a new phantom drops the old one's minted");

        let mut renamed = on_disk.clone();
        renamed[0].kind = "other".into();
        let mut written = planned.clone();
        keep_minted(&mut written, &renamed);
        assert!(written[0].minted.is_empty(), "another kind");

        let mut stale = planned;
        stale[0].minted.insert(REFRESH_TOKEN.into(), "sntrys_old".into());
        keep_minted(&mut stale, &on_disk);
        assert_eq!(stale[0].minted[REFRESH_TOKEN], "sntrys_refresh", "a re-login's phantom replaces the one plan carried");
    }

    #[test]
    fn an_agent_client_is_remembered_once_newest_last_bounded_and_kept_by_a_rebuild() {
        let mut clients = Vec::new();
        for c in ["a", "b", "a", "c", "d", "e"] {
            remember_client(&mut clients, c);
        }
        assert_eq!(clients, ["a", "c", "d", "e"], "`a` again made newest, the oldest dropped past {MAX_AGENT_CLIENTS}");

        let selected = sel(&[("./s".to_string(), sentry_cli())]);
        let mut first = plan(&selected, &[], None, None, None, &[], counter()).unwrap().claims;
        first[0].agent_clients = vec!["https://a.example/c.json".into()];
        let planned = plan(&selected, &first, None, None, None, &[], counter()).unwrap().claims;
        assert_eq!(planned[0].agent_clients, first[0].agent_clients, "the phantom kept, its agent clients too");
        let mut on_disk = planned.clone();
        remember_client(&mut on_disk[0].agent_clients, "https://b.example/c.json");
        let mut written = planned;
        keep_minted(&mut written, &on_disk);
        assert_eq!(written[0].agent_clients, on_disk[0].agent_clients, "one remembered during the rebuild");
        assert!(!written[0].phantoms().any(|p| p.starts_with("https://")), "never a phantom");
    }

    #[test]
    fn minted_phantoms_have_the_claims_head_and_are_known() {
        let anthropic = crate::credentials::builtin::by_kind("anthropic").unwrap();
        let p = mint_brokered("anthropic", anthropic.pinned.prefix.as_ref()).unwrap();
        assert!(p.starts_with(anthropic.pinned.prefix.as_deref().unwrap()) && looks_like_phantom(&p, &[], &[]), "{p}");
        let p = mint_brokered("x", None).unwrap();
        assert!(p.starts_with("dsbx_x_") && looks_like_phantom(&p, &[], &[]), "{p}");
        let p = mint_brokered("mcp:linear", None).unwrap();
        assert!(p.starts_with("dsbx_mcp_linear_") && looks_like_phantom(&p, &[], &[]), "{p}");
        assert!(!looks_like_phantom(&p.replace("dsbx_mcp_", "dsbx_foo_"), &[], &[]), "only the `mcp:` namespace maps back");

        let mut rec = plan(&sel(&[("./s".into(), sentry_cli())]), &[], None, None, None, &[], counter()).unwrap().claims;
        rec[0].minted.insert(REFRESH_TOKEN.into(), "sntrys_refresh".into());
        assert_eq!(rec[0].phantoms().collect::<Vec<_>>(), ["sntrys_1", "sntrys_refresh"]);
        assert_eq!(rec[0].minted_kind("sntrys_refresh"), Some(REFRESH_TOKEN));
        assert_eq!(rec[0].minted_kind("sntrys_1"), None);
        assert_eq!(by_phantom(&rec, "sntrys_refresh").map(|c| c.kind.as_str()), Some("sentry"));
        let known: Vec<String> = rec[0].phantoms().map(String::from).collect();
        assert!(looks_like_phantom("sntrys_refresh", &[], &known));

        let real = jwt::tests::token(serde_json::json!({ "sub": "user-1" }), "cmVhbHNpZ25hdHVyZQ");
        let pasted = jwt::phantom(&real, &p, 1000, 3600).unwrap();
        assert!(looks_like_phantom(&pasted, &[], &[]), "a pasted JWT phantom");
        assert!(looks_like_phantom(&jwt::phantom(&real, "sntrys_refresh", 1, 1).unwrap(), &[], &known));
        assert!(!looks_like_phantom(&real, &[], &known), "a real JWT");
        let jwt_refresh = jwt::phantom(&real, "sntrys_refresh", 1, 1).unwrap();
        assert_eq!(rec[0].minted_kind(&jwt_refresh), Some(REFRESH_TOKEN));
        assert_eq!(by_phantom(&rec, &jwt_refresh).map(|c| c.kind.as_str()), Some("sentry"));
        assert!(by_phantom(&rec, &real).is_none());
    }

    #[test]
    fn intercept_claims_share_one_proxy_port_kept_across_rebuilds() {
        let gh = intercept_of(
            "github",
            serde_json::json!(["api.github.com", "uploads.github.com", "github.com"]),
            Some(serde_json::json!({ "hosts": ["github.com"] })),
        );
        let other = intercept_of("x", serde_json::json!(["api.x.io"]), None);
        let selected = vec![("./s".to_string(), sentry_cli()), ("./gh".to_string(), gh.clone()), ("./x".to_string(), other)];
        let first = plan(&sel(&selected), &[], None, None, None, &[], counter()).unwrap();
        assert!(first.claims[1].listeners.is_empty() && first.claims[2].listeners.is_empty());
        assert_eq!(git_hosts(&first.claims), ["github.com"]);
        assert!(first.claims[0].git_hosts.is_empty());
        assert_eq!(
            first.proxy,
            Some(ProxyPort {
                port: 29003,
                hosts: vec!["api.github.com".into(), "api.x.io".into(), "uploads.github.com".into()]
            })
        );
        assert_eq!(first.git, Some(ProxyPort { port: 29004, hosts: vec!["github.com".into()] }));

        let mut prior = first.claims.clone();
        prior[0].listeners.retain(|l| l.upstream != "de.sentry.io");
        let next = plan(&sel(&selected), &prior, Some(29002), Some(29004), None, &[], counter()).unwrap();
        assert_eq!(next.proxy.as_ref().map(|p| p.port), Some(29002));
        assert_eq!(next.git.as_ref().map(|p| p.port), Some(29004));
        let added = next.claims[0].listeners.iter().find(|l| l.upstream == "de.sentry.io").unwrap();
        assert_eq!(added.port, 29003);
        let again = plan(&sel(&selected), &first.claims, Some(29003), Some(29004), None, &[], counter()).unwrap();
        assert_eq!((again.proxy, again.git), (first.proxy.clone(), first.git.clone()));
        let upgraded = plan(&sel(&selected), &first.claims, Some(29003), None, None, &[], counter()).unwrap();
        assert_eq!(upgraded.git.map(|g| g.port), Some(29004));
        let moved = plan(&sel(&selected), &first.claims, Some(29003), Some(80), None, &[], counter()).unwrap();
        assert_eq!(moved.git.map(|g| g.port), Some(29004));

        let git_only = intercept_of("g", serde_json::json!(["github.com"]), Some(serde_json::json!({ "hosts": ["github.com"] })));
        let planned = plan(&sel(&[("./g".into(), git_only)]), &[], Some(29000), Some(29001), None, &[], counter()).unwrap();
        assert_eq!(planned.proxy, Some(ProxyPort { port: 29000, hosts: vec![] }));
        assert_eq!(planned.git, Some(ProxyPort { port: 29001, hosts: vec!["github.com".into()] }));
        assert_eq!(plan(&sel(&selected[2..]), &[], None, Some(29001), None, &[], counter()).unwrap().git, None);
    }

    #[test]
    fn original_proxy_env_takes_each_variables_last_layer() {
        let image = vars(&[("HTTPS_PROXY", "http://img:1"), ("PATH", "/bin"), ("no_proxy", "corp"), ("HTTPS_PROXY", "http://img:2")]);
        let config: BTreeMap<String, String> =
            [("HTTP_PROXY".to_string(), "http://cfg:3".to_string()), ("https_proxy".into(), "http://cfg:4".into())].into();
        let layers = image.iter().map(|(k, v)| (k, v)).chain(config.iter());
        assert_eq!(
            original_proxy_env(layers),
            vars(&[("HTTPS_PROXY", "http://img:2"), ("https_proxy", "http://cfg:4"), ("HTTP_PROXY", "http://cfg:3"), ("no_proxy", "corp")])
        );
        assert!(original_proxy_env(std::iter::empty()).is_empty());
    }

    #[test]
    fn no_proxy_is_loopback_aliases_and_theirs_minus_bound_hosts() {
        let bound = vec!["api.github.com".to_string(), "uploads.github.com".to_string()];
        let original = vars(&[
            ("HTTPS_PROXY", "http://corp:3128"),
            ("NO_PROXY", "corp.lan, .github.com,db,api.github.com:443"),
            ("no_proxy", "*,10.0.0.0/8,localhost,github.com,xapi.github.com,*.GitHub.com"),
        ]);
        assert_eq!(
            no_proxy(&original, &bound, &["db".into(), "cache".into()]),
            "localhost,127.0.0.1,::1,db,cache,corp.lan,10.0.0.0/8,xapi.github.com"
        );
        assert_eq!(no_proxy(&[], &bound, &[]), "localhost,127.0.0.1,::1");
        assert_eq!(no_proxy(&[], &["localhost".into()], &["api".into()]), "127.0.0.1,::1,api");
    }

    #[test]
    fn intercept_env_routes_https_and_names_the_bundle() {
        let i = Intercept {
            port: 29004,
            hosts: vec!["api.github.com".into()],
            caches: Vec::new(),
            git: None,
            lfs: None,
            proxy_env: vars(&[("https_proxy", "http://corp:3128"), ("NO_PROXY", "corp")]),
            bundle: "/etc/pki/tls/certs/ca-bundle.crt".into(),
            installed: None,
            secret: None,
        };
        let env = intercept_env(&i, &["db".into()]);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("HTTPS_PROXY"), Some("http://127.0.0.1:29004"));
        assert_eq!(get("https_proxy"), Some("http://127.0.0.1:29004"));
        assert_eq!(get("NO_PROXY"), Some("localhost,127.0.0.1,::1,db,corp"));
        assert_eq!(get("no_proxy"), get("NO_PROXY"));
        assert_eq!(get("NODE_USE_ENV_PROXY"), Some("1"));
        for var in CA_VARS {
            assert_eq!(get(var), Some("/etc/pki/tls/certs/ca-bundle.crt"), "{var}");
        }
        assert!(get("SSL_CERT_FILE").is_none() && get("HTTP_PROXY").is_none());

        let keys = ["HTTPS_PROXY".to_string(), "FOO".into(), "no_proxy".into(), "HTTP_PROXY".into()];
        assert_eq!(proxy_overrides(&keys), ["HTTPS_PROXY", "no_proxy"]);
    }

    #[test]
    fn minted_values_are_long_random_and_plain() {
        let p = mint_phantom(&sentry_cli()).unwrap();
        let rest = p.strip_prefix("sntrys_").unwrap();
        assert_eq!(rest.len(), PHANTOM_RANDOM);
        assert!(rest.bytes().all(|b| b.is_ascii_alphanumeric()), "{p}");
        assert_ne!(p, mint_phantom(&sentry_cli()).unwrap());
        let gh = mint_phantom(&intercept("github")).unwrap();
        assert!(gh.starts_with("dsbx_github_"), "{gh}");
        assert_eq!(mint_incarnation().unwrap().len(), PHANTOM_RANDOM);
    }

    #[test]
    fn env_and_files_render_and_mount_targets_skip() {
        let claim = sentry_cli();
        let rec = plan(&sel(&[("./s".into(), claim.clone())]), &[], None, None, None, &[], counter()).unwrap().claims.remove(0);
        assert_eq!(
            env(&one_of(&claim, &rec), &rec),
            [
                ("SENTRY_AUTH_TOKEN".to_string(), "sntrys_1".to_string()),
                ("SENTRY_URL".to_string(), "http://127.0.0.1:29000".to_string())
            ]
        );
        let (files, warnings) = plain_files(&one_of(&claim, &rec), &rec, "/home/dev/", "dev", &[shared("/workspaces/x")]);
        assert!(warnings.is_empty());
        assert_eq!(
            files,
            [File {
                path: "/home/dev/.sentryclirc".into(),
                owner: "dev".into(),
                content: "[defaults]\nurl = http://127.0.0.1:29000\n\n[auth]\ntoken = sntrys_1\n".into(),
                from_login: false,
            }]
        );
        for target in ["/home/dev", "/home/dev/", "/", "/home/dev/.sentryclirc"] {
            let (files, warnings) = plain_files(&one_of(&claim, &rec), &rec, "/home/dev", "dev", &[shared(target)]);
            assert!(files.is_empty(), "{target}");
            assert!(warnings[0].contains("phantom file is skipped"), "{warnings:?}");
        }
        let (files, _) = plain_files(&one_of(&claim, &rec), &rec, "/home/dev", "dev", &[shared("/home/devx")]);
        assert_eq!(files.len(), 1);

        let claim = sentry();
        let planned = plan(&sel(&[("./s".into(), claim.clone())]), &[], None, None, None, &[], counter()).unwrap();
        let rec = &planned.claims[0];
        assert!(rec.listeners.is_empty());
        assert_eq!(env(&one_of(&claim, rec), rec), [("SENTRY_AUTH_TOKEN".to_string(), "dsbx_sentry_1".to_string())]);
        assert!(plain_files(&one_of(&claim, rec), rec, "/home/dev", "dev", &[]).0.is_empty());
        let hosts = planned.proxy.unwrap().hosts;
        assert_eq!(hosts, ["de.sentry.io", "sentry.io", "us.sentry.io"]);
    }

    #[cfg(unix)]
    #[test]
    fn gh_hosts_yml_renders_unless_mounted() {
        let claim = crate::credentials::home::tests::github();
        let rec = plan(&sel(&[("./gh".into(), claim.clone())]), &[], None, None, None, &[], counter()).unwrap().claims.remove(0);
        assert_eq!(env(&one_of(&claim, &rec), &rec), [("GH_TOKEN".to_string(), "dsbx_github_1".to_string())]);
        let (files, warnings) = plain_files(&one_of(&claim, &rec), &rec, "/home/dev", "dev", &[shared("/workspaces/x")]);
        assert!(warnings.is_empty());
        assert_eq!(
            files,
            [File {
                path: "/home/dev/.config/gh/hosts.yml".into(),
                owner: "dev".into(),
                content: "github.com:\n    users:\n        x-access-token:\n            oauth_token: dsbx_github_1\n    \
                          oauth_token: dsbx_github_1\n    user: x-access-token\n    git_protocol: https\n"
                    .into(),
                from_login: false,
            }]
        );
        let (files, warnings) = plain_files(&one_of(&claim, &rec), &rec, "/home/dev", "dev", &[shared("/home/dev/.config/gh")]);
        assert!(files.is_empty());
        assert_eq!(
            warnings,
            ["feature `./gh`: `/home/dev/.config/gh/hosts.yml` is under mount `/home/dev/.config/gh`, which isn't this \
              instance's own: the `github` phantom file is skipped; `GH_TOKEN` still holds the phantom, so a tool \
              reading it first goes through the broker anyway"]
        );
    }

    #[test]
    fn lookups_and_broker_spec() {
        let selected = vec![("./s".to_string(), sentry_cli()), ("./gh".to_string(), intercept("github"))];
        let planned = plan(&sel(&selected), &[], None, None, None, &[], counter()).unwrap();
        let mut rec = planned.claims;
        let (files, _) = plain_files(&one_of(&sentry_cli(), &rec[0]), &rec[0], "/home/dev", "dev", &[]);
        rec[0].files = files;
        assert_eq!(by_phantom(&rec, "sntrys_1").map(|c| c.kind.as_str()), Some("sentry"));
        assert!(by_phantom(&rec, "sntrys_2").is_none());
        assert_eq!(by_port(&rec, 29002).map(|(_, u)| u), Some("de.sentry.io"));
        let shared = planned.proxy.unwrap();
        let i = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: Vec::new(),
            git: None,
            lfs: None,
            proxy_env: vars(&[("HTTPS_PROXY", "http://corp:3128")]),
            bundle: "/b".into(),
            installed: None,
            secret: None,
        };
        assert_eq!(ports(&rec, None).collect::<Vec<_>>(), [29000, 29001, 29002]);
        assert_eq!(ports(&rec, Some(&i)).collect::<Vec<_>>(), [29000, 29001, 29002, 29003]);
        assert!(forward_refusal(&rec, None, "web", 29001).unwrap().contains("`sentry` credential broker listener"));
        assert!(forward_refusal(&rec, Some(&i), "web", 29003).unwrap().contains("credential broker proxy port"));
        assert!(forward_refusal(&rec, None, "web", 29003).is_none());
        assert!(forward_refusal(&rec, Some(&i), "web", 3000).is_none());

        assert_eq!(broker_spec(&[], None), None);
        let spec = broker_spec(&rec, None).unwrap();
        let text = brokerfile::serialize(&spec);
        assert_eq!(brokerfile::parse(&text), Ok(spec.clone()));
        assert!(text.starts_with("listen 29000 base-url sentry.io\n"), "{text}");
        assert_eq!(spec.files[0].phantom, "sntrys_1");
        assert_eq!(spec.files[0].path, "/home/dev/.sentryclirc");

        let text = brokerfile::serialize(&broker_spec(&rec, Some(&i)).unwrap());
        assert!(text.contains("\nproxy-listen 29003 api.github.com\n"), "{text}");
        assert!(text.ends_with("\nproxy HTTPS_PROXY=http://corp:3128\n"), "{text}");
        assert!(brokerfile::parse(&text).is_ok());
        assert!(!text.contains("credential "), "no git hosts: {text}");
    }

    #[test]
    fn git_port_is_a_broker_port_with_the_phantom_for_the_helper() {
        let gh = intercept_of(
            "github",
            serde_json::json!(["api.github.com", "github.com"]),
            Some(serde_json::json!({ "hosts": ["github.com"] })),
        );
        let planned = plan(&sel(&[("./gh".into(), gh)]), &[], None, None, None, &[], counter()).unwrap();
        let (shared, git) = (planned.proxy.unwrap(), planned.git.unwrap());
        let i = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: Vec::new(),
            git: Some(git),
            lfs: None,
            proxy_env: Vec::new(),
            bundle: "/b".into(),
            installed: None,
            secret: None,
        };
        assert_eq!(i.bound_hosts(), ["api.github.com", "github.com"]);
        assert_eq!(ports(&planned.claims, Some(&i)).collect::<Vec<_>>(), [29000, 29001]);
        assert!(forward_refusal(&planned.claims, Some(&i), "web", 29001).unwrap().contains("git's credential broker proxy port"));
        let text = brokerfile::serialize(&broker_spec(&planned.claims, Some(&i)).unwrap());
        assert_eq!(
            text,
            "proxy-listen 29000 api.github.com\nproxy-listen 29001 github.com\ncredential github.com dsbx_github_1\n"
        );
        assert!(brokerfile::parse(&text).is_ok());
    }

    #[test]
    fn an_lfs_claim_gets_a_listener_kept_across_rebuilds() {
        let mut gh = intercept_of(
            "github",
            serde_json::json!(["api.github.com", "github.com"]),
            Some(serde_json::json!({ "hosts": ["github.com"] })),
        );
        gh.pinned.lfs = Some(claim::Lfs { hosts: vec!["github.com".into()], upload: "git.push".into() });
        let selected = [("./gh".to_string(), gh.clone())];
        let planned = plan(&sel(&selected), &[], None, None, None, &[], counter()).unwrap();
        let ports_of = |p: &Planned| (p.proxy.as_ref().map(|p| p.port), p.git.as_ref().map(|g| g.port), p.lfs);
        assert_eq!(ports_of(&planned), (Some(29000), Some(29001), Some(29002)));
        let again = plan(&sel(&selected), &planned.claims, Some(29001), Some(29000), Some(29002), &[], counter()).unwrap();
        assert_eq!(ports_of(&again), (Some(29001), Some(29000), Some(29002)));
        assert_eq!(plan(&sel(&selected), &planned.claims, Some(29000), Some(29001), Some(80), &[], counter()).unwrap().lfs, Some(29002));
        gh.pinned.lfs = None;
        assert_eq!(plan(&sel(&[("./gh".into(), gh)]), &[], None, None, Some(29002), &[], counter()).unwrap().lfs, None);

        let (shared, git) = (planned.proxy.unwrap(), planned.git.unwrap());
        let i = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: Vec::new(),
            git: Some(git),
            lfs: planned.lfs,
            proxy_env: Vec::new(),
            bundle: "/b".into(),
            installed: None,
            secret: None,
        };
        assert_eq!(ports(&planned.claims, Some(&i)).collect::<Vec<_>>(), [29000, 29001, 29002]);
        assert!(forward_refusal(&planned.claims, Some(&i), "web", 29002).unwrap().contains("credential broker LFS listener"));
        let text = brokerfile::serialize(&broker_spec(&planned.claims, Some(&i)).unwrap());
        assert!(text.starts_with("listen 29002 lfs\nproxy-listen 29000 api.github.com\n"), "{text}");
        assert_eq!(brokerfile::parse(&text), Ok(broker_spec(&planned.claims, Some(&i)).unwrap()));
    }

    #[test]
    fn records_round_trip_through_toml() {
        let mut rec = plan(&sel(&[("./s".into(), sentry_cli())]), &[], None, None, None, &[], counter()).unwrap().claims;
        rec[0].files = plain_files(&one_of(&sentry_cli(), &rec[0]), &rec[0], "/home/dev", "dev", &[]).0;
        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct Wrap {
            claims: Vec<InstanceClaim>,
            intercept: Option<Intercept>,
        }
        let intercept = Intercept {
            port: 29003,
            hosts: vec!["api.github.com".into(), "registry.npmjs.org".into()],
            caches: vec!["registry.npmjs.org".into()],
            git: Some(ProxyPort { port: 29004, hosts: vec!["github.com".into()] }),
            lfs: None,
            proxy_env: vars(&[("HTTPS_PROXY", "http://corp:3128"), ("NO_PROXY", "")]),
            bundle: "/etc/ssl/certs/ca-certificates.crt".into(),
            installed: Some("ab".repeat(32)),
            secret: None,
        };
        let w = Wrap { claims: rec, intercept: Some(intercept) };
        let text = toml::to_string(&w).unwrap();
        assert!(!text.contains("minted"), "{text}");
        assert_eq!(toml::from_str::<Wrap>(&text).unwrap(), w);
        let mut w = w;
        w.claims[0].minted.insert(REFRESH_TOKEN.into(), "sntrys_refresh".into());
        let text = toml::to_string(&w).unwrap();
        assert!(text.contains("refresh_token = \"sntrys_refresh\""), "{text}");
        assert_eq!(toml::from_str::<Wrap>(&text).unwrap(), w);
        let mut bare = w;
        bare.intercept.as_mut().unwrap().caches.clear();
        let text = toml::to_string(&bare).unwrap();
        assert!(!text.contains("caches"), "{text}");
        assert_eq!(toml::from_str::<Wrap>(&text).unwrap(), bare);
    }

    fn npm_and_cargo() -> Vec<String> {
        ["index.crates.io", "registry.npmjs.org", "static.crates.io"].map(String::from).to_vec()
    }

    #[test]
    fn cache_hosts_open_the_shared_port_without_claims_kept_across_rebuilds() {
        let planned = plan(&[], &[], None, None, None, &npm_and_cargo(), counter()).unwrap();
        assert!(planned.claims.is_empty() && planned.git.is_none() && planned.lfs.is_none());
        assert_eq!(planned.proxy, Some(ProxyPort { port: 29000, hosts: npm_and_cargo() }));
        assert_eq!(planned.caches, npm_and_cargo());
        let again = plan(&[], &[], Some(29007), None, None, &npm_and_cargo(), counter()).unwrap();
        assert_eq!(again.proxy.map(|p| p.port), Some(29007));
        let none = plan(&[], &[], Some(29007), None, None, &[], counter()).unwrap();
        assert_eq!((none.proxy, none.caches), (None, Vec::new()));

        let selected = vec![("./s".to_string(), sentry_cli())];
        let planned = plan(&sel(&selected), &[], None, None, None, &npm_and_cargo(), counter()).unwrap();
        assert_eq!(planned.proxy.map(|p| (p.port, p.hosts)), Some((29003, npm_and_cargo())));

        let i = Intercept {
            port: 29000,
            hosts: npm_and_cargo(),
            caches: npm_and_cargo(),
            git: None,
            lfs: None,
            proxy_env: Vec::new(),
            bundle: "/b".into(),
            installed: None,
            secret: None,
        };
        let spec = broker_spec(&[], Some(&i)).expect("a broker file without claims");
        let text = brokerfile::serialize(&spec);
        assert_eq!(
            text,
            "proxy-listen 29000 index.crates.io registry.npmjs.org static.crates.io\n\
             proxy-fallback 29000 index.crates.io registry.npmjs.org static.crates.io\n"
        );
        assert_eq!(brokerfile::parse(&text), Ok(spec));

        let mixed = Intercept {
            hosts: vec!["api.github.com".into(), "registry.npmjs.org".into()],
            caches: vec!["registry.npmjs.org".into()],
            ..i
        };
        let spec = broker_spec(&[], Some(&mixed)).unwrap();
        let text = brokerfile::serialize(&spec);
        assert_eq!(text, "proxy-listen 29000 api.github.com registry.npmjs.org\nproxy-fallback 29000 registry.npmjs.org\n");
        assert_eq!(brokerfile::parse(&text), Ok(spec));
    }

    #[test]
    fn a_host_an_intercept_claim_takes_stays_the_claims() {
        let npm = intercept_of(
            "npm",
            serde_json::json!(["registry.npmjs.org", "static.crates.io"]),
            Some(serde_json::json!({ "hosts": ["static.crates.io"] })),
        );
        let selected = vec![("./npm".to_string(), npm)];
        let planned = plan(&sel(&selected), &[], None, None, None, &npm_and_cargo(), counter()).unwrap();
        assert_eq!(planned.proxy.unwrap().hosts, ["index.crates.io", "registry.npmjs.org"]);
        assert_eq!(planned.git.unwrap().hosts, ["static.crates.io"]);
        assert_eq!(planned.caches, ["index.crates.io"]);
    }

    pub(crate) const NOW: u64 = 1_800_000_000;

    const REAL_ACCESS_SIGNATURE: &str = "UkVBTC1hY2Nlc3Mtc2lnbmF0dXJl";

    pub(crate) fn codex() -> Claim {
        let path = format!("{}/tests/fixtures/features/codex/devcontainer-feature.json", env!("CARGO_MANIFEST_DIR"));
        let feature: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        claim::from_customizations("./codex", feature.get("customizations")).unwrap().remove(0)
    }

    fn id_claims(account: serde_json::Value) -> (String, String) {
        let header = serde_json::json!({ "alg": "RS256", "typ": "JWT", "kid": "k1" });
        let mut claims = serde_json::json!({ "email": "me@example.com", "iat": NOW - 100, "exp": NOW + 3500 });
        if !account.is_null() {
            claims["https://api.openai.com/auth"] = serde_json::json!({ "chatgpt_account_id": account, "chatgpt_plan_type": "plus" });
        }
        (header.to_string(), claims.to_string())
    }

    pub(crate) fn chatgpt_login(account: &str) -> Login {
        let access = jwt::tests::token(
            serde_json::json!({
                "iss": "https://auth.openai.com",
                "iat": NOW - 100,
                "exp": NOW + 3600,
                "jti": "real-jti",
                "https://api.openai.com/auth": { "chatgpt_account_id": account, "chatgpt_plan_type": "plus" },
            }),
            REAL_ACCESS_SIGNATURE,
        );
        Login {
            credential: "chatgpt".into(),
            access,
            expires_at: Some(NOW + 3600),
            refresh: true,
            id: Some(id_claims(account.into())),
        }
    }

    fn codex_render(prior: &[InstanceClaim], held: &Held, now: u64, mint: impl FnMut(&Claim) -> Result<String>) -> (InstanceClaim, Rendered) {
        let own = Mount { target: "/home/dev/.codex".into(), per_instance: true };
        codex_render_under(&[shared("/workspaces/x"), own], prior, held, now, mint)
    }

    fn codex_render_under(
        targets: &[Mount],
        prior: &[InstanceClaim],
        held: &Held,
        now: u64,
        mut mint: impl FnMut(&Claim) -> Result<String>,
    ) -> (InstanceClaim, Rendered) {
        let selected = select(vec![("./codex".to_string(), codex())]).unwrap();
        let mut rec = plan(&selected, prior, None, None, None, &[], &mut mint).unwrap().claims.remove(0);
        if let Held::Login(login) = held {
            mint_file_phantoms(&selected[0], &mut rec, login, "/home/dev", targets, &mut mint).unwrap();
        }
        let rendered = render_files(&selected[0], &rec, "/home/dev", "dev", targets, held, now);
        rec.files = rendered.files.clone();
        (rec, rendered)
    }

    pub(crate) fn codex_auth_json(login: &Login, prior: &[InstanceClaim], now: u64, mint: impl FnMut(&Claim) -> Result<String>) -> (InstanceClaim, String) {
        let (rec, rendered) = codex_render(prior, &Held::Login(login.clone()), now, mint);
        assert!(rendered.warnings.is_empty() && rendered.unwritten.is_empty(), "{rendered:?}");
        let [file] = &rec.files[..] else { panic!("one file: {:?}", rec.files) };
        assert_eq!((file.path.as_str(), file.owner.as_str()), ("/home/dev/.codex/auth.json", "dev"));
        let content = file.content.clone();
        (rec, content)
    }

    #[derive(Debug)]
    pub(crate) struct CodexAuth {
        pub access: String,
        pub id: String,
        pub refresh: String,
        pub account: Option<String>,
        pub last_refresh: u64,
    }

    pub(crate) fn codex_accepts(text: &str) -> Result<CodexAuth, String> {
        let doc: serde_json::Value = serde_json::from_str(text).map_err(|e| format!("`AuthDotJson` isn't JSON: {e}"))?;
        let string = |v: &serde_json::Value, what: &str| v.as_str().map(str::to_string).ok_or(format!("`{what}` isn't a string"));
        let api_key = doc.get("OPENAI_API_KEY").unwrap_or(&serde_json::Value::Null);
        if !api_key.is_null() && !api_key.is_string() {
            return Err("`OPENAI_API_KEY` is an `Option<String>`".into());
        }
        match doc.get("auth_mode") {
            Some(mode) if mode != "chatgpt" => return Err(format!("`resolved_mode` is `{mode}`, not `AuthMode::Chatgpt`")),
            None if !api_key.is_null() => return Err("`resolved_mode` is `AuthMode::ApiKey`: `OPENAI_API_KEY` isn't null".into()),
            _ => {}
        }
        let tokens = doc.get("tokens").ok_or("`get_token_data`: no `tokens`")?;
        let last_refresh = doc.get("last_refresh").ok_or("`get_token_data`: no `last_refresh`")?;
        let last_refresh =
            last_refresh.as_str().and_then(crate::broker::lfs::parse_rfc3339).ok_or("`last_refresh` isn't a `DateTime<Utc>`")?;
        let decode_jwt_payload = |jwt: &str| -> Result<serde_json::Value, String> {
            let mut parts = jwt.split('.');
            let (Some(h), Some(p), Some(s)) = (parts.next(), parts.next(), parts.next()) else { return Err("`InvalidFormat`".into()) };
            if h.is_empty() || p.is_empty() || s.is_empty() {
                return Err("`InvalidFormat`".into());
            }
            let payload = jwt::base64url_decode(p).ok_or("the payload isn't `URL_SAFE_NO_PAD`")?;
            serde_json::from_slice(&payload).map_err(|e| format!("the payload isn't JSON: {e}"))
        };
        let id = string(&tokens["id_token"], "id_token")?;
        decode_jwt_payload(&id).map_err(|e| format!("`parse_chatgpt_jwt_claims`: {e}"))?;
        let account = match &tokens["account_id"] {
            serde_json::Value::Null => None,
            v => Some(string(v, "account_id")?),
        };
        Ok(CodexAuth {
            access: string(&tokens["access_token"], "access_token")?,
            id,
            refresh: string(&tokens["refresh_token"], "refresh_token")?,
            account,
            last_refresh,
        })
    }

    #[test]
    fn a_codex_instance_starts_logged_in_from_the_homes_chatgpt_login_with_phantoms_only() {
        let login = chatgpt_login("acct-1");
        let mut minted = 0;
        let (rec, text) = codex_auth_json(&login, &[], NOW, |c| {
            minted += 1;
            mint_phantom(c)
        });
        assert_eq!(minted, 3, "the claim's phantom, then the refresh and id phantoms at run");
        for kind in [REFRESH_TOKEN, ID_TOKEN] {
            assert!(rec.minted[kind].starts_with("dsbx_chatgpt_") && rec.minted[kind] != rec.phantom, "{:?}", rec.minted);
        }
        let auth = codex_accepts(&text).unwrap();
        assert_eq!((auth.account.as_deref(), auth.last_refresh), (Some("acct-1"), NOW));
        assert_eq!(auth.refresh, rec.minted[REFRESH_TOKEN]);
        let real = jwt::parse(&login.access).unwrap();
        let access = jwt::parse(&auth.access).unwrap();
        assert_eq!((access.signature, &access.header), (rec.phantom.as_str(), &real.header), "the instance's phantom is its marker");
        assert_eq!((access.claims["iat"].as_u64(), access.claims["exp"].as_u64()), (Some(NOW), Some(NOW + 3600)), "the real token's remaining life");
        assert_eq!(access.claims["https://api.openai.com/auth"], real.claims["https://api.openai.com/auth"]);
        assert!(access.claims.get("jti").is_none());
        let id = jwt::parse(&auth.id).unwrap();
        assert_eq!(id.signature, rec.minted[ID_TOKEN]);
        assert_eq!((id.claims["email"].as_str(), id.claims["exp"].as_u64()), (Some("me@example.com"), Some(NOW + 3600)), "its own span");
        assert_eq!(by_phantom(std::slice::from_ref(&rec), &auth.access).map(|c| c.kind.as_str()), Some("chatgpt"));
        assert_eq!(rec.minted_kind(&auth.refresh), Some(REFRESH_TOKEN));
        assert_eq!(rec.minted_kind(&auth.id), Some(ID_TOKEN));
        assert!(!text.contains(&login.access) && !text.contains(REAL_ACCESS_SIGNATURE), "nothing real: {text}");

        let spec = broker_spec(std::slice::from_ref(&rec), None).unwrap();
        assert_eq!(brokerfile::parse(&brokerfile::serialize(&spec)), Ok(spec), "the content holds the phantom the helper checks for");

        let (again, text) = codex_auth_json(&login, std::slice::from_ref(&rec), NOW + 50, |_| panic!("minted once"));
        assert_eq!((&again.phantom, &again.minted), (&rec.phantom, &rec.minted), "a rebuild keeps every marker");
        let later = codex_accepts(&text).unwrap();
        assert_eq!((later.refresh, jwt::parse(&later.id).unwrap().signature), (auth.refresh, rec.minted[ID_TOKEN].as_str()));
        assert_eq!((jwt::parse(&later.access).unwrap().claims["iat"].as_u64(), later.last_refresh), (Some(NOW + 50), NOW + 50), "fresh JWT phantoms");
    }

    #[test]
    fn the_login_variables_are_json_escaped_so_no_value_leaves_its_string() {
        for account in ["a\",\"OPENAI_API_KEY\":\"sk-proj-REAL\"},\"x\":{\"y\":\"", "back\\slash\n\u{0}\u{7f}", "{now}{phantom}{accessToken}", "é\u{2028}"] {
            let mut login = chatgpt_login("acct-1");
            login.id = Some(id_claims(account.into()));
            let (_, text) = codex_auth_json(&login, &[], NOW, mint_phantom);
            let auth = codex_accepts(&text).unwrap_or_else(|e| panic!("{account:?}: {e}: {text}"));
            assert_eq!(auth.account.as_deref(), Some(account), "verbatim, nothing substituted inside it");
            let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert_eq!((doc["OPENAI_API_KEY"].is_null(), doc.as_object().unwrap().len()), (true, 4), "{text}");
        }
        assert_eq!(substitute("{a}{{b}}{", &[("{a}", "{b}".into()), ("{b}", "x".into())]), "{b}{x}{");
    }

    #[test]
    fn without_a_usable_login_on_the_home_auth_json_is_left_to_codex() {
        let (rec, rendered) = codex_render(&[], &Held::Nothing, NOW, mint_phantom);
        assert!(rendered.files.is_empty() && rendered.unwritten.is_empty() && rendered.warnings.is_empty(), "no credential: silent");
        assert!(rec.minted.is_empty());

        let pasted = Held::Unusable("credential `chatgpt` holds a pasted token, not a login".into());
        let (_, rendered) = codex_render(&[], &pasted, NOW, mint_phantom);
        assert!(rendered.files.is_empty(), "{rendered:?}");
        assert_eq!(
            rendered.notes(),
            ["feature `./codex`: `/home/dev/.codex/auth.json` isn't written, so its tool logs in itself: credential `chatgpt` holds a pasted token, not a login"]
        );

        type Spoil = fn(&mut Login);
        let cases: [(Spoil, &str); 5] = [
            (|l| l.access = "not-a-jwt".into(), "credential `chatgpt`'s access token isn't a JWT"),
            (|l| l.id = None, "credential `chatgpt` holds no id token"),
            (|l| l.id = Some(("not json".into(), "{}".into())), "credential `chatgpt` holds no id token"),
            (|l| l.refresh = false, "credential `chatgpt` holds no refresh token"),
            (|l| l.id = Some(id_claims(serde_json::Value::Null)), "credential `chatgpt`'s id token names no account"),
        ];
        for (spoil, why) in cases {
            let mut login = chatgpt_login("acct-1");
            spoil(&mut login);
            let (rec, rendered) = codex_render(&[], &Held::Login(login), NOW, mint_phantom);
            assert!(rendered.files.is_empty() && rendered.warnings.is_empty(), "{why}: {rendered:?}");
            assert!(rendered.notes()[0].ends_with(&format!("logs in itself: {why}")), "{:?}", rendered.notes());
            assert!(rec.minted.is_empty(), "{why}: nothing minted for a file that isn't written: {:?}", rec.minted);
        }

        let (rec, rendered) =
            codex_render_under(&[shared("/home/dev/.codex")], &[], &Held::Login(chatgpt_login("acct-1")), NOW, mint_phantom);
        assert!(rendered.files.is_empty() && rendered.warnings[0].contains("isn't this instance's own"), "{rendered:?}");
        assert!(rec.minted.is_empty(), "nothing minted for a file under a shared mount: {:?}", rec.minted);
    }

    #[test]
    fn a_login_during_the_run_drops_the_login_files_it_rendered_and_keeps_the_others() {
        let (mut rec, _) = codex_auth_json(&chatgpt_login("acct-1"), &[], NOW, mint_phantom);
        assert!(rec.files[0].from_login);
        let plain = File { path: "/home/dev/.other/token".into(), owner: "dev".into(), content: rec.phantom.clone(), from_login: false };
        rec.files.push(plain.clone());

        let mut written = vec![rec.clone()];
        keep_minted(&mut written, std::slice::from_ref(&rec));
        assert_eq!(written[0], rec, "the same markers: no login happened");

        let mut on_disk = rec.clone();
        on_disk.minted.insert(ID_TOKEN.into(), "dsbx_chatgpt_idlogin".into());
        let mut written = vec![rec.clone()];
        keep_minted(&mut written, &[on_disk]);
        assert_eq!(written[0].minted[ID_TOKEN], "dsbx_chatgpt_idlogin");
        assert_eq!(written[0].files, [plain], "the tool wrote its own after that login");

        #[derive(Serialize, Deserialize)]
        struct Saved {
            files: Vec<File>,
        }
        let text = toml::to_string(&Saved { files: rec.files.clone() }).unwrap();
        assert_eq!(text.matches("from_login").count(), 1, "left out when false: {text}");
        assert_eq!(toml::from_str::<Saved>(&text).unwrap().files, rec.files);
    }
}
