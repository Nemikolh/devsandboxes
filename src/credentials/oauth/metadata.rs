//! The browser login's check of a claim's pinned endpoints against the
//! server's live OAuth metadata: the claim's `metadata` document (RFC 9728)
//! must describe the claim's `resource` and name an authorization server
//! whose metadata (RFC 8414, else OpenID discovery) names the claim's
//! authorize, token and registration endpoints and offers PKCE `S256`.
//!
//! The documents are read only to check, never to pick an endpoint: the
//! claim stays the authority. One that names other endpoints ends the login
//! (the claim is out of date: upgrade devsandbox), and so does a malformed
//! one; one that can't be read within [`TIMEOUT`] only warns, since the
//! pinned endpoints may still work
//! (docs/architecture/credentials/decisions.md, *Endpoints pinned, checked
//! against the server*).

use std::time::Duration;

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use super::{Http, Ui};
use crate::broker::head::Header;
use crate::broker::upstream::Timeouts;
use crate::open::printable;

pub const TIMEOUT: Duration = Duration::from_secs(10);

pub const MAX_ECHO: usize = 200;

pub struct Pinned<'a> {
    pub resource: &'a str,
    pub authorize_url: &'a str,
    pub token_url: &'a str,
    pub register_url: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Problem {
    Differs(String),
    Malformed(String),
    Unreadable(String),
}

pub fn check(http: &Http, url: &str, pinned: &Pinned<'_>, timeout: Duration, ui: &mut dyn Ui) -> Result<()> {
    let http = http.within(Timeouts { connect: timeout, idle: timeout });
    match verify(&http, url, pinned) {
        Ok(None) => Ok(()),
        Ok(Some(unsure)) => {
            ui.show(&format!("warning: {unsure}; logging in with the claim's endpoints\n"));
            Ok(())
        }
        Err(Problem::Differs(what)) => {
            bail!(
                "the server's OAuth metadata ({url}) disagrees with this devsandbox's claim: {what}; \
                 the claim is out of date with the server: upgrade devsandbox"
            )
        }
        Err(Problem::Malformed(what)) => bail!("the server's OAuth metadata ({url}) is malformed: {what}"),
        Err(Problem::Unreadable(why)) => {
            ui.show(&format!("warning: cannot read the server's OAuth metadata, logging in with the claim's endpoints: {why}\n"));
            Ok(())
        }
    }
}

pub fn verify(http: &Http, url: &str, pinned: &Pinned<'_>) -> Result<Option<String>, Problem> {
    let resource = document(url, get(http, url)?)?;
    let issuer = issuer(&resource, pinned.resource)?;
    let (rfc8414, openid) =
        lookup_urls(&issuer).map_err(|why| Problem::Malformed(format!("`authorization_servers[0]` `{}` {why}", echo(&issuer))))?;
    let (at, reply, from_openid) = match get(http, &rfc8414)? {
        (404, _) => {
            let reply = get(http, &openid)?;
            (openid, reply, true)
        }
        reply => (rfc8414, reply, false),
    };
    check_server(&document(&at, reply)?, &issuer, pinned, from_openid)
}

fn get(http: &Http, url: &str) -> Result<(u16, Vec<u8>), Problem> {
    let accept = [Header { name: "Accept".into(), value: b"application/json".to_vec() }];
    let (status, _, body) = http
        .fetch("GET", url, &accept, false)
        .map_err(|e| Problem::Unreadable(format!("cannot read {}: {}", echo(url), echo(&e.root_cause().to_string()))))?;
    Ok((status, body))
}

fn document(url: &str, (status, body): (u16, Vec<u8>)) -> Result<Map<String, Value>, Problem> {
    if !(200..300).contains(&status) {
        return Err(Problem::Unreadable(format!("{} answered {status}", echo(url))));
    }
    match serde_json::from_slice(&body) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(Problem::Unreadable(format!("{}'s reply isn't a JSON object", echo(url)))),
    }
}

pub fn echo(s: &str) -> String {
    let s = printable(s);
    match s.char_indices().nth(MAX_ECHO) {
        Some((cut, _)) => format!("{}…", &s[..cut]),
        None => s,
    }
}

fn string<'a>(doc: &'a Map<String, Value>, field: &str) -> Result<Option<&'a str>, Problem> {
    match doc.get(field) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(Problem::Malformed(format!("`{field}` isn't a string"))),
    }
}

fn required<'a>(doc: &'a Map<String, Value>, field: &str) -> Result<&'a str, Problem> {
    string(doc, field)?.ok_or_else(|| Problem::Malformed(format!("`{field}` is absent")))
}

fn same(field: &str, there: Option<&str>, pinned: &str) -> Result<(), Problem> {
    match there {
        Some(s) if s == pinned => Ok(()),
        Some(s) => Err(Problem::Differs(format!("`{field}` is `{}` there, the claim pins `{}`", echo(s), echo(pinned)))),
        None => Err(Problem::Differs(format!("`{field}` is absent there, the claim pins `{}`", echo(pinned)))),
    }
}

pub fn issuer(doc: &Map<String, Value>, resource: &str) -> Result<String, Problem> {
    same("resource", Some(required(doc, "resource")?), resource)?;
    match doc.get("authorization_servers") {
        None => Err(Problem::Malformed("`authorization_servers` is absent".into())),
        Some(Value::Array(servers)) => match servers.first() {
            Some(Value::String(s)) => Ok(s.clone()),
            Some(_) => Err(Problem::Malformed("`authorization_servers[0]` isn't a string".into())),
            None => Err(Problem::Malformed("`authorization_servers` is empty".into())),
        },
        Some(_) => Err(Problem::Malformed("`authorization_servers` isn't a list".into())),
    }
}

pub fn lookup_urls(issuer: &str) -> Result<(String, String), &'static str> {
    let rest = match issuer.get(..8) {
        Some(scheme) if scheme.eq_ignore_ascii_case("https://") => &issuer[8..],
        _ => return Err("isn't an https URL"),
    };
    if rest.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("holds whitespace or a control character");
    }
    if rest.contains(['?', '#']) {
        return Err("has a query or fragment");
    }
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() {
        return Err("has no host");
    }
    Ok(match path.trim_end_matches('/') {
        "" => (
            format!("https://{host}/.well-known/oauth-authorization-server"),
            format!("https://{host}/.well-known/openid-configuration"),
        ),
        path => (
            format!("https://{host}/.well-known/oauth-authorization-server/{path}"),
            format!("https://{host}/{path}/.well-known/openid-configuration"),
        ),
    })
}

pub fn check_server(doc: &Map<String, Value>, issuer: &str, pinned: &Pinned<'_>, openid: bool) -> Result<Option<String>, Problem> {
    let there = required(doc, "issuer")?;
    if there != issuer {
        return Err(Problem::Malformed(format!("`issuer` is `{}`, `authorization_servers[0]` names `{}`", echo(there), echo(issuer))));
    }
    same("authorization_endpoint", Some(required(doc, "authorization_endpoint")?), pinned.authorize_url)?;
    same("token_endpoint", Some(required(doc, "token_endpoint")?), pinned.token_url)?;
    if let Some(register_url) = pinned.register_url {
        same("registration_endpoint", string(doc, "registration_endpoint")?, register_url)?;
    }
    let lacks = || Problem::Differs("`code_challenge_methods_supported` lacks `S256`, which the login sends".into());
    match doc.get("code_challenge_methods_supported") {
        None if openid => {
            Ok(Some("the server's OpenID configuration lists no `code_challenge_methods_supported`, so PKCE `S256` is unconfirmed".into()))
        }
        None => Err(lacks()),
        Some(Value::Array(methods)) if methods.iter().all(Value::is_string) => {
            if methods.iter().any(|m| m == "S256") {
                Ok(None)
            } else {
                Err(lacks())
            }
        }
        Some(_) => Err(Problem::Malformed("`code_challenge_methods_supported` isn't a list of strings".into())),
    }
}
