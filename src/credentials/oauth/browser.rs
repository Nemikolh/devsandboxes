//! The browser login: authorization code with PKCE `S256` (RFC 7636) and a
//! loopback redirect (RFC 8252 §7.3). The home listens on
//! `127.0.0.1:<random>`, opens the provider's authorize page, and takes
//! the one callback carrying the `state` it sent; the code is then
//! exchanged with the verifier, so a code caught on the way is useless.
//! Needs a browser on this host: the redirect lands on its loopback.
//!
//! A login naming no client registers one first (RFC 7591, [`register`]),
//! for that listener's exact redirect: the issued client and secret are
//! kept in the record for its refreshes
//! (docs/architecture/credentials/decisions.md, *A client registered per
//! login*).
//!
//! A login whose claim gives `metadata` first checks the server still names
//! the pinned endpoints ([`super::metadata`]), before registering or
//! opening the browser.

use std::io::{BufReader, ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::{Clock, Http, Reply, Ui, error, fields, form_decode, form_encode, metadata, pkce_challenge, random, text};
use crate::broker::head::{self, RequestHead};
use crate::broker::redact::Secrets;
use crate::credentials::claim;
use crate::credentials::store::{OAuthToken, Secret};

pub const TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub const CALLBACK: &str = "/callback";

pub fn authorize_url(
    authorize_url: &str,
    client_id: &str,
    scope: Option<&str>,
    resource: Option<&str>,
    redirect: &str,
    state: &str,
    challenge: &str,
) -> String {
    let mut params = vec![
        ("response_type", "code"),
        ("client_id", client_id),
        ("redirect_uri", redirect),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
    ];
    params.extend(scope.map(|s| ("scope", s)));
    params.extend(resource.map(|r| ("resource", r)));
    let query = form_encode(&params);
    let sep = if authorize_url.contains('?') { '&' } else { '?' };
    format!("{authorize_url}{sep}{query}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callback {
    Code(String),
    Denied(String),
    Refused(u16, &'static str),
}

pub fn callback(method: &str, target: &str, state: &str) -> Callback {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK {
        return Callback::Refused(404, "not the login callback");
    }
    if method != "GET" {
        return Callback::Refused(405, "the callback is a GET");
    }
    let params = form_decode(query);
    let one = |key: &str| -> Result<Option<&str>, ()> {
        let mut found = params.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_str());
        match (found.next(), found.next()) {
            (v, None) => Ok(v),
            _ => Err(()),
        }
    };
    let (Ok(got), Ok(code), Ok(error)) = (one("state"), one("code"), one("error")) else {
        return Callback::Refused(400, "a parameter given twice");
    };
    if !got.is_some_and(|g| constant_time_eq(g, state)) {
        return Callback::Refused(400, "not this login's state");
    }
    if let Some(error) = error {
        let why = match one("error_description") {
            Ok(Some(d)) => format!("{error} ({d})"),
            _ => error.to_string(),
        };
        return Callback::Denied(crate::open::printable(&why));
    }
    match code {
        Some(c) if !c.is_empty() => Callback::Code(c.to_string()),
        _ => Callback::Refused(400, "no code"),
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub const MAX_CLIENT_ID: usize = 512;

pub fn registration(redirect: &str, scope: Option<&str>) -> Value {
    let mut body = json!({
        "client_name": "devsandbox",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    if let Some(scope) = scope {
        body["scope"] = scope.into();
    }
    body
}

#[derive(Debug)]
pub struct Registered {
    pub client_id: String,
    pub client_secret: Option<Secret>,
}

pub fn parse_registration(status: u16, content_type: Option<&str>, body: &[u8]) -> Result<Registered> {
    let map = fields(content_type, body).with_context(|| format!("the registration endpoint answered {status}"))?;
    if let Some(e) = error(&map) {
        bail!("the registration endpoint refused the client ({status}): {e}");
    }
    if !(200..300).contains(&status) {
        bail!("the registration endpoint answered {status}");
    }
    let Some(client_id) = text(&map, "client_id") else {
        bail!("the registration endpoint issued no `client_id`");
    };
    if client_id.len() > MAX_CLIENT_ID || client_id.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("the registration endpoint issued a `client_id` over {MAX_CLIENT_ID} bytes or with whitespace");
    }
    Ok(Registered { client_id, client_secret: text(&map, "client_secret").map(Secret::new) })
}

pub fn register(http: &Http, url: &str, redirect: &str, scope: Option<&str>) -> Result<Registered> {
    let body = serde_json::to_vec(&registration(redirect, scope)).expect("a JSON object serializes");
    let (status, ct, reply) = http.post_encoded(url, claim::Body::Json, &body)?;
    parse_registration(status, ct.as_deref(), &reply).with_context(|| format!("registering devsandbox at {url}"))
}

pub enum Client<'a> {
    Fixed(&'a str),
    Register(&'a str),
}

pub struct Endpoints<'a> {
    pub client: Client<'a>,
    pub authorize_url: &'a str,
    pub token_url: &'a str,
    pub scope: Option<&'a str>,
    pub resource: Option<&'a str>,
    pub metadata: Option<&'a str>,
}

pub fn login(
    http: &Http,
    at: &Endpoints<'_>,
    timeout: Duration,
    clock: &mut dyn Clock,
    ui: &mut dyn Ui,
) -> Result<OAuthToken> {
    if let Some(url) = at.metadata {
        let Some(resource) = at.resource else {
            bail!("the claim's browser login gives `metadata` without `resource`: the document describes the login's resource");
        };
        let register_url = match at.client {
            Client::Register(url) => Some(url),
            Client::Fixed(_) => None,
        };
        let pinned = metadata::Pinned { resource, authorize_url: at.authorize_url, token_url: at.token_url, register_url };
        metadata::check(http, url, &pinned, metadata::TIMEOUT, ui)?;
    }
    let listener = TcpListener::bind("127.0.0.1:0").context("cannot listen on 127.0.0.1 for the login callback")?;
    listener.set_nonblocking(true)?;
    let redirect = format!("http://127.0.0.1:{}{CALLBACK}", listener.local_addr()?.port());
    let client = match at.client {
        Client::Fixed(id) => Registered { client_id: id.to_string(), client_secret: None },
        Client::Register(url) => register(http, url, &redirect, at.scope)?,
    };
    let state = random(32)?;
    let verifier = random(32)?;
    let url = authorize_url(at.authorize_url, &client.client_id, at.scope, at.resource, &redirect, &state, &pkce_challenge(&verifier));
    ui.show(&format!("Opening your browser to log in; if it doesn't open, visit:\n  {url}\nwaiting…\n"));
    ui.open(&url);

    let code = wait(&listener, &state, timeout, clock)?;
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect.as_str()),
        ("client_id", client.client_id.as_str()),
        ("code_verifier", verifier.as_str()),
    ];
    form.extend(client.client_secret.as_ref().map(|s| ("client_secret", s.expose())));
    form.extend(at.resource.map(|r| ("resource", r)));
    let reply = http.token(at.token_url, &form)?;
    match reply {
        Reply::Token(t) => Ok(OAuthToken {
            client_secret: client.client_secret,
            resource: at.resource.map(str::to_string),
            ..t.into_record(at.token_url, &client.client_id, clock.unix())
        }),
        Reply::Error(e) => {
            let mut why = e.to_string().into_bytes();
            let secrets = [Some(code.as_str()), Some(verifier.as_str()), client.client_secret.as_ref().map(Secret::expose)];
            Secrets::new(secrets.into_iter().flatten().map(|s| s.as_bytes().to_vec())).mask(&mut why);
            bail!("the token endpoint refused the code: {}", String::from_utf8_lossy(&why))
        }
    }
}

fn wait(listener: &TcpListener, state: &str, timeout: Duration, clock: &mut dyn Clock) -> Result<String> {
    let deadline = clock.now() + timeout;
    loop {
        if clock.now() >= deadline {
            bail!("no login callback within {}s: run `devsandbox login` again", timeout.as_secs());
        }
        let tcp = match listener.accept() {
            Ok((tcp, _)) => tcp,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                clock.sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) => return Err(e).context("accepting the login callback"),
        };
        match one(tcp, state) {
            Ok(Some(Ok(code))) => return Ok(code),
            Ok(Some(Err(why))) => bail!("the login was denied at the provider: {why}"),
            Ok(None) | Err(_) => {}
        }
    }
}

fn one(tcp: TcpStream, state: &str) -> std::io::Result<Option<Result<String, String>>> {
    tcp.set_nonblocking(false)?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(tcp.try_clone()?);
    let Some(RequestHead { method, target, .. }) = head::read_head(&mut reader)? else {
        return Ok(None);
    };
    let (status, page, out) = match callback(&method, target.path(), state) {
        Callback::Code(code) => (200, "Logged in: you can close this tab.", Some(Ok(code))),
        Callback::Denied(why) => (200, "The login was denied: you can close this tab.", Some(Err(why))),
        Callback::Refused(status, why) => (status, why, None),
    };
    let mut w = tcp;
    write!(
        w,
        "HTTP/1.1 {status} {}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nConnection: close\r\n\r\n{page}\n",
        if status == 200 { "OK" } else { "Refused" },
        page.len() + 1
    )?;
    Ok(out)
}
