//! An agent's dynamic client registration (RFC 7591) on a claim whose
//! client is registered per login (docs/architecture/credentials/broker.md,
//! *Brokered login*), answered by the broker with a phantom client id,
//! nothing sent upstream. Pure, the I/O in `serve`. Only a public client
//! is taken: loopback `http` redirects, the code grant (and refresh),
//! `code`, no secret; metadata it doesn't know is ignored, as RFC 7591
//! has a server do.

use serde_json::{Map, Value, json};

use super::graphql;
use super::refusal::Refusal;
use crate::open::printable;

pub const INVALID_CLIENT_METADATA: &str = "invalid_client_metadata";

pub const INVALID_REDIRECT_URI: &str = "invalid_redirect_uri";

const GRANT_TYPES: [&str; 2] = ["authorization_code", "refresh_token"];

const RESPONSE_TYPE: &str = "code";

const AUTH_METHOD: &str = "none";

const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "[::1]", "localhost"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    pub redirect_uris: Vec<String>,
    pub grant_types: Vec<String>,
    pub client_name: Option<String>,
}

pub fn refused(error: &'static str, why: impl Into<String>) -> Refusal {
    Refusal { oauth_error: Some(error), ..Refusal::new(400, "refused", why) }
}

fn metadata(why: impl Into<String>) -> Refusal {
    refused(INVALID_CLIENT_METADATA, why)
}

fn strings<'a>(map: &'a Map<String, Value>, key: &str, error: &'static str) -> Result<Option<Vec<&'a str>>, Refusal> {
    let not = || refused(error, format!("a client registration whose `{key}` isn't an array of strings"));
    match map.get(key) {
        None => Ok(None),
        Some(Value::Array(items)) => items.iter().map(|v| v.as_str().ok_or_else(not)).collect::<Result<_, _>>().map(Some),
        Some(_) => Err(not()),
    }
}

pub fn loopback(uri: &str) -> bool {
    let Some(rest) = uri.strip_prefix("http://") else { return false };
    if uri.bytes().any(|b| b <= b' ' || b >= 0x7f || b == b'#' || b == b'\\') {
        return false;
    }
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let port = LOOPBACK_HOSTS
        .iter()
        .find_map(|h| authority.get(..h.len()).filter(|a| a.eq_ignore_ascii_case(h)).map(|_| &authority[h.len()..]));
    match port {
        Some("") => true,
        Some(p) => p
            .strip_prefix(':')
            .is_some_and(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n != 0)),
        None => false,
    }
}

pub fn check(body: &[u8]) -> Result<Registration, Refusal> {
    let map = match graphql::strict_json(body) {
        Ok(Value::Object(map)) => map,
        Ok(_) => return Err(metadata("a client registration whose body isn't a JSON object")),
        Err(why) => return Err(metadata(format!("a client registration whose body isn't strict JSON: {why}"))),
    };
    let redirects = strings(&map, "redirect_uris", INVALID_REDIRECT_URI)?.unwrap_or_default();
    if redirects.is_empty() {
        return Err(refused(INVALID_REDIRECT_URI, "a client registration without `redirect_uris`: the broker registers a loopback callback"));
    }
    if let Some(uri) = redirects.iter().find(|u| !loopback(u)) {
        return Err(refused(
            INVALID_REDIRECT_URI,
            format!(
                "a client registration with redirect `{}`: only loopback `http` callbacks (`127.0.0.1`, `[::1]` or `localhost`, \
                 any port and path) are registered from a sandbox",
                printable(uri)
            ),
        ));
    }
    let grants = strings(&map, "grant_types", INVALID_CLIENT_METADATA)?.filter(|g| !g.is_empty()).unwrap_or(vec![GRANT_TYPES[0]]);
    if let Some(grant) = grants.iter().find(|g| !GRANT_TYPES.contains(g)) {
        return Err(metadata(format!(
            "a client registration with grant type `{}`: only `{}`",
            printable(grant),
            GRANT_TYPES.join("` and `")
        )));
    }
    if !grants.contains(&GRANT_TYPES[0]) {
        return Err(metadata(format!("a client registration whose `grant_types` lacks `{}`", GRANT_TYPES[0])));
    }
    if strings(&map, "response_types", INVALID_CLIENT_METADATA)?.is_some_and(|r| r != [RESPONSE_TYPE]) {
        return Err(metadata(format!("a client registration whose `response_types` isn't `[\"{RESPONSE_TYPE}\"]`")));
    }
    match map.get("token_endpoint_auth_method") {
        None => {}
        Some(Value::String(m)) if m == AUTH_METHOD => {}
        Some(other) => {
            let named = other.as_str().map_or_else(|| other.to_string(), |s| printable(s).to_string());
            return Err(metadata(format!(
                "a client registration with `token_endpoint_auth_method` `{named}`: only `{AUTH_METHOD}`, a sandbox's client gets no secret"
            )));
        }
    }
    let client_name = match map.get("client_name") {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(metadata("a client registration whose `client_name` isn't a string")),
    };
    Ok(Registration {
        redirect_uris: redirects.into_iter().map(String::from).collect(),
        grant_types: grants.into_iter().map(String::from).collect(),
        client_name,
    })
}

pub fn answer(reg: &Registration, client_id: &str, issued_at: u64) -> Vec<u8> {
    let mut doc = json!({
        "client_id": client_id,
        "client_id_issued_at": issued_at,
        "redirect_uris": reg.redirect_uris,
        "grant_types": reg.grant_types,
        "response_types": [RESPONSE_TYPE],
        "token_endpoint_auth_method": AUTH_METHOD,
    });
    if let Some(name) = &reg.client_name {
        doc["client_name"] = Value::String(name.clone());
    }
    serde_json::to_vec(&doc).expect("a JSON object serializes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_loopback_http_callback_is_a_redirect_the_broker_registers() {
        for ok in [
            "http://127.0.0.1/callback",
            "http://127.0.0.1:33418/oauth/callback?x=1",
            "http://[::1]:8080/cb",
            "http://localhost:3000",
            "http://LOCALHOST/cb",
            "http://localhost?x=1",
        ] {
            assert!(loopback(ok), "{ok}");
        }
        for not in [
            "https://127.0.0.1/cb",
            "HTTP://127.0.0.1/cb",
            "http://example.com/cb",
            "http://127.0.0.2/cb",
            "http://0.0.0.0/cb",
            "http://localhost.evil.com/cb",
            "http://localhost./cb",
            "http://localhost@evil.com/cb",
            "http://evil.com@localhost/cb",
            "http://127.0.0.1:/cb",
            "http://127.0.0.1:0/cb",
            "http://127.0.0.1:65536/cb",
            "http://127.0.0.1:+80/cb",
            "http://127.0.0.1/cb#frag",
            "http://127.0.0.1/c b",
            "http://127.0.0.1\\@evil.com/",
            "http://[::2]/cb",
            "http://[0:0:0:0:0:0:0:1]/cb",
            "cursor://callback",
            "",
        ] {
            assert!(!loopback(not), "{not}");
        }
    }

    fn checked(body: Value) -> Result<Registration, Refusal> {
        check(&serde_json::to_vec(&body).unwrap())
    }

    #[test]
    fn a_public_loopback_client_is_taken_and_echoed_with_its_defaults() {
        let reg = checked(json!({
            "client_name": "Claude Code (mcp)",
            "redirect_uris": ["http://localhost:33418/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "scope": "read write",
            "client_uri": "https://example.com",
        }))
        .unwrap();
        assert_eq!(reg.grant_types, ["authorization_code", "refresh_token"]);
        let out: Value = serde_json::from_slice(&answer(&reg, "dsbx_mcp_x_client", 1_700_000_000)).unwrap();
        assert_eq!(
            out,
            json!({
                "client_id": "dsbx_mcp_x_client",
                "client_id_issued_at": 1_700_000_000u64,
                "redirect_uris": ["http://localhost:33418/callback"],
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
                "token_endpoint_auth_method": "none",
                "client_name": "Claude Code (mcp)",
            }),
            "unknown metadata ignored, nothing else echoed"
        );

        let bare = checked(json!({ "redirect_uris": ["http://127.0.0.1/cb"] })).unwrap();
        assert_eq!((bare.grant_types.as_slice(), bare.client_name.as_deref()), (&["authorization_code".to_string()][..], None));
        let empty = checked(json!({ "redirect_uris": ["http://127.0.0.1/cb"], "grant_types": [] })).unwrap();
        assert_eq!(empty, bare, "no grant types: the RFC's default");
        let out: Value = serde_json::from_slice(&answer(&bare, "c", 1)).unwrap();
        assert!(out.get("client_name").is_none(), "{out}");
        assert_eq!((out["response_types"].clone(), out["token_endpoint_auth_method"].clone()), (json!(["code"]), json!("none")));
    }

    #[test]
    fn anything_but_a_public_loopback_client_is_refused_with_rfc_7591s_error() {
        let base = || json!({ "redirect_uris": ["http://127.0.0.1/cb"] });
        let with = |key: &str, value: Value| {
            let mut v = base();
            v[key] = value;
            v
        };
        let cases: Vec<(Value, &str, &str)> = vec![
            (json!({}), INVALID_REDIRECT_URI, "without `redirect_uris`"),
            (with("redirect_uris", json!([])), INVALID_REDIRECT_URI, "without `redirect_uris`"),
            (with("redirect_uris", json!("http://127.0.0.1/cb")), INVALID_REDIRECT_URI, "`redirect_uris` isn't an array of strings"),
            (with("redirect_uris", json!([1])), INVALID_REDIRECT_URI, "isn't an array of strings"),
            (with("redirect_uris", json!(["http://127.0.0.1/cb", "https://evil.example/cb"])), INVALID_REDIRECT_URI, "redirect `https://evil.example/cb`"),
            (with("grant_types", json!(["authorization_code", "client_credentials"])), INVALID_CLIENT_METADATA, "grant type `client_credentials`"),
            (with("grant_types", json!(["urn:ietf:params:oauth:grant-type:device_code"])), INVALID_CLIENT_METADATA, "grant type"),
            (with("grant_types", json!("authorization_code")), INVALID_CLIENT_METADATA, "`grant_types` isn't an array"),
            (with("grant_types", json!(["refresh_token"])), INVALID_CLIENT_METADATA, "`grant_types` lacks `authorization_code`"),
            (with("response_types", json!(["token"])), INVALID_CLIENT_METADATA, "`response_types` isn't `[\"code\"]`"),
            (with("response_types", json!(["code", "token"])), INVALID_CLIENT_METADATA, "`response_types`"),
            (with("response_types", json!([])), INVALID_CLIENT_METADATA, "`response_types`"),
            (with("token_endpoint_auth_method", json!("client_secret_basic")), INVALID_CLIENT_METADATA, "`client_secret_basic`: only `none`"),
            (with("token_endpoint_auth_method", json!("client_secret_post")), INVALID_CLIENT_METADATA, "gets no secret"),
            (with("token_endpoint_auth_method", json!(null)), INVALID_CLIENT_METADATA, "`null`"),
            (with("client_name", json!(7)), INVALID_CLIENT_METADATA, "`client_name` isn't a string"),
            (json!([]), INVALID_CLIENT_METADATA, "isn't a JSON object"),
        ];
        for (body, error, why) in cases {
            let r = checked(body.clone()).unwrap_err();
            assert_eq!((r.status, r.oauth_error), (400, Some(error)), "{body}");
            assert!(r.reason.contains(why), "{why:?} not in {:?}", r.reason);
        }
        let r = check(br#"{"redirect_uris":["http://127.0.0.1/a"],"redirect_uris":["https://evil.example/"]}"#).unwrap_err();
        assert_eq!(r.oauth_error, Some(INVALID_CLIENT_METADATA), "a key given twice isn't strict JSON: {r:?}");
        assert_eq!(check(b"redirect_uris=x").unwrap_err().oauth_error, Some(INVALID_CLIENT_METADATA));
    }
}
