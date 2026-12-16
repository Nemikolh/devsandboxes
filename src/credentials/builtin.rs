//! The provider claims devsandbox ships (`anthropic`, `chatgpt`), one per provider,
//! for model access (docs/architecture/credentials/providers.md). Each is
//! a JSON file under `builtin/` in exactly the format of a feature's
//! `customizations.devsandbox.credentials.<kind>`, parsed once by
//! `claim::parse_builtin`, so it obeys every rule a feature's claim does,
//! but holds no wiring: its `phantom` names only the prefix, which is
//! pinned. A feature naming the kind wires it (`claim::parse`). A
//! built-in that fails to parse is absent (`by_kind` answers `None`), never
//! a panic: `tests::every_builtin_parses` keeps that from shipping.
//!
//! [`NATIVE`] lists the built-ins `run` wires itself, with no feature
//! (docs/architecture/credentials/decisions.md, *Native claims*); test
//! builds add one test-only kind to both lists.

use std::sync::LazyLock;

use anyhow::{Context, Result};

use super::claim::{self, Claim};

const SOURCES: &[(&str, &str)] = &[
    ("anthropic", include_str!("builtin/anthropic.json")),
    ("chatgpt", include_str!("builtin/chatgpt.json")),
];

const NATIVE: &[&str] = &[];

#[cfg(not(test))]
const TEST_SOURCES: &[(&str, &str)] = &[];

#[cfg(test)]
const TEST_SOURCES: &[(&str, &str)] = &[(tests::NATIVE_KIND, tests::NATIVE_JSON)];

#[cfg(not(test))]
const TEST_NATIVE: &[&str] = &[];

#[cfg(test)]
const TEST_NATIVE: &[&str] = &[tests::NATIVE_KIND];

fn sources() -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    SOURCES.iter().chain(TEST_SOURCES)
}

fn native_kinds() -> impl Iterator<Item = &'static &'static str> {
    NATIVE.iter().chain(TEST_NATIVE)
}

static CLAIMS: LazyLock<Vec<Claim>> = LazyLock::new(|| parsed().into_iter().filter_map(Result::ok).collect());

fn parsed() -> Vec<Result<Claim>> {
    sources()
        .map(|(kind, src)| {
            let value: serde_json::Value = serde_json::from_str(src).with_context(|| format!("built-in `{kind}` isn't JSON"))?;
            claim::parse_builtin(kind, &value).with_context(|| format!("built-in claim `{kind}`"))
        })
        .collect()
}

pub fn all() -> &'static [Claim] {
    &CLAIMS
}

pub fn by_kind(kind: &str) -> Option<&'static Claim> {
    all().iter().find(|c| c.kind == kind)
}

pub fn is_builtin(kind: &str) -> bool {
    sources().any(|(k, _)| *k == kind)
}

pub fn native() -> impl Iterator<Item = &'static Claim> {
    native_kinds().filter_map(|kind| by_kind(kind))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const NATIVE_KIND: &str = "native-test";

    pub(crate) const NATIVE_JSON: &str = r#"{
        "upstreams": ["native.example.com"],
        "mode": "intercept",
        "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
        "login": [{ "method": "paste" }],
        "scopes": { "mcp": ["POST /mcp", "GET /mcp", "DELETE /mcp"] },
        "bare": ["POST /mcp", "GET /mcp", "DELETE /mcp"],
        "other": "deny"
    }"#;

    pub(crate) fn native_claim() -> Claim {
        by_kind(NATIVE_KIND).unwrap().clone()
    }

    #[test]
    fn every_builtin_parses() {
        for c in parsed() {
            if let Err(e) = c {
                panic!("{e:#}");
            }
        }
        assert_eq!(all().len(), SOURCES.len() + TEST_SOURCES.len());
        for (kind, _) in SOURCES.iter().chain(TEST_SOURCES) {
            assert_eq!(by_kind(kind).map(|c| c.kind.as_str()), Some(*kind));
            assert!(is_builtin(kind));
        }
        assert!(by_kind("github").is_none() && !is_builtin("github"));
        for kind in NATIVE {
            assert!(SOURCES.iter().any(|(k, _)| k == kind), "native `{kind}` is a shipped built-in");
        }
        assert_eq!(native().count(), NATIVE.len() + TEST_NATIVE.len(), "every native kind is a built-in that parses");
        let n = native_claim();
        assert_eq!(native().map(|c| c.kind.as_str()).collect::<Vec<_>>(), [NATIVE_KIND]);
        assert_eq!((n.pinned.mode, n.pinned.upstreams[0].host.as_str()), (claim::Mode::Intercept, "native.example.com"));
        assert_eq!(n.pinned.bare.len(), 3);
        assert_eq!(n.wiring, claim::Wiring::default(), "a built-in holds no wiring");
    }

    #[test]
    fn anthropic_is_an_oauth_intercept_claim_that_denies_by_default() {
        let c = by_kind("anthropic").unwrap();
        let p = &c.pinned;
        assert_eq!(p.mode, claim::Mode::Intercept);
        let hosts: Vec<(&str, bool)> = p.upstreams.iter().map(|u| (u.host.as_str(), u.auth)).collect();
        assert_eq!(
            hosts,
            [("api.anthropic.com", false), ("platform.claude.com", true), ("claude.com", true), ("claude.ai", true)]
        );
        assert_eq!(p.inject, [claim::Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }]);
        assert_eq!(p.refusal, Some(claim::Refusal::Anthropic {}));
        assert_eq!(p.other, claim::Other::Deny);
        assert_eq!(p.tokens.as_ref().map(|t| t.accept.clone()), Some(vec!["sk-ant-oat".to_string()]));
        assert!(matches!(&p.login[..], [claim::Login::Paste { hint: Some(h), create: None }] if h.contains("claude setup-token")));
        assert_eq!(p.never, [claim::Route::parse("POST /api/oauth/claude_cli/create_api_key").unwrap()]);
        assert!(p.websocket.is_empty(), "Claude Code streams over SSE");
        assert!(p.upstreams.iter().all(|u| !u.private));
        let passes: Vec<(&str, String)> =
            p.upstreams.iter().flat_map(|u| u.pass.iter().map(move |r| (u.host.as_str(), r.to_string()))).collect();
        assert_eq!(passes, [("platform.claude.com", "GET /v1/oauth/hello".to_string())], "only the first-start probe");
        assert!(p.prefix.as_deref().is_some_and(|x| x.starts_with("sk-ant-oat")), "Claude Code reads OAuth mode from it");
        assert_eq!(c.wiring, claim::Wiring::default(), "a built-in holds no wiring");
    }

    #[test]
    fn anthropics_version_is_pinned() {
        assert_eq!(
            by_kind("anthropic").unwrap().version(),
            "13d9fd5a19a273a5406f643e645dbbad30a57aa033e789d193a6f00274a3e9da",
            "a change to anthropic.json or to the canonical form moves every instance's pinned version: \
             update this only for a change meant to"
        );
    }

    #[test]
    fn chatgpt_is_an_oauth_intercept_claim_that_denies_by_default() {
        let c = by_kind("chatgpt").unwrap();
        let p = &c.pinned;
        assert_eq!(p.mode, claim::Mode::Intercept);
        let hosts: Vec<(&str, bool)> = p.upstreams.iter().map(|u| (u.host.as_str(), u.auth)).collect();
        assert_eq!(hosts, [("chatgpt.com", false), ("auth.openai.com", true)]);
        assert!(p.upstreams.iter().all(|u| !u.private && u.pass.is_empty()), "Codex makes no probe there");
        assert_eq!(p.inject, [claim::Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }]);
        assert_eq!(p.refusal, Some(claim::Refusal::Json { field: "error.message".into() }), "Codex prints `error.message`");
        assert_eq!(p.other, claim::Other::Deny);
        assert_eq!(p.tokens, None, "nothing is pasted");
        assert_eq!(p.login, [claim::Login::OpenaiDevice { page: "https://auth.openai.com/codex/device".into() }], "the page Codex prints");
        let never: Vec<String> = p.never.iter().map(ToString::to_string).collect();
        assert!(never.contains(&"POST /backend-api/accounts/switch-workspace-token".to_string()), "{never:?}");
        assert_eq!(p.websocket, [claim::Route::parse("GET /backend-api/codex/responses").unwrap()], "Codex's turns go over its WebSocket");
        let b = p.brokered.as_ref().expect("Codex's device login is brokered");
        assert!(b.authorize.is_empty() && b.redirect_uri.is_none(), "its browser login isn't");
        assert_eq!((b.client_id.as_str(), b.body), ("app_EMoamEEZ73f0CkXaXp7hrann", claim::Body::Form));
        assert_eq!(b.refresh_encoding(), claim::Body::Json, "Codex refreshes in JSON, renewed the same way");
        assert_eq!(b.token, "https://auth.openai.com/oauth/token");
        let d = b.device.as_ref().unwrap();
        assert_eq!(
            (d.usercode.as_str(), d.poll.as_str(), d.redirect_uri.as_str()),
            (
                "https://auth.openai.com/api/accounts/deviceauth/usercode",
                "https://auth.openai.com/api/accounts/deviceauth/token",
                "https://auth.openai.com/deviceauth/callback"
            )
        );
        assert!(b.account.is_empty());
        assert_eq!(b.account_claims, [vec!["email".to_string()], vec!["https://api.openai.com/auth".into(), "chatgpt_account_id".into()]]);
        assert_eq!(b.hold, 300, "past Codex's exchange, which has no response timeout");
        assert!(p.browser_refused.as_ref().is_some_and(|r| r.hint.contains("codex login --device-auth")));
        assert_eq!(p.prefix.as_deref(), Some("dsbx_chatgpt_"));
        assert_eq!(c.wiring, claim::Wiring::default(), "a built-in holds no wiring");
        assert_ne!(c.version(), by_kind("anthropic").unwrap().version());
    }
}
