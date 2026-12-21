//! A feature's credential claims: `customizations.devsandbox.credentials`
//! in its `devcontainer-feature.json`, an object keyed by credential kind
//! (`sentry`, `github`), the kind a config's `access.<credential>` and the
//! home's credentials name. The contract is
//! docs/architecture/credentials/claims.md.
//! Data only: parsed and validated here, acted on elsewhere.
//!
//! A claim splits in two. [`Pinned`] is what the home approves and binds
//! the secret to; its canonical JSON hashes into [`Claim::version`].
//! [`Wiring`] (`phantom`, `baseUrl`, `ca`, `git`) is what devsandbox sets up
//! in the container, left out of the version: the container could ignore
//! it anyway. Lists whose order means nothing are sorted at parse, so the
//! version changes with the claim's meaning, never with its layout.
//!
//! Strict on purpose (unknown fields refused): a field the home couldn't
//! see in the pinned part would be one no approval covered.

#![cfg_attr(not(unix), allow(dead_code, reason = "off unix, the broker modules that read the fences and routes (`policy`, `orgs`) aren't built"))]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const TOKEN: &str = "{token}";
pub const PHANTOM: &str = "{phantom}";
pub const BASE_URL: &str = "{baseUrl}";
pub const ACCESS_JWT: &str = "{accessToken}";
pub const ID_JWT: &str = "{idToken}";
pub const REFRESH_PHANTOM: &str = "{refreshToken}";
pub const ACCOUNT_ID: &str = "{accountId}";
pub const NOW: &str = "{now}";
pub const JSON_VARS: [&str; 5] = [ACCESS_JWT, ID_JWT, REFRESH_PHANTOM, ACCOUNT_ID, NOW];

const MAX_INJECT: usize = 2;
pub const MAX_HOLD_SECS: u32 = 3600;
const MAX_TEMPLATE: usize = 64 * 1024;
const MAX_KIND: usize = 32;
pub const MCP_NAMESPACE: &str = "mcp:";
const MAX_PREFIX: usize = 32;
pub const OTHER_SCOPE: &str = "other";
pub const GRAPHQL_PATH: &str = "/graphql";

const FIELDS: &[&str] = &[
    "upstreams", "mode", "inject", "phantom", "git", "baseUrl", "rewrite", "login", "check",
    "checkShows", "mint", "scopes", "never", "other", "presence", "hold", "refusal", "fence", "ca", "lfs",
    "tokens", "orgs", "note", "revoke", "brokered", "browserRefused", "websocket", "bare",
];

const MAX_NOTE: usize = 1024;

const MAX_ACCEPT: usize = 8;

const MAX_ACCOUNT: usize = 4;

const MAX_HINT: usize = 256;

const MAX_CLAIM_KEY: usize = 128;

pub const LOOPBACK: &str = "loopback";

#[derive(Debug, Clone, PartialEq)]
pub struct Claim {
    pub kind: String,
    pub pinned: Pinned,
    pub wiring: Wiring,
}

impl Claim {
    pub fn canonical(&self) -> String {
        #[derive(Serialize)]
        struct Canonical<'a> {
            kind: &'a str,
            claim: &'a Pinned,
        }
        serde_json::to_string(&Canonical { kind: &self.kind, claim: &self.pinned })
            .expect("a claim always serializes: every map key is a string")
    }

    pub fn version(&self) -> String {
        hex::encode(&Sha256::digest(self.canonical().as_bytes())[..])
    }
}

pub fn from_canonical(canonical: &str) -> Result<(String, Pinned)> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Canonical {
        kind: String,
        claim: Pinned,
    }
    let c: Canonical = serde_json::from_str(canonical).context("an approved claim version doesn't read back")?;
    Ok((c.kind, c.claim))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Pinned {
    pub upstreams: Vec<Upstream>,
    pub mode: Mode,
    pub inject: Vec<Slot>,
    pub rewrite: Vec<Rewrite>,
    pub login: Vec<Login>,
    pub check: Option<Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_shows: Option<String>,
    pub mint: Option<Mint>,
    pub scopes: BTreeMap<String, Scope>,
    pub never: Vec<Route>,
    #[serde(default, skip_serializing_if = "Other::is_ask")]
    pub other: Other,
    pub presence: Vec<Presence>,
    pub hold: Option<u32>,
    pub refusal: Option<Refusal>,
    pub fence: BTreeMap<Route, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orgs: Option<Orgs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lfs: Option<Lfs>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<Tokens>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brokered: Option<Brokered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_refused: Option<BrowserRefused>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub websocket: Vec<Route>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bare: Vec<Route>,
    #[serde(skip)]
    pub note: Option<String>,
    #[serde(skip)]
    pub revoke: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BrowserRefused {
    pub authorize: Vec<String>,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Brokered {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub register: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authorize: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect_uri: Option<String>,
    pub token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoke: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub body: Body,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_body: Option<Body>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub account_claims: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<Vec<String>>,
    pub hold: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<Device>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Device {
    pub usercode: String,
    pub poll: String,
    pub redirect_uri: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endpoint {
    Token,
    DeviceCode,
    DevicePoll,
}

impl Brokered {
    pub fn endpoint(&self, url: &str) -> Option<Endpoint> {
        if self.token == url {
            return Some(Endpoint::Token);
        }
        let d = self.device.as_ref()?;
        match url {
            u if u == d.usercode => Some(Endpoint::DeviceCode),
            u if u == d.poll => Some(Endpoint::DevicePoll),
            _ => None,
        }
    }

    pub fn refresh_encoding(&self) -> Body {
        self.refresh_body.unwrap_or(self.body)
    }

    pub fn url(&self, endpoint: Endpoint) -> &str {
        match (endpoint, &self.device) {
            (Endpoint::DeviceCode, Some(d)) => &d.usercode,
            (Endpoint::DevicePoll, Some(d)) => &d.poll,
            _ => &self.token,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Body {
    Json,
    #[default]
    Form,
}

impl Body {
    pub fn is_form(&self) -> bool {
        *self == Body::Form
    }

    pub fn media_type(self) -> &'static str {
        match self {
            Body::Json => "application/json",
            Body::Form => "application/x-www-form-urlencoded",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tokens {
    #[serde(default, rename = "as", skip_serializing_if = "Vec::is_empty")]
    pub as_: Vec<TokenKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accept: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broad: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TokenKind {
    App,
    User,
}

impl TokenKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::App => "app",
            TokenKind::User => "user",
        }
    }

    pub fn parse(s: &str) -> Result<TokenKind> {
        match s {
            "app" => Ok(TokenKind::App),
            "user" => Ok(TokenKind::User),
            _ => bail!("`{s}` isn't a token kind: `user` or `app`"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Orgs {
    pub var: String,
    pub resolve: Route,
    pub id: String,
    #[serde(default)]
    pub lists: BTreeMap<Route, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lfs {
    pub hosts: Vec<String>,
    pub upload: String,
}

impl Pinned {
    pub fn fenced(&self) -> bool {
        !self.fence.is_empty()
    }

    pub fn graphql(&self) -> bool {
        self.scopes.values().flat_map(|s| &s.routes).chain(&self.never).any(Route::is_graphql)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upstream {
    pub host: String,
    pub private: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auth: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass: Vec<Route>,
    #[serde(default, rename = "authRoutes", skip_serializing_if = "Vec::is_empty")]
    pub auth_routes: Vec<Route>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Other {
    #[default]
    Ask,
    Deny,
}

impl Other {
    fn is_ask(&self) -> bool {
        *self == Other::Ask
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    BaseUrl,
    Intercept,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Slot {
    Header { name: String, format: String },
    Basic { username: String },
    Query { param: String },
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rewrite {
    pub route: Route,
    pub fields: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    tag = "method",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Login {
    Paste {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hint: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        create: Option<Create>,
    },
    Device {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        device_url: String,
        token_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        broad: bool,
    },
    Browser {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_id: Option<String>,
        authorize_url: String,
        token_url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        register_url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resource: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        broad: bool,
    },
    GithubAppManifest {},
    OpenaiDevice {
        page: String,
    },
}

impl Login {
    pub fn broad(&self) -> bool {
        matches!(self, Login::Device { broad: true, .. } | Login::Browser { broad: true, .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub url: String,
    #[serde(default)]
    pub permissions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mint {
    GithubApp,
    OauthRefresh,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub routes: Vec<Route>,
    pub permissions: BTreeMap<String, Level>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Read,
    Write,
    Admin,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Read => "read",
            Level::Write => "write",
            Level::Admin => "admin",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Presence {
    Route { route: Route, target: String },
    Ref { pattern: String, on: Vec<RefOp> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RefOp {
    Create,
    Update,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "shape", rename_all = "kebab-case", deny_unknown_fields)]
pub enum Refusal {
    Json { field: String },
    Anthropic {},
    Git {},
    Mcp {},
    Oauth {},
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Wiring {
    pub phantom: Phantom,
    pub base_url: Option<BaseUrl>,
    pub ca: Option<Ca>,
    pub git: Option<Git>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Phantom {
    pub prefix: Option<String>,
    pub env: Vec<String>,
    pub files: Vec<PhantomFile>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhantomFile {
    pub path: String,
    pub template: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BaseUrl {
    pub env: String,
    pub upstream: String,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ca {
    pub env: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Git {
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Method {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
    Options,
}

const METHODS: &[(Method, &str)] = &[
    (Method::Get, "GET"),
    (Method::Head, "HEAD"),
    (Method::Post, "POST"),
    (Method::Put, "PUT"),
    (Method::Patch, "PATCH"),
    (Method::Delete, "DELETE"),
    (Method::Options, "OPTIONS"),
];

impl Method {
    pub fn as_str(self) -> &'static str {
        METHODS.iter().find(|(m, _)| *m == self).map(|(_, s)| *s).expect("every method is listed")
    }

    pub fn parse(s: &str) -> Option<Method> {
        METHODS.iter().find(|(_, name)| *name == s).map(|(m, _)| *m)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Route {
    Http { method: Method, path: String },
    GraphqlQuery,
    GraphqlMutation(String),
}

impl Route {
    pub fn parse(s: &str) -> Result<Route> {
        if s == "graphql query" {
            return Ok(Route::GraphqlQuery);
        }
        if let Some(name) = s.strip_prefix("graphql mutation ") {
            if !is_ident(name, false) {
                bail!("`{s}`: `{name}` isn't a GraphQL name");
            }
            return Ok(Route::GraphqlMutation(name.to_string()));
        }
        if s.starts_with("graphql ") {
            bail!("`{s}`: write `graphql query` or `graphql mutation <name>`");
        }
        let Some((m, path)) = s.split_once(' ') else {
            bail!("`{s}`: write `METHOD /path` or `graphql mutation <name>`");
        };
        let Some(method) = Method::parse(m) else {
            let all: Vec<&str> = METHODS.iter().map(|(_, s)| *s).collect();
            bail!("`{s}`: `{m}` isn't one of {}", all.join(", "));
        };
        check_path(path).with_context(|| format!("`{s}`"))?;
        Ok(Route::Http { method, path: path.to_string() })
    }

    pub fn vars(&self) -> Vec<&str> {
        match self {
            Route::Http { path, .. } => {
                path.split_once('?').map_or(path.as_str(), |(p, _)| p).split('/').filter_map(path_var).collect()
            }
            Route::GraphqlQuery | Route::GraphqlMutation(_) => Vec::new(),
        }
    }

    pub fn is_graphql(&self) -> bool {
        !matches!(self, Route::Http { .. })
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Route::Http { method, path } => write!(f, "{} {path}", method.as_str()),
            Route::GraphqlQuery => write!(f, "graphql query"),
            Route::GraphqlMutation(name) => write!(f, "graphql mutation {name}"),
        }
    }
}

impl Serialize for Route {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Route {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Route, D::Error> {
        let s = String::deserialize(d)?;
        Route::parse(&s).map_err(|e| serde::de::Error::custom(format!("{e:#}")))
    }
}

pub fn from_customizations(feature: &str, customizations: Option<&Value>) -> Result<Vec<Claim>> {
    match customizations.and_then(|c| c.pointer("/devsandbox/credentials")) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(credentials) => parse_all(feature, credentials),
    }
}

fn parse_all(feature: &str, credentials: &Value) -> Result<Vec<Claim>> {
    let Some(map) = credentials.as_object() else {
        bail!(
            "feature `{feature}`: `customizations.devsandbox.credentials` must be an object keyed by credential kind"
        );
    };
    map.iter()
        .map(|(kind, claim)| {
            parse(kind, claim).with_context(|| format!("feature `{feature}`: credential `{kind}`"))
        })
        .collect()
}

pub fn check_kind(kind: &str) -> Result<()> {
    let part = kind.strip_prefix(MCP_NAMESPACE).unwrap_or(kind);
    if kind.len() > MAX_KIND
        || !part.starts_with(|c: char| c.is_ascii_lowercase())
        || !part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!(
            "the kind must be lowercase letters, digits and `-`, starting with a letter, optionally after `{MCP_NAMESPACE}`, \
             at most {MAX_KIND} bytes"
        );
    }
    Ok(())
}

pub fn parse(kind: &str, value: &Value) -> Result<Claim> {
    if let Some(builtin) = super::builtin::by_kind(kind) {
        return wire_builtin(builtin, value);
    }
    if super::builtin::is_builtin(kind) {
        bail!("`{kind}` is a built-in claim this build can't read");
    }
    let claim = parse_claim(kind, value, false)?;
    for u in &claim.pinned.upstreams {
        let owner = super::builtin::all().iter().find(|b| b.pinned.upstreams.iter().any(|bu| bu.host == u.host));
        if let Some(b) = owner {
            bail!(
                "`upstreams`: `{}` is the built-in `{}` claim's: wire it through `credentials.{}` instead",
                u.host,
                b.kind,
                b.kind
            );
        }
    }
    Ok(claim)
}

pub(super) fn parse_builtin(kind: &str, value: &Value) -> Result<Claim> {
    parse_claim(kind, value, true)
}

#[cfg(test)]
pub(crate) fn parse_test_builtin(kind: &str, value: &Value) -> Result<Claim> {
    parse_builtin(kind, value)
}

const WIRING_FIELDS: &[&str] = &["phantom", "ca", "git", "baseUrl"];
const BUILTIN_WIRING: &[&str] = &["phantom", "ca"];

fn wire_builtin(builtin: &Claim, value: &Value) -> Result<Claim> {
    let kind = &builtin.kind;
    let Some(obj) = value.as_object() else {
        bail!("must be an object");
    };
    if let Some(k) = obj.keys().find(|k| !BUILTIN_WIRING.contains(&k.as_str())) {
        if FIELDS.contains(&k.as_str()) {
            bail!(
                "`{k}` isn't a feature's to set on the built-in `{kind}` claim: a feature wires it with `phantom` (env vars and files, no `prefix`) and `ca` only"
            );
        }
        bail!("unknown field `{k}`");
    }
    let p = &builtin.pinned;
    let raw: Option<RawPhantom> = field(obj, "phantom")?;
    if raw.as_ref().is_some_and(|r| r.prefix.is_some()) {
        bail!("`phantom.prefix` is the built-in `{kind}` claim's own: every wiring shares its one phantom");
    }
    let mut env_names = BTreeSet::new();
    let phantom = match raw {
        None => Phantom::default(),
        raw => phantom(raw, p.mode, &p.inject, p.brokered.as_ref(), &mut env_names)?,
    };
    let ca = ca(field(obj, "ca")?, p.mode, &mut env_names)?;
    Ok(Claim { kind: kind.clone(), pinned: p.clone(), wiring: Wiring { phantom, base_url: None, ca, git: None } })
}

fn parse_claim(kind: &str, value: &Value, builtin: bool) -> Result<Claim> {
    check_kind(kind)?;
    if !builtin && kind.starts_with(MCP_NAMESPACE) {
        bail!("the `{MCP_NAMESPACE}` kinds are devsandbox's own, for its built-in MCP claims");
    }
    let Some(obj) = value.as_object() else {
        bail!("must be an object");
    };
    if let Some(unknown) = obj.keys().find(|k| !FIELDS.contains(&k.as_str())) {
        bail!("unknown field `{unknown}`");
    }
    if !builtin && obj.contains_key("note") {
        bail!("`note` is for a built-in claim: what `devsandbox login` says about its provider");
    }
    if !builtin && obj.contains_key("revoke") {
        bail!("`revoke` is for a built-in claim: where its provider revokes a login devsandbox replaced");
    }
    if !builtin && obj.contains_key("brokered") {
        bail!("`brokered` is for a built-in claim: the provider login devsandbox brokers");
    }
    if !builtin && obj.contains_key("bare") {
        bail!("`bare` is for a built-in claim: a call without the phantom is injected only on routes devsandbox ships");
    }
    if !builtin && obj.contains_key("browserRefused") {
        bail!("`browserRefused` is for a built-in claim: the provider's browser login devsandbox refuses from a sandbox");
    }
    if builtin && let Some(w) = WIRING_FIELDS.iter().find(|f| **f != "phantom" && obj.contains_key(**f)) {
        bail!("a built-in claim holds no wiring: `{w}` is a feature's");
    }

    let mode: Mode = required(obj, "mode")?;
    let raw_upstreams: Vec<RawUpstream> = required(obj, "upstreams")?;
    let upstreams = upstreams(raw_upstreams, mode, builtin)?;
    let first_upstream = upstreams[0].host.clone();

    let inject = inject(field(obj, "inject")?.unwrap_or_default())?;

    let mut env_names = BTreeSet::new();
    let base_url = base_url(field(obj, "baseUrl")?, mode, first_upstream, &mut env_names)?;
    let (phantom, prefix) = match builtin {
        false => (phantom(field(obj, "phantom")?, mode, &inject, None, &mut env_names)?, None),
        true => (Phantom::default(), builtin_prefix(field(obj, "phantom")?, &inject)?),
    };
    let ca = ca(field(obj, "ca")?, mode, &mut env_names)?;
    let git = git(field(obj, "git")?, mode, &upstreams)?;

    let rewrite = rewrite(field(obj, "rewrite")?.unwrap_or_default(), mode)?;
    let tokens = tokens(field(obj, "tokens")?, &inject)?;
    let brokered = brokered(field(obj, "brokered")?, &upstreams)?;
    let parts = Parts { builtin, brokered: brokered.as_ref(), upstreams: &upstreams };
    let login = login(field(obj, "login")?, &inject, tokens.as_ref(), &parts)?;
    let check = match field::<String>(obj, "check")? {
        None => None,
        Some(raw) => Some(check_route(&raw).context("`check`")?),
    };
    let check_shows: Option<String> = field(obj, "checkShows")?;
    if let Some(name) = &check_shows {
        if check.is_none() {
            bail!("`checkShows` reads `check`'s response: the claim has no `check`");
        }
        if !is_ident(name, true) {
            bail!("`checkShows`: `{name}` isn't a field name (letters, digits, `_` and `-`)");
        }
    }
    let mint: Option<Mint> = field(obj, "mint")?;
    let scopes = scopes(field(obj, "scopes")?.unwrap_or_default())?;
    let never = never(field(obj, "never")?.unwrap_or_default(), &scopes)?;
    let websocket = websocket(field(obj, "websocket")?.unwrap_or_default(), mode, &scopes)?;
    let bare = bare(field(obj, "bare")?.unwrap_or_default(), mode, &inject, &never)?;
    check_auth_routes(&upstreams, &scopes, &never, &bare)?;
    let other: Other = field(obj, "other")?.unwrap_or_default();
    check_graphql_path(&scopes, &never)?;
    let presence = presence(field(obj, "presence")?.unwrap_or_default())?;
    let hold: Option<u32> = field(obj, "hold")?;
    if let Some(secs) = hold
        && !(1..=MAX_HOLD_SECS).contains(&secs)
    {
        bail!("`hold`: {secs} isn't between 1 and {MAX_HOLD_SECS} seconds");
    }
    let note: Option<String> = field(obj, "note")?;
    if let Some(n) = &note
        && (n.trim().is_empty() || n.len() > MAX_NOTE || n.chars().any(char::is_control))
    {
        bail!("`note`: one line of up to {MAX_NOTE} bytes, no control characters");
    }
    let revoke: Option<String> = field(obj, "revoke")?;
    if let Some(r) = &revoke
        && (r.trim().is_empty() || r.len() > MAX_NOTE || r.chars().any(char::is_control))
    {
        bail!("`revoke`: one line of up to {MAX_NOTE} bytes, no control characters");
    }
    let refusal: Option<Refusal> = field(obj, "refusal")?;
    if let Some(Refusal::Json { field }) = &refusal {
        check_field_path(field).context("`refusal.field`")?;
    }
    let fence = fence(field(obj, "fence")?.unwrap_or_default())?;
    let lfs = lfs(field(obj, "lfs")?, mode, git.as_ref(), &scopes)?;
    let orgs = orgs(field(obj, "orgs")?, &scopes)?;
    let browser_refused = browser_refused(field(obj, "browserRefused")?, &upstreams, brokered.as_ref())?;

    Ok(Claim {
        kind: kind.to_string(),
        pinned: Pinned {
            upstreams,
            mode,
            inject,
            rewrite,
            login,
            check,
            check_shows,
            mint,
            scopes,
            never,
            other,
            presence,
            hold,
            refusal,
            fence,
            orgs,
            lfs,
            tokens,
            prefix,
            brokered,
            browser_refused,
            websocket,
            bare,
            note,
            revoke,
        },
        wiring: Wiring { phantom, base_url, ca, git },
    })
}

fn builtin_prefix(raw: Option<RawPhantom>, inject: &[Slot]) -> Result<Option<String>> {
    let Some(raw) = raw else { return Ok(None) };
    if inject.is_empty() {
        bail!("`phantom` without an `inject` slot: nothing would replace it");
    }
    if !raw.env.is_empty() || !raw.files.is_empty() {
        bail!("a built-in claim's `phantom` names only its `prefix`: the features wiring it name the env vars and files");
    }
    if let Some(prefix) = &raw.prefix {
        check_prefix(prefix)?;
    }
    Ok(raw.prefix)
}

pub fn check_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty()
        || prefix.len() > MAX_PREFIX
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        bail!("`phantom.prefix`: up to {MAX_PREFIX} letters, digits, `_` and `-`");
    }
    Ok(())
}

fn field<T: DeserializeOwned>(obj: &Map<String, Value>, name: &str) -> Result<Option<T>> {
    obj.get(name)
        .map(|v| serde_json::from_value(v.clone()).with_context(|| format!("`{name}`")))
        .transpose()
}

fn required<T: DeserializeOwned>(obj: &Map<String, Value>, name: &str) -> Result<T> {
    field(obj, name)?.with_context(|| format!("`{name}` is required"))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawUpstream {
    Host(String),
    Entry(RawUpstreamEntry),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUpstreamEntry {
    host: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    auth: bool,
    #[serde(default)]
    pass: Vec<String>,
    #[serde(default, rename = "authRoutes")]
    auth_routes: Vec<String>,
}

fn upstreams(raw: Vec<RawUpstream>, mode: Mode, builtin: bool) -> Result<Vec<Upstream>> {
    if raw.is_empty() {
        bail!("`upstreams` must name at least one host");
    }
    let mut out: Vec<Upstream> = Vec::new();
    for (i, entry) in raw.into_iter().enumerate() {
        let (host, private, auth, raw_pass, raw_auth_routes) = match entry {
            RawUpstream::Host(host) => (host, false, false, Vec::new(), Vec::new()),
            RawUpstream::Entry(e) => (e.host, e.private, e.auth, e.pass, e.auth_routes),
        };
        check_host(&host).with_context(|| format!("`upstreams[{i}]`"))?;
        if out.iter().any(|u| u.host == host) {
            bail!("`upstreams[{i}]`: `{host}` is listed twice");
        }
        if auth && mode != Mode::Intercept {
            bail!("`upstreams[{i}]`: `auth` is only for `intercept` mode: an auth host is refused on its own connections");
        }
        if !auth && !raw_pass.is_empty() {
            bail!("`upstreams[{i}].pass`: only an `auth` upstream names pass-through routes; the others go by `scopes`");
        }
        let pass = pass(&raw_pass).with_context(|| format!("`upstreams[{i}].pass`"))?;
        let auth_routes = auth_routes(&raw_auth_routes, mode, auth, builtin, i)?;
        out.push(Upstream { host, private, auth, pass, auth_routes });
    }
    if out.iter().filter(|u| u.private).count() > 1 {
        bail!("`upstreams`: at most one upstream is `private`");
    }
    Ok(out)
}

fn pass(raw: &[String]) -> Result<Vec<Route>> {
    let mut out = Vec::new();
    for s in raw {
        let route = Route::parse(s)?;
        match &route {
            Route::Http { method: Method::Get | Method::Head, path } if route.vars().is_empty() && !path.contains('?') => {}
            _ => bail!("`{route}`: a pass-through route is a `GET` or `HEAD` of one literal path, no `{{var}}` or query"),
        }
        if out.contains(&route) {
            bail!("`{route}` is listed twice");
        }
        out.push(route);
    }
    out.sort();
    Ok(out)
}

fn auth_routes(raw: &[String], mode: Mode, auth: bool, builtin: bool, upstream: usize) -> Result<Vec<Route>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let field = format!("upstreams[{upstream}].authRoutes");
    let at = format!("`{field}`");
    if !builtin {
        bail!("{at} is for a built-in claim: only routes devsandbox ships are refused while a credential is granted");
    }
    if mode != Mode::Intercept {
        bail!("{at} is only for `intercept` mode, as an auth host is");
    }
    if auth {
        bail!("{at}: an `auth` upstream refuses every request already; auth routes are for an upstream not marked `auth`");
    }
    let mut out = Vec::new();
    for (i, s) in raw.iter().enumerate() {
        let at = || format!("`{field}[{i}]`");
        let route = Route::parse(s).with_context(at)?;
        match &route {
            Route::Http { path, .. } if path.contains('?') => {
                bail!("{}: `{route}` has a query: a call that drops or repeats the parameter would miss it", at())
            }
            Route::Http { .. } if route.vars().contains(&"repo") => {
                bail!("{}: `{route}` takes `{{repo}}`, which names a repo fence's repo, not an auth endpoint", at())
            }
            Route::Http { .. } => {}
            _ => bail!("{}: `{route}` isn't an HTTP route", at()),
        }
        if out.contains(&route) {
            bail!("{}: `{route}` is listed twice", at());
        }
        out.push(route);
    }
    out.sort();
    Ok(out)
}

fn check_auth_routes(upstreams: &[Upstream], scopes: &BTreeMap<String, Scope>, never: &[Route], bare: &[Route]) -> Result<()> {
    for (i, u) in upstreams.iter().enumerate() {
        for route in &u.auth_routes {
            let at = || format!("`upstreams[{i}].authRoutes`: `{route}`");
            if bare.contains(route) {
                bail!("{} is a `bare` route too", at());
            }
            if never.contains(route) {
                bail!("{} is a `never` route too", at());
            }
            if let Some((name, _)) = scopes.iter().find(|(_, s)| s.routes.contains(route)) {
                bail!("{} is in scope `{name}` too: an auth route is decided before scopes", at());
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSlot {
    header: Option<String>,
    format: Option<String>,
    basic: Option<String>,
    query: Option<String>,
}


fn inject(raw: Vec<RawSlot>) -> Result<Vec<Slot>> {
    if raw.len() > MAX_INJECT {
        bail!("`inject`: at most {MAX_INJECT} slots");
    }
    let mut out = Vec::new();
    for (i, slot) in raw.into_iter().enumerate() {
        let slot = one_slot(slot).with_context(|| format!("`inject[{i}]`"))?;
        if out.contains(&slot) {
            bail!("`inject[{i}]`: the same slot twice");
        }
        out.push(slot);
    }
    out.sort();
    Ok(out)
}

fn one_slot(raw: RawSlot) -> Result<Slot> {
    match raw {
        RawSlot { header: Some(name), format: Some(format), basic: None, query: None } => {
            if !is_http_token(&name) {
                bail!("`{name}` isn't a header name");
            }
            let name = name.to_ascii_lowercase();
            if crate::broker::upstream::RESERVED.contains(&name.as_str()) {
                bail!("`{name}` can't take a token");
            }
            if format.matches(TOKEN).count() != 1 {
                bail!("`format` must hold `{TOKEN}` once, e.g. `Bearer {TOKEN}`");
            }
            if format.chars().any(char::is_control) {
                bail!("`format` holds a control character");
            }
            Ok(Slot::Header { name, format })
        }
        RawSlot { header: Some(_), format: None, basic: None, query: None } => {
            bail!("a `header` slot needs a `format`, e.g. `Bearer {TOKEN}`")
        }
        RawSlot { header: None, format: Some(_), .. } => bail!("`format` goes with `header`"),
        RawSlot { header: None, format: None, basic: Some(username), query: None } => {
            if username.is_empty() || username.contains(':') || username.chars().any(char::is_control) {
                bail!("`basic` takes the username: non-empty, no `:` or control characters");
            }
            Ok(Slot::Basic { username })
        }
        RawSlot { header: None, format: None, basic: None, query: Some(param) } => {
            if param.is_empty() || !param.bytes().all(is_unreserved) {
                bail!("`query`: `{param}` isn't a plain query parameter name");
            }
            Ok(Slot::Query { param })
        }
        _ => bail!("name exactly one of `header` (with `format`), `basic` or `query`"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhantom {
    #[serde(default)]
    prefix: Option<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    files: Vec<RawPhantomFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPhantomFile {
    path: String,
    template: String,
}

fn phantom(
    raw: Option<RawPhantom>,
    mode: Mode,
    inject: &[Slot],
    brokered: Option<&Brokered>,
    env_names: &mut BTreeSet<String>,
) -> Result<Phantom> {
    let raw = match (raw, inject.is_empty()) {
        (None, true) => return Ok(Phantom::default()),
        (Some(_), true) => bail!("`phantom` without an `inject` slot: nothing would replace it"),
        (raw, false) => raw.unwrap_or(RawPhantom { prefix: None, env: Vec::new(), files: Vec::new() }),
    };
    if raw.env.is_empty() && raw.files.is_empty() {
        bail!("`phantom` must name an env var or a file: every injected call carries the phantom");
    }
    if let Some(prefix) = &raw.prefix {
        check_prefix(prefix)?;
    }
    for (i, name) in raw.env.iter().enumerate() {
        add_env(name, env_names).with_context(|| format!("`phantom.env[{i}]`"))?;
    }
    let mut files: Vec<PhantomFile> = Vec::new();
    for (i, file) in raw.files.into_iter().enumerate() {
        let at = || format!("`phantom.files[{i}]`");
        check_home_path(&file.path).with_context(at)?;
        if files.iter().any(|f| f.path == file.path) {
            bail!("{}: `{}` is listed twice", at(), file.path);
        }
        if file.template.len() > MAX_TEMPLATE {
            bail!("{}: the template is over {MAX_TEMPLATE} bytes", at());
        }
        let holds = |var: &str| file.template.contains(var);
        if !holds(PHANTOM) && !holds(ACCESS_JWT) {
            bail!("{}: the template must hold `{PHANTOM}` or `{ACCESS_JWT}`", at());
        }
        if mode == Mode::Intercept && holds(BASE_URL) {
            bail!("{}: `{BASE_URL}` is only for `base-url` mode", at());
        }
        if JSON_VARS.iter().any(|v| holds(v)) {
            check_json_template(&file.template).with_context(at)?;
        }
        if let Some(var) = [ACCESS_JWT, ID_JWT, REFRESH_PHANTOM, ACCOUNT_ID].into_iter().find(|v| holds(v) && brokered.is_none()) {
            bail!("{}: `{var}` is only for a built-in claim's brokered login", at());
        }
        if holds(ACCOUNT_ID) && brokered.is_some_and(|b| b.account_id.is_none()) {
            bail!("{}: `{ACCOUNT_ID}` needs the claim's `brokered.accountId`", at());
        }
        files.push(PhantomFile { path: file.path, template: file.template });
    }
    Ok(Phantom { prefix: raw.prefix, env: raw.env, files })
}

fn check_json_template(template: &str) -> Result<()> {
    let (mut quoted, mut escaped) = (false, false);
    for (i, c) in template.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            _ if !quoted => {
                if let Some(var) = JSON_VARS.iter().find(|v| template[i..].starts_with(**v)) {
                    bail!("`{var}` must be inside a JSON string: its value is JSON-escaped");
                }
            }
            _ => {}
        }
    }
    let sample = [PHANTOM, BASE_URL].iter().chain(&JSON_VARS).fold(template.to_string(), |t, var| t.replace(var, "x"));
    serde_json::from_str::<Value>(&sample).with_context(|| format!("a template with {} must be JSON", JSON_VARS.map(|v| format!("`{v}`")).join(", ")))?;
    Ok(())
}

fn base_url(
    raw: Option<String>,
    mode: Mode,
    first_upstream: String,
    env_names: &mut BTreeSet<String>,
) -> Result<Option<BaseUrl>> {
    match (mode, raw) {
        (Mode::BaseUrl, None) => bail!("`base-url` mode needs `baseUrl`, the env var that takes the loopback URL"),
        (Mode::Intercept, Some(_)) => bail!("`baseUrl` is only for `base-url` mode"),
        (Mode::Intercept, None) => Ok(None),
        (Mode::BaseUrl, Some(env)) => {
            add_env(&env, env_names).context("`baseUrl`")?;
            Ok(Some(BaseUrl { env, upstream: first_upstream }))
        }
    }
}

fn ca(raw: Option<Ca>, mode: Mode, env_names: &mut BTreeSet<String>) -> Result<Option<Ca>> {
    let Some(ca) = raw else { return Ok(None) };
    if mode != Mode::Intercept {
        bail!("`ca` is only for `intercept` mode: `base-url` is plain HTTP");
    }
    add_env(&ca.env, env_names).context("`ca.env`")?;
    Ok(Some(ca))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGit {
    hosts: Vec<String>,
}

fn git(raw: Option<RawGit>, mode: Mode, upstreams: &[Upstream]) -> Result<Option<Git>> {
    let Some(raw) = raw else { return Ok(None) };
    if mode != Mode::Intercept {
        bail!("`git` is only for `intercept` mode");
    }
    if raw.hosts.is_empty() {
        bail!("`git.hosts` must name at least one host");
    }
    for (i, host) in raw.hosts.iter().enumerate() {
        match upstreams.iter().find(|u| u.host == *host) {
            None => bail!("`git.hosts[{i}]`: `{host}` isn't one of the claim's `upstreams`"),
            Some(u) if u.auth => {
                bail!("`git.hosts[{i}]`: `{host}` is an `auth` upstream: git's proxy port would carry its other requests past the refusal")
            }
            Some(_) => {}
        }
        if raw.hosts[..i].contains(host) {
            bail!("`git.hosts[{i}]`: `{host}` is listed twice");
        }
    }
    Ok(Some(Git { hosts: raw.hosts }))
}

fn lfs(raw: Option<Lfs>, mode: Mode, git: Option<&Git>, scopes: &BTreeMap<String, Scope>) -> Result<Option<Lfs>> {
    let Some(mut raw) = raw else { return Ok(None) };
    if mode != Mode::Intercept {
        bail!("`lfs` is only for `intercept` mode");
    }
    let Some(git) = git else {
        bail!("`lfs` needs `git`: LFS batches go to the git hosts");
    };
    if raw.hosts.is_empty() {
        bail!("`lfs.hosts` must name at least one host");
    }
    for (i, host) in raw.hosts.iter().enumerate() {
        if !git.hosts.contains(host) {
            bail!("`lfs.hosts[{i}]`: `{host}` isn't one of `git.hosts`");
        }
        if raw.hosts[..i].contains(host) {
            bail!("`lfs.hosts[{i}]`: `{host}` is listed twice");
        }
    }
    if !scopes.contains_key(&raw.upload) {
        bail!("`lfs.upload`: `{}` isn't one of the claim's `scopes`", raw.upload);
    }
    raw.hosts.sort();
    Ok(Some(raw))
}

fn orgs(raw: Option<Orgs>, scopes: &BTreeMap<String, Scope>) -> Result<Option<Orgs>> {
    let Some(mut raw) = raw else { return Ok(None) };
    let var = match path_var(&raw.var) {
        Some(name) if is_ident(name, false) => name.to_string(),
        _ => bail!("`orgs.var`: `{}` isn't a whole `{{name}}` variable", raw.var),
    };
    if var == "repo" {
        bail!("`orgs.var`: `{{repo}}` is the repo fence's");
    }
    let holds = |r: &Route| r.vars().contains(&var.as_str());
    if !scopes.values().flat_map(|s| &s.routes).any(holds) {
        bail!("`orgs.var`: no scoped route holds `{}`", raw.var);
    }
    if !matches!(raw.resolve, Route::Http { method: Method::Get, .. }) {
        bail!("`orgs.resolve`: `{}` isn't a `GET` route: its answer names the id", raw.resolve);
    }
    if !holds(&raw.resolve) {
        bail!("`orgs.resolve`: `{}` has no `{}`", raw.resolve, raw.var);
    }
    if !is_ident(&raw.id, true) {
        bail!("`orgs.id`: `{}` isn't a field name (letters, digits, `_` and `-`)", raw.id);
    }
    for (route, fields) in &mut raw.lists {
        let at = || format!("`orgs.lists.{route}`");
        if route.is_graphql() {
            bail!("{}: lists are HTTP routes", at());
        }
        if !scopes.values().any(|s| s.routes.contains(route)) {
            bail!("{}: not in any of the claim's `scopes`", at());
        }
        if holds(route) {
            bail!("{}: it holds `{}`, so the fence checks it already", at(), raw.var);
        }
        if fields.is_empty() {
            bail!("{}: name at least one field", at());
        }
        for (i, f) in fields.iter().enumerate() {
            if !is_ident(f, true) {
                bail!("{}: `{f}` isn't a field name (letters, digits, `_` and `-`)", at());
            }
            if fields[..i].contains(f) {
                bail!("{}: `{f}` is listed twice", at());
            }
        }
        fields.sort();
    }
    Ok(Some(raw))
}

fn brokered(raw: Option<Brokered>, upstreams: &[Upstream]) -> Result<Option<Brokered>> {
    let Some(mut raw) = raw else { return Ok(None) };
    match (&raw.client_id, &raw.register) {
        (Some(id), None) => check_client_id(id).context("`brokered`")?,
        (None, Some(_)) => {}
        (Some(_), Some(_)) => bail!("`brokered`: `clientId` and `register` both: a login registers its client or names one"),
        (None, None) => bail!("`brokered` names no client: `clientId`, or `register` for a client registered per login"),
    }
    let registered = raw.register.is_some();
    if registered && raw.device.is_some() {
        bail!("`brokered.device` with `register`: a client registered per login is for a browser login");
    }
    if !registered && let Some(f) = [("revoke", &raw.revoke), ("resource", &raw.resource)].iter().find(|(_, v)| v.is_some()) {
        bail!("`brokered.{}` is only for `register`: a client registered per login", f.0);
    }
    match (&raw.redirect_uri, raw.authorize.is_empty(), &raw.device) {
        (Some(_), true, _) => bail!("`brokered.authorize` must name at least one URL"),
        (None, false, _) => bail!("`brokered.redirectUri` is required with `authorize`: the browser login's callback"),
        (None, true, None) => bail!("`brokered` names no login: `authorize` with `redirectUri` (a browser login), or `device`"),
        _ => {}
    }
    if let Some(register) = &raw.register {
        registered_client(&raw, register, upstreams)?;
    }
    for (i, url) in raw.authorize.iter().enumerate() {
        let at = || format!("`brokered.authorize[{i}]`");
        match registered {
            true => check_auth_route_url(url, Method::Get, upstreams).with_context(at)?,
            false => check_auth_url(url, upstreams).with_context(at)?,
        }
        if raw.authorize[..i].contains(url) {
            bail!("`brokered.authorize[{i}]`: `{url}` is listed twice");
        }
    }
    raw.authorize.sort();
    if !registered {
        if let Some(uri) = &raw.redirect_uri {
            if uri == LOOPBACK {
                bail!("`brokered.redirectUri`: `{LOOPBACK}` is only for `register`: a pinned client's callback is a URL");
            }
            check_auth_url(uri, upstreams).context("`brokered.redirectUri`")?;
        }
        check_auth_url(&raw.token, upstreams).context("`brokered.token`")?;
    }
    if raw.refresh_body == Some(raw.body) {
        bail!("`brokered.refreshBody` is `body` already: leave it out, a refresh is in `body` by default");
    }
    if let Some(d) = &raw.device {
        check_auth_url(&d.usercode, upstreams).context("`brokered.device.usercode`")?;
        check_auth_url(&d.poll, upstreams).context("`brokered.device.poll`")?;
        check_auth_url(&d.redirect_uri, upstreams).context("`brokered.device.redirectUri`")?;
        let endpoints = [&raw.token, &d.usercode, &d.poll];
        if endpoints.iter().enumerate().any(|(i, u)| endpoints[..i].contains(u)) {
            bail!("`brokered.device`: `usercode`, `poll` and `token` are three endpoints");
        }
        if raw.redirect_uri.as_ref() == Some(&d.redirect_uri) {
            bail!("`brokered.device.redirectUri` is the browser login's `redirectUri` too: an exchange's callback names its login");
        }
    }
    let named = raw.account.len() + raw.account_claims.len();
    if (named == 0 && !registered) || named > MAX_ACCOUNT {
        bail!("`brokered.account`: 1 to {MAX_ACCOUNT} fields of the token response (with `accountClaims`, of its `id_token`)");
    }
    let key = |k: &String| !k.is_empty() && k.len() <= MAX_CLAIM_KEY && !k.chars().any(char::is_control);
    if let Some(path) = &raw.account_id
        && (path.is_empty() || path.len() > MAX_ACCOUNT || !path.iter().all(key))
    {
        bail!("`brokered.accountId`: 1 to {MAX_ACCOUNT} claim names, each up to {MAX_CLAIM_KEY} bytes with no control characters");
    }
    for (i, path) in raw.account_claims.iter().enumerate() {
        if path.is_empty() || path.len() > MAX_ACCOUNT || !path.iter().all(key) {
            bail!(
                "`brokered.accountClaims[{i}]`: 1 to {MAX_ACCOUNT} claim names, each up to {MAX_CLAIM_KEY} bytes with no control characters"
            );
        }
        if raw.account_claims[..i].contains(path) {
            bail!("`brokered.accountClaims[{i}]` is listed twice");
        }
    }
    raw.account_claims.sort();
    for (i, f) in raw.account.iter().enumerate() {
        let segment = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !f.split('.').all(segment) {
            bail!("`brokered.account[{i}]`: `{f}` isn't a dotted field name (`a.b`: letters, digits and `_`)");
        }
        if raw.account[..i].contains(f) {
            bail!("`brokered.account[{i}]`: `{f}` is listed twice");
        }
    }
    raw.account.sort();
    if !(1..=MAX_HOLD_SECS).contains(&raw.hold) {
        bail!("`brokered.hold`: {} isn't between 1 and {MAX_HOLD_SECS} seconds", raw.hold);
    }
    Ok(Some(raw))
}

fn registered_client(raw: &Brokered, register: &str, upstreams: &[Upstream]) -> Result<()> {
    if !upstreams.iter().any(|u| !u.auth_routes.is_empty()) {
        bail!("`brokered.register` needs an upstream with `authRoutes`: a client registered per login logs in on auth routes");
    }
    if raw.redirect_uri.as_deref() != Some(LOOPBACK) {
        bail!("`brokered.redirectUri` must be `{LOOPBACK}` with `register`: the tool's own callback, registered per login");
    }
    check_auth_route_url(register, Method::Post, upstreams).context("`brokered.register`")?;
    check_auth_route_url(&raw.token, Method::Post, upstreams).context("`brokered.token`")?;
    if let Some(revoke) = &raw.revoke {
        check_auth_route_url(revoke, Method::Post, upstreams).context("`brokered.revoke`")?;
    }
    if raw.token == register || raw.revoke.as_deref() == Some(register) {
        bail!("`brokered.register` is the `token` or `revoke` URL too: registering a client is its own endpoint");
    }
    if let Some(r) = &raw.resource {
        check_https_url(r).context("`brokered.resource`")?;
        if r.contains('#') {
            bail!("`brokered.resource` `{r}` has a fragment");
        }
    }
    Ok(())
}

fn check_auth_route_url(url: &str, method: Method, upstreams: &[Upstream]) -> Result<()> {
    check_https_url(url)?;
    if url.contains(['?', '#', '{', '}']) {
        bail!("`{url}` has a query, a fragment or a `{{var}}`: a pinned endpoint is one concrete URL");
    }
    let rest = url.trim_start_matches("https://");
    let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let route = Route::Http { method, path: path.to_string() };
    if !upstreams.iter().any(|u| u.host == host && u.auth_routes.contains(&route)) {
        bail!("`{url}`: `{route}` isn't one of `{host}`'s `authRoutes`");
    }
    Ok(())
}

fn browser_refused(
    raw: Option<BrowserRefused>,
    upstreams: &[Upstream],
    brokered: Option<&Brokered>,
) -> Result<Option<BrowserRefused>> {
    let Some(mut raw) = raw else { return Ok(None) };
    if raw.authorize.is_empty() {
        bail!("`browserRefused.authorize` must name at least one URL");
    }
    for (i, url) in raw.authorize.iter().enumerate() {
        let at = || format!("`browserRefused.authorize[{i}]`");
        check_auth_url(url, upstreams).with_context(at)?;
        if raw.authorize[..i].contains(url) {
            bail!("{}: `{url}` is listed twice", at());
        }
        if brokered.is_some_and(|b| b.authorize.contains(url)) {
            bail!("{}: `{url}` is a `brokered.authorize` URL too: an authorize URL is brokered or refused, not both", at());
        }
    }
    raw.authorize.sort();
    let hint = &raw.hint;
    if hint.trim().is_empty() || hint.len() > MAX_HINT || hint.chars().any(char::is_control) {
        bail!("`browserRefused.hint`: one line of up to {MAX_HINT} bytes, no control characters");
    }
    Ok(Some(raw))
}

fn check_auth_url(url: &str, upstreams: &[Upstream]) -> Result<()> {
    check_https_url(url)?;
    if url.contains(['?', '#']) {
        bail!("`{url}` has a query or fragment");
    }
    let host = url.trim_start_matches("https://").split('/').next().unwrap_or_default();
    if !upstreams.iter().any(|u| u.auth && u.host == host) {
        bail!("`{url}`: `{host}` isn't one of the claim's `auth` upstreams (an `intercept` claim's)");
    }
    Ok(())
}

fn tokens(raw: Option<Tokens>, inject: &[Slot]) -> Result<Option<Tokens>> {
    let Some(mut raw) = raw else { return Ok(None) };
    if inject.is_empty() {
        bail!("`tokens` without an `inject` slot: there is no secret");
    }
    if raw.as_.is_empty() && raw.accept.is_empty() && raw.broad.is_empty() && raw.expiry.is_none() {
        bail!("`tokens` names nothing: `as`, `accept`, `broad` or `expiry`");
    }
    raw.as_.sort();
    if raw.as_.windows(2).any(|w| w[0] == w[1]) {
        bail!("`tokens.as`: a kind is listed twice");
    }
    for (name, list) in [("accept", &mut raw.accept), ("broad", &mut raw.broad)] {
        if list.len() > MAX_ACCEPT {
            bail!("`tokens.{name}`: at most {MAX_ACCEPT} prefixes");
        }
        for (i, p) in list.iter().enumerate() {
            if p.is_empty() || p.len() > MAX_PREFIX || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                bail!("`tokens.{name}[{i}]`: up to {MAX_PREFIX} letters, digits, `_` and `-`");
            }
            if list[..i].contains(p) {
                bail!("`tokens.{name}[{i}]`: `{p}` is listed twice");
            }
        }
        list.sort();
    }
    for b in &raw.broad {
        if let Some(a) = raw.accept.iter().find(|a| a.starts_with(b.as_str()) || b.starts_with(a.as_str())) {
            bail!("`tokens.broad`: `{b}` overlaps `tokens.accept`'s `{a}`: a prefix is accepted or broad, not both");
        }
    }
    if let Some(h) = &mut raw.expiry {
        if !is_http_token(h) {
            bail!("`tokens.expiry`: `{h}` isn't a header name");
        }
        *h = h.to_ascii_lowercase();
    }
    Ok(Some(raw))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRewrite {
    route: String,
    fields: Vec<String>,
}

fn rewrite(raw: Vec<RawRewrite>, mode: Mode) -> Result<Vec<Rewrite>> {
    if !raw.is_empty() && mode != Mode::BaseUrl {
        bail!("`rewrite` is only for `base-url` mode");
    }
    let mut out: Vec<Rewrite> = Vec::new();
    for (i, entry) in raw.into_iter().enumerate() {
        let at = || format!("`rewrite[{i}]`");
        let route = Route::parse(&entry.route).with_context(at)?;
        if route.is_graphql() {
            bail!("{}: rewrites apply to HTTP routes", at());
        }
        if out.iter().any(|r| r.route == route) {
            bail!("{}: `{route}` is listed twice", at());
        }
        if entry.fields.is_empty() {
            bail!("{}: `fields` must name at least one field", at());
        }
        let mut fields = BTreeSet::new();
        for f in entry.fields {
            check_field_path(&f).with_context(at)?;
            if !fields.insert(f.clone()) {
                bail!("{}: `{f}` is listed twice", at());
            }
        }
        out.push(Rewrite { route, fields: fields.into_iter().collect() });
    }
    out.sort();
    Ok(out)
}

struct Parts<'a> {
    builtin: bool,
    brokered: Option<&'a Brokered>,
    upstreams: &'a [Upstream],
}

fn login(raw: Option<Vec<Login>>, inject: &[Slot], tokens: Option<&Tokens>, parts: &Parts<'_>) -> Result<Vec<Login>> {
    let mut raw = match (raw, inject.is_empty()) {
        (None, true) => return Ok(Vec::new()),
        (Some(_), true) => bail!("`login` without an `inject` slot: there is no secret to get"),
        (None, false) => bail!("`login` is required: how `devsandbox login` gets the secret"),
        (Some(raw), false) => raw,
    };
    if raw.is_empty() {
        bail!("`login` must name at least one method");
    }
    for (i, l) in raw.iter().enumerate() {
        let at = || format!("`login[{i}]`");
        if raw[..i].iter().any(|o| std::mem::discriminant(o) == std::mem::discriminant(l) && o.broad() == l.broad()) {
            bail!("{}: the same method twice", at());
        }
        if l.broad() && tokens.is_none_or(|t| t.broad.is_empty()) {
            bail!("{}: a `broad` login needs `tokens.broad`: the prefixes of the tokens it yields", at());
        }
        match l {
            Login::Paste { hint, create } => {
                if hint.as_deref().is_some_and(str::is_empty) {
                    bail!("{}: `hint` is empty", at());
                }
                if let Some(c) = create {
                    check_https_url(&c.url).with_context(|| format!("{}: `create.url`", at()))?;
                    if c.url.contains(['?', '#']) {
                        bail!("{}: `create.url` `{}` has a query or fragment: login adds its own", at(), c.url);
                    }
                }
            }
            Login::Device { client_id, device_url, token_url, scope, .. } => {
                client_id.as_deref().map(check_client_id).transpose().with_context(at)?;
                scope.as_deref().map(check_scope).transpose().with_context(at)?;
                check_https_url(device_url).with_context(|| format!("{}: `deviceUrl`", at()))?;
                check_https_url(token_url).with_context(|| format!("{}: `tokenUrl`", at()))?;
            }
            Login::Browser { client_id, authorize_url, token_url, register_url, scope, resource, metadata, .. } => {
                client_id.as_deref().map(check_client_id).transpose().with_context(at)?;
                scope.as_deref().map(check_scope).transpose().with_context(at)?;
                check_https_url(authorize_url).with_context(|| format!("{}: `authorizeUrl`", at()))?;
                check_https_url(token_url).with_context(|| format!("{}: `tokenUrl`", at()))?;
                if let Some(r) = register_url {
                    check_https_url(r).with_context(|| format!("{}: `registerUrl`", at()))?;
                    if client_id.is_some() {
                        bail!("{}: `registerUrl` and `clientId` both: a login registers its client or names one", at());
                    }
                }
                if let Some(r) = resource {
                    check_https_url(r).with_context(|| format!("{}: `resource`", at()))?;
                    if r.contains('#') {
                        bail!("{}: `resource` `{r}` has a fragment", at());
                    }
                }
                if let Some(m) = metadata {
                    check_https_url(m).with_context(|| format!("{}: `metadata`", at()))?;
                    if resource.is_none() {
                        bail!("{}: `metadata` without `resource`: the document describes the login's resource", at());
                    }
                }
            }
            Login::GithubAppManifest {} => {}
            Login::OpenaiDevice { page } => {
                if !parts.builtin {
                    bail!("{}: `openai-device` is for a built-in claim: OpenAI's device login, run on the home", at());
                }
                if parts.brokered.is_none_or(|b| b.device.is_none()) {
                    bail!("{}: `openai-device` runs the claim's `brokered.device` login: the claim has none", at());
                }
                if raw.iter().any(|o| matches!(o, Login::Device { broad: false, .. })) {
                    bail!("{}: `openai-device` and a `device` login are both `--method device`: list one", at());
                }
                check_auth_url(page, parts.upstreams).with_context(|| format!("{}: `page`", at()))?;
            }
        }
    }
    raw.sort();
    Ok(raw)
}

fn check_route(raw: &str) -> Result<Route> {
    let route = Route::parse(raw)?;
    match &route {
        Route::Http { method: Method::Get | Method::Head, .. } if route.vars().is_empty() => Ok(route),
        _ => bail!("`{route}`: the broker calls it with no sandbox input: a `GET` or `HEAD` with no `{{var}}`"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawScope {
    routes: Vec<String>,
    #[serde(default)]
    permissions: BTreeMap<String, Level>,
}

fn scopes(raw: BTreeMap<String, Value>) -> Result<BTreeMap<String, Scope>> {
    let mut out = BTreeMap::new();
    let mut seen: BTreeMap<Route, String> = BTreeMap::new();
    for (name, value) in raw {
        let at = format!("`scopes.{name}`");
        if !is_scope_name(&name) {
            bail!("{at}: scope names are lowercase dot-separated words (`pr.write`)");
        }
        if name == OTHER_SCOPE {
            bail!("{at}: `{OTHER_SCOPE}` is the scope of unknown routes; no claim names it");
        }
        let RawScope { routes, permissions } = match value {
            Value::Array(_) => RawScope {
                routes: serde_json::from_value(value).with_context(|| at.clone())?,
                permissions: BTreeMap::new(),
            },
            other => serde_json::from_value(other).with_context(|| at.clone())?,
        };
        if routes.is_empty() {
            bail!("{at}: a scope needs at least one route");
        }
        let mut parsed = Vec::new();
        for raw in &routes {
            let route = Route::parse(raw).with_context(|| at.clone())?;
            if let Some(other) = seen.insert(route.clone(), name.clone()) {
                if other == name {
                    bail!("{at}: `{route}` is listed twice");
                }
                bail!("{at}: `{route}` is in scope `{other}` too: a route has one scope");
            }
            parsed.push(route);
        }
        for key in permissions.keys() {
            if !key.starts_with(|c: char| c.is_ascii_lowercase())
                || !key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_:-".contains(&b))
            {
                bail!("{at}: `{key}` isn't a permission name");
            }
        }
        parsed.sort();
        out.insert(name, Scope { routes: parsed, permissions });
    }
    Ok(out)
}

fn check_graphql_path(scopes: &BTreeMap<String, Scope>, never: &[Route]) -> Result<()> {
    let routes = || scopes.values().flat_map(|s| &s.routes).chain(never);
    if !routes().any(Route::is_graphql) {
        return Ok(());
    }
    match routes().find(|r| matches!(r, Route::Http { path, .. } if path.split('?').next() == Some(GRAPHQL_PATH))) {
        Some(r) => bail!("`{r}`: a claim with GraphQL routes decides `{GRAPHQL_PATH}` by its document"),
        None => Ok(()),
    }
}

fn never(raw: Vec<String>, scopes: &BTreeMap<String, Scope>) -> Result<Vec<Route>> {
    let mut out = Vec::new();
    for (i, raw) in raw.iter().enumerate() {
        let at = || format!("`never[{i}]`");
        let route = Route::parse(raw).with_context(at)?;
        if out.contains(&route) {
            bail!("{}: `{route}` is listed twice", at());
        }
        if let Some((name, _)) = scopes.iter().find(|(_, s)| s.routes.contains(&route)) {
            bail!("{}: `{route}` is in scope `{name}` too: a route is scoped or `never`, not both", at());
        }
        out.push(route);
    }
    out.sort();
    Ok(out)
}

fn websocket(raw: Vec<String>, mode: Mode, scopes: &BTreeMap<String, Scope>) -> Result<Vec<Route>> {
    if !raw.is_empty() && mode != Mode::Intercept {
        bail!("`websocket` is only for `intercept` mode: a WebSocket is brokered inside the TLS the broker terminates");
    }
    let mut out = Vec::new();
    for (i, raw) in raw.iter().enumerate() {
        let at = || format!("`websocket[{i}]`");
        let route = Route::parse(raw).with_context(at)?;
        if !matches!(route, Route::Http { method: Method::Get, .. }) {
            bail!("{}: `{route}` isn't a `GET`: a WebSocket handshake is one", at());
        }
        if out.contains(&route) {
            bail!("{}: `{route}` is listed twice", at());
        }
        if !scopes.values().any(|s| s.routes.contains(&route)) {
            bail!("{}: `{route}` is in no scope: a handshake is decided like any call to its route", at());
        }
        out.push(route);
    }
    out.sort();
    Ok(out)
}

fn bare(raw: Vec<String>, mode: Mode, inject: &[Slot], never: &[Route]) -> Result<Vec<Route>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if mode != Mode::Intercept {
        bail!("`bare` is only for `intercept` mode: the broker knows the instance from its intercepted connection");
    }
    if !matches!(inject, [Slot::Header { .. }]) {
        bail!("`bare` needs `inject` to be exactly one `header` slot: a bare call gets that header added");
    }
    let mut out = Vec::new();
    for (i, raw) in raw.iter().enumerate() {
        let at = || format!("`bare[{i}]`");
        let route = Route::parse(raw).with_context(at)?;
        if !matches!(route, Route::Http { method: Method::Get | Method::Post | Method::Delete, .. }) {
            bail!("{}: `{route}` isn't a `GET`, `POST` or `DELETE`", at());
        }
        if out.contains(&route) {
            bail!("{}: `{route}` is listed twice", at());
        }
        if never.contains(&route) {
            bail!("{}: `{route}` is a `never` route too", at());
        }
        out.push(route);
    }
    out.sort();
    Ok(out)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPresence {
    route: Option<String>,
    target: Option<String>,
    #[serde(rename = "ref")]
    pattern: Option<String>,
    on: Option<Vec<RefOp>>,
}

fn presence(raw: Vec<RawPresence>) -> Result<Vec<Presence>> {
    let mut out = Vec::new();
    for (i, entry) in raw.into_iter().enumerate() {
        let at = || format!("`presence[{i}]`");
        let p = match entry {
            RawPresence { route: Some(route), target: Some(target), pattern: None, on: None } => {
                let route = Route::parse(&route).with_context(at)?;
                check_input(&route, &target).with_context(|| format!("{}: `target`", at()))?;
                Presence::Route { route, target }
            }
            RawPresence { route: Some(_), target: None, .. } => {
                bail!("{}: a `route` needs the `target` field naming what it acts on", at())
            }
            RawPresence { route: None, target: None, pattern: Some(pattern), on } => {
                check_ref_pattern(&pattern).with_context(at)?;
                let on: BTreeSet<RefOp> = match on {
                    None => [RefOp::Create, RefOp::Update, RefOp::Delete].into(),
                    Some(on) if on.is_empty() => bail!("{}: `on` is empty", at()),
                    Some(on) => on.into_iter().collect(),
                };
                Presence::Ref { pattern, on: on.into_iter().collect() }
            }
            _ => bail!("{}: name a `route` with its `target`, or a `ref` (with `on`)", at()),
        };
        if out.contains(&p) {
            bail!("{}: listed twice", at());
        }
        out.push(p);
    }
    out.sort();
    Ok(out)
}

fn fence(raw: BTreeMap<String, Vec<String>>) -> Result<BTreeMap<Route, Vec<String>>> {
    let mut out = BTreeMap::new();
    for (raw_route, inputs) in raw {
        let at = || format!("`fence.{raw_route}`");
        let route = Route::parse(&raw_route).with_context(at)?;
        if route == Route::GraphqlQuery {
            bail!("{}: queries pass under the token's own reach, never fenced", at());
        }
        if inputs.is_empty() {
            bail!("{}: name at least one input", at());
        }
        let mut set = BTreeSet::new();
        for input in inputs {
            check_input(&route, &input).with_context(at)?;
            if !set.insert(input.clone()) {
                bail!("{}: `{input}` is listed twice", at());
            }
        }
        if out.insert(route.clone(), set.into_iter().collect()).is_some() {
            bail!("{}: `{route}` is listed twice", at());
        }
    }
    Ok(out)
}

fn check_input(route: &Route, input: &str) -> Result<()> {
    if let Some(var) = path_var(input) {
        if !route.vars().contains(&var) {
            bail!("`{input}`: `{route}` has no `{{{var}}}`");
        }
        return Ok(());
    }
    check_field_path(input)
}

fn add_env(name: &str, seen: &mut BTreeSet<String>) -> Result<()> {
    if !is_ident(name, false) {
        bail!("`{name}` isn't an env var name");
    }
    if !seen.insert(name.to_string()) {
        bail!("`{name}` is already set by this claim");
    }
    Ok(())
}

fn check_host(h: &str) -> Result<()> {
    if h.contains(['/', ':', '@', '?', '#']) {
        bail!("`{h}` isn't a hostname: write the bare host, without scheme, port or path");
    }
    if h.ends_with('.') {
        bail!("`{h}`: drop the trailing dot");
    }
    if h.bytes().any(|b| b.is_ascii_uppercase()) {
        bail!("`{h}`: write hosts in lowercase");
    }
    let label_ok = |l: &str| {
        !l.is_empty()
            && l.len() <= 63
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    if h.is_empty() || h.len() > 253 || !h.split('.').all(label_ok) {
        bail!("`{h}` isn't a hostname");
    }
    Ok(())
}

fn check_https_url(url: &str) -> Result<()> {
    let Some(rest) = url.strip_prefix("https://") else {
        bail!("`{url}` isn't an https URL");
    };
    let host = rest.split('/').next().unwrap_or_default();
    check_host(host)?;
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("`{url}` holds whitespace or a control character");
    }
    Ok(())
}

fn check_client_id(id: &str) -> Result<()> {
    if id.is_empty() || id.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("`clientId` must be non-empty, no whitespace");
    }
    Ok(())
}

fn check_scope(scope: &str) -> Result<()> {
    let token = |t: &str| !t.is_empty() && t.bytes().all(|b| matches!(b, 0x21 | 0x23..=0x5b | 0x5d..=0x7e));
    if !scope.split(' ').all(token) {
        bail!("`scope` `{}`: OAuth scopes separated by single spaces", scope.escape_debug());
    }
    Ok(())
}

fn check_home_path(path: &str) -> Result<()> {
    if path.starts_with('~') {
        bail!("`{path}`: write it relative to the home, without `~/`");
    }
    if path.starts_with('/') {
        bail!("`{path}`: must be relative to the remote user's home, not absolute");
    }
    if path.is_empty()
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|c| c.is_empty() || c == "." || c == "..")
    {
        bail!("`{path}`: must be a relative path under the home, without `.`, `..` or empty parts");
    }
    Ok(())
}

fn check_path(path: &str) -> Result<()> {
    let (path, query) = path.split_once('?').map_or((path, None), |(p, q)| (p, Some(q)));
    let Some(rest) = path.strip_prefix('/') else {
        bail!("the path must start with `/`");
    };
    if let Some(q) = query {
        let ok = q.split_once('=').is_some_and(|(k, v)| {
            !k.is_empty() && !v.is_empty() && k.bytes().all(is_unreserved) && v.bytes().all(is_unreserved)
        });
        if !ok {
            bail!("`?{q}`: a route's query is one `?name=value`, unreserved characters only");
        }
    }
    if path.contains('#') {
        bail!("no fragment in a route");
    }
    let segments: Vec<&str> = rest.split('/').collect();
    let mut vars = BTreeSet::new();
    for (i, seg) in segments.iter().enumerate() {
        if seg.is_empty() {
            if i + 1 == segments.len() {
                continue;
            }
            bail!("an empty segment (`//`)");
        }
        if let Some(var) = path_var(seg) {
            if !is_ident(var, false) {
                bail!("`{seg}`: a variable is `{{name}}`, letters, digits and `_`");
            }
            if !vars.insert(var) {
                bail!("`{{{var}}}` twice");
            }
            continue;
        }
        if *seg == "." || *seg == ".." {
            bail!("a dot-segment (`{seg}`)");
        }
        if !seg.bytes().all(|b| is_unreserved(b) || b"!$&'()*+,;=:@".contains(&b)) {
            bail!("`{seg}`: a segment is literal (no `%`, `{{` or `}}` but a whole `{{var}}`)");
        }
    }
    Ok(())
}

fn check_field_path(p: &str) -> Result<()> {
    if p.is_empty() || !p.split('.').all(|seg| is_ident(seg.strip_suffix("[]").unwrap_or(seg), true)) {
        bail!("`{p}` isn't a field path (`name`, `a.b`, `list[].name`)");
    }
    Ok(())
}

fn check_ref_pattern(p: &str) -> Result<()> {
    let Some(rest) = p.strip_prefix("refs/") else {
        bail!("`{p}`: a ref pattern starts with `refs/`");
    };
    let segments: Vec<&str> = rest.split('/').collect();
    for (i, seg) in segments.iter().enumerate() {
        let last = i + 1 == segments.len();
        let ok = if *seg == "*" {
            last
        } else {
            !seg.is_empty()
                && *seg != "."
                && *seg != ".."
                && !seg.chars().any(|c| c.is_control() || c.is_whitespace() || "~^:?[\\*".contains(c))
        };
        if !ok {
            bail!("`{p}` isn't a ref pattern (`refs/tags/*`, `refs/heads/main`; `*` only as the last part)");
        }
    }
    Ok(())
}

pub fn ref_pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/')),
        None => pattern == name,
    }
}

fn path_var(seg: &str) -> Option<&str> {
    seg.strip_prefix('{')?.strip_suffix('}')
}

fn is_ident(s: &str, dash: bool) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || (dash && b == b'-'))
}

fn is_scope_name(s: &str) -> bool {
    s.split('.').all(|w| {
        w.starts_with(|c: char| c.is_ascii_lowercase())
            && w.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    })
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

fn is_http_token(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SENTRY: &str = include_str!("../../tests/fixtures/features/sentry/devcontainer-feature.json");
    const SENTRY_CLI: &str = include_str!("../../tests/fixtures/features/sentry-cli/devcontainer-feature.json");

    fn claim_of(feature: &str) -> Value {
        let feature: Value = serde_json::from_str(feature).unwrap();
        feature.pointer("/customizations/devsandbox/credentials/sentry").unwrap().clone()
    }

    fn cli_value() -> Value {
        claim_of(SENTRY_CLI)
    }

    fn cli_with(field: &str, value: Value) -> Value {
        let mut claim = cli_value();
        let obj = claim.as_object_mut().unwrap();
        if value.is_null() {
            obj.remove(field);
        } else {
            obj.insert(field.to_string(), value);
        }
        claim
    }

    fn cli() -> Claim {
        parse("sentry", &cli_value()).unwrap()
    }

    fn version_of(claim: Value) -> String {
        parse("sentry", &claim).unwrap().version()
    }

    fn err(claim: Value) -> String {
        let all = json!({ "sentry": claim });
        format!("{:#}", parse_all("sentry", &all).unwrap_err())
    }

    fn assert_err(claim: Value, wants: &[&str]) {
        let e = err(claim);
        assert!(e.starts_with("feature `sentry`: credential `sentry`: "), "{e}");
        for want in wants {
            assert!(e.contains(want), "{want:?} not in {e:?}");
        }
    }

    #[test]
    fn sentry_fixture_parses() {
        let c = parse("sentry", &claim_of(SENTRY)).unwrap();
        let p = &c.pinned;
        assert_eq!(p.mode, Mode::Intercept);
        let hosts: Vec<&str> = p.upstreams.iter().map(|u| u.host.as_str()).collect();
        assert_eq!(hosts, ["sentry.io", "us.sentry.io", "de.sentry.io"]);
        assert_eq!(
            p.inject,
            [Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }]
        );
        assert!(p.rewrite.is_empty());
        assert_eq!(p.check, Some(Route::parse("GET /api/0/users/me/").unwrap()));
        assert_eq!(p.check_shows.as_deref(), Some("email"));
        assert!(matches!(
            p.login[..],
            [Login::Paste { create: Some(_), .. }, Login::Device { client_id: Some(_), broad: false, .. }]
        ));
        assert!(p.tokens.is_none());
        let org_read = &p.scopes["org.read"].routes;
        assert!(org_read.contains(&Route::parse("GET /api/0/users/me/").unwrap()));
        assert!(p.never.contains(&Route::parse("DELETE /api/0/projects/{org}/{project}/").unwrap()));

        let w = &c.wiring;
        assert_eq!(w.base_url, None);
        assert_eq!(w.phantom.prefix, None);
        assert_eq!(w.phantom.env, ["SENTRY_AUTH_TOKEN"]);
        assert!(w.phantom.files.is_empty());
        assert_eq!((&w.ca, &w.git), (&None, &None));
    }

    #[test]
    fn sentry_cli_fixture_parses() {
        let c = cli();
        assert_eq!(c.kind, "sentry");
        let p = &c.pinned;
        assert_eq!(p.mode, Mode::BaseUrl);
        let hosts: Vec<&str> = p.upstreams.iter().map(|u| u.host.as_str()).collect();
        assert_eq!(hosts, ["sentry.io", "us.sentry.io", "de.sentry.io"]);
        assert!(p.upstreams.iter().all(|u| !u.private));
        assert_eq!(
            p.inject,
            [Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }]
        );
        assert_eq!(p.check, Some(Route::parse("GET /api/0/").unwrap()));
        assert_eq!(p.refusal, Some(Refusal::Json { field: "detail".into() }));
        assert!(matches!(p.login[..], [Login::Paste { hint: Some(_), create: None }]));
        assert_eq!(p.rewrite.len(), 2);
        let chunk = p.rewrite.iter().find(|r| r.route.to_string().contains("chunk-upload")).unwrap();
        assert_eq!(chunk.fields, ["url"]);
        let regions = p.rewrite.iter().find(|r| r.route.to_string().contains("regions")).unwrap();
        assert_eq!(regions.fields, ["regions[].url"]);
        assert_eq!(
            p.scopes.keys().map(String::as_str).collect::<Vec<_>>(),
            ["issues.read", "org.read", "releases.read", "releases.write", "uploads"]
        );
        assert_eq!(p.scopes["uploads"].permissions["release"], Level::Admin);
        assert!(p.never.contains(&Route::parse("POST /api/0/organizations/{org}/org-auth-tokens/").unwrap()));

        let w = &c.wiring;
        assert_eq!(
            w.base_url,
            Some(BaseUrl { env: "SENTRY_URL".into(), upstream: "sentry.io".into() })
        );
        assert_eq!(w.phantom.prefix.as_deref(), Some("sntrys_"));
        assert_eq!(w.phantom.env, ["SENTRY_AUTH_TOKEN"]);
        let rc = &w.phantom.files[0];
        assert_eq!(rc.path, ".sentryclirc");
        assert!(rc.template.contains("[defaults]\nurl = {baseUrl}"), "{}", rc.template);
        assert!(rc.template.contains("token = {phantom}"), "{}", rc.template);
        assert_eq!(w.ca, None);
        assert_eq!(w.git, None);
    }

    #[test]
    fn routes_parse_and_print_back() {
        for s in [
            "GET /",
            "GET /api/0/",
            "POST /repos/{repo}/pulls",
            "DELETE /api/0/projects/{org}/{project}/keys/{key}/",
            "PUT /a/b:c@d",
            "GET /{repo}/info/refs?service=git-receive-pack",
            "graphql mutation createPullRequest",
            "graphql query",
        ] {
            assert_eq!(Route::parse(s).unwrap().to_string(), s);
        }
        let r = Route::parse("GET /api/0/projects/{org}/{project}/").unwrap();
        assert_eq!(r.vars(), ["org", "project"]);
        assert!(Route::parse("graphql mutation x").unwrap().vars().is_empty());
    }

    #[test]
    fn bad_routes_are_refused() {
        for (s, want) in [
            ("get /api/", "isn't one of GET"),
            ("FETCH /api/", "isn't one of GET"),
            ("GET", "write `METHOD /path`"),
            ("GET api/0/", "must start with `/`"),
            ("GET /api//0/", "empty segment"),
            ("GET /api/../0/", "dot-segment"),
            ("GET /api/./0/", "dot-segment"),
            ("GET /repos/%2e%2e/x", "a segment is literal"),
            ("GET /a{b}/", "a segment is literal"),
            ("GET /{a}/{a}/", "`{a}` twice"),
            ("GET /{a-b}/", "a variable is"),
            ("GET /api/?x", "one `?name=value`"),
            ("GET /api/?x=1&y=2", "one `?name=value`"),
            ("GET /api/?x=%41", "one `?name=value`"),
            ("GET /api/?=1", "one `?name=value`"),
            ("GET /api/#x", "no fragment"),
            ("GET  /api/", "must start with `/`"),
            ("graphql mutation create-pr", "isn't a GraphQL name"),
            ("graphql query viewer", "write `graphql query` or `graphql mutation <name>`"),
            ("graphql subscription x", "write `graphql query`"),
        ] {
            let e = format!("{:#}", Route::parse(s).unwrap_err());
            assert!(e.contains(want), "{s:?}: {want:?} not in {e:?}");
        }
    }

    #[test]
    fn credentials_must_be_an_object() {
        let e = from_customizations(
            "f",
            Some(&json!({ "devsandbox": { "credentials": ["sentry"] } })),
        )
        .unwrap_err();
        assert!(format!("{e:#}").contains("feature `f`: `customizations.devsandbox.credentials`"));
        assert!(from_customizations("f", None).unwrap().is_empty());
        assert!(from_customizations("f", Some(&json!({ "vscode": {} }))).unwrap().is_empty());
    }

    #[test]
    fn kind_and_shape_errors() {
        let e = format!("{:#}", parse_all("f", &json!({ "Sentry": cli_value() })).unwrap_err());
        assert!(e.contains("credential `Sentry`: the kind must be lowercase"), "{e}");
        assert_err(json!([]), &["must be an object"]);
        assert_err(cli_with("upstream", json!(["sentry.io"])), &["unknown field `upstream`"]);
        assert_err(cli_with("mode", Value::Null), &["`mode` is required"]);
        assert_err(cli_with("mode", json!("proxy")), &["`mode`: unknown variant `proxy`"]);
        assert_err(cli_with("hold", json!(0)), &["`hold`: 0 isn't between 1 and 3600"]);
        assert_err(cli_with("hold", json!("2m")), &["`hold`: invalid type"]);
        assert_err(cli_with("mint", json!("magic")), &["`mint`: unknown variant `magic`"]);
        assert_err(
            cli_with("refusal", json!({ "shape": "json", "field": "a..b" })),
            &["`refusal.field`", "isn't a field path"],
        );
        assert_eq!(
            parse("sentry", &cli_with("refusal", json!({ "shape": "git" }))).unwrap().pinned.refusal,
            Some(Refusal::Git {})
        );
        assert_err(
            cli_with("refusal", json!({ "shape": "git", "field": "x" })),
            &["`refusal`", "unknown field `field`"],
        );
    }

    #[test]
    fn the_mcp_namespace_is_for_builtin_claims_only() {
        for good in ["mcp:linear", "mcp:linear-work", "mcp", &format!("mcp:{}", "x".repeat(28))] {
            check_kind(good).unwrap();
        }
        let long = format!("mcp:{}", "x".repeat(29));
        for bad in ["mcp:", "mcp:Linear", "mcp:-x", "foo:bar", "mcp:a:b", ":x", "mcp:mcp:x", &long] {
            assert!(check_kind(bad).is_err(), "{bad}");
        }
        let customizations = json!({ "devsandbox": { "credentials": { "mcp:x": cli_value() } } });
        let e = format!("{:#}", from_customizations("f", Some(&customizations)).unwrap_err());
        assert!(e.contains("credential `mcp:x`: the `mcp:` kinds are devsandbox's own"), "{e}");
        let builtin = json!({
            "upstreams": ["mcp.example.com"],
            "mode": "intercept",
            "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
            "login": [{ "method": "paste" }],
        });
        assert_eq!(parse_test_builtin("mcp:x", &builtin).unwrap().kind, "mcp:x");
    }

    #[test]
    fn upstream_errors() {
        for (upstreams, want) in [
            (json!([]), "at least one host"),
            (json!(["https://sentry.io"]), "`upstreams[0]`: `https://sentry.io` isn't a hostname: write the bare host"),
            (json!(["sentry.io:443"]), "without scheme, port or path"),
            (json!(["sentry.io/api"]), "without scheme, port or path"),
            (json!(["Sentry.io"]), "write hosts in lowercase"),
            (json!(["sentry.io."]), "drop the trailing dot"),
            (json!(["*.sentry.io"]), "isn't a hostname"),
            (json!(["-a.io"]), "isn't a hostname"),
            (json!(["sentry.io", "sentry.io"]), "`upstreams[1]`: `sentry.io` is listed twice"),
            (
                json!([{ "host": "a.lan", "private": true }, { "host": "b.lan", "private": true }]),
                "at most one upstream is `private`",
            ),
            (json!([{ "host": "a.lan", "lan": true }]), "`upstreams`"),
            (
                json!(["sentry.io", { "host": "auth.sentry.io", "auth": true }]),
                "`upstreams[1]`: `auth` is only for `intercept` mode",
            ),
            (json!([{ "host": "auth.sentry.io", "auth": "yes" }]), "`upstreams`"),
        ] {
            assert_err(cli_with("upstreams", upstreams), &[want]);
        }
        let c = parse("sentry", &cli_with("upstreams", json!(["sentry.io", { "host": "sentry.lan", "private": true }]))).unwrap();
        assert!(c.pinned.upstreams.iter().any(|u| u.host == "sentry.lan" && u.private));
    }

    #[test]
    fn mode_and_base_url_errors() {
        assert_err(cli_with("baseUrl", Value::Null), &["`base-url` mode needs `baseUrl`"]);
        assert_err(cli_with("baseUrl", json!("SENTRY-URL")), &["`baseUrl`: `SENTRY-URL` isn't an env var name"]);
        assert_err(
            cli_with("baseUrl", json!("SENTRY_AUTH_TOKEN")),
            &["`phantom.env[0]`: `SENTRY_AUTH_TOKEN` is already set by this claim"],
        );
        let mut intercept = cli_with("mode", json!("intercept"));
        assert_err(intercept.clone(), &["`baseUrl` is only for `base-url` mode"]);
        intercept.as_object_mut().unwrap().remove("baseUrl");
        assert_err(intercept.clone(), &["`phantom.files[0]`: `{baseUrl}` is only for `base-url` mode"]);
        let obj = intercept.as_object_mut().unwrap();
        obj.insert("phantom".into(), json!({ "env": ["SENTRY_AUTH_TOKEN"] }));
        assert_err(intercept.clone(), &["`rewrite` is only for `base-url` mode"]);
        intercept.as_object_mut().unwrap().remove("rewrite");
        let c = parse("sentry", &intercept).unwrap();
        assert_eq!(c.pinned.mode, Mode::Intercept);
        assert_eq!(c.wiring.base_url, None);
    }

    #[test]
    fn inject_errors() {
        let bearer = json!({ "header": "Authorization", "format": "Bearer {token}" });
        for (inject, want) in [
            (json!([bearer, { "header": "x-api-key", "format": "{token}" }, { "query": "t" }]), "at most 2 slots"),
            (json!([{ "header": "Authorization" }]), "`inject[0]`: a `header` slot needs a `format`"),
            (json!([{ "format": "Bearer {token}" }]), "`format` goes with `header`"),
            (json!([{ "header": "Authorization", "format": "Bearer" }]), "must hold `{token}` once"),
            (json!([{ "header": "Authorization", "format": "{token} {token}" }]), "must hold `{token}` once"),
            (json!([{ "header": "Bad Header", "format": "{token}" }]), "isn't a header name"),
            (json!([{ "header": "Host", "format": "{token}" }]), "`host` can't take a token"),
            (json!([{ "header": "Proxy-Authorization", "format": "{token}" }]), "`proxy-authorization` can't take a token"),
            (json!([{ "header": "a", "format": "{token}\r\nx: y" }]), "control character"),
            (json!([{ "header": "a", "format": "{token}", "basic": "u" }]), "exactly one of"),
            (json!([{}]), "exactly one of"),
            (json!([{ "basic": "x:y" }]), "`basic` takes the username"),
            (json!([{ "query": "a b" }]), "isn't a plain query parameter name"),
            (json!([{ "cookie": "a" }]), "unknown field `cookie`"),
            (json!([bearer, { "header": "authorization", "format": "Bearer {token}" }]), "`inject[1]`: the same slot twice"),
        ] {
            assert_err(cli_with("inject", inject), &[want]);
        }
        let two = cli_with("inject", json!([bearer, { "header": "X-Api-Key", "format": "{token}" }]));
        assert_eq!(parse("sentry", &two).unwrap().pinned.inject.len(), 2);
    }

    #[test]
    fn guard_only_claim_has_no_phantom_or_login() {
        let mut claim = cli_value();
        let obj = claim.as_object_mut().unwrap();
        obj.remove("inject");
        assert_err(claim.clone(), &["`phantom` without an `inject` slot"]);
        claim.as_object_mut().unwrap().remove("phantom");
        assert_err(claim.clone(), &["`login` without an `inject` slot"]);
        claim.as_object_mut().unwrap().remove("login");
        let c = parse("sentry", &claim).unwrap();
        assert!(c.pinned.inject.is_empty());
        assert_eq!(c.wiring.phantom, Phantom::default());
    }

    #[test]
    fn phantom_errors() {
        let rc = |path: &str, template: &str| json!({ "env": [], "files": [{ "path": path, "template": template }] });
        for (phantom, want) in [
            (Value::Null, "`phantom` must name an env var or a file"),
            (json!({}), "`phantom` must name an env var or a file"),
            (json!({ "env": ["1TOKEN"] }), "`phantom.env[0]`: `1TOKEN` isn't an env var name"),
            (json!({ "env": ["A", "A"] }), "`phantom.env[1]`: `A` is already set"),
            (json!({ "env": ["A"], "prefix": "sk ant" }), "`phantom.prefix`"),
            (json!({ "env": ["A"], "secret": true }), "unknown field `secret`"),
            (rc("/root/.sentryclirc", "{phantom}"), "`phantom.files[0]`: `/root/.sentryclirc`: must be relative"),
            (rc("~/.sentryclirc", "{phantom}"), "without `~/`"),
            (rc("../.sentryclirc", "{phantom}"), "without `.`, `..`"),
            (rc(".config//gh/hosts.yml", "{phantom}"), "without `.`, `..` or empty parts"),
            (rc(".sentryclirc", "[auth]\ntoken = x\n"), "the template must hold `{phantom}`"),
        ] {
            assert_err(cli_with("phantom", phantom), &[want]);
        }
        let dup = json!({ "files": [
            { "path": ".a", "template": "{phantom}" },
            { "path": ".a", "template": "{phantom}" },
        ] });
        assert_err(cli_with("phantom", dup), &["`phantom.files[1]`: `.a` is listed twice"]);
    }

    #[test]
    fn scope_and_never_errors() {
        let scopes = |v: Value| cli_with("scopes", v);
        assert_err(scopes(json!({ "a": ["GET /x"], "b": ["GET /x"] })), &["`scopes.b`: `GET /x` is in scope `a` too"]);
        assert_err(scopes(json!({ "a": ["GET /x", "GET /x"] })), &["`scopes.a`: `GET /x` is listed twice"]);
        assert_err(scopes(json!({ "other": ["GET /x"] })), &["`other` is the scope of unknown routes"]);
        assert_err(scopes(json!({ "Pr.Write": ["GET /x"] })), &["scope names are lowercase"]);
        assert_err(scopes(json!({ "a": [] })), &["`scopes.a`: a scope needs at least one route"]);
        assert_err(scopes(json!({ "a": ["get /x"] })), &["`scopes.a`: `get /x`"]);
        assert_err(scopes(json!({ "a": { "routes": ["GET /x"], "permissions": { "x": "owner" } } })), &["`scopes.a`", "unknown variant `owner`"]);
        assert_err(scopes(json!({ "a": { "routes": ["GET /x"], "permissions": { "X Y": "read" } } })), &["`X Y` isn't a permission name"]);
        assert_err(scopes(json!({ "a": { "routes": ["GET /x"], "ask": true } })), &["unknown field `ask`"]);
        let pr = parse("sentry", &scopes(json!({ "pr.write": ["POST /repos/{repo}/pulls", "graphql mutation createPullRequest"] }))).unwrap();
        assert_eq!(pr.pinned.scopes["pr.write"].routes.len(), 2);
        assert!(pr.pinned.scopes["pr.write"].permissions.is_empty());

        assert_err(
            cli_with("never", json!(["GET /api/0/"])),
            &["`never[0]`: `GET /api/0/` is in scope `org.read` too: a route is scoped or `never`, not both"],
        );
        assert_err(cli_with("never", json!(["POST /x", "POST /x"])), &["`never[1]`: `POST /x` is listed twice"]);
    }

    #[test]
    fn rewrite_errors() {
        let rewrite = |v: Value| cli_with("rewrite", v);
        assert_err(rewrite(json!([{ "route": "GET /x", "fields": [] }])), &["`rewrite[0]`: `fields` must name"]);
        assert_err(rewrite(json!([{ "route": "GET /x", "fields": ["regions[]url"] }])), &["isn't a field path"]);
        assert_err(rewrite(json!([{ "route": "GET /x", "fields": ["a", "a"] }])), &["`a` is listed twice"]);
        assert_err(rewrite(json!([{ "route": "graphql mutation x", "fields": ["a"] }])), &["rewrites apply to HTTP routes"]);
        assert_err(
            rewrite(json!([{ "route": "GET /x", "fields": ["a"] }, { "route": "GET /x", "fields": ["b"] }])),
            &["`rewrite[1]`: `GET /x` is listed twice"],
        );
        assert_err(rewrite(json!([{ "route": "GET /x", "field": "a" }])), &["unknown field `field`"]);
    }

    #[test]
    fn login_and_check_errors() {
        assert_err(cli_with("login", Value::Null), &["`login` is required"]);
        assert_err(cli_with("login", json!([])), &["at least one method"]);
        assert_err(cli_with("login", json!([{ "method": "paste" }, { "method": "paste", "hint": "x" }])), &["`login[1]`: the same method twice"]);
        assert_err(cli_with("login", json!([{ "method": "sms" }])), &["`login`", "unknown variant `sms`"]);
        assert_err(cli_with("login", json!([{ "method": "paste", "url": "x" }])), &["unknown field `url`"]);
        assert_err(cli_with("login", json!([{ "method": "github-app-manifest", "owner": "x" }])), &["unknown field `owner`"]);
        assert_err(
            cli_with("login", json!([{ "method": "device", "clientId": "abc", "deviceUrl": "http://github.com/login/device/code", "tokenUrl": "https://github.com/login/oauth/access_token" }])),
            &["`login[0]`: `deviceUrl`", "isn't an https URL"],
        );
        let all = json!([
            { "method": "github-app-manifest" },
            { "method": "browser", "clientId": "abc", "authorizeUrl": "https://github.com/login/oauth/authorize", "tokenUrl": "https://github.com/login/oauth/access_token" },
            { "method": "device", "clientId": "abc", "deviceUrl": "https://github.com/login/device/code", "tokenUrl": "https://github.com/login/oauth/access_token" },
            { "method": "paste" },
        ]);
        assert_eq!(parse("sentry", &cli_with("login", all)).unwrap().pinned.login.len(), 4);
        assert_err(
            cli_with("login", json!([{ "method": "device", "clientId": "", "deviceUrl": "https://github.com/login/device/code", "tokenUrl": "https://github.com/login/oauth/access_token" }])),
            &["`login[0]`", "`clientId` must be non-empty"],
        );
        let home_app = json!([
            { "method": "browser", "authorizeUrl": "https://github.com/login/oauth/authorize", "tokenUrl": "https://github.com/login/oauth/access_token" },
            { "method": "device", "deviceUrl": "https://github.com/login/device/code", "tokenUrl": "https://github.com/login/oauth/access_token" },
        ]);
        let c = parse("sentry", &cli_with("login", home_app)).unwrap();
        assert!(c.pinned.login.iter().all(|l| matches!(l, Login::Device { client_id: None, .. } | Login::Browser { client_id: None, .. })));
        assert!(!c.canonical().contains("clientId"), "an absent client id stays absent in the pinned claim");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);

        let device = |extra: Value| {
            let mut d = json!({ "method": "device", "clientId": "c", "deviceUrl": "https://github.com/login/device/code", "tokenUrl": "https://github.com/login/oauth/access_token" });
            d.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            d
        };
        let broad = |logins: Value, tokens: Value| {
            let mut c = cli_with("login", logins);
            if !tokens.is_null() {
                c["tokens"] = tokens;
            }
            c
        };
        let two = json!([device(json!({})), device(json!({ "broad": true, "scope": "repo read:org" }))]);
        let c = parse("sentry", &broad(two.clone(), json!({ "accept": ["sntryu_"], "broad": ["gho_", "ghb_"] }))).unwrap();
        let t = c.pinned.tokens.as_ref().unwrap();
        assert_eq!(t.broad, ["ghb_", "gho_"], "sorted");
        assert_eq!(c.pinned.login.iter().filter(|l| l.broad()).count(), 1);
        assert!(c.pinned.login.iter().any(|l| matches!(l, Login::Device { scope: Some(s), broad: true, .. } if s == "repo read:org")));
        assert!(!c.canonical().contains("\"broad\":false"), "a narrow login stays without it");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert_err(broad(two.clone(), json!({ "accept": ["sntryu_"] })), &["`login[1]`: a `broad` login needs `tokens.broad`"]);
        assert_err(broad(two.clone(), Value::Null), &["`login[1]`: a `broad` login needs `tokens.broad`"]);
        let twice = json!([device(json!({ "broad": true })), device(json!({ "broad": true }))]);
        assert_err(broad(twice, json!({ "broad": ["gho_"] })), &["`login[1]`: the same method twice"]);
        for (tokens, wants) in [
            (json!({ "accept": ["gh"], "broad": ["gho_"] }), "`tokens.broad`: `gho_` overlaps `tokens.accept`'s `gh`"),
            (json!({ "accept": ["gho_x"], "broad": ["gho_"] }), "overlaps `tokens.accept`'s `gho_x`"),
            (json!({ "accept": ["gho_"], "broad": ["gho_"] }), "overlaps"),
            (json!({ "broad": ["gho_", "gho_"] }), "`tokens.broad[1]`: `gho_` is listed twice"),
            (json!({ "broad": ["g o"] }), "`tokens.broad[0]`: up to 32 letters"),
            (json!({ "broad": vec!["a"; 9] }), "`tokens.broad`: at most 8 prefixes"),
        ] {
            assert_err(broad(two.clone(), tokens), &[wants]);
        }
        for bad in ["", "repo  read", " repo", "a\"b", "a\\b", "r\u{e9}po", "a\tb"] {
            assert_err(broad(json!([device(json!({ "scope": bad }))]), Value::Null), &["`login[0]`", "OAuth scopes separated by single spaces"]);
        }
        let browser = json!([{ "method": "browser", "authorizeUrl": "https://github.com/login/oauth/authorize", "tokenUrl": "https://github.com/login/oauth/access_token", "scope": "repo", "broad": true }]);
        let c = parse("sentry", &broad(browser, json!({ "broad": ["gho_"] }))).unwrap();
        assert!(matches!(&c.pinned.login[..], [Login::Browser { client_id: None, broad: true, .. }]), "the client id may be the home's");
        assert!(!c.canonical().contains("resource"), "an absent resource stays absent in the pinned claim");

        let resourced = |resource: &str| {
            cli_with("login", json!([{ "method": "browser", "authorizeUrl": "https://mcp.linear.app/authorize", "tokenUrl": "https://mcp.linear.app/token", "resource": resource }]))
        };
        let c = parse("sentry", &resourced("https://mcp.linear.app/mcp")).unwrap();
        assert!(matches!(&c.pinned.login[..], [Login::Browser { resource: Some(r), .. }] if r == "https://mcp.linear.app/mcp"));
        assert!(c.canonical().contains(r#""resource":"https://mcp.linear.app/mcp""#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert_err(resourced("http://mcp.linear.app/mcp"), &["`login[0]`: `resource`", "isn't an https URL"]);
        assert_err(resourced("https://mcp.linear.app/mcp#x"), &["`login[0]`: `resource`", "has a fragment"]);
        assert_err(cli_with("login", json!([device(json!({ "resource": "https://mcp.linear.app/mcp" }))])), &["unknown field `resource`"]);
        assert_err(cli_with("login", json!([{ "method": "paste", "resource": "https://mcp.linear.app/mcp" }])), &["unknown field `resource`"]);

        let registered = |extra: Value| {
            let mut b = json!({ "method": "browser", "authorizeUrl": "https://mcp.linear.app/authorize", "tokenUrl": "https://mcp.linear.app/token" });
            b.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            cli_with("login", json!([b]))
        };
        let c = parse("sentry", &registered(json!({ "registerUrl": "https://mcp.linear.app/register" }))).unwrap();
        assert!(matches!(&c.pinned.login[..], [Login::Browser { client_id: None, register_url: Some(r), .. }] if r == "https://mcp.linear.app/register"));
        assert!(c.canonical().contains(r#""registerUrl":"https://mcp.linear.app/register""#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert!(!parse("sentry", &registered(json!({}))).unwrap().canonical().contains("registerUrl"), "absent, not written");
        assert_err(
            registered(json!({ "registerUrl": "https://mcp.linear.app/register", "clientId": "abc" })),
            &["`login[0]`: `registerUrl` and `clientId` both"],
        );
        assert_err(registered(json!({ "registerUrl": "http://mcp.linear.app/register" })), &["`login[0]`: `registerUrl`", "isn't an https URL"]);
        assert_err(cli_with("login", json!([device(json!({ "registerUrl": "https://mcp.linear.app/register" }))])), &["unknown field `registerUrl`"]);

        const METADATA: &str = "https://mcp.sentry.dev/.well-known/oauth-protected-resource/mcp";
        let c = parse("sentry", &registered(json!({ "resource": "https://mcp.sentry.dev/mcp", "metadata": METADATA }))).unwrap();
        assert!(matches!(&c.pinned.login[..], [Login::Browser { metadata: Some(m), .. }] if m == METADATA));
        assert!(c.canonical().contains(&format!(r#""metadata":"{METADATA}""#)), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let without = parse("sentry", &registered(json!({ "resource": "https://mcp.sentry.dev/mcp" }))).unwrap();
        assert!(!without.canonical().contains("metadata"), "absent, not written: versions without it unchanged");
        assert_err(registered(json!({ "metadata": METADATA })), &["`login[0]`: `metadata` without `resource`"]);
        assert_err(
            registered(json!({ "resource": "https://mcp.sentry.dev/mcp", "metadata": "http://mcp.sentry.dev/.well-known/oauth-protected-resource/mcp" })),
            &["`login[0]`: `metadata`", "isn't an https URL"],
        );
        assert_err(cli_with("login", json!([device(json!({ "metadata": METADATA }))])), &["unknown field `metadata`"]);

        let paste = |create: Value| cli_with("login", json!([{ "method": "paste", "create": create }]));
        let c = parse("sentry", &paste(json!({ "url": "https://github.com/settings/personal-access-tokens/new" }))).unwrap();
        let want = Create { url: "https://github.com/settings/personal-access-tokens/new".into(), permissions: false };
        assert_eq!(c.pinned.login, [Login::Paste { hint: None, create: Some(want) }]);
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert_err(paste(json!({ "url": "http://github.com/new" })), &["`login[0]`: `create.url`", "isn't an https URL"]);
        assert_err(paste(json!({ "url": "https://github.com/new?x=1" })), &["`login[0]`: `create.url`", "a query or fragment"]);
        assert_err(paste(json!({ "url": "https://github.com/new#x" })), &["a query or fragment"]);
        assert_err(paste(json!({ "url": "https://github.com/new", "name": "x" })), &["unknown field `name`"]);
        assert_err(paste(json!({ "permissions": true })), &["missing field `url`"]);

        assert_err(cli_with("check", json!("GET /api/0/organizations/{org}/")), &["`check`", "no `{var}`"]);
        assert_err(cli_with("check", json!("POST /api/0/")), &["`check`", "a `GET` or `HEAD`"]);
        assert_err(cli_with("check", json!("graphql mutation x")), &["`check`"]);

        let c = parse("sentry", &cli_with("checkShows", json!("user_name"))).unwrap();
        assert_eq!(c.pinned.check_shows.as_deref(), Some("user_name"));
        assert!(c.canonical().contains(r#""checkShows":"user_name""#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert!(!cli().canonical().contains("checkShows"), "absent stays absent");
        assert_err(cli_with("checkShows", json!("user.name")), &["`checkShows`", "isn't a field name"]);
        assert_err(cli_with("checkShows", json!("")), &["isn't a field name"]);
        let mut unchecked = cli_with("checkShows", json!("login"));
        unchecked.as_object_mut().unwrap().remove("check");
        assert_err(unchecked, &["the claim has no `check`"]);
    }

    #[test]
    fn presence_and_fence() {
        let ok = cli_with(
            "presence",
            json!([
                { "route": "POST /repos/{repo}/releases", "target": "tag_name" },
                { "route": "DELETE /repos/{repo}/git/refs/{ref}", "target": "{ref}" },
                { "route": "graphql mutation updateRef", "target": "input.refId" },
                { "ref": "refs/tags/*" },
                { "ref": "refs/heads/*", "on": ["delete"] },
            ]),
        );
        let p = parse("sentry", &ok).unwrap().pinned.presence;
        assert!(p.contains(&Presence::Ref { pattern: "refs/tags/*".into(), on: vec![RefOp::Create, RefOp::Update, RefOp::Delete] }));
        assert!(p.contains(&Presence::Ref { pattern: "refs/heads/*".into(), on: vec![RefOp::Delete] }));

        let presence = |v: Value| cli_with("presence", v);
        assert_err(presence(json!([{ "route": "DELETE /a/{x}", "target": "{y}" }])), &["`presence[0]`: `target`", "has no `{y}`"]);
        assert_err(presence(json!([{ "route": "POST /a" }])), &["needs the `target` field"]);
        assert_err(presence(json!([{ "ref": "tags/*" }])), &["starts with `refs/`"]);
        assert_err(presence(json!([{ "ref": "refs/*/x" }])), &["`*` only as the last part"]);
        assert_err(presence(json!([{ "ref": "refs/tags/*", "on": [] }])), &["`on` is empty"]);
        assert_err(presence(json!([{ "ref": "refs/tags/*", "route": "POST /a", "target": "x" }])), &["name a `route` with its `target`, or a `ref`"]);
        assert_err(presence(json!([{ "ref": "refs/tags/*" }, { "ref": "refs/tags/*", "on": ["delete", "create", "update"] }])), &["`presence[1]`: listed twice"]);

        let fence = cli_with(
            "fence",
            json!({
                "POST /repos/{repo}/forks": ["{repo}", "organization"],
                "graphql mutation createPullRequest": ["input.repositoryId", "input.headRepositoryId"],
                "graphql mutation createCommitOnBranch": ["input.branch.repositoryNameWithOwner", "input.ids[].id"],
            }),
        );
        let f = parse("sentry", &fence).unwrap().pinned.fence;
        assert_eq!(f[&Route::parse("graphql mutation createPullRequest").unwrap()], ["input.headRepositoryId", "input.repositoryId"]);
        assert_err(cli_with("fence", json!({ "graphql query": ["owner"] })), &["`fence.graphql query`", "never fenced"]);
        assert_err(cli_with("fence", json!({ "graphql mutation m": ["input..x"] })), &["isn't a field path"]);
        assert_err(cli_with("fence", json!({ "GET /a/{x}": ["{y}"] })), &["`fence.GET /a/{x}`", "has no `{y}`"]);
        assert_err(cli_with("fence", json!({ "graphql mutation m": ["{repo}"] })), &["has no `{repo}`"]);
        assert_err(cli_with("fence", json!({ "GET /a": [] })), &["name at least one input"]);
        assert_err(cli_with("fence", json!({ "GET /a": ["x", "x"] })), &["`x` is listed twice"]);
    }

    fn orgs_value() -> Value {
        json!({
            "var": "{org}",
            "resolve": "GET /api/0/organizations/{org}/",
            "id": "id",
            "lists": { "GET /api/0/organizations/": ["slug", "id"] },
        })
    }

    fn orgs_with(field: &str, value: Value) -> Value {
        let mut orgs = orgs_value();
        orgs[field] = value;
        cli_with("orgs", orgs)
    }

    #[test]
    fn orgs_fence_one_scoped_variable() {
        let c = parse("sentry", &cli_with("orgs", orgs_value())).unwrap();
        let o = c.pinned.orgs.as_ref().unwrap();
        assert_eq!(o.var, "{org}");
        assert_eq!(o.resolve, Route::parse("GET /api/0/organizations/{org}/").unwrap());
        assert_eq!(o.id, "id");
        assert_eq!(o.lists[&Route::parse("GET /api/0/organizations/").unwrap()], ["id", "slug"], "sorted");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert!(!cli().canonical().contains("\"orgs\""), "absent: the canonical form doesn't change");
        let mut no_lists = orgs_value();
        no_lists.as_object_mut().unwrap().remove("lists");
        assert!(parse("sentry", &cli_with("orgs", no_lists)).unwrap().pinned.orgs.unwrap().lists.is_empty());

        assert_err(orgs_with("extra", json!(1)), &["`orgs`", "unknown field `extra`"]);
        assert_err(orgs_with("var", json!("org")), &["`orgs.var`: `org` isn't a whole `{name}` variable"]);
        assert_err(orgs_with("var", json!("{a-b}")), &["isn't a whole `{name}` variable"]);
        assert_err(orgs_with("var", json!("{repo}")), &["`orgs.var`: `{repo}` is the repo fence's"]);
        assert_err(orgs_with("var", json!("{team}")), &["`orgs.var`: no scoped route holds `{team}`"]);
        assert_err(orgs_with("resolve", json!("graphql query")), &["`orgs.resolve`: `graphql query` isn't a `GET` route"]);
        assert_err(orgs_with("resolve", json!("PUT /api/0/organizations/{org}/")), &["isn't a `GET` route"]);
        assert_err(orgs_with("resolve", json!("GET /api/0/organizations/")), &["`orgs.resolve`: `GET /api/0/organizations/` has no `{org}`"]);
        assert_err(orgs_with("resolve", json!("GET /a//")), &["`orgs`", "empty segment"]);
        assert_err(orgs_with("id", json!("")), &["`orgs.id`: `` isn't a field name"]);
        assert_err(orgs_with("id", json!("a.b")), &["`orgs.id`: `a.b` isn't a field name"]);
        let lists = |l: Value| orgs_with("lists", l);
        assert_err(lists(json!({ "graphql query": ["slug"] })), &["`orgs.lists.graphql query`: lists are HTTP routes"]);
        assert_err(lists(json!({ "GET /api/0/teams/": ["slug"] })), &["`orgs.lists.GET /api/0/teams/`: not in any of the claim's `scopes`"]);
        assert_err(
            lists(json!({ "GET /api/0/organizations/{org}/projects/": ["slug"] })),
            &["`orgs.lists.GET /api/0/organizations/{org}/projects/`: it holds `{org}`"],
        );
        assert_err(lists(json!({ "GET /api/0/organizations/": [] })), &["name at least one field"]);
        assert_err(lists(json!({ "GET /api/0/organizations/": ["a[]"] })), &["`a[]` isn't a field name"]);
        assert_err(lists(json!({ "GET /api/0/organizations/": ["slug", "slug"] })), &["`slug` is listed twice"]);
    }

    #[test]
    fn graphql_routes_own_the_graphql_path() {
        let gql = parse("sentry", &cli_with("scopes", json!({ "read": ["graphql query", "GET /api/0/"] }))).unwrap();
        assert!(gql.pinned.graphql());
        assert!(!parse("sentry", &cli_with("scopes", json!({ "read": ["POST /graphql"] }))).unwrap().pinned.graphql());
        assert_err(
            cli_with("scopes", json!({ "read": ["graphql query"], "w": ["POST /graphql"] })),
            &["`POST /graphql`: a claim with GraphQL routes decides `/graphql` by its document"],
        );
    }

    #[test]
    fn git_and_ca_are_intercept_only() {
        assert_err(cli_with("git", json!({ "hosts": ["sentry.io"] })), &["`git` is only for `intercept` mode"]);
        assert_err(cli_with("ca", json!({ "env": "X" })), &["`ca` is only for `intercept` mode"]);

        let gh = json!({
            "upstreams": ["api.github.com", "uploads.github.com", "github.com"],
            "mode": "intercept",
            "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
            "phantom": { "env": ["GH_TOKEN"], "files": [{ "path": ".config/gh/hosts.yml", "template": "github.com:\n  oauth_token: {phantom}\n" }] },
            "login": [{ "method": "paste" }],
            "git": { "hosts": ["github.com"] },
            "ca": { "env": "SOME_CA" },
        });
        let c = parse("github", &gh).unwrap();
        assert_eq!(c.wiring.git, Some(Git { hosts: vec!["github.com".into()] }));
        assert_eq!(c.wiring.ca, Some(Ca { env: "SOME_CA".into() }));

        let with = |field: &str, v: Value| {
            let mut c = gh.clone();
            c.as_object_mut().unwrap().insert(field.into(), v);
            format!("{:#}", parse("github", &c).unwrap_err())
        };
        assert!(with("git", json!({ "hosts": ["gitlab.com"] })).contains("`git.hosts[0]`: `gitlab.com` isn't one of the claim's `upstreams`"));
        assert!(with("git", json!({ "hosts": [] })).contains("at least one host"));
        assert!(with("git", json!({ "hosts": ["github.com", "github.com"] })).contains("listed twice"));
        assert!(with("ca", json!({ "env": "GH_TOKEN" })).contains("`ca.env`: `GH_TOKEN` is already set"));
    }

    #[test]
    fn lfs_is_pinned_and_rides_on_git_hosts() {
        let gh = json!({
            "upstreams": ["api.github.com", "github.com"],
            "mode": "intercept",
            "inject": [{ "basic": "x-access-token" }],
            "phantom": { "env": ["GH_TOKEN"] },
            "login": [{ "method": "paste" }],
            "git": { "hosts": ["github.com"] },
            "scopes": { "repo.read": ["POST /{repo}/info/lfs/objects/batch"], "git.push": ["POST /{repo}/git-receive-pack"] },
        });
        let with = |lfs: Value| {
            let mut c = gh.clone();
            c.as_object_mut().unwrap().insert("lfs".into(), lfs);
            c
        };
        let ok = with(json!({ "hosts": ["github.com"], "upload": "git.push" }));
        let c = parse("github", &ok).unwrap();
        assert_eq!(c.pinned.lfs, Some(Lfs { hosts: vec!["github.com".into()], upload: "git.push".into() }));
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let without = parse("github", &gh).unwrap();
        assert_ne!(c.version(), without.version(), "lfs is pinned");
        assert!(!without.canonical().contains("\"lfs\""), "absent: the canonical form doesn't change");
        let other_scope = with(json!({ "hosts": ["github.com"], "upload": "repo.read" }));
        assert_ne!(parse("github", &other_scope).unwrap().version(), c.version());

        let err = |v: Value| format!("{:#}", parse("github", &v).unwrap_err());
        assert!(err(with(json!({ "hosts": ["api.github.com"], "upload": "git.push" }))).contains("`lfs.hosts[0]`: `api.github.com` isn't one of `git.hosts`"));
        assert!(err(with(json!({ "hosts": [], "upload": "git.push" }))).contains("at least one host"));
        assert!(err(with(json!({ "hosts": ["github.com", "github.com"], "upload": "git.push" }))).contains("listed twice"));
        assert!(err(with(json!({ "hosts": ["github.com"], "upload": "lfs.write" }))).contains("`lfs.upload`: `lfs.write` isn't one of the claim's `scopes`"));
        assert!(err(with(json!({ "hosts": ["github.com"] }))).contains("`lfs`"));
        assert!(err(with(json!({ "hosts": ["github.com"], "upload": "git.push", "verify": true }))).contains("unknown field `verify`"));
        let mut no_git = ok.clone();
        no_git.as_object_mut().unwrap().remove("git");
        assert!(err(no_git).contains("`lfs` needs `git`"));
        assert_err(cli_with("lfs", json!({ "hosts": ["sentry.io"], "upload": "uploads" })), &["`lfs` is only for `intercept` mode"]);
    }

    fn with_auth_host() -> Value {
        json!({
            "upstreams": ["api.example.com", { "host": "auth.example.com", "auth": true }],
            "mode": "intercept",
            "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
            "phantom": { "env": ["EXAMPLE_TOKEN"] },
            "login": [{ "method": "paste" }],
        })
    }

    #[test]
    fn auth_hosts_are_pinned_on_intercept_claims() {
        let c = parse("example", &with_auth_host()).unwrap();
        let marked: Vec<(&str, bool)> = c.pinned.upstreams.iter().map(|u| (u.host.as_str(), u.auth)).collect();
        assert_eq!(marked, [("api.example.com", false), ("auth.example.com", true)]);
        assert!(c.canonical().contains(r#"{"host":"auth.example.com","private":false,"auth":true}"#), "{}", c.canonical());
        assert!(c.canonical().contains(r#"{"host":"api.example.com","private":false}"#), "unmarked stays without it");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);

        let mut unmarked = with_auth_host();
        unmarked["upstreams"][1] = json!("auth.example.com");
        let unmarked = parse("example", &unmarked).unwrap();
        assert!(unmarked.pinned.upstreams.iter().all(|u| !u.auth));
        assert_ne!(unmarked.version(), c.version(), "auth is pinned");

        let mut passing = with_auth_host();
        passing["upstreams"][1]["pass"] = json!(["GET /v1/oauth/hello", "HEAD /ping"]);
        let p = parse("example", &passing).unwrap();
        assert_eq!(p.pinned.upstreams[1].pass, [Route::parse("GET /v1/oauth/hello").unwrap(), Route::parse("HEAD /ping").unwrap()]);
        assert_ne!(p.version(), c.version(), "pass is pinned");
        assert!(!c.canonical().contains("\"pass\""), "absent: the canonical form doesn't change");
        assert_eq!(from_canonical(&p.canonical()).unwrap().1, p.pinned);
        let pass_err = |upstream: usize, pass: Value, want: &str| {
            let mut v = with_auth_host();
            v["upstreams"][upstream] = match upstream {
                0 => json!({ "host": "api.example.com", "pass": pass }),
                _ => json!({ "host": "auth.example.com", "auth": true, "pass": pass }),
            };
            assert_err_of("example", v, want);
        };
        pass_err(0, json!(["GET /v1/oauth/hello"]), "`upstreams[0].pass`: only an `auth` upstream names pass-through routes");
        pass_err(1, json!(["POST /v1/oauth/token"]), "`upstreams[1].pass`: `POST /v1/oauth/token`: a pass-through route is a `GET` or `HEAD`");
        pass_err(1, json!(["GET /a/{x}"]), "a pass-through route is");
        pass_err(1, json!(["GET /a?x=1"]), "a pass-through route is");
        pass_err(1, json!(["GET /a", "GET /a"]), "`GET /a` is listed twice");
        pass_err(1, json!(["GET a"]), "`upstreams[1].pass`");
        let mut base_url = cli_value();
        base_url["upstreams"] = json!([{ "host": "sentry.io", "pass": ["GET /x"] }]);
        assert_err(base_url, &["`upstreams[0].pass`: only an `auth` upstream"]);

        let mut git = with_auth_host();
        git["git"] = json!({ "hosts": ["auth.example.com"] });
        assert_err_of("example", git.clone(), "`git.hosts[0]`: `auth.example.com` is an `auth` upstream");
        git["git"] = json!({ "hosts": ["api.example.com"] });
        assert!(parse("example", &git).is_ok(), "a git host beside an auth host is fine");
        git["git"] = json!({ "hosts": ["auth.example.com"] });
        git["lfs"] = json!({ "hosts": ["auth.example.com"], "upload": "x" });
        assert_err_of("example", git, "is an `auth` upstream");

        let marker = c.canonical().replace(r#""auth":true"#, r#""auth":true,"later":true"#);
        let e = format!("{:#}", from_canonical(&marker).unwrap_err());
        assert!(e.contains("unknown field `later`"), "an upstream marker this build doesn't know fails closed: {e}");
    }

    #[track_caller]
    fn assert_err_of(kind: &str, claim: Value, want: &str) {
        let e = format!("{:#}", parse(kind, &claim).unwrap_err());
        assert!(e.contains(want), "{want:?} not in {e:?}");
    }

    #[test]
    fn a_feature_wires_a_builtin_with_wiring_only_fields() {
        let builtin = crate::credentials::builtin::by_kind("anthropic").unwrap();
        let wiring = json!({
            "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"], "files": [{ "path": ".claude/token", "template": "{phantom}" }] },
            "ca": { "env": "CLAUDE_CA" },
        });
        let c = parse("anthropic", &wiring).unwrap();
        assert_eq!((&c.kind, &c.pinned), (&builtin.kind, &builtin.pinned), "the built-in's pinned part, whatever the feature");
        assert_eq!(c.version(), builtin.version());
        assert_eq!(c.wiring.phantom.env, ["CLAUDE_CODE_OAUTH_TOKEN"]);
        assert_eq!(c.wiring.phantom.files[0].path, ".claude/token");
        assert_eq!(c.wiring.phantom.prefix, None);
        assert_eq!(c.wiring.ca, Some(Ca { env: "CLAUDE_CA".into() }));

        let refused = |v: Value, want: &str| {
            let e = format!("{:#}", parse_all("cc", &json!({ "anthropic": v })).unwrap_err());
            assert!(e.contains("feature `cc`: credential `anthropic`: ") && e.contains(want), "{want:?} not in {e:?}");
        };
        for pinned in ["upstreams", "scopes", "other", "refusal", "login", "inject", "tokens", "git", "baseUrl"] {
            refused(
                json!({ "phantom": { "env": ["T"] }, pinned: [] }),
                &format!("`{pinned}` isn't a feature's to set on the built-in `anthropic` claim: a feature wires it with `phantom` (env vars and files, no `prefix`) and `ca` only"),
            );
        }
        refused(json!({ "phantom": { "env": ["T"] }, "git": { "hosts": ["api.anthropic.com"] } }), "`git` isn't a feature's to set");
        refused(json!({ "phantom": { "env": ["T"], "prefix": "x_" } }), "`phantom.prefix` is the built-in `anthropic` claim's own");
        refused(json!({ "phantom": { "env": ["T"] }, "wires": 1 }), "unknown field `wires`");
        refused(json!({ "phantom": {} }), "`phantom` must name an env var or a file");
        let bare = parse("anthropic", &json!({ "ca": { "env": "CLAUDE_CA" } })).unwrap();
        assert_eq!(bare.wiring.phantom, Phantom::default(), "a tool that writes its own token file after a brokered login needs no phantom wiring");
        assert_eq!((bare.version(), &bare.wiring.ca), (builtin.version(), &Some(Ca { env: "CLAUDE_CA".into() })));
        assert_eq!(parse("anthropic", &json!({})).unwrap().wiring, Wiring::default());
        refused(json!({ "phantom": { "env": ["T", "T"] } }), "`T` is already set");
        refused(json!([]), "must be an object");

        let mut own = cli_value();
        own["upstreams"] = json!(["sentry.io", "api.anthropic.com"]);
        assert_err(own, &["`upstreams`: `api.anthropic.com` is the built-in `anthropic` claim's: wire it through `credentials.anthropic` instead"]);
        let mut auth = with_auth_host();
        auth["upstreams"][1] = json!({ "host": "claude.ai", "auth": true });
        assert_err_of("example", auth, "`claude.ai` is the built-in `anthropic` claim's");
    }

    #[test]
    fn login_variables_sit_in_json_strings_of_a_json_template_and_need_what_they_read() {
        let file = |template: &str| json!({ "phantom": { "files": [{ "path": ".codex/auth.json", "template": template }] } });
        let chatgpt = |template: &str| parse("chatgpt", &file(template)).map_err(|e| format!("{e:#}"));
        let b = crate::credentials::builtin::by_kind("chatgpt").unwrap().pinned.brokered.clone().unwrap();
        assert_eq!(b.account_id, Some(vec!["https://api.openai.com/auth".to_string(), "chatgpt_account_id".into()]));
        for ok in [
            r#"{"a":"{accessToken}","i":"{idToken}","r":"{refreshToken}","n":"{accountId}","t":"{now}"}"#,
            r#"{"a":"Bearer {accessToken} \"{now}\\","p":"{phantom}"}"#,
            r#"["{phantom}","{now}"]"#,
        ] {
            chatgpt(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for (bad, want) in [
            (r#"{"a":{accessToken}}"#, "`{accessToken}` must be inside a JSON string"),
            (r#"{"a":"{phantom}"}{now}"#, "`{now}` must be inside a JSON string"),
            (r#"{"a":"\"{accessToken}""#, "must be JSON"),
            (r#"{"a":"\{accessToken}"}"#, "must be JSON"),
            ("token={accessToken}\n", "`{accessToken}` must be inside a JSON string"),
            (r#"{"a":"{now}"}"#, "the template must hold `{phantom}` or `{accessToken}`"),
        ] {
            let e = chatgpt(bad).unwrap_err();
            assert!(e.contains(want), "{bad}: {want:?} not in {e:?}");
        }
        let e = format!("{:#}", parse("anthropic", &file(r#"{"a":"{accessToken}","n":"{accountId}"}"#)).unwrap_err());
        assert!(e.contains("`{accountId}` needs the claim's `brokered.accountId`"), "{e}");
        parse("anthropic", &file(r#"{"a":"{accessToken}","r":"{refreshToken}","i":"{idToken}"}"#)).unwrap();

        let own = |template: &str| {
            let v = json!({
                "upstreams": ["api.example.com"],
                "mode": "intercept",
                "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
                "phantom": { "files": [{ "path": ".example/auth.json", "template": template }] },
                "login": [{ "method": "paste" }],
            });
            parse("example", &v).map_err(|e| format!("{e:#}"))
        };
        own(r#"{"p":"{phantom}","t":"{now}"}"#).unwrap();
        for var in ["{accessToken}", "{refreshToken}", "{idToken}", "{accountId}"] {
            let e = own(&format!(r#"{{"p":"{{phantom}}","x":"{var}"}}"#)).unwrap_err();
            assert!(e.contains(&format!("`{var}` is only for a built-in claim's brokered login")), "{e}");
        }
        let e = own(r#"{"a":"{accessToken}"}"#).unwrap_err();
        assert!(e.contains("`{accessToken}` is only for a built-in claim's brokered login"), "a feature's own wiring copies no token's claims: {e}");

        let c = parse_builtin("example", &with_brokered("accountId", json!(["https://x/auth", "id"]))).unwrap();
        assert!(c.canonical().contains(r#""accountId":["https://x/auth","id"]"#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        for path in [json!([]), json!([""]), json!(["a\nb"]), json!(["a", "b", "c", "d", "e"])] {
            let e = format!("{:#}", parse_builtin("example", &with_brokered("accountId", path.clone())).unwrap_err());
            assert!(e.contains("`brokered.accountId`: 1 to 4 claim names"), "{path}: {e}");
        }
    }

    #[test]
    fn a_builtin_claim_holds_no_wiring_but_its_prefix() {
        let mut v = with_auth_host();
        v["phantom"] = json!({ "prefix": "ex_" });
        let c = parse_builtin("example", &v).unwrap();
        assert_eq!((c.pinned.prefix.as_deref(), &c.wiring), (Some("ex_"), &Wiring::default()));
        assert!(c.canonical().contains(r#""prefix":"ex_""#), "the prefix is pinned: {}", c.canonical());
        assert_ne!(c.version(), { v["phantom"] = json!({ "prefix": "ey_" }); parse_builtin("example", &v).unwrap().version() });
        let feature = parse("example", &with_auth_host()).unwrap();
        assert_eq!(feature.pinned.prefix, None, "a feature's own claim keeps its prefix in the wiring");

        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        v["phantom"] = json!({ "prefix": "ex_", "env": ["T"] });
        assert!(err(v.clone()).contains("a built-in claim's `phantom` names only its `prefix`"));
        v["phantom"] = json!({ "prefix": "e x" });
        assert!(err(v.clone()).contains("`phantom.prefix`: up to 32"));
        v["phantom"] = json!({ "prefix": "ex_" });
        v["ca"] = json!({ "env": "X" });
        assert!(err(v).contains("a built-in claim holds no wiring: `ca` is a feature's"));
        let mut bare = with_auth_host();
        bare.as_object_mut().unwrap().remove("phantom");
        let mut noted = bare.clone();
        noted["note"] = json!("what login says");
        assert_eq!(parse_builtin("example", &noted).unwrap().pinned.note.as_deref(), Some("what login says"));
        let with_note = parse_builtin("example", &noted).unwrap();
        assert_eq!(with_note.version(), parse_builtin("example", &bare).unwrap().version(), "a note-only edit keeps the version");
        assert!(!with_note.canonical().contains("what login says"), "{}", with_note.canonical());
        assert_eq!(from_canonical(&with_note.canonical()).unwrap().1.note, None);
        let mut feature = with_auth_host();
        feature["note"] = json!("x");
        assert_err_of("example", feature, "`note` is for a built-in claim");
        noted["note"] = json!("two\nlines");
        assert!(err(noted.clone()).contains("`note`: one line"));
        noted["note"] = json!(" ");
        assert!(err(noted).contains("`note`: one line"));
        let wiring = json!({ "phantom": { "env": ["T"] }, "note": "x" });
        assert!(format!("{:#}", parse("anthropic", &wiring).unwrap_err()).contains("`note` isn't a feature's to set"));
        let mut no_phantom = with_auth_host();
        no_phantom.as_object_mut().unwrap().remove("phantom");
        assert_eq!(parse_builtin("example", &no_phantom).unwrap().pinned.prefix, None);
    }

    #[test]
    fn revoke_is_a_builtins_one_line_outside_the_version() {
        let mut bare = with_auth_host();
        bare.as_object_mut().unwrap().remove("phantom");
        let mut v = bare.clone();
        v["revoke"] = json!("Settings → Authorized applications");
        let c = parse_builtin("example", &v).unwrap();
        assert_eq!(c.pinned.revoke.as_deref(), Some("Settings → Authorized applications"));
        assert_eq!(c.version(), parse_builtin("example", &bare).unwrap().version(), "a revoke-only edit keeps the version");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1.revoke, None);
        assert_eq!(parse_builtin("example", &bare).unwrap().pinned.revoke, None, "optional");
        let mut feature = with_auth_host();
        feature["revoke"] = json!("x");
        assert_err_of("example", feature, "`revoke` is for a built-in claim");
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for bad in ["two\nlines", " "] {
            v["revoke"] = json!(bad);
            assert!(err(v.clone()).contains("`revoke`: one line"), "{bad:?}");
        }
        let wiring = json!({ "phantom": { "env": ["T"] }, "revoke": "x" });
        assert!(format!("{:#}", parse("anthropic", &wiring).unwrap_err()).contains("`revoke` isn't a feature's to set"));
    }

    fn brokered_value() -> Value {
        json!({
            "clientId": "client-1",
            "authorize": ["https://auth.example.com/oauth/authorize"],
            "redirectUri": "https://auth.example.com/oauth/callback",
            "token": "https://auth.example.com/v1/oauth/token",
            "body": "form",
            "account": ["account.email"],
            "hold": 60,
        })
    }

    fn with_brokered(field: &str, value: Value) -> Value {
        let mut v = with_auth_host();
        v.as_object_mut().unwrap().remove("phantom");
        let mut b = brokered_value();
        if value.is_null() {
            b.as_object_mut().unwrap().remove(field);
        } else {
            b[field] = value;
        }
        v["brokered"] = b;
        v
    }

    #[test]
    fn the_anthropic_builtin_pins_its_brokered_login() {
        let b = crate::credentials::builtin::by_kind("anthropic").unwrap().pinned.brokered.clone().unwrap();
        assert_eq!(
            b,
            Brokered {
                client_id: Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e".into()),
                register: None,
                authorize: vec![
                    "https://claude.ai/oauth/authorize".into(),
                    "https://claude.com/cai/oauth/authorize".into(),
                    "https://platform.claude.com/oauth/authorize".into(),
                ],
                redirect_uri: Some("https://platform.claude.com/oauth/code/callback".into()),
                token: "https://platform.claude.com/v1/oauth/token".into(),
                revoke: None,
                resource: None,
                body: Body::Json,
                refresh_body: None,
                account: vec!["account.email_address".into(), "organization.name".into()],
                account_claims: vec![],
                account_id: None,
                hold: 300,
                device: None,
            }
        );
    }

    #[test]
    fn brokered_is_a_pinned_builtin_field() {
        let mut bare = with_auth_host();
        bare.as_object_mut().unwrap().remove("phantom");
        let without = parse_builtin("example", &bare).unwrap();
        assert_eq!(without.pinned.brokered, None);
        assert!(!without.canonical().contains("brokered"), "absent: the canonical form doesn't change");
        assert_eq!(without.version(), parse("example", &with_auth_host()).unwrap().version());

        let c = parse_builtin("example", &with_brokered("hold", json!(60))).unwrap();
        let b = c.pinned.brokered.as_ref().unwrap();
        assert_eq!((b.client_id.as_deref(), b.body, b.hold), (Some("client-1"), Body::Form, 60));
        assert_eq!((b.refresh_body, b.refresh_encoding()), (None, Body::Form), "a refresh is in `body` by default");
        assert!(!c.canonical().contains("refreshBody"), "absent: the canonical form doesn't change");
        let split = parse_builtin("example", &with_brokered("refreshBody", json!("json"))).unwrap();
        assert_eq!(split.pinned.brokered.as_ref().unwrap().refresh_encoding(), Body::Json);
        assert!(c.canonical().contains(r#""brokered":{"clientId":"client-1","#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert_ne!(c.version(), without.version(), "adding `brokered` moves the version");

        let mut seen = BTreeSet::from([c.version()]);
        for (field, value) in [
            ("clientId", json!("client-2")),
            ("authorize", json!(["https://auth.example.com/authorize"])),
            ("redirectUri", json!("https://auth.example.com/cb")),
            ("token", json!("https://auth.example.com/token")),
            ("body", json!("json")),
            ("refreshBody", json!("json")),
            ("account", json!(["account.name"])),
            ("hold", json!(61)),
        ] {
            let v = parse_builtin("example", &with_brokered(field, value)).unwrap().version();
            assert!(seen.insert(v), "{field}: version unchanged or same as another change");
        }

        let two = |a: &str, b: &str| {
            let urls = json!([format!("https://auth.example.com/{a}"), format!("https://auth.example.com/{b}")]);
            parse_builtin("example", &with_brokered("authorize", urls)).unwrap().version()
        };
        assert_eq!(two("a", "b"), two("b", "a"), "authorize order means nothing");
        let accounts = |a: Value| parse_builtin("example", &with_brokered("account", a)).unwrap().version();
        assert_eq!(accounts(json!(["a.b", "c"])), accounts(json!(["c", "a.b"])));

        let mut feature = with_auth_host();
        feature["brokered"] = brokered_value();
        assert_err_of("example", feature, "`brokered` is for a built-in claim");
        let wiring = json!({ "phantom": { "env": ["T"] }, "brokered": brokered_value() });
        assert!(format!("{:#}", parse("anthropic", &wiring).unwrap_err()).contains("`brokered` isn't a feature's to set"));
    }

    #[test]
    fn brokered_fields_are_checked() {
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for (field, value, want) in [
            ("clientId", Value::Null, "`brokered` names no client: `clientId`, or `register`"),
            ("register", json!("https://auth.example.com/register"), "`brokered`: `clientId` and `register` both"),
            ("revoke", json!("https://auth.example.com/revoke"), "`brokered.revoke` is only for `register`"),
            ("resource", json!("https://api.example.com/"), "`brokered.resource` is only for `register`"),
            ("redirectUri", json!("loopback"), "`brokered.redirectUri`: `loopback` is only for `register`"),
            ("clientId", json!("a b"), "`brokered`: `clientId` must be non-empty, no whitespace"),
            ("authorize", json!([]), "`brokered.authorize` must name at least one URL"),
            ("authorize", json!(["http://auth.example.com/a"]), "`brokered.authorize[0]`: `http://auth.example.com/a` isn't an https URL"),
            ("authorize", json!(["https://auth.example.com/a?x=1"]), "`brokered.authorize[0]`: `https://auth.example.com/a?x=1` has a query or fragment"),
            ("authorize", json!(["https://auth.example.com/a#f"]), "has a query or fragment"),
            ("authorize", json!(["https://api.example.com/a"]), "`brokered.authorize[0]`: `https://api.example.com/a`: `api.example.com` isn't one of the claim's `auth` upstreams"),
            ("authorize", json!(["https://other.example.com/a"]), "`other.example.com` isn't one of the claim's `auth` upstreams"),
            ("authorize", json!(["https://auth.example.com/a", "https://auth.example.com/a"]), "`brokered.authorize[1]`: `https://auth.example.com/a` is listed twice"),
            ("redirectUri", Value::Null, "`brokered.redirectUri` is required with `authorize`"),
            ("redirectUri", json!("https://api.example.com/cb"), "`brokered.redirectUri`: `https://api.example.com/cb`: `api.example.com` isn't one of"),
            ("redirectUri", json!("https://auth.example.com/cb?x=1"), "`brokered.redirectUri`: `https://auth.example.com/cb?x=1` has a query or fragment"),
            ("token", json!("https://api.example.com/t"), "`brokered.token`: `https://api.example.com/t`: `api.example.com` isn't one of"),
            ("token", json!("https://auth.example.com:443/t"), "`brokered.token`: `auth.example.com:443` isn't a hostname"),
            ("token", json!("https://auth.example.com/t#x"), "`brokered.token`: `https://auth.example.com/t#x` has a query or fragment"),
            ("body", json!("xml"), "`brokered`: unknown variant `xml`"),
            ("body", Value::Null, "`brokered`: missing field `body`"),
            ("refreshBody", json!("xml"), "`brokered`: unknown variant `xml`"),
            ("refreshBody", json!("form"), "`brokered.refreshBody` is `body` already: leave it out"),
            ("account", json!([]), "`brokered.account`: 1 to 4 fields of the token response"),
            ("account", json!(["a", "b", "c", "d", "e"]), "`brokered.account`: 1 to 4 fields"),
            ("account", json!(["a..b"]), "`brokered.account[0]`: `a..b` isn't a dotted field name"),
            ("account", json!(["a-b"]), "`a-b` isn't a dotted field name"),
            ("account", json!(["a.b", "a.b"]), "`brokered.account[1]`: `a.b` is listed twice"),
            ("hold", json!(0), "`brokered.hold`: 0 isn't between 1 and 3600 seconds"),
            ("hold", json!(3601), "`brokered.hold`: 3601 isn't between 1 and 3600 seconds"),
            ("hold", Value::Null, "`brokered`: missing field `hold`"),
            ("later", json!(1), "`brokered`: unknown field `later`"),
        ] {
            let e = err(with_brokered(field, value));
            assert!(e.contains(want), "{field}: {want:?} not in {e:?}");
        }

        let mut unmarked = with_brokered("hold", json!(60));
        unmarked["upstreams"][1] = json!("auth.example.com");
        let e = err(unmarked);
        assert!(e.contains("`auth.example.com` isn't one of the claim's `auth` upstreams (an `intercept` claim's)"), "{e}");
    }

    fn registered(edit: impl FnOnce(&mut Map<String, Value>)) -> Value {
        let mut v = with_auth_routes(json!(["GET /authorize", "POST /token", "POST /register", "POST /revoke"]));
        let mut b = json!({
            "register": "https://api.example.com/register",
            "authorize": ["https://api.example.com/authorize"],
            "redirectUri": "loopback",
            "token": "https://api.example.com/token",
            "revoke": "https://api.example.com/revoke",
            "resource": "https://api.example.com/mcp",
            "body": "form",
            "hold": 120,
        });
        edit(b.as_object_mut().unwrap());
        v["brokered"] = b;
        v
    }

    #[test]
    fn a_registered_client_login_is_pinned_on_a_resource_hosts_auth_routes() {
        let c = parse_builtin("example", &registered(|_| {})).unwrap();
        let b = c.pinned.brokered.as_ref().unwrap();
        assert_eq!((b.client_id.as_deref(), b.register.as_deref()), (None, Some("https://api.example.com/register")));
        assert_eq!((b.redirect_uri.as_deref(), b.revoke.as_deref()), (Some(LOOPBACK), Some("https://api.example.com/revoke")));
        assert_eq!(b.resource.as_deref(), Some("https://api.example.com/mcp"));
        assert!(b.account.is_empty() && b.account_claims.is_empty(), "an MCP server names no account");
        assert_eq!(b.endpoint("https://api.example.com/token"), Some(Endpoint::Token));
        let canonical = c.canonical();
        assert!(canonical.contains(r#""brokered":{"register":"https://api.example.com/register","#), "{canonical}");
        assert!(canonical.contains(r#""redirectUri":"loopback""#) && !canonical.contains("clientId"), "{canonical}");
        assert_eq!(from_canonical(&canonical).unwrap().1, c.pinned);

        let bare = parse_builtin("example", &registered(|b| {
            b.remove("revoke");
            b.remove("resource");
        }))
        .unwrap();
        assert!(!bare.canonical().contains(r#""revoke":"#) && !bare.canonical().contains(r#""resource":"#), "absent: the canonical form doesn't change");
        let on_token = parse_builtin("example", &registered(|b| b["revoke"] = json!("https://api.example.com/token"))).unwrap();
        assert_eq!(on_token.pinned.brokered.unwrap().revoke.as_deref(), Some("https://api.example.com/token"), "Linear and Notion revoke on `/token`");

        let mut seen = BTreeSet::from([c.version(), bare.version()]);
        for (field, value) in [
            ("revoke", json!("https://api.example.com/token")),
            ("resource", json!("https://api.example.com/other")),
            ("token", json!("https://api.example.com/revoke")),
        ] {
            let v = parse_builtin("example", &registered(|b| b[field] = value)).unwrap().version();
            assert!(seen.insert(v), "{field}: version unchanged or same as another change");
        }
    }

    #[test]
    fn a_registered_client_login_is_checked() {
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        let cases: Vec<(Value, &str)> = vec![
            (registered(|b| _ = b.insert("clientId".into(), json!("client-1"))), "`brokered`: `clientId` and `register` both"),
            (registered(|b| _ = b.remove("register")), "`brokered` names no client: `clientId`, or `register`"),
            (registered(|b| b["redirectUri"] = json!("https://api.example.com/cb")), "`brokered.redirectUri` must be `loopback` with `register`"),
            (registered(|b| _ = b.remove("redirectUri")), "`brokered.redirectUri` is required with `authorize`"),
            (registered(|b| _ = b.insert("device".into(), device_value())), "`brokered.device` with `register`"),
            (
                registered(|b| b["register"] = json!("https://api.example.com/oauth/register")),
                "`brokered.register`: `https://api.example.com/oauth/register`: `POST /oauth/register` isn't one of `api.example.com`'s `authRoutes`",
            ),
            (registered(|b| b["register"] = json!("https://auth.example.com/register")), "`POST /register` isn't one of `auth.example.com`'s `authRoutes`"),
            (registered(|b| b["token"] = json!("https://api.example.com/oauth/token")), "`brokered.token`: `https://api.example.com/oauth/token`: `POST /oauth/token` isn't one of"),
            (registered(|b| b["revoke"] = json!("https://api.example.com/oauth/revoke")), "`brokered.revoke`: `https://api.example.com/oauth/revoke`: `POST /oauth/revoke` isn't one of"),
            (registered(|b| b["authorize"] = json!(["https://api.example.com/token"])), "`brokered.authorize[0]`: `https://api.example.com/token`: `GET /token` isn't one of"),
            (registered(|b| b["token"] = json!("https://api.example.com/register")), "`brokered.register` is the `token` or `revoke` URL too"),
            (registered(|b| b["revoke"] = json!("https://api.example.com/register")), "`brokered.register` is the `token` or `revoke` URL too"),
            (registered(|b| b["register"] = json!("https://api.example.com/register?x=1")), "`brokered.register`: `https://api.example.com/register?x=1` has a query, a fragment or a `{var}`"),
            (registered(|b| b["register"] = json!("https://api.example.com/register/{client}")), "has a query, a fragment or a `{var}`"),
            (registered(|b| b["resource"] = json!("http://api.example.com/mcp")), "`brokered.resource`: `http://api.example.com/mcp` isn't an https URL"),
            (registered(|b| b["resource"] = json!("https://api.example.com/mcp#x")), "`brokered.resource` `https://api.example.com/mcp#x` has a fragment"),
        ];
        for (v, want) in cases {
            let e = err(v);
            assert!(e.contains(want), "{want:?} not in {e:?}");
        }
        let mut no_routes = registered(|_| {});
        no_routes["upstreams"][0] = json!("api.example.com");
        let e = err(no_routes);
        assert!(e.contains("`brokered.register` needs an upstream with `authRoutes`"), "{e}");
    }

    fn device_value() -> Value {
        json!({
            "usercode": "https://auth.example.com/api/deviceauth/usercode",
            "poll": "https://auth.example.com/api/deviceauth/token",
            "redirectUri": "https://auth.example.com/deviceauth/callback",
        })
    }

    fn device_only(edit: impl FnOnce(&mut Map<String, Value>)) -> Value {
        let mut v = with_brokered("device", device_value());
        let b = v["brokered"].as_object_mut().unwrap();
        b.remove("authorize");
        b.remove("redirectUri");
        edit(b);
        v
    }

    #[test]
    fn a_device_login_is_pinned_and_leaves_the_browser_parts_optional() {
        let c = parse_builtin("example", &device_only(|_| {})).unwrap();
        let b = c.pinned.brokered.as_ref().unwrap();
        assert!(b.authorize.is_empty() && b.redirect_uri.is_none());
        let canonical = c.canonical();
        assert!(!canonical.contains("authorize") && !canonical.contains(r#""redirectUri":"https://auth.example.com/oauth"#), "{canonical}");
        assert!(canonical.contains(r#""device":{"usercode":"https://auth.example.com/api/deviceauth/usercode","poll":"#), "{canonical}");
        assert_eq!(from_canonical(&canonical).unwrap().1, c.pinned);
        assert_eq!(b.endpoint("https://auth.example.com/api/deviceauth/usercode"), Some(Endpoint::DeviceCode));
        assert_eq!(b.endpoint("https://auth.example.com/api/deviceauth/token"), Some(Endpoint::DevicePoll));
        assert_eq!(b.endpoint("https://auth.example.com/v1/oauth/token"), Some(Endpoint::Token));
        assert_eq!(b.endpoint("https://auth.example.com/deviceauth/callback"), None, "a callback isn't an endpoint");
        assert_eq!(b.url(Endpoint::DevicePoll), "https://auth.example.com/api/deviceauth/token");
        let browser = parse_builtin("example", &with_brokered("hold", json!(60))).unwrap();
        assert_eq!(browser.pinned.brokered.as_ref().unwrap().endpoint("https://auth.example.com/api/deviceauth/token"), None);

        let both = parse_builtin("example", &with_brokered("device", device_value())).unwrap();
        assert!(both.pinned.brokered.as_ref().unwrap().redirect_uri.is_some(), "a browser and a device login together");
        let mut seen = BTreeSet::from([c.version(), both.version(), browser.version()]);
        assert_eq!(seen.len(), 3);
        for (field, value) in
            [("usercode", "https://auth.example.com/uc"), ("poll", "https://auth.example.com/p"), ("redirectUri", "https://auth.example.com/cb2")]
        {
            let v = parse_builtin("example", &device_only(|b| b["device"][field] = json!(value))).unwrap().version();
            assert!(seen.insert(v), "{field}: version unchanged or same as another change");
        }
    }

    #[test]
    fn device_fields_are_checked() {
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        let e = err(device_only(|b| {
            b.remove("device");
        }));
        assert!(e.contains("`brokered` names no login: `authorize` with `redirectUri` (a browser login), or `device`"), "{e}");
        for (field, value, want) in [
            ("usercode", json!("https://api.example.com/uc"), "`brokered.device.usercode`: `https://api.example.com/uc`: `api.example.com` isn't one of"),
            ("poll", json!("https://auth.example.com/p?x=1"), "`brokered.device.poll`: `https://auth.example.com/p?x=1` has a query or fragment"),
            ("redirectUri", json!("http://auth.example.com/cb"), "`brokered.device.redirectUri`: `http://auth.example.com/cb` isn't an https URL"),
            ("poll", json!("https://auth.example.com/api/deviceauth/usercode"), "`brokered.device`: `usercode`, `poll` and `token` are three endpoints"),
            ("usercode", json!("https://auth.example.com/v1/oauth/token"), "are three endpoints"),
            ("poll", Value::Null, "missing field `poll`"),
            ("later", json!(1), "unknown field `later`"),
        ] {
            let e = err(device_only(|b| {
                let d = b["device"].as_object_mut().unwrap();
                match value {
                    Value::Null => d.remove(field),
                    v => d.insert(field.into(), v),
                };
            }));
            assert!(e.contains(want), "{field}: {want:?} not in {e:?}");
        }
        let mut shared = with_brokered("device", device_value());
        shared["brokered"]["device"]["redirectUri"] = shared["brokered"]["redirectUri"].clone();
        let e = err(shared);
        assert!(e.contains("`brokered.device.redirectUri` is the browser login's `redirectUri` too"), "{e}");
    }

    fn openai_device(page: &str) -> Value {
        json!({ "method": "openai-device", "page": page })
    }

    #[test]
    fn an_openai_device_login_runs_the_brokered_device_login_and_names_its_page() {
        let mut v = device_only(|_| {});
        v["login"] = json!([openai_device("https://auth.example.com/codex/device")]);
        let c = parse_builtin("example", &v).unwrap();
        assert_eq!(c.pinned.login, [Login::OpenaiDevice { page: "https://auth.example.com/codex/device".into() }]);
        assert!(c.canonical().contains(r#""login":[{"method":"openai-device","page":"https://auth.example.com/codex/device"}]"#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let paste = parse_builtin("example", &device_only(|_| {})).unwrap();
        assert_ne!(c.version(), paste.version(), "the login is pinned");
        let mut other_page = v.clone();
        other_page["login"] = json!([openai_device("https://auth.example.com/device")]);
        assert_ne!(parse_builtin("example", &other_page).unwrap().version(), c.version(), "and so is its page");
        let mut both = v.clone();
        both["login"] = json!([{ "method": "paste" }, openai_device("https://auth.example.com/codex/device")]);
        assert_eq!(parse_builtin("example", &both).unwrap().pinned.login.len(), 2);
    }

    #[test]
    fn an_openai_device_login_is_a_builtins_with_a_brokered_device_and_a_page_on_an_auth_host() {
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        let with_login = |mut v: Value, login: Value| {
            v["login"] = login;
            v
        };
        let page = || openai_device("https://auth.example.com/codex/device");
        let mut feature = with_auth_host();
        feature["login"] = json!([page()]);
        assert_err_of("example", feature, "`login[0]`: `openai-device` is for a built-in claim");
        let browser_only = with_login(with_brokered("hold", json!(60)), json!([page()]));
        assert!(err(browser_only).contains("`login[0]`: `openai-device` runs the claim's `brokered.device` login: the claim has none"));
        let mut unbrokered = with_auth_host();
        unbrokered.as_object_mut().unwrap().remove("phantom");
        assert!(err(with_login(unbrokered, json!([page()]))).contains("the claim has none"));
        let device = json!({ "method": "device", "clientId": "c", "deviceUrl": "https://auth.example.com/d", "tokenUrl": "https://auth.example.com/t" });
        let e = err(with_login(device_only(|_| {}), json!([device, page()])));
        assert!(e.contains("`login[1]`: `openai-device` and a `device` login are both `--method device`"), "{e}");
        let e = err(with_login(device_only(|_| {}), json!([page(), page()])));
        assert!(e.contains("`login[1]`: the same method twice"), "{e}");
        for (bad, want) in [
            ("http://auth.example.com/codex/device", "isn't an https URL"),
            ("https://api.example.com/codex/device", "`api.example.com` isn't one of the claim's `auth` upstreams"),
            ("https://auth.example.com/codex/device?x=1", "has a query or fragment"),
        ] {
            let e = err(with_login(device_only(|_| {}), json!([openai_device(bad)])));
            assert!(e.contains("`login[0]`: `page`") && e.contains(want), "{bad}: {e}");
        }
        let e = err(with_login(device_only(|_| {}), json!([{ "method": "openai-device" }])));
        assert!(e.contains("missing field `page`"), "{e}");
    }

    #[test]
    fn account_claims_name_the_id_tokens_claims_by_whole_keys() {
        let with_claims = |a: Value| with_brokered("accountClaims", a);
        let c = parse_builtin("example", &with_claims(json!([["https://api.openai.com/auth", "chatgpt_account_id"], ["email"]]))).unwrap();
        let b = c.pinned.brokered.as_ref().unwrap();
        let want: Vec<Vec<String>> = vec![vec!["email".into()], vec!["https://api.openai.com/auth".into(), "chatgpt_account_id".into()]];
        assert_eq!(b.account_claims, want, "sorted, each key whole: `.`, `:` and `/` are a key's own");
        assert!(c.canonical().contains(r#""accountClaims":[["email"],["https://api.openai.com/auth","chatgpt_account_id"]]"#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let version = |a: Value| parse_builtin("example", &with_claims(a)).unwrap().version();
        assert_eq!(version(json!([["a"], ["b", "c"]])), version(json!([["b", "c"], ["a"]])));
        assert_ne!(version(json!([["a"]])), parse_builtin("example", &with_brokered("hold", json!(60))).unwrap().version());
        let mut only = with_claims(json!([["email"]]));
        only["brokered"].as_object_mut().unwrap().remove("account");
        let only = parse_builtin("example", &only).unwrap();
        assert!(only.pinned.brokered.as_ref().unwrap().account.is_empty());
        assert!(!only.canonical().contains(r#""account":"#), "an empty `account` leaves the canonical form");

        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for (value, want) in [
            (json!([[]]), "`brokered.accountClaims[0]`: 1 to 4 claim names"),
            (json!([[""]]), "`brokered.accountClaims[0]`: 1 to 4 claim names"),
            (json!([["a\nb"]]), "no control characters"),
            (json!([["x".repeat(129)]]), "each up to 128 bytes"),
            (json!([["a", "b", "c", "d", "e"]]), "1 to 4 claim names"),
            (json!([["a"], ["a"]]), "`brokered.accountClaims[1]` is listed twice"),
            (json!([["a"], ["b"], ["c"], ["d"]]), "`brokered.account`: 1 to 4 fields of the token response"),
            (json!(["email"]), "`brokered`"),
        ] {
            let e = err(with_claims(value.clone()));
            assert!(e.contains(want), "{value}: {want:?} not in {e:?}");
        }
    }

    fn with_browser_refused(field: &str, value: Value) -> Value {
        let mut v = with_auth_host();
        v.as_object_mut().unwrap().remove("phantom");
        let mut r = json!({ "authorize": ["https://auth.example.com/oauth/authorize"], "hint": "log in with `tool login --device`" });
        if value.is_null() {
            r.as_object_mut().unwrap().remove(field);
        } else {
            r[field] = value;
        }
        v["browserRefused"] = r;
        v
    }

    #[test]
    fn the_chatgpt_builtin_refuses_its_browser_login_and_anthropic_refuses_none() {
        let chatgpt = crate::credentials::builtin::by_kind("chatgpt").unwrap();
        assert_eq!(
            chatgpt.pinned.browser_refused,
            Some(BrowserRefused {
                authorize: vec!["https://auth.openai.com/oauth/authorize".into()],
                hint: "log in with `codex login --device-auth`".into(),
            })
        );
        let anthropic = crate::credentials::builtin::by_kind("anthropic").unwrap();
        assert_eq!(anthropic.pinned.browser_refused, None);
        assert!(!anthropic.canonical().contains("browserRefused"), "absent: anthropic's version is unchanged");
    }

    #[test]
    fn browser_refused_is_a_pinned_builtin_field() {
        let mut bare = with_auth_host();
        bare.as_object_mut().unwrap().remove("phantom");
        let without = parse_builtin("example", &bare).unwrap();
        assert!(!without.canonical().contains("browserRefused"), "absent: the canonical form doesn't change");
        assert_eq!(without.version(), parse("example", &with_auth_host()).unwrap().version());

        let c = parse_builtin("example", &with_browser_refused("hint", json!("log in with `tool login --device`"))).unwrap();
        assert!(c.canonical().contains(r#""browserRefused":{"authorize":["https://auth.example.com/oauth/authorize"],"hint":"#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let mut seen = BTreeSet::from([without.version(), c.version()]);
        for (field, value) in [("authorize", json!(["https://auth.example.com/authorize"])), ("hint", json!("another hint"))] {
            let v = parse_builtin("example", &with_browser_refused(field, value)).unwrap().version();
            assert!(seen.insert(v), "{field}: version unchanged or same as another change");
        }
        let two = |a: &str, b: &str| {
            let urls = json!([format!("https://auth.example.com/{a}"), format!("https://auth.example.com/{b}")]);
            parse_builtin("example", &with_browser_refused("authorize", urls)).unwrap().version()
        };
        assert_eq!(two("a", "b"), two("b", "a"), "authorize order means nothing");

        let mut feature = with_auth_host();
        feature["browserRefused"] = with_browser_refused("hint", json!("x"))["browserRefused"].clone();
        assert_err_of("example", feature.clone(), "`browserRefused` is for a built-in claim");
        let wiring = json!({ "browserRefused": feature["browserRefused"] });
        assert!(format!("{:#}", parse("chatgpt", &wiring).unwrap_err()).contains("`browserRefused` isn't a feature's to set"));
    }

    #[test]
    fn browser_refused_fields_are_checked() {
        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for (field, value, want) in [
            ("authorize", json!([]), "`browserRefused.authorize` must name at least one URL"),
            ("authorize", Value::Null, "`browserRefused`: missing field `authorize`"),
            ("authorize", json!(["http://auth.example.com/a"]), "`browserRefused.authorize[0]`: `http://auth.example.com/a` isn't an https URL"),
            ("authorize", json!(["https://auth.example.com/a?x=1"]), "has a query or fragment"),
            ("authorize", json!(["https://api.example.com/a"]), "`api.example.com` isn't one of the claim's `auth` upstreams"),
            ("authorize", json!(["https://auth.example.com/a", "https://auth.example.com/a"]), "`browserRefused.authorize[1]`: `https://auth.example.com/a` is listed twice"),
            ("hint", Value::Null, "`browserRefused`: missing field `hint`"),
            ("hint", json!(" "), "`browserRefused.hint`: one line of up to 256 bytes"),
            ("hint", json!("two\nlines"), "`browserRefused.hint`: one line"),
            ("hint", json!("x".repeat(257)), "`browserRefused.hint`: one line"),
            ("later", json!(1), "`browserRefused`: unknown field `later`"),
        ] {
            let e = err(with_browser_refused(field, value));
            assert!(e.contains(want), "{field}: {want:?} not in {e:?}");
        }
        let mut both = with_browser_refused("authorize", json!(["https://auth.example.com/oauth/authorize"]));
        both["brokered"] = brokered_value();
        assert!(err(both).contains("`browserRefused.authorize[0]`: `https://auth.example.com/oauth/authorize` is a `brokered.authorize` URL too"));
    }

    #[test]
    fn websocket_routes_are_pinned_get_routes_of_a_scope_in_intercept_mode() {
        let with_ws = |ws: Value| {
            let mut v = with_auth_host();
            v["scopes"] = json!({ "model": ["GET /v1/ws", "POST /v1/ws"] });
            if !ws.is_null() {
                v["websocket"] = ws;
            }
            v
        };
        let without = parse("example", &with_ws(Value::Null)).unwrap();
        assert!(without.pinned.websocket.is_empty() && !without.canonical().contains("websocket"), "absent: the canonical form doesn't change");
        let c = parse("example", &with_ws(json!(["GET /v1/ws"]))).unwrap();
        assert_eq!(c.pinned.websocket, [Route::parse("GET /v1/ws").unwrap()]);
        assert!(c.canonical().contains(r#""websocket":["GET /v1/ws"]"#), "{}", c.canonical());
        assert_ne!(c.version(), without.version());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        for (ws, want) in [
            (json!(["POST /v1/ws"]), "`websocket[0]`: `POST /v1/ws` isn't a `GET`"),
            (json!(["graphql query"]), "`websocket[0]`: `graphql query` isn't a `GET`"),
            (json!(["GET /v1/other"]), "`websocket[0]`: `GET /v1/other` is in no scope"),
            (json!(["GET /v1/ws", "GET /v1/ws"]), "`websocket[1]`: `GET /v1/ws` is listed twice"),
            (json!("GET /v1/ws"), "`websocket`"),
        ] {
            assert_err_of("example", with_ws(ws.clone()), want);
        }
        assert_err(cli_with("websocket", json!(["GET /api/0/"])), &["`websocket` is only for `intercept` mode"]);
    }

    fn with_bare(bare: Value) -> Value {
        let mut v = with_auth_host();
        v.as_object_mut().unwrap().remove("phantom");
        v["never"] = json!(["POST /admin"]);
        if !bare.is_null() {
            v["bare"] = bare;
        }
        v
    }

    #[test]
    fn bare_routes_are_pinned_get_post_or_delete_routes_of_a_builtin_with_one_header_slot() {
        let without = parse_builtin("example", &with_bare(Value::Null)).unwrap();
        assert!(without.pinned.bare.is_empty() && !without.canonical().contains("bare"), "absent: the canonical form doesn't change");
        let c = parse_builtin("example", &with_bare(json!(["DELETE /mcp", "POST /mcp/{org}", "GET /mcp"]))).unwrap();
        let routes: Vec<String> = c.pinned.bare.iter().map(Route::to_string).collect();
        assert_eq!(routes, ["GET /mcp", "POST /mcp/{org}", "DELETE /mcp"], "sorted");
        assert!(c.canonical().contains(r#""bare":["GET /mcp","POST /mcp/{org}","DELETE /mcp"]"#), "{}", c.canonical());
        assert_ne!(c.version(), without.version());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let other_order = parse_builtin("example", &with_bare(json!(["GET /mcp", "DELETE /mcp", "POST /mcp/{org}"]))).unwrap();
        assert_eq!(other_order.version(), c.version(), "order means nothing");

        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for (bare, want) in [
            (json!(["HEAD /mcp"]), "`bare[0]`: `HEAD /mcp` isn't a `GET`, `POST` or `DELETE`"),
            (json!(["PUT /mcp"]), "`bare[0]`: `PUT /mcp` isn't a `GET`, `POST` or `DELETE`"),
            (json!(["graphql query"]), "`bare[0]`: `graphql query` isn't a `GET`, `POST` or `DELETE`"),
            (json!(["POST /mcp", "POST /mcp"]), "`bare[1]`: `POST /mcp` is listed twice"),
            (json!(["POST /admin"]), "`bare[0]`: `POST /admin` is a `never` route too"),
            (json!("POST /mcp"), "`bare`"),
        ] {
            let e = err(with_bare(bare.clone()));
            assert!(e.contains(want), "{bare}: {want:?} not in {e:?}");
        }
        for inject in [
            json!([]),
            json!([{ "basic": "x" }]),
            json!([{ "query": "key" }]),
            json!([{ "header": "Authorization", "format": "Bearer {token}" }, { "header": "x-api-key", "format": "{token}" }]),
        ] {
            let mut v = with_bare(json!(["POST /mcp"]));
            v["inject"] = inject.clone();
            if inject == json!([]) {
                v.as_object_mut().unwrap().remove("login");
            }
            assert!(err(v).contains("`bare` needs `inject` to be exactly one `header` slot"), "{inject}");
        }
        let one_header = [Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }];
        let e = format!("{:#}", bare(vec!["POST /mcp".into()], Mode::BaseUrl, &one_header, &[]).unwrap_err());
        assert!(e.contains("`bare` is only for `intercept` mode"), "{e}");

        let mut feature = with_auth_host();
        feature["bare"] = json!(["POST /mcp"]);
        assert_err_of("example", feature, "`bare` is for a built-in claim");
        let e = format!("{:#}", parse("anthropic", &json!({ "bare": ["POST /mcp"] })).unwrap_err());
        assert!(e.contains("`bare` isn't a feature's to set on the built-in `anthropic` claim"), "{e}");
    }

    fn with_auth_routes(routes: Value) -> Value {
        let mut v = with_bare(json!(["POST /mcp"]));
        v["scopes"] = json!({ "mcp": ["POST /mcp"] });
        if !routes.is_null() {
            v["upstreams"][0] = json!({ "host": "api.example.com", "authRoutes": routes });
        }
        v
    }

    #[test]
    fn auth_routes_are_pinned_http_routes_of_a_builtins_resource_host() {
        let without = parse_builtin("example", &with_auth_routes(Value::Null)).unwrap();
        assert!(!without.canonical().contains("authRoutes"), "absent: the canonical form doesn't change");
        let empty = parse_builtin("example", &with_auth_routes(json!([]))).unwrap();
        assert_eq!(empty.version(), without.version(), "empty is absent");
        let c = parse_builtin("example", &with_auth_routes(json!(["POST /token", "GET /authorize", "POST /register/{client}"]))).unwrap();
        let routes: Vec<String> = c.pinned.upstreams[0].auth_routes.iter().map(Route::to_string).collect();
        assert_eq!(routes, ["GET /authorize", "POST /register/{client}", "POST /token"], "sorted");
        assert!(
            c.canonical().contains(r#"{"host":"api.example.com","private":false,"authRoutes":["GET /authorize","POST /register/{client}","POST /token"]}"#),
            "{}",
            c.canonical()
        );
        assert_ne!(c.version(), without.version(), "auth routes are pinned");
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        let other_order = parse_builtin("example", &with_auth_routes(json!(["GET /authorize", "POST /register/{client}", "POST /token"]))).unwrap();
        assert_eq!(other_order.version(), c.version(), "order means nothing");

        let err = |v: Value| format!("{:#}", parse_builtin("example", &v).unwrap_err());
        for (routes, want) in [
            (json!(["POST /token", "POST /token"]), "`upstreams[0].authRoutes[1]`: `POST /token` is listed twice"),
            (json!(["graphql query"]), "`upstreams[0].authRoutes[0]`: `graphql query` isn't an HTTP route"),
            (json!(["GET /authorize?response_type=code"]), "`upstreams[0].authRoutes[0]`: `GET /authorize?response_type=code` has a query"),
            (json!(["POST /token", "POST /{repo}/token"]), "`upstreams[0].authRoutes[1]`: `POST /{repo}/token` takes `{repo}`"),
            (json!(["token"]), "`upstreams[0].authRoutes[0]`"),
            (json!(["POST /mcp"]), "`upstreams[0].authRoutes`: `POST /mcp` is a `bare` route too"),
            (json!(["POST /admin"]), "`upstreams[0].authRoutes`: `POST /admin` is a `never` route too"),
            (json!("POST /token"), "`upstreams`"),
        ] {
            let e = err(with_auth_routes(routes.clone()));
            assert!(e.contains(want), "{routes}: {want:?} not in {e:?}");
        }
        let mut scoped = with_auth_routes(json!(["GET /authorize"]));
        scoped["scopes"]["login"] = json!(["GET /authorize"]);
        assert!(err(scoped).contains("`upstreams[0].authRoutes`: `GET /authorize` is in scope `login` too"));

        let mut on_auth = with_auth_routes(Value::Null);
        on_auth["upstreams"][1]["authRoutes"] = json!(["POST /token"]);
        assert!(err(on_auth).contains("`upstreams[1].authRoutes`: an `auth` upstream refuses every request already"));
        let mut with_pass = with_auth_routes(json!(["GET /authorize"]));
        with_pass["upstreams"][0]["pass"] = json!(["GET /authorize"]);
        assert!(err(with_pass).contains("`upstreams[0].pass`: only an `auth` upstream names pass-through routes"), "a pass route is an auth host's");
        let e = format!("{:#}", auth_routes(&["POST /token".into()], Mode::BaseUrl, false, true, 0).unwrap_err());
        assert!(e.contains("`upstreams[0].authRoutes` is only for `intercept` mode"), "{e}");

        let mut feature = with_auth_host();
        feature["upstreams"][0] = json!({ "host": "api.example.com", "authRoutes": ["POST /token"] });
        assert_err_of("example", feature, "`upstreams[0].authRoutes` is for a built-in claim");
    }

    #[test]
    fn other_is_pinned_and_asks_by_default() {
        assert_eq!(cli().pinned.other, Other::Ask);
        assert!(!cli().canonical().contains("\"other\""), "absent: the canonical form doesn't change");
        assert_eq!(version_of(cli_with("other", json!("ask"))), cli().version(), "`ask` is the default");
        let c = parse("sentry", &cli_with("other", json!("deny"))).unwrap();
        assert_eq!(c.pinned.other, Other::Deny);
        assert!(c.canonical().contains(r#""other":"deny""#), "{}", c.canonical());
        assert_eq!(from_canonical(&c.canonical()).unwrap().1, c.pinned);
        assert_err(cli_with("other", json!("allow")), &["`other`: unknown variant `allow`"]);
        assert_err(cli_with("other", json!(true)), &["`other`"]);
    }

    #[test]
    fn canonical_reads_back() {
        let mut c = cli();
        c.pinned.upstreams[0].private = true;
        c.pinned.upstreams[1].auth = true;
        c.pinned.other = Other::Deny;
        c.pinned.inject.push(Slot::Basic { username: "u".into() });
        c.pinned.inject.push(Slot::Query { param: "key".into() });
        c.pinned.presence.push(Presence::Ref { pattern: "refs/tags/*".into(), on: vec![RefOp::Create] });
        c.pinned.fence.insert(Route::parse("GET /a/{x}/").unwrap(), vec!["{x}".into()]);
        c.pinned.hold = Some(5);
        let (kind, pinned) = from_canonical(&c.canonical()).unwrap();
        assert_eq!((kind.as_str(), &pinned), ("sentry", &c.pinned));
        assert!(from_canonical(r#"{"kind":"x","claim":{}}"#).is_err());
    }

    #[test]
    fn version_is_sha256_hex_of_the_canonical_pinned_part() {
        let c = cli();
        let v = c.version();
        assert_eq!(v.len(), 64);
        assert!(v.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(v, hex::encode(&Sha256::digest(c.canonical().as_bytes())[..]));
        let canonical = c.canonical();
        assert!(canonical.starts_with(r#"{"kind":"sentry","claim":{"upstreams":"#), "{canonical}");
        for wiring in ["SENTRY_AUTH_TOKEN", "SENTRY_URL", "sntrys_", ".sentryclirc"] {
            assert!(!canonical.contains(wiring), "{wiring} in {canonical}");
        }
    }

    #[test]
    fn reordering_keeps_the_version() {
        let base = cli().version();
        let mut claim = cli_value();
        let obj = claim.as_object_mut().unwrap();
        for list in ["never", "rewrite"] {
            obj.get_mut(list).unwrap().as_array_mut().unwrap().reverse();
        }
        for scope in obj["scopes"].as_object_mut().unwrap().values_mut() {
            scope["routes"].as_array_mut().unwrap().reverse();
        }
        assert_eq!(parse("sentry", &claim).unwrap().version(), base);
        claim["upstreams"].as_array_mut().unwrap().reverse();
        let reordered = parse("sentry", &claim).unwrap();
        assert_ne!(reordered.version(), base);
        assert_eq!(reordered.wiring.base_url.unwrap().upstream, "de.sentry.io");

        let two = |a: Value, b: Value| version_of(cli_with("inject", json!([a, b])));
        let bearer = json!({ "header": "Authorization", "format": "Bearer {token}" });
        let key = json!({ "header": "x-api-key", "format": "{token}" });
        assert_eq!(two(bearer.clone(), key.clone()), two(key, bearer));
        assert_eq!(
            version_of(cli_with("inject", json!([{ "header": "AUTHORIZATION", "format": "Bearer {token}" }]))),
            base
        );
        let rewrite = |fields: Value| {
            version_of(cli_with("rewrite", json!([{ "route": "GET /x", "fields": fields }])))
        };
        assert_eq!(rewrite(json!(["a", "b"])), rewrite(json!(["b", "a"])));
    }

    #[test]
    fn wiring_changes_keep_the_version() {
        let base = cli().version();
        let rc = "[defaults]\nurl = {baseUrl}\n\n[auth]\ntoken = {phantom}\n";
        for (field, value) in [
            ("baseUrl", json!("SENTRY_BASE")),
            ("phantom", json!({ "env": ["SENTRY_TOKEN"], "files": [{ "path": ".sentryclirc", "template": rc }] })),
            ("phantom", json!({ "prefix": "x_", "env": ["SENTRY_AUTH_TOKEN"] })),
            ("phantom", json!({ "files": [{ "path": ".config/sentry/rc", "template": "token={phantom}" }] })),
        ] {
            assert_eq!(version_of(cli_with(field, value.clone())), base, "{field} = {value}");
        }
    }

    #[test]
    fn semantic_changes_move_the_version() {
        let base = cli().version();
        let mut seen = BTreeSet::from([base.clone()]);
        let mut changed = |claim: Value, what: &str| {
            let v = version_of(claim);
            assert!(seen.insert(v), "{what}: version unchanged or same as another change");
        };
        changed(cli_with("upstreams", json!(["sentry.io", "us.sentry.io", "de.sentry.io", "eu.sentry.io"])), "upstream added");
        changed(cli_with("upstreams", json!(["sentry.io", "us.sentry.io"])), "upstream dropped");
        changed(cli_with("upstreams", json!(["sentry.io", "us.sentry.io", { "host": "de.sentry.io", "private": true }])), "private");
        changed(cli_with("inject", json!([{ "header": "Authorization", "format": "Token {token}" }])), "format");
        changed(cli_with("inject", json!([{ "query": "token" }])), "slot");
        changed(cli_with("check", json!("HEAD /api/0/")), "check");
        changed(cli_with("check", Value::Null), "no check");
        changed(cli_with("checkShows", json!("user")), "checkShows");
        changed(cli_with("hold", json!(30)), "hold");
        changed(cli_with("mint", json!("oauth-refresh")), "mint");
        changed(cli_with("refusal", json!({ "shape": "json", "field": "message" })), "refusal");
        changed(cli_with("refusal", json!({ "shape": "oauth" })), "refusal shape");
        changed(cli_with("other", json!("deny")), "other");
        changed(cli_with("login", json!([{ "method": "paste" }])), "login hint");
        changed(cli_with("rewrite", json!([{ "route": "GET /api/0/organizations/{org}/chunk-upload/", "fields": ["url"] }])), "rewrite dropped");
        changed(cli_with("presence", json!([{ "ref": "refs/tags/*" }])), "presence");
        changed(cli_with("fence", json!({ "GET /api/0/organizations/{org}/": ["{org}"] })), "fence");
        changed(cli_with("orgs", orgs_value()), "orgs");
        changed(orgs_with("id", json!("uuid")), "orgs.id");
        changed(orgs_with("lists", json!({})), "orgs.lists");

        let mut scopes = cli_value()["scopes"].clone();
        scopes["issues.read"]["routes"].as_array_mut().unwrap().push(json!("GET /api/0/issues/{id}/hashes/"));
        changed(cli_with("scopes", scopes), "route added to a scope");

        let mut scopes = cli_value()["scopes"].clone();
        let moved = scopes["issues.read"]["routes"].as_array_mut().unwrap().pop().unwrap();
        scopes["org.read"]["routes"].as_array_mut().unwrap().push(moved);
        changed(cli_with("scopes", scopes), "route moved between scopes");

        let mut scopes = cli_value()["scopes"].clone();
        scopes["issues.read"]["permissions"]["event"] = json!("write");
        changed(cli_with("scopes", scopes), "permission level");

        let mut never = cli_value()["never"].clone();
        never.as_array_mut().unwrap().pop();
        changed(cli_with("never", never), "never dropped");

        let other_kind = parse("sentry-alt", &cli_value()).unwrap().version();
        assert_ne!(other_kind, base, "kind");
    }
}
