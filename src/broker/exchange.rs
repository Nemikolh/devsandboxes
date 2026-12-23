//! A brokered login's token exchange (docs/architecture/credentials/broker.md,
//! *Brokered login*), the pure parts `serve` drives. The tool's code
//! exchange is [`check`]ed strictly: one `authorization_code` grant for the
//! claim's client and its paste or device callback (a client registered per
//! login: the agent's client, the instance's phantom client or a client
//! metadata document's URL, and a loopback callback, which
//! [`Grant::swapped_client`] turns into devsandbox's client, secret and
//! `resource`), or one `refresh_token`
//! grant for the claim's client in its refresh encoding
//! ([`Checked::Refresh`], answered by the broker itself with [`refreshed`],
//! never forwarded), nothing else, since a field the broker doesn't know
//! could carry what the provider redeems. Its
//! `code_verifier` names the recorded flow; [`Grant::swapped`] puts the
//! host's verifier in its place, the one the code was issued against (a
//! device login's phantom code names its flow, and [`Grant::swapped_code`]
//! puts the real code and verifier in). A provider's error is rebuilt
//! ([`provider_error`]), never passed on raw, and its token response
//! becomes [`answer`]: the instance's phantoms in place of the access,
//! refresh and id tokens (a JWT's phantom a JWT phantom), and any other
//! copy of a real token masked, so the real tokens never reach the sandbox.

use serde_json::{Map, Value};

use super::graphql;
use super::redact::Secrets;
use super::refusal::Refusal;
use crate::credentials::claim::{Body, Brokered};
use crate::credentials::instance::{ID_TOKEN, REFRESH_TOKEN};
use crate::credentials::jwt;
use crate::credentials::oauth::{self, OAuthError};
use crate::credentials::store::OAuthToken;
use crate::notifier::Popup;
use crate::open::printable;

pub const MAX_BODY: u64 = 64 * 1024;

pub const LOGIN_SCOPE: &str = "login";

pub const INVALID_GRANT: &str = "invalid_grant";

pub const NO_FLOW: &str = "no_flow";

pub const UNSUPPORTED_TOKEN_TYPE: &str = "unsupported_token_type";

const AUTHORIZATION_CODE: &str = "authorization_code";

const FIELDS: [&str; 7] = ["grant_type", "code", "redirect_uri", "client_id", "code_verifier", "state", "expires_in"];

const REFRESH_FIELDS: [&str; 5] = ["grant_type", REFRESH_TOKEN, "client_id", "scope", "refresh_reason"];

const RESOURCE: &str = "resource";

const TOKEN_TYPE: &str = "Bearer";

const UNNAMED: &str = "an account the provider didn't name";

#[derive(Debug, Clone, PartialEq)]
pub enum Checked {
    Code(Grant),
    Refresh(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grant {
    fields: Vec<(String, Value)>,
    encoding: Body,
}

impl Grant {
    fn text(&self, key: &str) -> &str {
        self.fields.iter().find(|(k, _)| k == key).and_then(|(_, v)| v.as_str()).unwrap_or_default()
    }

    pub fn verifier(&self) -> &str {
        self.text("code_verifier")
    }

    pub fn code(&self) -> &str {
        self.text("code")
    }

    pub fn redirect_uri(&self) -> &str {
        self.text("redirect_uri")
    }

    pub fn client_id(&self) -> &str {
        self.text("client_id")
    }

    pub fn swapped(&self, verifier: &str) -> Vec<u8> {
        self.with(&[("code_verifier", Some(verifier))])
    }

    pub fn swapped_code(&self, code: &str, verifier: &str) -> Vec<u8> {
        self.with(&[("code", Some(code)), ("code_verifier", Some(verifier))])
    }

    pub fn swapped_client(&self, client_id: &str, client_secret: Option<&str>, verifier: &str, resource: Option<&str>) -> Vec<u8> {
        self.with(&[
            ("client_id", Some(client_id)),
            ("client_secret", client_secret),
            ("code_verifier", Some(verifier)),
            (RESOURCE, resource),
        ])
    }

    fn with(&self, swaps: &[(&str, Option<&str>)]) -> Vec<u8> {
        let swap = |key: &str| swaps.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let kept = self.fields.iter().filter_map(|(k, v)| match swap(k) {
            Some(Some(swapped)) => Some((k.clone(), Value::String(swapped.to_string()))),
            Some(None) => None,
            None => Some((k.clone(), v.clone())),
        });
        let added = swaps
            .iter()
            .filter(|(k, _)| !self.fields.iter().any(|(f, _)| f == k))
            .filter_map(|(k, v)| Some((k.to_string(), Value::String((*v)?.to_string()))));
        let fields = kept.chain(added);
        match self.encoding {
            Body::Json => serde_json::to_vec(&fields.collect::<Map<_, _>>()).expect("a JSON object serializes"),
            Body::Form => {
                let pairs: Vec<(String, String)> = fields
                    .map(|(k, v)| match v {
                        Value::String(s) => (k, s),
                        other => (k, other.to_string()),
                    })
                    .collect();
                let pairs: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                oauth::form_encode(&pairs).into_bytes()
            }
        }
    }
}

pub fn typed(content_type: Option<&[u8]>, encoding: Body) -> bool {
    let Some(ct) = content_type else { return false };
    let ct = String::from_utf8_lossy(ct);
    ct.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case(encoding.media_type())
}

pub fn token_encoding(content_type: Option<&[u8]>, brokered: &Brokered) -> Option<Body> {
    [brokered.body, brokered.refresh_encoding()].into_iter().find(|e| typed(content_type, *e))
}

pub fn token_media(brokered: &Brokered) -> String {
    match brokered.refresh_encoding() {
        refresh if refresh == brokered.body => format!("`{}`", refresh.media_type()),
        refresh => format!("`{}` (a refresh `{}`)", brokered.body.media_type(), refresh.media_type()),
    }
}

fn encoded(encoding: Body, wants: Body, what: &str, kind: &str) -> Result<(), Refusal> {
    match encoding == wants {
        true => Ok(()),
        false => Err(bad(format!("{what} to the `{kind}` claim's token endpoint that isn't `{}`", wants.media_type()))),
    }
}

fn bad(why: impl Into<String>) -> Refusal {
    Refusal::new(400, "refused", why)
}

pub fn grant_refused(grant: &str, kind: &str) -> Refusal {
    bad(format!(
        "a `{}` grant to the `{kind}` claim's token endpoint: only a login's code exchange and its refresh from the \
         sandbox are brokered, log in on the home",
        printable(grant)
    ))
    .todo(format!("devsandbox login {kind}"))
}

pub fn refresh_refused(login: &str, why: impl Into<String>) -> Refusal {
    Refusal { oauth_error: Some(INVALID_GRANT), ..bad(why).todo(format!("devsandbox login {login}")) }
}

fn known(fields: &[(String, Value)], allowed: &[&str]) -> Result<(), Refusal> {
    for (i, (key, _)) in fields.iter().enumerate() {
        if !allowed.contains(&key.as_str()) {
            return Err(bad(format!(
                "a token exchange with field `{}`: only `{}`",
                printable(key),
                allowed.join("`, `")
            )));
        }
        if fields[..i].iter().any(|(k, _)| k == key) {
            return Err(bad(format!("a token exchange with `{key}` given twice")));
        }
    }
    Ok(())
}

pub fn revocation(content_type: Option<&[u8]>, body: &[u8]) -> bool {
    let keys: Vec<String> = if typed(content_type, Body::Form) {
        let Ok(text) = std::str::from_utf8(body) else { return false };
        oauth::form_decode(text).into_iter().map(|(k, _)| k).collect()
    } else if typed(content_type, Body::Json) {
        let Ok(Value::Object(map)) = graphql::strict_json(body) else { return false };
        map.into_iter().map(|(k, _)| k).collect()
    } else {
        return false;
    };
    keys.iter().any(|k| k == "token") && !keys.iter().any(|k| k == "grant_type")
}

pub fn check(body: &[u8], encoding: Body, brokered: &Brokered, clients: &[String], kind: &str) -> Result<Checked, Refusal> {
    let registered = brokered.client_id.is_none();
    let not_this_client = || match registered {
        false => bad(format!("a token exchange whose `client_id` isn't the `{kind}` claim's")),
        true => bad(format!(
            "a token exchange whose `client_id` isn't the client the broker registered for this sandbox's `{kind}` claim, \
             nor the client metadata document's URL its login named"
        )),
    };
    let allowed = |fields: &[&'static str]| -> Vec<&'static str> { fields.iter().copied().chain(registered.then_some(RESOURCE)).collect() };
    let fields: Vec<(String, Value)> = match encoding {
        Body::Json => match graphql::strict_json(body) {
            Ok(Value::Object(map)) => map.into_iter().collect(),
            Ok(_) => return Err(bad("a token exchange whose body isn't a JSON object")),
            Err(why) => return Err(bad(format!("a token exchange whose body isn't strict JSON: {why}"))),
        },
        Body::Form => {
            let text = std::str::from_utf8(body).map_err(|_| bad("a token exchange whose form isn't UTF-8"))?;
            oauth::form_decode(text).into_iter().map(|(k, v)| (k, Value::String(v))).collect()
        }
    };
    let get = |key: &str| fields.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    let text = |key: &str| match get(key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(bad(format!("a token exchange whose `{key}` isn't a string"))),
    };
    let client = |text: Option<&str>| match text.is_some_and(|t| clients.iter().any(|c| c == t)) {
        true => Ok(()),
        false => Err(not_this_client()),
    };
    match text("grant_type")? {
        Some(AUTHORIZATION_CODE) => encoded(encoding, brokered.body, "a code exchange", kind)?,
        Some(REFRESH_TOKEN) => {
            encoded(encoding, brokered.refresh_encoding(), "a refresh", kind)?;
            known(&fields, &allowed(&REFRESH_FIELDS))?;
            let Some(token) = text(REFRESH_TOKEN)?.filter(|t| !t.is_empty()) else {
                return Err(bad(format!("a token exchange without a `{REFRESH_TOKEN}`")));
            };
            client(text("client_id")?)?;
            text("scope")?;
            text("refresh_reason")?;
            text(RESOURCE)?;
            return Ok(Checked::Refresh(token.to_string()));
        }
        Some(other) => return Err(grant_refused(other, kind)),
        None => return Err(bad("a token exchange without `grant_type`")),
    }
    known(&fields, &allowed(&FIELDS))?;
    for key in ["code", "code_verifier"] {
        if text(key)?.is_none_or(str::is_empty) {
            return Err(bad(format!("a token exchange without a `{key}`")));
        }
    }
    let sent = text("redirect_uri")?;
    if registered {
        if !sent.is_some_and(super::register::loopback) {
            return Err(bad(format!("a token exchange whose `redirect_uri` isn't a loopback `http` URL, the `{kind}` claim's callback")));
        }
        let sent = text("client_id")?;
        if !sent.is_some_and(super::logins::metadata_client) {
            client(sent)?;
        }
        text("state")?;
        text(RESOURCE)?;
        return seconds(get("expires_in"), encoding).map(|()| Checked::Code(Grant { fields, encoding }));
    }
    let callbacks: Vec<(&str, &str)> = [
        brokered.redirect_uri.as_deref().map(|u| ("paste callback", u)),
        brokered.device.as_ref().map(|d| ("device callback", d.redirect_uri.as_str())),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !callbacks.iter().any(|(_, u)| sent == Some(*u)) {
        let named: Vec<String> = callbacks.iter().map(|(what, u)| format!("{what} (`{u}`)")).collect();
        return Err(bad(format!("a token exchange whose `redirect_uri` isn't the `{kind}` claim's {}", named.join(" or "))));
    }
    client(text("client_id")?)?;
    text("state")?;
    seconds(get("expires_in"), encoding)?;
    Ok(Checked::Code(Grant { fields, encoding }))
}

fn seconds(expires_in: Option<&Value>, encoding: Body) -> Result<(), Refusal> {
    let seconds = match expires_in {
        None => true,
        Some(Value::Number(n)) => n.is_u64(),
        Some(Value::String(s)) => encoding == Body::Form && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        Some(_) => false,
    };
    match seconds {
        true => Ok(()),
        false => Err(bad("a token exchange whose `expires_in` isn't a number of seconds")),
    }
}

pub fn refreshed(real: &OAuthToken, minted: &Minted<'_>, now: u64) -> Vec<u8> {
    let expires_in = real.expires_at.map(|at| at.saturating_sub(now));
    let access_life = jwt::access_life(real.access_token.expose(), now, expires_in);
    let access =
        jwt::access_phantom(real.access_token.expose(), minted.access, now, expires_in).unwrap_or_else(|| minted.access.to_string());
    let id = real
        .id_claims
        .as_ref()
        .zip(minted.id)
        .and_then(|(stored, marker)| jwt::id_phantom(&stored.header, &stored.claims, marker, now, access_life));
    let mut reply = Map::new();
    reply.insert("access_token".into(), Value::String(access));
    if let Some(refresh) = minted.refresh {
        reply.insert(REFRESH_TOKEN.into(), Value::String(refresh.to_string()));
    }
    if let Some(id) = id {
        reply.insert(ID_TOKEN.into(), Value::String(id));
    }
    reply.insert("token_type".into(), Value::String(TOKEN_TYPE.to_string()));
    if let Some(secs) = expires_in {
        reply.insert("expires_in".into(), Value::from(secs));
    }
    if let Some(scope) = &real.scope {
        reply.insert("scope".into(), Value::String(scope.clone()));
    }
    serde_json::to_vec(&Value::Object(reply)).expect("a JSON object serializes")
}

fn walk<'a>(root: &Map<String, Value>, mut keys: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut at = root.get(keys.next()?)?;
    for k in keys {
        at = at.get(k)?;
    }
    at.as_str().filter(|s| !s.is_empty()).map(printable)
}

fn id_jwt(reply: &Map<String, Value>) -> Option<jwt::Jwt<'_>> {
    jwt::parse(reply.get(ID_TOKEN)?.as_str()?).ok()
}

pub fn account(reply: &Map<String, Value>, fields: &[String], claims: &[Vec<String>]) -> Option<String> {
    if fields.is_empty() && claims.is_empty() {
        return None;
    }
    let id = id_jwt(reply);
    let from_id = claims.iter().filter_map(|path| walk(&id.as_ref()?.claims, path.iter().map(String::as_str)));
    let found: Vec<String> = fields.iter().filter_map(|f| walk(reply, f.split('.'))).chain(from_id).collect();
    Some(match found.is_empty() {
        true => UNNAMED.to_string(),
        false => found.join(", "),
    })
}

pub fn issues_id_token(reply: &Map<String, Value>) -> bool {
    id_jwt(reply).is_some()
}

#[derive(Debug, Clone, Copy)]
pub struct Minted<'a> {
    pub access: &'a str,
    pub refresh: Option<&'a str>,
    pub id: Option<&'a str>,
}

pub fn answer(mut reply: Map<String, Value>, minted: &Minted<'_>, tokens: &[&str], secrets: &[&str], now: u64) -> Vec<u8> {
    let text = |v: &Option<Value>| v.as_ref().and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    let real_refresh = text(&reply.remove(REFRESH_TOKEN));
    let real_id = text(&reply.remove(ID_TOKEN));
    let real_access = text(&reply.get("access_token").cloned());
    let expires_in = reply.get("expires_in").and_then(|v| v.as_u64().or_else(|| v.as_str()?.parse().ok()));
    let access = real_access
        .as_deref()
        .and_then(|real| jwt::access_phantom(real, minted.access, now, expires_in))
        .unwrap_or_else(|| minted.access.to_string());
    let id = real_id.as_deref().zip(minted.id).and_then(|(real, marker)| jwt::access_phantom(real, marker, now, expires_in));
    let mut tokens = tokens.to_vec();
    tokens.extend(real_id.as_deref());
    let (access_phantom, id_phantom) = (access.as_str(), id.as_deref());
    let swap = |real: &str| match (minted.refresh, id_phantom) {
        (Some(r), _) if real_refresh.as_deref() == Some(real) => r,
        (_, Some(id)) if real_id.as_deref() == Some(real) => id,
        _ => access_phantom,
    };
    for v in reply.values_mut() {
        replace(v, &tokens, &swap);
    }
    reply.insert("access_token".into(), Value::String(access.clone()));
    if let Some(r) = minted.refresh {
        reply.insert(REFRESH_TOKEN.into(), Value::String(r.to_string()));
    }
    if let Some(id) = &id {
        reply.insert(ID_TOKEN.into(), Value::String(id.clone()));
    }
    let mut out = serde_json::to_vec(&Value::Object(reply)).expect("a JSON object serializes");
    Secrets::new(tokens.iter().chain(secrets).map(|t| t.as_bytes().to_vec())).mask(&mut out);
    out
}

fn replace<'a>(v: &mut Value, tokens: &[&str], swap: &impl Fn(&str) -> &'a str) {
    match v {
        Value::String(s) if tokens.contains(&s.as_str()) => *s = swap(s).to_string(),
        Value::Array(items) => items.iter_mut().for_each(|v| replace(v, tokens, swap)),
        Value::Object(map) => map.values_mut().for_each(|v| replace(v, tokens, swap)),
        _ => {}
    }
}

pub fn no_flow(kind: &str) -> String {
    format!(
        "this login wasn't opened through devsandbox's opener (a link copied by hand, or a sandbox `BROWSER` \
         that bypasses it), or its login expired ({} minutes), the daemon restarted, or the exchange was \
         already sent; log in again from the page the tool opens, or `devsandbox login {kind}`",
        super::logins::FLOW_TTL.as_secs() / 60
    )
}

pub fn invalid_grant(kind: &str) -> String {
    format!(
        "the provider refused the login's code (`{INVALID_GRANT}`): it wasn't from the page devsandbox opened \
         (a link copied by hand can't be brokered), or it expired; log in again from the page the tool opens, \
         or `devsandbox login {kind}`"
    )
}

pub fn provider_error(status: u16, e: &OAuthError, kind: &str, secrets: &[&str], browser: bool) -> (u16, Vec<u8>) {
    let status = if (400..600).contains(&status) { status } else { 400 };
    let description = match e.code.as_str() {
        INVALID_GRANT if browser => Some(format!("devsandbox: {}", invalid_grant(kind))),
        _ => e.description.as_deref().map(printable),
    };
    let mut doc = Map::new();
    doc.insert("error".into(), Value::String(printable(&e.code)));
    if let Some(d) = description {
        doc.insert("error_description".into(), Value::String(d));
    }
    let mut body = serde_json::to_vec(&Value::Object(doc)).expect("a JSON object serializes");
    Secrets::new(secrets.iter().map(|s| s.as_bytes().to_vec())).mask(&mut body);
    (status, body)
}

pub fn login_popup(instance: &str, credential: &str, kind: &str, account: Option<&str>, new: bool, replaces: Option<&str>, open_inbox: bool) -> Popup {
    let key = crate::credentials::SecretKey::parse(credential).unwrap_or_else(|_| crate::credentials::SecretKey::shared(credential));
    let what = crate::credentials::tokens::login_writes(new, key.profile.as_deref(), replaces.map(printable).as_deref());
    let (instance, credential) = (printable(instance), printable(&key.name));
    let answer = super::asks::POPUP_ANSWER;
    let named = account.filter(|a| *a != UNNAMED);
    let (title, body) = match (named, account) {
        (Some(account), _) => (format!("{instance} logs in {credential} as {}", printable(account)), format!("{what}\n{answer}")),
        (None, Some(account)) => (format!("{instance} logs in {credential}"), format!("as {account} ({what})\n{answer}")),
        (None, None) => (format!("{instance} logs in {credential}"), format!("{kind} login ({what})\n{answer}")),
    };
    let approvable = named.is_some_and(|a| !a.chars().any(invisible));
    Popup { actions: super::asks::popup_actions(approvable, open_inbox), ..Popup::new(visible(&title), visible(&body)) }
}

fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{17b4}'
            | '\u{17b5}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e007f}'
            | '\u{e0100}'..='\u{e01ef}'
    )
}

pub(crate) fn visible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if invisible(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

pub fn stored_as(key: &crate::credentials::SecretKey, added: bool) -> String {
    let name = &key.name;
    match (&key.profile, added) {
        (Some(p), true) => format!("stored as profile `{p}`'s secret, added to credential `{name}`"),
        (Some(p), false) => format!("stored as profile `{p}`'s secret of credential `{name}`"),
        (None, _) => format!("stored as credential `{name}`"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::builtin;
    use crate::credentials::store::IdClaims;

    const CLIENT: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
    const PASTE: &str = "https://platform.claude.com/oauth/code/callback";

    fn brokered() -> Brokered {
        builtin::by_kind("anthropic").unwrap().pinned.brokered.clone().unwrap()
    }

    fn exchange(extra: &[(&str, Value)]) -> Value {
        let mut v = serde_json::json!({
            "grant_type": "authorization_code",
            "code": "the-code",
            "redirect_uri": PASTE,
            "client_id": CLIENT,
            "code_verifier": "sandbox-verifier",
            "state": "st",
        });
        for (k, x) in extra {
            match x {
                Value::Null => v.as_object_mut().unwrap().remove(*k),
                x => v.as_object_mut().unwrap().insert(k.to_string(), x.clone()),
            };
        }
        v
    }

    fn checked(v: &Value) -> Result<Checked, Refusal> {
        check(&serde_json::to_vec(v).unwrap(), Body::Json, &brokered(), &[CLIENT.into()], "anthropic")
    }

    #[track_caller]
    fn code(checked: Result<Checked, Refusal>) -> Grant {
        match checked {
            Ok(Checked::Code(g)) => g,
            other => panic!("want a code exchange, got {other:?}"),
        }
    }

    #[track_caller]
    fn refused(v: &Value, wants: &str) {
        let r = checked(v).unwrap_err();
        assert_eq!(r.status, 400, "{r:?}");
        assert!(r.reason.contains(wants), "{wants:?} not in {:?}", r.reason);
    }

    #[test]
    fn claude_codes_exchange_passes_with_setup_tokens_expires_in() {
        let g = code(checked(&exchange(&[])));
        assert_eq!(g.verifier(), "sandbox-verifier");
        code(checked(&exchange(&[("expires_in", serde_json::json!(31536000))])));
    }

    #[test]
    fn every_doubt_in_the_body_is_refused_naming_the_field() {
        refused(&exchange(&[("grant_type", Value::Null)]), "without `grant_type`");
        refused(&exchange(&[("code", Value::Null)]), "without a `code`");
        refused(&exchange(&[("code", "".into())]), "without a `code`");
        refused(&exchange(&[("code_verifier", Value::Null)]), "without a `code_verifier`");
        refused(&exchange(&[("code", serde_json::json!(1))]), "`code` isn't a string");
        refused(&exchange(&[("redirect_uri", "http://localhost:5555/callback".into())]), "`redirect_uri`");
        refused(&exchange(&[("redirect_uri", Value::Null)]), "`redirect_uri`");
        refused(&exchange(&[("client_id", "someone-else".into())]), "`client_id`");
        refused(&exchange(&[("state", serde_json::json!(true))]), "`state` isn't a string");
        refused(&exchange(&[("expires_in", "soon".into())]), "`expires_in`");
        refused(&exchange(&[("expires_in", serde_json::json!(-1))]), "`expires_in`");
        refused(&exchange(&[("scope", "user:inference".into())]), "field `scope`");
        refused(&serde_json::json!(["authorization_code"]), "isn't a JSON object");
        let twice = br#"{"grant_type":"authorization_code","code":"a","code":"b"}"#;
        let r = check(twice, Body::Json, &brokered(), &[CLIENT.into()], "anthropic").unwrap_err();
        assert!(r.reason.contains("strict JSON"), "{r:?}");
        refused(&exchange(&[("resource", "https://api.anthropic.com/".into())]), "field `resource`");
        refused(&refresh(&[("resource", "https://api.anthropic.com/".into())]), "field `resource`");
    }

    const PHANTOM_CLIENT: &str = "dsbx_mcp_example_client";
    const CIMD_CLIENT: &str = "https://chatgpt.com/oauth/codex/client.json";
    const AGENT_REDIRECT: &str = "http://localhost:33418/callback";

    fn registered() -> Brokered {
        crate::broker::policy::tests::mcp_registered().pinned.brokered.unwrap()
    }

    fn mcp_form(pairs: &[(&str, &str)]) -> Vec<u8> {
        oauth::form_encode(pairs).into_bytes()
    }

    fn mcp_exchange(edit: &[(&str, Option<&str>)]) -> Vec<u8> {
        let mut pairs = vec![
            ("grant_type", "authorization_code"),
            ("code", "the-code"),
            ("redirect_uri", AGENT_REDIRECT),
            ("client_id", PHANTOM_CLIENT),
            ("code_verifier", "sandbox-verifier"),
            ("resource", "https://mcp.example.com/mcp"),
        ];
        for (k, v) in edit {
            pairs.retain(|(key, _)| key != k);
            pairs.extend(v.map(|v| (*k, v)));
        }
        mcp_form(&pairs)
    }

    fn mcp_checked(body: &[u8]) -> Result<Checked, Refusal> {
        check(body, Body::Form, &registered(), &[PHANTOM_CLIENT.into()], "mcp:example")
    }

    #[test]
    fn a_registered_clients_exchange_names_the_phantom_client_and_a_loopback_callback() {
        let g = code(mcp_checked(&mcp_exchange(&[])));
        assert_eq!((g.verifier(), g.redirect_uri()), ("sandbox-verifier", AGENT_REDIRECT));
        code(mcp_checked(&mcp_exchange(&[("resource", None)])));
        code(mcp_checked(&mcp_exchange(&[("redirect_uri", Some("http://127.0.0.1:9/cb")), ("state", Some("s"))])));
        let refused = |body: Vec<u8>, wants: &str| {
            let r = mcp_checked(&body).unwrap_err();
            assert!(r.reason.contains(wants), "{wants:?} not in {:?}", r.reason);
        };
        let other = "`client_id` isn't the client the broker registered for this sandbox's `mcp:example` claim";
        refused(mcp_exchange(&[("client_id", Some("devsandbox-real-client"))]), other);
        refused(mcp_exchange(&[("client_id", None)]), other);
        refused(mcp_exchange(&[("redirect_uri", Some("https://evil.example/cb"))]), "`redirect_uri` isn't a loopback `http` URL");
        refused(mcp_exchange(&[("redirect_uri", Some("loopback"))]), "`redirect_uri` isn't a loopback");
        refused(mcp_exchange(&[("redirect_uri", None)]), "`redirect_uri` isn't a loopback");
        refused(mcp_exchange(&[("client_secret", Some("s"))]), "field `client_secret`");
        refused(mcp_exchange(&[("expires_in", Some("soon"))]), "`expires_in`");
        refused(mcp_exchange(&[("code_verifier", None)]), "without a `code_verifier`");
        let json = serde_json::to_vec(&serde_json::json!({"grant_type": "authorization_code"})).unwrap();
        assert!(check(&json, Body::Json, &registered(), &[PHANTOM_CLIENT.into()], "mcp:example").unwrap_err().reason.contains("isn't `application/x-www-form-urlencoded`"));
    }

    #[test]
    fn a_registered_clients_exchange_may_name_a_client_metadata_documents_url_its_flow_then_checks() {
        let g = code(check(&mcp_exchange(&[("client_id", Some(CIMD_CLIENT))]), Body::Form, &registered(), &[], "mcp:example"));
        assert_eq!(g.client_id(), CIMD_CLIENT, "for `redeem` to match against the flow's agent client");
        let r = check(&mcp_exchange(&[("client_id", Some("http://chatgpt.com/oauth/codex/client.json"))]), Body::Form, &registered(), &[], "mcp:example");
        assert!(r.unwrap_err().reason.contains("nor the client metadata document's URL"));
    }

    #[test]
    fn a_registered_clients_refresh_names_the_phantom_client_and_may_name_the_resource() {
        let refresh = |client: &str, extra: &[(&str, &str)]| {
            let mut pairs = vec![("grant_type", "refresh_token"), ("refresh_token", "dsbx_mcp_example_refresh"), ("client_id", client)];
            pairs.extend_from_slice(extra);
            mcp_checked(&mcp_form(&pairs))
        };
        let want = Checked::Refresh("dsbx_mcp_example_refresh".into());
        assert_eq!(refresh(PHANTOM_CLIENT, &[]).unwrap(), want);
        assert_eq!(refresh(PHANTOM_CLIENT, &[("resource", "https://mcp.example.com/mcp"), ("scope", "read")]).unwrap(), want);
        assert!(refresh("devsandbox-real-client", &[]).unwrap_err().reason.contains("`client_id` isn't the client the broker registered"));
        assert!(refresh(CIMD_CLIENT, &[]).unwrap_err().reason.contains("`client_id` isn't the client"), "a URL no login named");
        let body = mcp_form(&[("grant_type", "refresh_token"), ("refresh_token", "dsbx_mcp_example_refresh"), ("client_id", CIMD_CLIENT)]);
        let remembered = [PHANTOM_CLIENT.to_string(), CIMD_CLIENT.to_string()];
        assert_eq!(check(&body, Body::Form, &registered(), &remembered, "mcp:example").unwrap(), want, "one a login named");
    }

    #[test]
    fn a_registered_clients_revocation_is_refused_as_no_grant() {
        let r = mcp_checked(&mcp_form(&[("token", "dsbx_mcp_example_refresh"), ("token_type_hint", "refresh_token")])).unwrap_err();
        assert_eq!(r.status, 400);
        assert!(r.reason.contains("without `grant_type`"), "{r:?}");
        let r = mcp_checked(&mcp_form(&[("grant_type", "urn:ietf:params:oauth:grant-type:token-exchange"), ("client_id", PHANTOM_CLIENT)])).unwrap_err();
        assert!(r.reason.contains("grant-type:token-exchange` grant"), "{r:?}");
    }

    #[test]
    fn a_revocation_is_a_token_and_no_grant_type_in_a_form_or_json_body() {
        let (form, json) = (Some(&b"application/x-www-form-urlencoded; charset=utf-8"[..]), Some(&b"application/json"[..]));
        for body in [&b"token=dsbx_mcp_example_refresh&token_type_hint=refresh_token"[..], b"token=t&client_id=c", b"token="] {
            assert!(revocation(form, body), "{}", String::from_utf8_lossy(body));
        }
        assert!(revocation(json, br#"{"token":"t","token_type_hint":"access_token","client_id":"c"}"#));
        assert!(revocation(json, br#"{"token":1}"#), "whatever its value: never a grant");
        for (ct, body) in [
            (form, "grant_type=refresh_token&token=t"),
            (form, "token_type_hint=refresh_token"),
            (form, "grant_type=authorization_code&code=c"),
            (json, r#"{"grant_type":"refresh_token","token":"t"}"#),
            (json, r#"{"token":"a","token":"b"}"#),
            (json, r#"["token"]"#),
            (Some(&b"text/plain"[..]), "token=t"),
            (None, "token=t"),
        ] {
            assert!(!revocation(ct, body.as_bytes()), "{body}");
        }
        assert!(!revocation(form, &[b't', b'o', b'k', b'e', b'n', b'=', 0xff]), "a form that isn't UTF-8");
    }

    #[test]
    fn the_client_swap_puts_in_the_real_client_secret_verifier_and_resource() {
        let g = code(mcp_checked(&mcp_exchange(&[("state", Some("s"))])));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped_client("real-client", Some("real-secret"), "host-v", Some("https://r/"))).unwrap());
        assert_eq!(
            sent,
            [
                ("grant_type", "authorization_code"),
                ("code", "the-code"),
                ("redirect_uri", AGENT_REDIRECT),
                ("client_id", "real-client"),
                ("code_verifier", "host-v"),
                ("resource", "https://r/"),
                ("state", "s"),
                ("client_secret", "real-secret"),
            ]
            .map(|(k, v)| (k.to_string(), v.to_string()))
        );
        let g = code(mcp_checked(&mcp_exchange(&[("resource", None)])));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped_client("real-client", None, "host-v", Some("https://r/"))).unwrap());
        assert!(sent.iter().any(|(k, v)| k == "resource" && v == "https://r/"), "added: {sent:?}");
        assert!(!sent.iter().any(|(k, _)| k == "client_secret"), "none issued, none sent: {sent:?}");
        let g = code(mcp_checked(&mcp_exchange(&[])));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped_client("real-client", None, "host-v", None)).unwrap());
        assert!(!sent.iter().any(|(k, _)| k == "resource"), "the flow names none: the agent's dropped: {sent:?}");
    }

    #[test]
    fn any_other_grant_is_refused_like_the_auth_host() {
        for grant in ["urn:ietf:params:oauth:grant-type:device_code", "client_credentials", "password"] {
            let v = serde_json::json!({ "grant_type": grant, "refresh_token": "sk-ant-ort01-x", "client_id": CLIENT });
            let r = checked(&v).unwrap_err();
            assert!(r.reason.contains(&format!("a `{grant}` grant")), "{r:?}");
            assert_eq!(r.todo.as_deref(), Some("devsandbox login anthropic"));
        }
    }

    fn refresh(extra: &[(&str, Value)]) -> Value {
        let mut v = serde_json::json!({
            "grant_type": "refresh_token",
            "refresh_token": "sk-ant-oat01-dsbx_refresh",
            "client_id": CLIENT,
        });
        for (k, x) in extra {
            match x {
                Value::Null => v.as_object_mut().unwrap().remove(*k),
                x => v.as_object_mut().unwrap().insert(k.to_string(), x.clone()),
            };
        }
        v
    }

    #[test]
    fn claude_codes_refresh_is_checked_and_names_its_token() {
        let want = Checked::Refresh("sk-ant-oat01-dsbx_refresh".into());
        assert_eq!(checked(&refresh(&[])).unwrap(), want);
        let scoped = refresh(&[("scope", "user:profile user:inference".into())]);
        assert_eq!(checked(&scoped).unwrap(), want, "Claude Code sends its scopes");
        assert_eq!(checked(&refresh(&[("refresh_reason", "forced".into())])).unwrap(), want, "accepted and ignored");
        refused(&refresh(&[("refresh_reason", serde_json::json!(1))]), "`refresh_reason` isn't a string");
        refused(&exchange(&[("refresh_reason", "forced".into())]), "field `refresh_reason`");

        refused(&refresh(&[("refresh_token", Value::Null)]), "without a `refresh_token`");
        refused(&refresh(&[("refresh_token", "".into())]), "without a `refresh_token`");
        refused(&refresh(&[("refresh_token", serde_json::json!(7))]), "`refresh_token` isn't a string");
        refused(&refresh(&[("client_id", "someone-else".into())]), "`client_id`");
        refused(&refresh(&[("client_id", Value::Null)]), "`client_id`");
        refused(&refresh(&[("scope", serde_json::json!(["user:inference"]))]), "`scope` isn't a string");
        refused(&refresh(&[("code", "c".into())]), "field `code`");
        refused(&refresh(&[("code_verifier", "v".into())]), "field `code_verifier`");
        refused(&exchange(&[("refresh_token", "r".into())]), "field `refresh_token`");

        let mut b = brokered();
        b.body = Body::Form;
        let form = format!("grant_type=refresh_token&refresh_token=r%2B1&client_id={CLIENT}");
        assert_eq!(check(form.as_bytes(), Body::Form, &b, &[CLIENT.into()], "x").unwrap(), Checked::Refresh("r+1".into()));
        let twice = format!("{form}&refresh_token=r2");
        assert!(check(twice.as_bytes(), Body::Form, &b, &[CLIENT.into()], "x").unwrap_err().reason.contains("`refresh_token` given twice"));
    }

    #[test]
    fn a_refresh_refusal_is_invalid_grant_naming_the_login() {
        let r = refresh_refused("claude", "gone");
        assert_eq!((r.status, r.verdict, r.oauth_error), (400, "refused", Some(INVALID_GRANT)));
        assert_eq!(r.todo.as_deref(), Some("devsandbox login claude"));
        let (_, body) = r.body(Some(&crate::credentials::claim::Refusal::Oauth {}));
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error"], INVALID_GRANT);
    }

    fn record(access: &str, expires_at: Option<u64>, scope: Option<&str>, id_claims: Option<IdClaims>) -> OAuthToken {
        OAuthToken {
            access_token: crate::credentials::store::Secret::new(access.into()),
            refresh_token: Some(crate::credentials::store::Secret::new("REALrefresh".into())),
            expires_at,
            refresh_expires_at: None,
            token_url: "https://auth.example.com/token".into(),
            client_id: CLIENT.into(),
            client_secret: None,
            scope: scope.map(str::to_string),
            resource: None,
            body: Body::Json,
            id_claims,
        }
    }

    #[test]
    fn the_refresh_answer_is_the_phantoms_with_the_real_tokens_life() {
        let refreshed = |access: &str, expires: Option<u64>, scope: Option<&str>| {
            let minted = Minted { access: "p-access", refresh: Some("p-refresh"), id: Some("p-id") };
            refreshed(&record(access, expires.map(|e| NOW + e), scope, None), &minted, NOW)
        };
        let v: Value = serde_json::from_slice(&refreshed("sk-ant-oat01-REAL", Some(3600), Some("user:inference"))).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "access_token": "p-access",
                "refresh_token": "p-refresh",
                "token_type": "Bearer",
                "expires_in": 3600,
                "scope": "user:inference",
            })
        );
        let v: Value = serde_json::from_slice(&refreshed("sk-ant-oat01-REAL", None, None)).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 3, "{v}");
    }

    #[test]
    fn a_jwt_logins_refresh_answer_is_fresh_jwt_phantoms_of_the_current_tokens() {
        let reply = codex_reply();
        let access = reply["access_token"].as_str().unwrap().to_string();
        let stored = oauth::id_claims(&reply).unwrap();
        let later = NOW + 1000;
        let real = record(&access, Some(NOW + 3500), None, Some(stored.clone()));
        let minted = Minted { access: "dsbx_chatgpt_access", refresh: Some("dsbx_chatgpt_refresh"), id: Some("dsbx_chatgpt_id") };
        let out = refreshed(&real, &minted, later);
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();

        let a = jwt::parse(v["access_token"].as_str().unwrap()).unwrap();
        assert_eq!(a.signature, "dsbx_chatgpt_access");
        assert_eq!(a.claims["https://api.openai.com/auth"]["chatgpt_account_id"], "acct-1");
        assert_eq!((a.claims["iat"].as_u64(), a.claims["exp"].as_u64()), (Some(later), Some(NOW + 3600)), "the real token's own `exp`");
        let i = jwt::parse(v["id_token"].as_str().unwrap()).unwrap();
        assert_eq!(i.signature, "dsbx_chatgpt_id");
        assert_eq!(i.claims["email"], "me@example.com");
        assert_eq!((i.claims["iat"].as_u64(), i.claims["exp"].as_u64()), (Some(later), Some(NOW + 3600)), "no `iat`: the access token's life");
        assert_eq!(i.header, jwt::parse(reply["id_token"].as_str().unwrap()).unwrap().header);
        assert_eq!((v["refresh_token"].as_str(), v["expires_in"].as_u64()), (Some("dsbx_chatgpt_refresh"), Some(2500)));
        assert!(v.get("scope").is_none(), "{v}");

        let mut claims: Map<String, Value> = serde_json::from_str(&stored.claims).unwrap();
        claims.insert("iat".into(), (NOW - 100).into());
        let own = IdClaims { claims: serde_json::to_string(&claims).unwrap(), ..stored.clone() };
        let v: Value = serde_json::from_slice(&refreshed(&record(&access, Some(NOW + 3500), None, Some(own)), &minted, later)).unwrap();
        let i = jwt::parse(v["id_token"].as_str().unwrap()).unwrap();
        assert_eq!(i.claims["exp"].as_u64(), Some(later + 700), "its own `exp` less `iat`");

        let unminted = Minted { id: None, ..minted };
        let v: Value = serde_json::from_slice(&refreshed(&real, &unminted, later)).unwrap();
        assert!(v.get("id_token").is_none(), "no id phantom recorded: no id token");
        let v: Value = serde_json::from_slice(&refreshed(&record(&access, None, None, None), &minted, later)).unwrap();
        assert!(v.get("id_token").is_none() && v.get("expires_in").is_none(), "no id claims kept: no id token");
        let plain: Value = serde_json::from_slice(&refreshed(&record("opaque", Some(NOW + 60), None, Some(stored)), &minted, NOW)).unwrap();
        assert_eq!(plain["access_token"], "dsbx_chatgpt_access", "a token that isn't a JWT: the plain phantom");
    }

    #[test]
    fn codexs_refresh_is_json_with_its_reason_and_a_form_one_is_refused() {
        let b = chatgpt();
        for reason in ["proactive_expiry", "scheduled", "unauthorized_recovery", "forced"] {
            let body = serde_json::json!({
                "client_id": CODEX_CLIENT,
                "grant_type": "refresh_token",
                "refresh_reason": reason,
                "refresh_token": "dsbx_chatgpt_refresh",
            });
            let got = check(&serde_json::to_vec(&body).unwrap(), Body::Json, &b, &[CODEX_CLIENT.into()], "chatgpt").unwrap();
            assert_eq!(got, Checked::Refresh("dsbx_chatgpt_refresh".into()), "{reason}");
        }
        let form = format!("grant_type=refresh_token&refresh_token=dsbx_chatgpt_refresh&client_id={CODEX_CLIENT}");
        let r = check(form.as_bytes(), Body::Form, &b, &[CODEX_CLIENT.into()], "chatgpt").unwrap_err();
        assert!(r.reason.contains("a refresh to the `chatgpt` claim's token endpoint that isn't `application/json`"), "{r:?}");
        let code = serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": CODEX_CLIENT,
            "code": "c",
            "redirect_uri": "https://auth.openai.com/deviceauth/callback",
            "code_verifier": "v",
        });
        let r = check(&serde_json::to_vec(&code).unwrap(), Body::Json, &b, &[CODEX_CLIENT.into()], "chatgpt").unwrap_err();
        assert!(r.reason.contains("a code exchange to the `chatgpt` claim's token endpoint that isn't `application/x-www-form-urlencoded`"), "{r:?}");
    }

    #[test]
    fn the_token_endpoint_takes_the_claims_two_encodings() {
        let (claude, codex) = (brokered(), chatgpt());
        assert_eq!(token_encoding(Some(b"application/json"), &claude), Some(Body::Json));
        assert_eq!(token_encoding(Some(b"application/x-www-form-urlencoded"), &claude), None);
        assert_eq!(token_encoding(Some(b"application/x-www-form-urlencoded"), &codex), Some(Body::Form));
        assert_eq!(token_encoding(Some(b"application/json; charset=utf-8"), &codex), Some(Body::Json));
        assert_eq!(token_encoding(Some(b"text/plain"), &codex), None);
        assert_eq!(token_media(&claude), "`application/json`");
        assert_eq!(token_media(&codex), "`application/x-www-form-urlencoded` (a refresh `application/json`)");
    }

    #[test]
    fn a_form_exchange_is_checked_the_same_and_re_encoded() {
        let mut b = brokered();
        b.body = Body::Form;
        let form = format!(
            "grant_type=authorization_code&code=c%2B1&redirect_uri={}&client_id={CLIENT}&code_verifier=v1&state=s",
            crate::broker::policy::percent_encode(PASTE)
        );
        let g = code(check(form.as_bytes(), Body::Form, &b, &[CLIENT.into()], "x"));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped("host-v")).unwrap());
        let keys: Vec<&str> = sent.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["grant_type", "code", "redirect_uri", "client_id", "code_verifier", "state"], "order kept");
        assert_eq!(sent[1].1, "c+1");
        assert_eq!(sent[4].1, "host-v");
        let twice = format!("{form}&state=t");
        assert!(check(twice.as_bytes(), Body::Form, &b, &[CLIENT.into()], "x").unwrap_err().reason.contains("`state` given twice"));
        assert!(check(b"grant_type=authorization_code&code=\xff", Body::Form, &b, &[CLIENT.into()], "x").is_err());
    }

    #[test]
    fn the_swap_replaces_only_the_verifier() {
        let g = code(checked(&exchange(&[("expires_in", serde_json::json!(60))])));
        let sent: Value = serde_json::from_slice(&g.swapped("host-verifier")).unwrap();
        let mut want = exchange(&[("expires_in", serde_json::json!(60))]);
        want["code_verifier"] = "host-verifier".into();
        assert_eq!(sent, want);
    }

    #[test]
    fn the_content_type_must_be_the_claims_encoding() {
        assert!(typed(Some(b"application/json"), Body::Json));
        assert!(typed(Some(b"Application/JSON; charset=utf-8"), Body::Json));
        assert!(typed(Some(b"application/x-www-form-urlencoded"), Body::Form));
        assert!(!typed(Some(b"application/x-www-form-urlencoded"), Body::Json));
        assert!(!typed(Some(b"text/plain"), Body::Json));
        assert!(!typed(None, Body::Json));
    }

    fn reply() -> Map<String, Value> {
        serde_json::from_value(serde_json::json!({
            "access_token": "sk-ant-oat01-REAL",
            "refresh_token": "sk-ant-ort01-REAL",
            "id_token": "eyJ.REAL",
            "expires_in": 28800,
            "scope": "user:inference user:profile",
            "token_type": "Bearer",
            "account": { "uuid": "u-1", "email_address": "me@example.com" },
            "organization": { "uuid": "o-1", "name": "Acme\u{1b}[2J" },
            "echo": ["sk-ant-oat01-REAL", { "nested": "sk-ant-ort01-REAL" }, "url?t=sk-ant-oat01-REAL", "eyJ.REAL", "v=host-verifier-REAL"],
        }))
        .unwrap()
    }

    #[test]
    fn the_account_is_the_named_fields_found_escaped() {
        let fields = brokered().account;
        assert_eq!(account(&reply(), &fields, &[]).as_deref(), Some("me@example.com, Acme\\u{1b}[2J"));
        let mut no_org = reply();
        no_org.remove("organization");
        assert_eq!(account(&no_org, &fields, &[]).as_deref(), Some("me@example.com"));
        let mut neither = reply();
        neither.remove("organization");
        neither.insert("account".into(), serde_json::json!({ "email_address": 7 }));
        assert_eq!(account(&neither, &fields, &[]).as_deref(), Some(UNNAMED));
        assert_eq!(account(&reply(), &[], &[]), None, "a claim naming no account field: no account to show");
    }

    #[test]
    fn the_answer_carries_the_phantom_and_no_real_token() {
        let minted = Minted { access: "sk-ant-oat01-dsbx_phantom", refresh: None, id: Some("sk-ant-oat01-dsbx_id") };
        let out = answer(reply(), &minted, &["sk-ant-oat01-REAL", "sk-ant-ort01-REAL"], &["host-verifier-REAL"], 1000);
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(v["access_token"], "sk-ant-oat01-dsbx_phantom");
        assert!(v.get("refresh_token").is_none() && v.get("id_token").is_none(), "{v}");
        assert_eq!((v["expires_in"].as_u64(), v["scope"].as_str()), (Some(28800), Some("user:inference user:profile")));
        assert_eq!(v["account"]["email_address"], "me@example.com");
        assert_eq!(v["echo"][0], "sk-ant-oat01-dsbx_phantom");
        assert_eq!(v["echo"][1]["nested"], "sk-ant-oat01-dsbx_phantom");
        assert!(v["echo"][2].as_str().unwrap().starts_with("url?t=*"), "{v}");
        assert_eq!(v["echo"][3], "sk-ant-oat01-dsbx_phantom", "the id token's value too");
        assert_eq!(v["echo"][4], format!("v={}", "*".repeat("host-verifier-REAL".len())), "the host's verifier masked");
    }

    #[test]
    fn a_refresh_phantom_takes_the_refresh_tokens_place_and_its_copies() {
        let tokens = ["sk-ant-oat01-REAL", "sk-ant-ort01-REAL"];
        let minted = Minted { access: "sk-ant-oat01-dsbx_access", refresh: Some("sk-ant-oat01-dsbx_refresh"), id: None };
        let out = answer(reply(), &minted, &tokens, &["host-verifier-REAL"], 1000);
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str()), (Some("sk-ant-oat01-dsbx_access"), Some("sk-ant-oat01-dsbx_refresh")));
        assert!(v.get("id_token").is_none(), "{v}");
        assert_eq!(v["echo"][0], "sk-ant-oat01-dsbx_access");
        assert_eq!(v["echo"][1]["nested"], "sk-ant-oat01-dsbx_refresh", "a copy of the real refresh token is its phantom");
        assert_eq!(v["echo"][3], "sk-ant-oat01-dsbx_access");
    }

    fn chatgpt() -> Brokered {
        builtin::by_kind("chatgpt").unwrap().pinned.brokered.clone().unwrap()
    }

    const CODEX_CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

    fn codex_exchange(redirect: &str) -> String {
        format!(
            "grant_type=authorization_code&client_id={CODEX_CLIENT}&code=dsbx_chatgpt_code&redirect_uri={}&code_verifier=dsbx_chatgpt_v",
            crate::broker::policy::percent_encode(redirect)
        )
    }

    #[test]
    fn codexs_device_exchange_passes_on_the_device_callback_and_swaps_code_and_verifier() {
        let form = codex_exchange("https://auth.openai.com/deviceauth/callback");
        let g = code(check(form.as_bytes(), Body::Form, &chatgpt(), &[CODEX_CLIENT.into()], "chatgpt"));
        assert_eq!((g.code(), g.verifier(), g.redirect_uri()), ("dsbx_chatgpt_code", "dsbx_chatgpt_v", "https://auth.openai.com/deviceauth/callback"));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped_code("real-code", "real-v")).unwrap());
        let keys: Vec<&str> = sent.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["grant_type", "client_id", "code", "redirect_uri", "code_verifier"], "Codex's order kept");
        assert_eq!((sent[2].1.as_str(), sent[4].1.as_str()), ("real-code", "real-v"));

        let browser = codex_exchange("http://127.0.0.1:1455/auth/callback");
        let r = check(browser.as_bytes(), Body::Form, &chatgpt(), &[CODEX_CLIENT.into()], "chatgpt").unwrap_err();
        assert!(
            r.reason.ends_with("isn't the `chatgpt` claim's device callback (`https://auth.openai.com/deviceauth/callback`)"),
            "a device-only claim names its one callback: {r:?}"
        );
        let mut both = chatgpt();
        both.redirect_uri = Some(PASTE.into());
        let r = check(browser.as_bytes(), Body::Form, &both, &[CODEX_CLIENT.into()], "x").unwrap_err();
        assert!(r.reason.contains("paste callback (`https://platform.claude.com/oauth/code/callback`) or device callback"), "{r:?}");
        code(check(codex_exchange(PASTE).as_bytes(), Body::Form, &both, &[CODEX_CLIENT.into()], "x"));
        let api_key = format!(
            "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Atoken-exchange&client_id={CODEX_CLIENT}&requested_token=openai-api-key"
        );
        let r = check(api_key.as_bytes(), Body::Form, &chatgpt(), &[CODEX_CLIENT.into()], "chatgpt").unwrap_err();
        assert!(r.reason.contains("a `urn:ietf:params:oauth:grant-type:token-exchange` grant"), "the API-key exchange stays refused: {r:?}");
    }

    const NOW: u64 = 1_000_000;

    fn codex_reply() -> Map<String, Value> {
        let auth = serde_json::json!({ "chatgpt_account_id": "acct-1", "chatgpt_plan_type": "plus", "chatgpt_user_id": "user-1" });
        let access = jwt::tests::token(serde_json::json!({ "https://api.openai.com/auth": auth, "exp": NOW + 3600, "iat": NOW - 10 }), "REALaccesssig");
        let id = jwt::tests::token(
            serde_json::json!({ "email": "me@example.com", "https://api.openai.com/auth": auth, "exp": NOW + 600, "nothing": null }),
            "REALidsig",
        );
        serde_json::from_value(serde_json::json!({
            "access_token": access,
            "id_token": id,
            "refresh_token": "REALrefresh",
            "expires_in": 3500,
            "echo": [access, id, "REALrefresh"],
        }))
        .unwrap()
    }

    #[test]
    fn a_jwt_tokens_phantoms_are_jwts_with_the_real_claims_and_the_instances_markers() {
        let reply = codex_reply();
        let real = |k: &str| reply[k].as_str().unwrap().to_string();
        let (access, id) = (real("access_token"), real("id_token"));
        let minted = Minted { access: "dsbx_chatgpt_access", refresh: Some("dsbx_chatgpt_refresh"), id: Some("dsbx_chatgpt_id") };
        let out = answer(reply.clone(), &minted, &[&access, "REALrefresh"], &["REAL-code", "REAL-verifier"], NOW);
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();

        let a = jwt::parse(v["access_token"].as_str().unwrap()).unwrap();
        assert_eq!(a.signature, "dsbx_chatgpt_access");
        assert_eq!(a.claims["https://api.openai.com/auth"]["chatgpt_account_id"], "acct-1", "Codex reads its account from it");
        assert_eq!((a.claims["iat"].as_u64(), a.claims["exp"].as_u64()), (Some(NOW), Some(NOW + 3600)), "the real token's own `exp`");
        let i = jwt::parse(v["id_token"].as_str().unwrap()).unwrap();
        assert_eq!(i.signature, "dsbx_chatgpt_id");
        assert_eq!((i.claims["email"].as_str(), i.claims["exp"].as_u64()), (Some("me@example.com"), Some(NOW + 600)));
        assert_eq!(i.header, jwt::parse(&id).unwrap().header);
        assert_eq!(v["refresh_token"], "dsbx_chatgpt_refresh");
        assert_eq!(v["expires_in"], 3500);
        assert_eq!(v["echo"][0], v["access_token"]);
        assert_eq!(v["echo"][1], v["id_token"], "a copy of the real id token is its phantom");
        assert_eq!(v["echo"][2], "dsbx_chatgpt_refresh");

        let unminted = Minted { id: None, ..minted };
        let v: Value = serde_json::from_slice(&answer(reply.clone(), &unminted, &[&access, "REALrefresh"], &[], NOW)).unwrap();
        assert!(v.get("id_token").is_none(), "no id phantom recorded: no id token");
        assert_eq!(v["echo"][1], v["access_token"]);

        let mut no_exp = reply;
        let bare = jwt::tests::token(serde_json::json!({ "sub": "x" }), "REALbare");
        no_exp.insert("access_token".into(), bare.clone().into());
        let v: Value = serde_json::from_slice(&answer(no_exp, &unminted, &[&bare], &[], NOW)).unwrap();
        assert_eq!(jwt::parse(v["access_token"].as_str().unwrap()).unwrap().claims["exp"].as_u64(), Some(NOW + 3500), "else `expires_in`");
    }

    #[test]
    fn the_account_and_the_stored_claims_come_from_the_id_token() {
        let b = chatgpt();
        assert_eq!(account(&codex_reply(), &b.account, &b.account_claims).as_deref(), Some("me@example.com, acct-1"));
        let mut plain = codex_reply();
        plain.insert("id_token".into(), "not-a-jwt".into());
        assert_eq!(account(&plain, &b.account, &b.account_claims).as_deref(), Some(UNNAMED));
        assert_eq!(oauth::id_claims(&plain), None);
        assert!(!issues_id_token(&plain));

        let stored = oauth::id_claims(&codex_reply()).unwrap();
        let claims: Map<String, Value> = serde_json::from_str(&stored.claims).unwrap();
        let header: Map<String, Value> = serde_json::from_str(&stored.header).unwrap();
        assert_eq!((claims["email"].as_str(), header["alg"].as_str()), (Some("me@example.com"), Some("RS256")));
        assert!(!stored.claims.contains("REAL") && !stored.header.contains("REAL"), "no signature kept: {stored:?}");
        let again = jwt::phantom_from(&header, &claims, "dsbx_chatgpt_id", NOW, 60).unwrap();
        assert_eq!(jwt::parse(&again).unwrap().claims["email"], "me@example.com", "enough to mint the id phantom again");
    }

    #[test]
    fn a_provider_error_is_rebuilt_and_invalid_grant_explained() {
        let e = OAuthError { code: INVALID_GRANT.into(), description: Some("bad code".into()), interval: None };
        let (status, body) = provider_error(400, &e, "anthropic", &["host-verifier"], true);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, v["error"].as_str()), (400, Some(INVALID_GRANT)));
        let d = v["error_description"].as_str().unwrap();
        assert!(d.contains("a link copied by hand can't be brokered") && d.contains("devsandbox login anthropic"), "{d}");
        assert_eq!(v.as_object().unwrap().len(), 2);
        let e = OAuthError { code: INVALID_GRANT.into(), description: Some("code REAL-code expired".into()), interval: None };
        let (_, body) = provider_error(400, &e, "chatgpt", &["REAL-code", "REAL-verifier"], false);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["error_description"], format!("code {} expired", "*".repeat(9)), "a device login opened no link: the provider's words");

        let e = OAuthError { code: "invalid_request\u{7}".into(), description: Some("echo host-verifier".into()), interval: None };
        let (status, body) = provider_error(200, &e, "anthropic", &["host-verifier"], true);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, v["error"].as_str()), (400, Some("invalid_request\\u{7}")));
        assert_eq!(v["error_description"], format!("echo {}", "*".repeat("host-verifier".len())));
        let e = OAuthError { code: "server_error".into(), description: None, interval: None };
        let (status, body) = provider_error(503, &e, "anthropic", &["host-verifier"], true);
        assert_eq!((status, serde_json::from_slice::<Value>(&body).unwrap()), (503, serde_json::json!({"error": "server_error"})));
    }

    #[test]
    fn the_login_popup_escapes() {
        let popup = |title: &str, body: &str| (title.to_string(), format!("{body}\nAnswer it in devsandbox's Inbox"));
        let shown = |p: Popup| (p.title, p.body);
        assert_eq!(
            shown(login_popup("web-1\u{1b}", "claude", "anthropic", Some("me@example.com\u{1b}[2J"), true, None, false)),
            popup("web-1\\u{1b} logs in claude as me@example.com\\u{1b}[2J", "new")
        );
        assert_eq!(
            shown(login_popup("web-1", "claude", "anthropic", Some("me@example.com"), false, Some("a pasted token\u{7}"), false)),
            popup("web-1 logs in claude as me@example.com", "replaces a pasted token\\u{7}")
        );
        assert_eq!(
            shown(login_popup("web-1", "claude", "anthropic", Some("me@example.com"), false, Some("nothing stored"), false)),
            popup("web-1 logs in claude as me@example.com", "fills an empty credential")
        );
        assert_eq!(
            shown(login_popup("web-1\u{1b}", "mcp-linear", "mcp:linear", None, true, None, false)),
            popup("web-1\\u{1b} logs in mcp-linear", "mcp:linear login (new)"),
            "an MCP server names no account"
        );
        assert_eq!(
            shown(login_popup("web-1", "claude", "anthropic", Some(UNNAMED), true, None, false)),
            popup("web-1 logs in claude", "as an account the provider didn't name (new)")
        );
        assert_eq!(
            shown(login_popup("web-1", "anthropic@personal", "anthropic", Some("me@example.com"), false, None, false)),
            popup("web-1 logs in anthropic as me@example.com", "adds profile personal's secret, its other secrets stay")
        );
        assert_eq!(
            shown(login_popup("web-1", "anthropic@personal", "anthropic", Some("me@example.com"), false, Some("a login, renewable"), false)),
            popup("web-1 logs in anthropic as me@example.com", "profile personal's secret, replaces a login, renewable")
        );
    }

    #[test]
    fn a_login_popup_offers_approve_only_when_it_names_the_account() {
        let actions = |account: Option<&str>, open_inbox: bool| {
            let p = login_popup("web-1", "claude", "anthropic", account, true, None, open_inbox);
            p.actions.into_iter().map(|(key, label)| format!("{key}: {label}")).collect::<Vec<_>>()
        };
        assert_eq!(actions(Some("me@example.com"), false), ["once: Approve once", "deny: Deny"]);
        assert_eq!(actions(None, false), ["deny: Deny"], "an account-less login would be approved blind");
        assert_eq!(actions(Some(UNNAMED), false), ["deny: Deny"], "nor one the provider didn't name");
        assert_eq!(actions(Some("me@example.com"), true), ["once: Approve once", "deny: Deny", "default: Open Inbox"]);
        assert_eq!(actions(None, true), ["deny: Deny", "default: Open Inbox"], "a click opens the Inbox either way");
    }

    #[test]
    fn an_account_hiding_formatting_characters_is_shown_escaped_and_never_approvable() {
        for (account, shown) in [
            ("me@example.com\u{202e}moc.live", "me@example.com\\u{202e}moc.live"),
            ("me@exa\u{200b}mple.com", "me@exa\\u{200b}mple.com"),
            ("\u{2067}me\u{2069}\u{feff}@x\u{e0041}", "\\u{2067}me\\u{2069}\\u{feff}@x\\u{e0041}"),
        ] {
            let p = login_popup("web-1", "claude", "anthropic", Some(account), false, Some("a pasted token\u{ad}"), true);
            assert_eq!(p.title, format!("web-1 logs in claude as {shown}"));
            assert_eq!(p.body, "replaces a pasted token\\u{ad}\nAnswer it in devsandbox's Inbox", "the body too");
            assert_eq!(p.actions, [("deny".to_string(), "Deny".to_string()), ("default".to_string(), "Open Inbox".to_string())], "{account:?}");
        }
        assert!(visible("web-1 · me@example.com, Acme").eq("web-1 · me@example.com, Acme"), "visible characters stay");
    }

    #[test]
    fn a_stored_login_names_the_secret_it_wrote() {
        use crate::credentials::SecretKey;
        assert_eq!(stored_as(&SecretKey::shared("anthropic"), false), "stored as credential `anthropic`");
        assert_eq!(
            stored_as(&SecretKey::of_profile("anthropic", "personal"), true),
            "stored as profile `personal`'s secret, added to credential `anthropic`"
        );
        assert_eq!(
            stored_as(&SecretKey::of_profile("anthropic", "personal"), false),
            "stored as profile `personal`'s secret of credential `anthropic`"
        );
    }
}
