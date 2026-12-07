//! A brokered device login's calls before its code exchange, OpenAI's
//! device flow (docs/architecture/credentials/broker.md, *Device login*):
//! pure, the I/O in `serve`. Requests are checked strictly and rebuilt by
//! the broker; a success answer has every value the provider issued for
//! the flow replaced by the phantom `serve` minted, and any other answer is
//! rebuilt to its status and at most a plain `error` code, so the sandbox
//! never holds a handle it could poll with, nor a code and verifier it
//! could redeem, nor any other text the provider wrote on a failure.

use serde_json::{Map, Value};

use super::graphql;
use super::redact::Secrets;
use super::refusal::Refusal;
use crate::credentials::oauth;
use crate::open::printable;

pub const HANDLE: &str = "device_auth_id";

const USER_CODE: &str = "user_code";

const USER_CODE_ALIAS: &str = "usercode";

const CODE: &str = "authorization_code";

const VERIFIER: &str = "code_verifier";

const CHALLENGE: &str = "code_challenge";

const MAX_ERROR: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Poll {
    pub handle: String,
    pub user_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coded {
    Issued { real: String, user_code: String, out: Vec<u8> },
    Passed(u16, Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Polled {
    Issued { real_code: String, real_verifier: String, out: Vec<u8> },
    Passed(u16, Vec<u8>),
}

fn bad(why: impl Into<String>) -> Refusal {
    Refusal::new(400, "refused", why)
}

fn object(body: &[u8], what: &str) -> Result<Map<String, Value>, Refusal> {
    match graphql::strict_json(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(bad(format!("a device login {what} whose body isn't a JSON object"))),
        Err(why) => Err(bad(format!("a device login {what} whose body isn't strict JSON: {why}"))),
    }
}

fn only(map: &Map<String, Value>, allowed: &[&str], what: &str) -> Result<(), Refusal> {
    match map.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(key) => Err(bad(format!("a device login {what} with field `{}`: only `{}`", printable(key), allowed.join("`, `")))),
        None => Ok(()),
    }
}

fn text<'a>(map: &'a Map<String, Value>, key: &str, what: &str) -> Result<&'a str, Refusal> {
    match map.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s),
        Some(Value::String(_)) | None => Err(bad(format!("a device login {what} without a `{key}`"))),
        Some(_) => Err(bad(format!("a device login {what} whose `{key}` isn't a string"))),
    }
}

pub fn check_code(body: &[u8], client_id: &str, kind: &str) -> Result<Vec<u8>, Refusal> {
    let what = "user-code request";
    let map = object(body, what)?;
    only(&map, &["client_id"], what)?;
    if text(&map, "client_id", what)? != client_id {
        return Err(bad(format!("a device login {what} whose `client_id` isn't the `{kind}` claim's")));
    }
    Ok(serde_json::to_vec(&serde_json::json!({ "client_id": client_id })).expect("a JSON object serializes"))
}

pub fn check_poll(body: &[u8]) -> Result<Poll, Refusal> {
    let what = "poll";
    let map = object(body, what)?;
    only(&map, &[HANDLE, USER_CODE], what)?;
    Ok(Poll { handle: text(&map, HANDLE, what)?.to_string(), user_code: text(&map, USER_CODE, what)?.to_string() })
}

pub fn poll_body(real_handle: &str, user_code: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ HANDLE: real_handle, USER_CODE: user_code })).expect("a JSON object serializes")
}

fn upstream_error(kind: &str, what: &str, why: impl std::fmt::Display) -> Refusal {
    Refusal::new(502, "error", format!("the `{kind}` device login's {what}: {why}"))
}

fn masked(value: &Value, secrets: &[&str]) -> Vec<u8> {
    let mut out = serde_json::to_vec(value).expect("a JSON value serializes");
    Secrets::new(secrets.iter().map(|s| s.as_bytes().to_vec())).mask(&mut out);
    out
}

fn error_code(value: &Value) -> Option<&str> {
    let code = match value.get("error")? {
        Value::String(s) => s.as_str(),
        e => e.get("code")?.as_str()?,
    };
    let plain = code.len() <= MAX_ERROR && code.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    (!code.is_empty() && plain).then_some(code)
}

pub fn passed(status: u16, body: &[u8], secrets: &[&str]) -> (u16, Vec<u8>) {
    let status = if (400..600).contains(&status) { status } else { 502 };
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let mut doc = Map::new();
    if let Some(code) = parsed.as_ref().and_then(error_code) {
        doc.insert("error".into(), Value::String(code.to_string()));
    }
    (status, masked(&Value::Object(doc), secrets))
}

fn reply(content_type: Option<&str>, body: &[u8], kind: &str, what: &str) -> Result<Map<String, Value>, Refusal> {
    oauth::fields(content_type, body).map_err(|e| upstream_error(kind, what, format!("{e:#}")))
}

pub fn code_answer(status: u16, content_type: Option<&str>, body: &[u8], handle: &str, kind: &str) -> Result<Coded, Refusal> {
    if !(200..300).contains(&status) {
        let (status, out) = passed(status, body, &[]);
        return Ok(Coded::Passed(status, out));
    }
    let what = "user-code answer";
    let mut map = reply(content_type, body, kind, what)?;
    let real = match map.get(HANDLE) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(upstream_error(kind, what, format!("no `{HANDLE}`"))),
    };
    let user_code = match map.get(USER_CODE).or_else(|| map.get(USER_CODE_ALIAS)) {
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => return Err(upstream_error(kind, what, format!("no `{USER_CODE}`"))),
    };
    map.insert(HANDLE.into(), Value::String(handle.to_string()));
    let out = masked(&Value::Object(map), &[&real]);
    Ok(Coded::Issued { real, user_code, out })
}

pub fn poll_answer(
    status: u16,
    content_type: Option<&str>,
    body: &[u8],
    real_handle: &str,
    code: &str,
    verifier: &str,
    kind: &str,
) -> Result<Polled, Refusal> {
    if !(200..300).contains(&status) {
        let (status, out) = passed(status, body, &[real_handle]);
        return Ok(Polled::Passed(status, out));
    }
    let what = "poll answer";
    let mut map = reply(content_type, body, kind, what)?;
    let field = |key: &str| match map.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(upstream_error(kind, what, format!("no `{key}`"))),
    };
    let (real_code, real_verifier) = (field(CODE)?, field(VERIFIER)?);
    map.insert(CODE.into(), Value::String(code.to_string()));
    map.insert(VERIFIER.into(), Value::String(verifier.to_string()));
    map.insert(CHALLENGE.into(), Value::String(oauth::pkce_challenge(verifier)));
    let out = masked(&Value::Object(map), &[&real_code, &real_verifier, real_handle]);
    Ok(Polled::Issued { real_code, real_verifier, out })
}

pub fn unknown_handle(kind: &str) -> String {
    format!(
        "a device login poll whose `{HANDLE}` is no device login this instance started through devsandbox (it \
         expired ({} minutes), the daemon restarted, or the handle is the provider's own); log in again, or \
         `devsandbox login {kind}`",
        super::logins::DEVICE_TTL.as_secs() / 60
    )
}

pub fn full(kind: &str, wait: std::time::Duration) -> String {
    format!(
        "this instance already has {} device logins pending, the oldest expiring in {} minutes: finish one on the \
         provider's page, wait, or `devsandbox login {kind}`",
        super::logins::MAX_FLOWS_PER_INSTANCE,
        wait.as_secs().div_ceil(60)
    )
}

pub fn unknown_code(kind: &str) -> String {
    format!(
        "a device login's code exchange whose `code` no poll of this instance gave (its login expired ({} minutes), \
         the daemon restarted, the exchange was already sent, or the code is the provider's own); log in again, or \
         `devsandbox login {kind}`",
        super::logins::DEVICE_TTL.as_secs() / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";

    fn refused(r: Result<impl std::fmt::Debug, Refusal>, wants: &str) {
        let r = r.unwrap_err();
        assert_eq!(r.status, 400, "{r:?}");
        assert!(r.reason.contains(wants), "{wants:?} not in {:?}", r.reason);
    }

    #[test]
    fn codexs_user_code_request_is_rebuilt_with_the_claims_client_only() {
        let sent = check_code(br#"{"client_id":"app_EMoamEEZ73f0CkXaXp7hrann"}"#, CLIENT, "chatgpt").unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&sent).unwrap(), serde_json::json!({ "client_id": CLIENT }));
        refused(check_code(br#"{"client_id":"someone-else"}"#, CLIENT, "chatgpt"), "`client_id` isn't the `chatgpt` claim's");
        refused(check_code(br#"{}"#, CLIENT, "chatgpt"), "without a `client_id`");
        refused(check_code(br#"{"client_id":7}"#, CLIENT, "chatgpt"), "`client_id` isn't a string");
        refused(check_code(br#"{"client_id":"app_EMoamEEZ73f0CkXaXp7hrann","scope":"x"}"#, CLIENT, "chatgpt"), "field `scope`");
        refused(check_code(br#"{"client_id":"a","client_id":"b"}"#, CLIENT, "chatgpt"), "strict JSON");
        refused(check_code(b"client_id=app", CLIENT, "chatgpt"), "strict JSON");
        refused(check_code(b"[]", CLIENT, "chatgpt"), "isn't a JSON object");
    }

    #[test]
    fn a_poll_names_its_handle_and_user_code_only() {
        let p = check_poll(br#"{"device_auth_id":"dsbx_chatgpt_h","user_code":"ABCD-1234"}"#).unwrap();
        assert_eq!(p, Poll { handle: "dsbx_chatgpt_h".into(), user_code: "ABCD-1234".into() });
        refused(check_poll(br#"{"user_code":"ABCD-1234"}"#), "without a `device_auth_id`");
        refused(check_poll(br#"{"device_auth_id":"h","user_code":""}"#), "without a `user_code`");
        refused(check_poll(br#"{"device_auth_id":"h","user_code":"u","code":"c"}"#), "field `code`");
        let sent: Value = serde_json::from_slice(&poll_body("real-h", "ABCD-1234")).unwrap();
        assert_eq!(sent, serde_json::json!({ "device_auth_id": "real-h", "user_code": "ABCD-1234" }));
    }

    #[test]
    fn the_user_code_answer_carries_the_phantom_handle_and_the_rest_as_is() {
        let body = br#"{"device_auth_id":"REAL-handle","user_code":"ABCD-1234","interval":"5","echo":"see REAL-handle"}"#;
        let Coded::Issued { real, user_code, out } = code_answer(200, Some("application/json"), body, "dsbx_chatgpt_h", "chatgpt").unwrap()
        else {
            panic!("issued")
        };
        assert_eq!((real.as_str(), user_code.as_str()), ("REAL-handle", "ABCD-1234"));
        let text = String::from_utf8(out.clone()).unwrap();
        assert!(!text.contains("REAL"), "{text}");
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["device_auth_id"].as_str(), v["user_code"].as_str()), (Some("dsbx_chatgpt_h"), Some("ABCD-1234")));
        assert_eq!(v["interval"], "5", "Codex reads a string interval");

        let alias = br#"{"device_auth_id":"REAL-handle","usercode":"WXYZ"}"#;
        let Coded::Issued { user_code, .. } = code_answer(200, None, alias, "h", "chatgpt").unwrap() else { panic!() };
        assert_eq!(user_code, "WXYZ", "Codex's alias too");

        assert_eq!(code_answer(404, None, b"not json", "h", "chatgpt").unwrap(), Coded::Passed(404, b"{}".to_vec()), "Codex falls back on a 404");
        assert_eq!(code_answer(302, None, br#"{"a":1}"#, "h", "chatgpt").unwrap(), Coded::Passed(502, b"{}".to_vec()));
        for bad in [&br#"{"user_code":"U"}"#[..], br#"{"device_auth_id":"R"}"#, b"[1]", b"garbage"] {
            let r = code_answer(200, Some("application/json"), bad, "h", "chatgpt").unwrap_err();
            assert_eq!(r.status, 502, "{r:?}");
            assert!(!r.reason.contains("\"R\""), "{r:?}");
        }
    }

    #[test]
    fn a_successful_poll_carries_phantoms_and_a_pending_one_passes_masked() {
        let body = br#"{"authorization_code":"REAL-code","code_challenge":"REAL-challenge","code_verifier":"REAL-verifier","x":"REAL-code","for":"REAL-handle"}"#;
        let Polled::Issued { real_code, real_verifier, out } =
            poll_answer(200, Some("application/json"), body, "REAL-handle", "dsbx_chatgpt_c", "dsbx_chatgpt_v", "chatgpt").unwrap()
        else {
            panic!("issued")
        };
        assert_eq!((real_code.as_str(), real_verifier.as_str()), ("REAL-code", "REAL-verifier"));
        let text = String::from_utf8(out.clone()).unwrap();
        for real in ["REAL-code", "REAL-verifier", "REAL-handle", "REAL-challenge"] {
            assert!(!text.contains(real), "{real} in {text}");
        }
        let v: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!((v["authorization_code"].as_str(), v["code_verifier"].as_str()), (Some("dsbx_chatgpt_c"), Some("dsbx_chatgpt_v")));
        assert_eq!(v["for"], "*".repeat("REAL-handle".len()), "the real handle echoed is masked");
        assert_eq!(v["code_challenge"], oauth::pkce_challenge("dsbx_chatgpt_v"), "the phantom pair holds together");

        let pending = br#"{"error":{"message":"pending for REAL-handle","code":"deviceauth_authorization_unknown"}}"#;
        let Polled::Passed(status, out) = poll_answer(403, None, pending, "REAL-handle", "c", "v", "chatgpt").unwrap() else { panic!() };
        assert_eq!((status, String::from_utf8(out).unwrap()), (403, r#"{"error":"deviceauth_authorization_unknown"}"#.to_string()));
        assert_eq!(poll_answer(404, None, b"", "h", "c", "v", "chatgpt").unwrap(), Polled::Passed(404, b"{}".to_vec()));
        for body in [
            &br#"{"error":{"message":"pending for REAL-handle"}}"#[..],
            br#"{"error":"Pending for REAL-handle"}"#,
            br#"{"detail":"REAL-handle"}"#,
            br#"["REAL-handle"]"#,
        ] {
            let passed = poll_answer(400, None, body, "REAL-handle", "c", "v", "chatgpt").unwrap();
            assert_eq!(passed, Polled::Passed(400, b"{}".to_vec()), "nothing the provider wrote but a plain code: {}", String::from_utf8_lossy(body));
        }
        let echoed = br#"{"error":"real_handle"}"#;
        let Polled::Passed(_, out) = poll_answer(400, None, echoed, "real_handle", "c", "v", "chatgpt").unwrap() else { panic!() };
        assert_eq!(out, br#"{"error":"***********"}"#, "a code that is a real value is masked too");
        for bad in [&br#"{"authorization_code":"C"}"#[..], br#"{"code_verifier":"V"}"#, br#"{"authorization_code":"","code_verifier":"V"}"#] {
            assert_eq!(poll_answer(200, None, bad, "h", "c", "v", "chatgpt").unwrap_err().status, 502);
        }
    }

    #[test]
    fn the_unknown_handle_and_code_refusals_name_the_ttl_and_the_login() {
        let ttl = format!("expired ({} minutes)", super::super::logins::DEVICE_TTL.as_secs() / 60);
        assert!(unknown_handle("chatgpt").contains(&ttl) && unknown_handle("chatgpt").contains("devsandbox login chatgpt"));
        assert!(unknown_code("chatgpt").contains("already sent") && unknown_code("chatgpt").contains("devsandbox login chatgpt"));
    }
}
