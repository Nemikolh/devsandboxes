//! OAuth logins for `devsandbox login` (docs/architecture/credentials/login.md):
//! the device flow ([`device`], RFC 8628), the browser's authorization
//! code with PKCE ([`browser`], RFC 7636 / 8252) and OpenAI's device login
//! ([`openai_device`]), for a claim whose `login` lists them. Each ends in
//! an [`OAuthToken`] for the store.
//!
//! The provider's endpoints are called over the broker's upstream client
//! ([`Http`]), so they pass its public-address check like any upstream: a
//! claim's token URL can't point the home at its LAN. Replies are parsed
//! here, pure, and never quoted back: a token endpoint's body may hold the
//! token.

pub mod browser;
pub mod device;
pub mod metadata;
pub mod openai_device;
pub mod refresh;

use std::io::Read;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::broker::head::{self, Header};
use crate::broker::upstream::{Body, Request, Timeouts, Upstream};
use crate::credentials::claim;
use crate::credentials::jwt::{self, base64url};
use crate::credentials::store::{IdClaims, OAuthToken, Secret};

const MAX_REPLY: u64 = 64 * 1024;

pub trait Ui {
    fn show(&mut self, text: &str);
    fn open(&mut self, url: &str);
}

pub fn openable(url: &str) -> bool {
    url.starts_with("https://") && !crate::open::has_bad_chars(url)
}

pub trait Clock {
    fn now(&self) -> Duration;
    fn sleep(&mut self, d: Duration);
    fn unix(&self) -> u64;
}

pub struct SystemClock(Instant);

impl SystemClock {
    pub fn new() -> SystemClock {
        SystemClock(Instant::now())
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }

    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }

    fn unix(&self) -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
    }
}

pub struct TokenSet {
    pub access_token: Secret,
    pub refresh_token: Option<Secret>,
    pub expires_in: Option<u64>,
    pub refresh_token_expires_in: Option<u64>,
    pub scope: Option<String>,
    pub id_claims: Option<IdClaims>,
}

impl TokenSet {
    pub fn into_record(self, token_url: &str, client_id: &str, now: u64) -> OAuthToken {
        let given = self.expires_in.map(|s| now.saturating_add(s));
        let jwt_exp = jwt::parse(self.access_token.expose()).ok().and_then(|j| j.claims.get("exp")?.as_u64());
        OAuthToken {
            expires_at: given.into_iter().chain(jwt_exp).min(),
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            refresh_expires_at: self.refresh_token_expires_in.map(|s| now.saturating_add(s)),
            token_url: token_url.to_string(),
            client_id: client_id.to_string(),
            client_secret: None,
            scope: self.scope,
            resource: None,
            body: claim::Body::Form,
            id_claims: self.id_claims,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthError {
    pub code: String,
    pub description: Option<String>,
    pub interval: Option<u64>,
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::open::printable(&self.code))?;
        if let Some(d) = &self.description {
            write!(f, " ({})", crate::open::printable(d))?;
        }
        Ok(())
    }
}

pub enum Reply {
    Token(TokenSet),
    Error(OAuthError),
}

pub fn fields(content_type: Option<&str>, body: &[u8]) -> Result<Map<String, Value>> {
    let ct = content_type.unwrap_or_default().to_ascii_lowercase();
    if ct.starts_with("application/x-www-form-urlencoded") {
        let text = std::str::from_utf8(body).context("a form reply isn't UTF-8")?;
        return Ok(form_decode(text).into_iter().map(|(k, v)| (k, Value::String(v))).collect());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => bail!("the reply is neither a JSON object nor a form"),
    }
}

fn text(map: &Map<String, Value>, key: &str) -> Option<String> {
    match map.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        _ => None,
    }
}

fn seconds(map: &Map<String, Value>, key: &str) -> Option<u64> {
    match map.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn error(map: &Map<String, Value>) -> Option<OAuthError> {
    Some(OAuthError {
        code: text(map, "error")?,
        description: text(map, "error_description"),
        interval: seconds(map, "interval"),
    })
}

pub fn id_claims(reply: &Map<String, Value>) -> Option<IdClaims> {
    let jwt = jwt::parse(reply.get("id_token")?.as_str()?).ok()?;
    Some(IdClaims {
        header: serde_json::to_string(&jwt.header).ok()?,
        claims: serde_json::to_string(&jwt.claims).ok()?,
    })
}

pub fn parse_token_reply(status: u16, content_type: Option<&str>, body: &[u8]) -> Result<Reply> {
    let map = fields(content_type, body).with_context(|| format!("the token endpoint answered {status}"))?;
    if let Some(e) = error(&map) {
        return Ok(Reply::Error(e));
    }
    let access_token = match text(&map, "access_token") {
        Some(t) if (200..300).contains(&status) => t,
        _ => bail!("the token endpoint answered {status} with no access token and no error"),
    };
    if let Some(kind) = text(&map, "token_type")
        && !kind.eq_ignore_ascii_case("bearer")
    {
        bail!("the token endpoint issued a `{}` token, not a bearer one", crate::open::printable(&kind));
    }
    Ok(Reply::Token(TokenSet {
        access_token: Secret::new(access_token),
        refresh_token: text(&map, "refresh_token").map(Secret::new),
        expires_in: seconds(&map, "expires_in"),
        refresh_token_expires_in: seconds(&map, "refresh_token_expires_in"),
        scope: text(&map, "scope"),
        id_claims: id_claims(&map),
    }))
}

pub struct Http {
    upstream: Upstream,
    private: bool,
}

impl Http {
    pub fn from_host() -> Result<Http> {
        Ok(Http::new(Upstream::from_host()?))
    }

    pub fn new(upstream: Upstream) -> Http {
        Http { upstream, private: false }
    }

    pub fn within(&self, timeouts: Timeouts) -> Http {
        Http { upstream: self.upstream.within(timeouts), private: self.private }
    }

    #[cfg(test)]
    pub fn loopback(upstream: Upstream) -> Http {
        Http { upstream, private: true }
    }

    fn post(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, Option<String>, Vec<u8>)> {
        self.post_encoded(url, claim::Body::Form, form_encode(form).as_bytes())
    }

    pub fn post_encoded(&self, url: &str, encoding: claim::Body, body: &[u8]) -> Result<(u16, Option<String>, Vec<u8>)> {
        let headers = [
            Header { name: "Accept".into(), value: b"application/json".to_vec() },
            Header { name: "Content-Type".into(), value: encoding.media_type().into() },
            Header { name: "User-Agent".into(), value: USER_AGENT.into() },
        ];
        let mut reader = body;
        let resp = self
            .upstream
            .send(Request {
                method: "POST",
                url,
                headers: &headers,
                body: Body::Length(body.len() as u64, &mut reader),
                private: self.private,
                passthrough: None,
            })
            .with_context(|| format!("cannot reach {url}"))?;
        let content_type = head::header(&resp.headers, "content-type").map(|v| String::from_utf8_lossy(v).into_owned());
        let status = resp.status;
        Ok((status, content_type, bounded(url, resp.body)?))
    }

    pub fn fetch(&self, method: &str, url: &str, headers: &[Header], private: bool) -> Result<(u16, Vec<Header>, Vec<u8>)> {
        let mut sent = vec![Header { name: "User-Agent".into(), value: USER_AGENT.into() }];
        sent.extend(headers.iter().cloned());
        let resp = self
            .upstream
            .send(Request { method, url, headers: &sent, body: Body::Empty, private: self.private || private, passthrough: None })
            .with_context(|| format!("cannot reach {url}"))?;
        let body = bounded(url, resp.body)?;
        Ok((resp.status, resp.headers, body))
    }

    pub fn token(&self, url: &str, form: &[(&str, &str)]) -> Result<Reply> {
        self.token_encoded(url, claim::Body::Form, form)
    }

    pub fn token_encoded(&self, url: &str, encoding: claim::Body, fields: &[(&str, &str)]) -> Result<Reply> {
        let (status, ct, body) = self.post_encoded(url, encoding, &encode(encoding, fields))?;
        parse_token_reply(status, ct.as_deref(), &body).with_context(|| format!("calling {url}"))
    }
}

const USER_AGENT: &str = concat!("devsandbox/", env!("CARGO_PKG_VERSION"));

fn bounded(url: &str, body: impl Read) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    body.take(MAX_REPLY + 1).read_to_end(&mut out).with_context(|| format!("reading {url}'s reply"))?;
    if out.len() as u64 > MAX_REPLY {
        bail!("{url} answered over {MAX_REPLY} bytes");
    }
    Ok(out)
}

pub fn encode(encoding: claim::Body, fields: &[(&str, &str)]) -> Vec<u8> {
    match encoding {
        claim::Body::Form => form_encode(fields).into_bytes(),
        claim::Body::Json => {
            let map: Map<String, Value> = fields.iter().map(|(k, v)| (k.to_string(), Value::String(v.to_string()))).collect();
            serde_json::to_vec(&map).expect("a JSON object serializes")
        }
    }
}

pub fn form_encode(fields: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in fields.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        percent_encode(k, &mut out);
        out.push('=');
        percent_encode(v, &mut out);
    }
    out
}

fn percent_encode(s: &str, out: &mut String) {
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
}

pub fn form_decode(s: &str) -> Vec<(String, String)> {
    s.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                match (hex(b[i + 1]), hex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 2;
                    }
                    _ => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn random(n: usize) -> Result<String> {
    let mut bytes = vec![0u8; n];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("cannot read the OS random source: {e}"))?;
    Ok(base64url(&bytes))
}

pub fn pkce_challenge(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

#[cfg(test)]
pub(crate) mod tests;
