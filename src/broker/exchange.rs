//! A brokered login's token exchange (docs/architecture/credentials/broker.md,
//! *Brokered login*), the pure parts `serve` drives. The tool's code
//! exchange is [`check`]ed strictly: one `authorization_code` grant for the
//! claim's client and paste callback, or one `refresh_token` grant for the
//! claim's client ([`Checked::Refresh`], answered by the broker itself with
//! [`refreshed`], never forwarded), nothing else, since a field the broker
//! doesn't know could carry what the provider redeems. Its `code_verifier`
//! names the recorded flow; [`Grant::swapped`] puts the host's verifier in
//! its place, the one the code was issued against. A provider's error is
//! rebuilt ([`provider_error`]), never passed on raw, and its token
//! response becomes [`answer`]: the instance's phantoms in place of the
//! access and refresh tokens, no id token, and any other copy of a real
//! token masked, so the real tokens never reach the sandbox.

use serde_json::{Map, Value};

use super::graphql;
use super::redact::Secrets;
use super::refusal::Refusal;
use crate::credentials::claim::{Body, Brokered};
use crate::credentials::instance::REFRESH_TOKEN;
use crate::credentials::oauth::{self, OAuthError};
use crate::open::printable;

pub const MAX_BODY: u64 = 64 * 1024;

pub const LOGIN_SCOPE: &str = "login";

pub const INVALID_GRANT: &str = "invalid_grant";

pub const NO_FLOW: &str = "no_flow";

const AUTHORIZATION_CODE: &str = "authorization_code";

const FIELDS: [&str; 7] = ["grant_type", "code", "redirect_uri", "client_id", "code_verifier", "state", "expires_in"];

const REFRESH_FIELDS: [&str; 4] = ["grant_type", REFRESH_TOKEN, "client_id", "scope"];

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
    pub fn verifier(&self) -> &str {
        self.fields.iter().find(|(k, _)| k == "code_verifier").and_then(|(_, v)| v.as_str()).unwrap_or_default()
    }

    pub fn swapped(&self, verifier: &str) -> Vec<u8> {
        let fields = self.fields.iter().map(|(k, v)| match k.as_str() {
            "code_verifier" => (k.clone(), Value::String(verifier.to_string())),
            _ => (k.clone(), v.clone()),
        });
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

pub fn check(body: &[u8], encoding: Body, brokered: &Brokered, kind: &str) -> Result<Checked, Refusal> {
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
    let client = |text: Option<&str>| match text == Some(brokered.client_id.as_str()) {
        true => Ok(()),
        false => Err(bad(format!("a token exchange whose `client_id` isn't the `{kind}` claim's"))),
    };
    match text("grant_type")? {
        Some(AUTHORIZATION_CODE) => {}
        Some(REFRESH_TOKEN) => {
            known(&fields, &REFRESH_FIELDS)?;
            let Some(token) = text(REFRESH_TOKEN)?.filter(|t| !t.is_empty()) else {
                return Err(bad(format!("a token exchange without a `{REFRESH_TOKEN}`")));
            };
            client(text("client_id")?)?;
            text("scope")?;
            return Ok(Checked::Refresh(token.to_string()));
        }
        Some(other) => return Err(grant_refused(other, kind)),
        None => return Err(bad("a token exchange without `grant_type`")),
    }
    known(&fields, &FIELDS)?;
    for key in ["code", "code_verifier"] {
        if text(key)?.is_none_or(str::is_empty) {
            return Err(bad(format!("a token exchange without a `{key}`")));
        }
    }
    if text("redirect_uri")? != Some(brokered.redirect_uri.as_str()) {
        return Err(bad(format!(
            "a token exchange whose `redirect_uri` isn't the `{kind}` claim's paste callback (`{}`)",
            brokered.redirect_uri
        )));
    }
    client(text("client_id")?)?;
    text("state")?;
    let seconds = match get("expires_in") {
        None => true,
        Some(Value::Number(n)) => n.is_u64(),
        Some(Value::String(s)) => encoding == Body::Form && !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()),
        Some(_) => false,
    };
    if !seconds {
        return Err(bad("a token exchange whose `expires_in` isn't a number of seconds"));
    }
    Ok(Checked::Code(Grant { fields, encoding }))
}

pub fn refreshed(phantom: &str, refresh: &str, expires_in: Option<u64>, scope: Option<&str>) -> Vec<u8> {
    let mut reply = Map::new();
    reply.insert("access_token".into(), Value::String(phantom.to_string()));
    reply.insert(REFRESH_TOKEN.into(), Value::String(refresh.to_string()));
    reply.insert("token_type".into(), Value::String(TOKEN_TYPE.to_string()));
    if let Some(secs) = expires_in {
        reply.insert("expires_in".into(), Value::from(secs));
    }
    if let Some(scope) = scope {
        reply.insert("scope".into(), Value::String(scope.to_string()));
    }
    serde_json::to_vec(&Value::Object(reply)).expect("a JSON object serializes")
}

pub fn account(reply: &Map<String, Value>, fields: &[String]) -> String {
    let found: Vec<String> = fields
        .iter()
        .filter_map(|f| {
            let mut parts = f.split('.');
            let mut at = reply.get(parts.next()?)?;
            for p in parts {
                at = at.get(p)?;
            }
            at.as_str().filter(|s| !s.is_empty()).map(printable)
        })
        .collect();
    match found.is_empty() {
        true => UNNAMED.to_string(),
        false => found.join(", "),
    }
}

pub fn answer(mut reply: Map<String, Value>, phantom: &str, refresh: Option<&str>, tokens: &[&str], verifier: &str) -> Vec<u8> {
    let real_refresh = reply.remove(REFRESH_TOKEN);
    let real_refresh = real_refresh.as_ref().and_then(Value::as_str).filter(|t| !t.is_empty());
    let id_token = reply.remove("id_token");
    let mut tokens = tokens.to_vec();
    tokens.extend(id_token.as_ref().and_then(Value::as_str).filter(|t| !t.is_empty()));
    let swap = |real: &str| match refresh {
        Some(r) if real_refresh == Some(real) => r,
        _ => phantom,
    };
    for v in reply.values_mut() {
        replace(v, &tokens, &swap);
    }
    reply.insert("access_token".into(), Value::String(phantom.to_string()));
    if let Some(r) = refresh {
        reply.insert(REFRESH_TOKEN.into(), Value::String(r.to_string()));
    }
    let mut out = serde_json::to_vec(&Value::Object(reply)).expect("a JSON object serializes");
    Secrets::new(tokens.iter().chain([&verifier]).map(|t| t.as_bytes().to_vec())).mask(&mut out);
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

pub fn provider_error(status: u16, e: &OAuthError, kind: &str, verifier: &str) -> (u16, Vec<u8>) {
    let status = if (400..600).contains(&status) { status } else { 400 };
    let description = match e.code.as_str() {
        INVALID_GRANT => Some(format!("devsandbox: {}", invalid_grant(kind))),
        _ => e.description.as_deref().map(printable),
    };
    let mut doc = Map::new();
    doc.insert("error".into(), Value::String(printable(&e.code)));
    if let Some(d) = description {
        doc.insert("error_description".into(), Value::String(d));
    }
    let mut body = serde_json::to_vec(&Value::Object(doc)).expect("a JSON object serializes");
    Secrets::new([verifier.as_bytes().to_vec()]).mask(&mut body);
    (status, body)
}

pub fn login_popup(instance: &str, credential: &str, account: &str, replaces: Option<&str>, id: &str) -> String {
    let what = replaces.map_or("new".to_string(), |r| crate::credentials::tokens::replacing(&printable(r)));
    format!("{} logs in {} as {account} ({what}): devsandbox access approve {id}", printable(instance), printable(credential))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::builtin;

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
        check(&serde_json::to_vec(v).unwrap(), Body::Json, &brokered(), "anthropic")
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
        let r = check(twice, Body::Json, &brokered(), "anthropic").unwrap_err();
        assert!(r.reason.contains("strict JSON"), "{r:?}");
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
        assert_eq!(check(form.as_bytes(), Body::Form, &b, "x").unwrap(), Checked::Refresh("r+1".into()));
        let twice = format!("{form}&refresh_token=r2");
        assert!(check(twice.as_bytes(), Body::Form, &b, "x").unwrap_err().reason.contains("`refresh_token` given twice"));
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

    #[test]
    fn the_refresh_answer_is_the_phantoms_with_the_real_tokens_life() {
        let v: Value = serde_json::from_slice(&refreshed("p-access", "p-refresh", Some(3600), Some("user:inference"))).unwrap();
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
        let v: Value = serde_json::from_slice(&refreshed("p-access", "p-refresh", None, None)).unwrap();
        assert_eq!(v.as_object().unwrap().len(), 3, "{v}");
    }

    #[test]
    fn a_form_exchange_is_checked_the_same_and_re_encoded() {
        let mut b = brokered();
        b.body = Body::Form;
        let form = format!(
            "grant_type=authorization_code&code=c%2B1&redirect_uri={}&client_id={CLIENT}&code_verifier=v1&state=s",
            crate::broker::policy::percent_encode(PASTE)
        );
        let g = code(check(form.as_bytes(), Body::Form, &b, "x"));
        let sent = oauth::form_decode(std::str::from_utf8(&g.swapped("host-v")).unwrap());
        let keys: Vec<&str> = sent.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["grant_type", "code", "redirect_uri", "client_id", "code_verifier", "state"], "order kept");
        assert_eq!(sent[1].1, "c+1");
        assert_eq!(sent[4].1, "host-v");
        let twice = format!("{form}&state=t");
        assert!(check(twice.as_bytes(), Body::Form, &b, "x").unwrap_err().reason.contains("`state` given twice"));
        assert!(check(b"grant_type=authorization_code&code=\xff", Body::Form, &b, "x").is_err());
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
        assert_eq!(account(&reply(), &fields), "me@example.com, Acme\\u{1b}[2J");
        let mut no_org = reply();
        no_org.remove("organization");
        assert_eq!(account(&no_org, &fields), "me@example.com");
        let mut neither = reply();
        neither.remove("organization");
        neither.insert("account".into(), serde_json::json!({ "email_address": 7 }));
        assert_eq!(account(&neither, &fields), UNNAMED);
    }

    #[test]
    fn the_answer_carries_the_phantom_and_no_real_token() {
        let out = answer(reply(), "sk-ant-oat01-dsbx_phantom", None, &["sk-ant-oat01-REAL", "sk-ant-ort01-REAL"], "host-verifier-REAL");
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
        let out = answer(reply(), "sk-ant-oat01-dsbx_access", Some("sk-ant-oat01-dsbx_refresh"), &tokens, "host-verifier-REAL");
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str()), (Some("sk-ant-oat01-dsbx_access"), Some("sk-ant-oat01-dsbx_refresh")));
        assert!(v.get("id_token").is_none(), "{v}");
        assert_eq!(v["echo"][0], "sk-ant-oat01-dsbx_access");
        assert_eq!(v["echo"][1]["nested"], "sk-ant-oat01-dsbx_refresh", "a copy of the real refresh token is its phantom");
        assert_eq!(v["echo"][3], "sk-ant-oat01-dsbx_access");
    }

    #[test]
    fn a_provider_error_is_rebuilt_and_invalid_grant_explained() {
        let e = OAuthError { code: INVALID_GRANT.into(), description: Some("bad code".into()), interval: None };
        let (status, body) = provider_error(400, &e, "anthropic", "host-verifier");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, v["error"].as_str()), (400, Some(INVALID_GRANT)));
        let d = v["error_description"].as_str().unwrap();
        assert!(d.contains("a link copied by hand can't be brokered") && d.contains("devsandbox login anthropic"), "{d}");
        assert_eq!(v.as_object().unwrap().len(), 2);

        let e = OAuthError { code: "invalid_request\u{7}".into(), description: Some("echo host-verifier".into()), interval: None };
        let (status, body) = provider_error(200, &e, "anthropic", "host-verifier");
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!((status, v["error"].as_str()), (400, Some("invalid_request\\u{7}")));
        assert_eq!(v["error_description"], format!("echo {}", "*".repeat("host-verifier".len())));
        let e = OAuthError { code: "server_error".into(), description: None, interval: None };
        let (status, body) = provider_error(503, &e, "anthropic", "host-verifier");
        assert_eq!((status, serde_json::from_slice::<Value>(&body).unwrap()), (503, serde_json::json!({"error": "server_error"})));
    }

    #[test]
    fn the_login_popup_escapes() {
        assert_eq!(
            login_popup("web-1\u{1b}", "claude", "me@example.com", None, "R-1"),
            "web-1\\u{1b} logs in claude as me@example.com (new): devsandbox access approve R-1"
        );
        assert_eq!(
            login_popup("web-1", "claude", "me@example.com", Some("a pasted token\u{7}"), "R-1"),
            "web-1 logs in claude as me@example.com (replaces a pasted token\\u{7}): devsandbox access approve R-1"
        );
        assert_eq!(
            login_popup("web-1", "claude", "me@example.com", Some("nothing stored"), "R-1"),
            "web-1 logs in claude as me@example.com (fills an empty credential): devsandbox access approve R-1"
        );
    }
}
