//! The claims devsandbox ships: one per model provider (`anthropic`,
//! `chatgpt`) and one per hosted MCP server (`mcp:linear`, `mcp:notion`, …)
//! (docs/architecture/credentials/providers.md). Each is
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
    ("mcp:linear", include_str!("builtin/mcp-linear.json")),
    ("mcp:notion", include_str!("builtin/mcp-notion.json")),
    ("mcp:sentry", include_str!("builtin/mcp-sentry.json")),
    ("mcp:cloudflare", include_str!("builtin/mcp-cloudflare.json")),
    ("mcp:intercom", include_str!("builtin/mcp-intercom.json")),
    ("mcp:intercom-eu", include_str!("builtin/mcp-intercom-eu.json")),
    ("mcp:paypal", include_str!("builtin/mcp-paypal.json")),
    ("mcp:stripe", include_str!("builtin/mcp-stripe.json")),
    ("mcp:atlassian", include_str!("builtin/mcp-atlassian.json")),
];

const NATIVE: &[&str] = &[
    "mcp:linear",
    "mcp:notion",
    "mcp:sentry",
    "mcp:cloudflare",
    "mcp:intercom",
    "mcp:intercom-eu",
    "mcp:paypal",
    "mcp:stripe",
    "mcp:atlassian",
];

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
        assert_eq!(native().map(|c| c.kind.as_str()).collect::<Vec<_>>(), ["mcp:linear", "mcp:notion", "mcp:sentry", "mcp:cloudflare", "mcp:intercom", "mcp:intercom-eu", "mcp:paypal", "mcp:stripe", "mcp:atlassian", NATIVE_KIND]);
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
        assert_eq!((b.client_id.as_deref(), b.body), (Some("app_EMoamEEZ73f0CkXaXp7hrann"), claim::Body::Form));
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

    fn sorted(routes: &[claim::Route]) -> Vec<String> {
        let mut out: Vec<String> = routes.iter().map(ToString::to_string).collect();
        out.sort();
        out
    }

    struct McpLogin<'a> {
        upstreams: &'a [(&'a str, &'a [&'a str])],
        at: &'a str,
        resource: &'a str,
        metadata: &'a str,
        revoke: &'a str,
    }

    #[track_caller]
    fn mcp_claim(kind: &str, host: &str, auth: &str, scope: &str, resource: &[&str]) -> &'static Claim {
        let routes = [format!("GET {auth}/authorize"), format!("POST {auth}/register"), format!("POST {auth}/token")];
        let routes: Vec<&str> = routes.iter().map(String::as_str).collect();
        let base = format!("https://{host}");
        let at = format!("{base}{auth}");
        let login = McpLogin {
            upstreams: &[(host, routes.as_slice())],
            at: &at,
            resource: &format!("{base}/mcp"),
            metadata: &format!("{base}/.well-known/oauth-protected-resource/mcp"),
            revoke: &format!("{at}/token"),
        };
        mcp_claim_with(kind, &login, scope, resource)
    }

    #[track_caller]
    fn mcp_claim_with(kind: &str, l: &McpLogin<'_>, scope: &str, resource: &[&str]) -> &'static Claim {
        let c = mcp_resource_claim(kind, l.upstreams[0].0, resource);
        let p = &c.pinned;
        let hosts: Vec<(&str, Vec<String>)> = p.upstreams.iter().map(|u| (u.host.as_str(), sorted(&u.auth_routes))).collect();
        let want: Vec<(&str, Vec<String>)> = l.upstreams.iter().map(|(h, r)| (*h, r.iter().map(ToString::to_string).collect())).collect();
        assert_eq!(hosts, want, "the resource host, then the auth endpoints' host when it is another");
        let at = l.at;
        let browser = claim::Login::Browser {
            client_id: None,
            authorize_url: format!("{at}/authorize"),
            token_url: format!("{at}/token"),
            register_url: Some(format!("{at}/register")),
            scope: Some(scope.into()),
            resource: Some(l.resource.into()),
            metadata: Some(l.metadata.into()),
            broad: false,
        };
        assert!(p.login.contains(&browser), "{:?}", p.login);
        let b = p.brokered.as_ref().expect("an agent's own login is captured");
        assert_eq!((b.client_id.as_deref(), b.register.as_deref()), (None, Some(format!("{at}/register").as_str())), "a client registered per login");
        assert_eq!((&b.authorize[..], b.redirect_uri.as_deref()), (&[format!("{at}/authorize")][..], Some(claim::LOOPBACK)), "the agent's loopback callback");
        assert_eq!((b.token.as_str(), b.revoke.as_deref()), (format!("{at}/token").as_str(), Some(l.revoke)), "RFC 7009 where the server serves it");
        assert_eq!(b.resource.as_deref(), Some(l.resource), "the host login's resource, whichever path the agent calls");
        assert_eq!((b.body, b.refresh_encoding()), (claim::Body::Form, claim::Body::Form));
        assert!(b.account.is_empty() && b.account_claims.is_empty() && b.account_id.is_none() && b.device.is_none(), "an MCP server names no account");
        assert_eq!(b.hold, 300, "as `anthropic`'s: the agent's exchange waits on the home's confirmation");
        assert_eq!(b.endpoint(&format!("{at}/token")), Some(claim::Endpoint::Token));
        c
    }

    #[track_caller]
    fn mcp_resource_claim(kind: &str, host: &str, resource: &[&str]) -> &'static Claim {
        let c = by_kind(kind).unwrap();
        let p = &c.pinned;
        assert_eq!(p.mode, claim::Mode::Intercept);
        assert_eq!(p.upstreams[0].host, host, "the resource host first");
        assert!(p.upstreams.iter().all(|u| !u.auth && !u.private && u.pass.is_empty()), "no host refuses every request: {:?}", p.upstreams);
        assert_eq!(p.inject, [claim::Slot::Header { name: "authorization".into(), format: "Bearer {token}".into() }]);
        assert_eq!(sorted(&p.bare), resource, "a call with no token is injected on every resource route the server serves");
        assert_eq!(p.scopes.keys().collect::<Vec<_>>(), ["mcp"]);
        assert_eq!(sorted(&p.scopes["mcp"].routes), resource);
        assert_eq!(p.other, claim::Other::Deny);
        assert!(p.never.is_empty() && p.websocket.is_empty() && p.check.is_none());
        assert_eq!(p.refusal, Some(claim::Refusal::Mcp {}));
        assert_eq!(p.prefix.as_deref(), Some(format!("dsbx_{}_", kind.replace(':', "_")).as_str()));
        assert!(p.note.as_deref().is_some_and(|n| n.contains("every agent in every sandbox") && n.contains(host)), "{:?}", p.note);
        assert!(
            p.revoke.as_deref().and_then(|r| r.split_once(": ")).is_some_and(|(_, path)| path.contains(" → ")),
            "the provider, then the path in its pages where `run`'s warning sends the user: {:?}",
            p.revoke
        );
        assert_eq!(c.wiring, claim::Wiring::default(), "a built-in holds no wiring");
        c
    }

    #[test]
    fn mcp_linear_injects_on_its_resource_routes_and_takes_a_browser_login_or_an_api_key() {
        let resource = [
            "DELETE /mcp",
            "DELETE /mcp/readonly",
            "GET /mcp",
            "GET /mcp/readonly",
            "POST /mcp",
            "POST /mcp/readonly",
        ];
        let p = &mcp_claim("mcp:linear", "mcp.linear.app", "", "read write", &resource).pinned;
        assert_eq!(p.login.len(), 2);
        assert!(matches!(&p.login[0], claim::Login::Paste { hint: Some(h), create: None } if h.contains("lin_api_")), "{:?}", p.login);
        assert_eq!(p.tokens, None, "`tokens.accept` would refuse the browser login's OAuth token too");
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Linear: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_notion_injects_on_its_resource_routes_and_takes_a_browser_login() {
        let resource = ["DELETE /mcp", "GET /mcp", "GET /sse", "POST /mcp", "POST /sse/message"];
        let p = &mcp_claim("mcp:notion", "mcp.notion.com", "", "default", &resource).pinned;
        assert_eq!(p.login.len(), 1);
        assert_eq!(p.tokens, None);
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Notion: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_sentry_injects_on_its_org_and_project_paths_and_takes_a_browser_login_only() {
        let resource = [
            "DELETE /mcp",
            "DELETE /mcp/{org}",
            "DELETE /mcp/{org}/{project}",
            "GET /mcp",
            "GET /mcp/{org}",
            "GET /mcp/{org}/{project}",
            "POST /mcp",
            "POST /mcp/{org}",
            "POST /mcp/{org}/{project}",
        ];
        let scope = "org:read project:write team:write event:write alerts:write dashboard:read dashboard:write saved_query:read saved_query:write";
        let p = &mcp_claim("mcp:sentry", "mcp.sentry.dev", "/oauth", scope, &resource).pinned;
        assert_eq!(p.login.len(), 1, "Sentry's remote MCP takes OAuth only");
        assert_eq!(p.tokens, None);
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Sentry: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_cloudflare_injects_on_its_one_resource_path_and_takes_a_browser_login_or_an_api_token() {
        let resource = ["DELETE /mcp", "GET /mcp", "POST /mcp"];
        let p = &mcp_claim("mcp:cloudflare", "mcp.cloudflare.com", "", "user:read account:read", &resource).pinned;
        assert_eq!(p.login.len(), 2);
        assert!(
            p.login.iter().any(|l| matches!(l, claim::Login::Paste { hint: Some(h), create: None } if h.contains("Cloudflare API token"))),
            "{:?}",
            p.login
        );
        assert_eq!(p.tokens, None, "`tokens.accept` would refuse the browser login's OAuth token too");
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Cloudflare: ")), "{:?}", p.revoke);
    }

    #[track_caller]
    fn mcp_intercom_claim(kind: &str, host: &str) {
        let resource = ["DELETE /mcp", "GET /mcp", "GET /sse", "POST /mcp", "POST /sse/message"];
        let p = &mcp_claim(kind, host, "", "mcp operator", &resource).pinned;
        assert_eq!(p.login.len(), 2);
        assert!(
            p.login.iter().any(|l| matches!(l, claim::Login::Paste { hint: Some(h), create: None } if h.contains("Intercom access token"))),
            "{:?}",
            p.login
        );
        assert_eq!(p.tokens, None, "`tokens.accept` would refuse the browser login's OAuth token too");
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Intercom: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_intercom_injects_on_its_us_servers_paths_and_takes_a_browser_login_or_an_access_token() {
        mcp_intercom_claim("mcp:intercom", "mcp.intercom.com");
    }

    #[test]
    fn mcp_intercom_eu_is_the_same_claim_on_the_eu_server_its_own_oauth_server() {
        mcp_intercom_claim("mcp:intercom-eu", "mcp.eu.intercom.com");
        let (us, eu) = (by_kind("mcp:intercom").unwrap(), by_kind("mcp:intercom-eu").unwrap());
        assert!(!eu.pinned.prefix.as_deref().unwrap().starts_with(us.pinned.prefix.as_deref().unwrap()), "one phantom prefix never covers the other");
    }

    #[test]
    fn mcp_paypal_injects_on_its_resource_and_sse_paths_and_takes_a_browser_login_only() {
        let resource = ["DELETE /mcp", "GET /mcp", "GET /sse", "POST /mcp", "POST /sse/message"];
        let scope = "openid email https://uri.paypal.com/services/invoicing https://uri.paypal.com/services/reporting/search/read \
                     https://uri.paypal.com/services/paypalattributes https://uri.paypal.com/services/checkout/payment-resources/readwrite \
                     https://uri.paypal.com/services/disputes/read";
        let p = &mcp_claim("mcp:paypal", "mcp.paypal.com", "", scope, &resource).pinned;
        assert_eq!(p.login.len(), 1, "no paste: PayPal's remote-server docs name client credentials, not an access token");
        assert_eq!(p.tokens, None);
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("PayPal: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_stripe_injects_on_its_root_and_logs_in_on_its_auth_server_another_host_that_isnt_an_auth_host() {
        let at = "https://access.stripe.com/mcp/oauth2";
        let auth = ["GET /mcp/oauth2/authorize", "POST /mcp/oauth2/register", "POST /mcp/oauth2/revoke", "POST /mcp/oauth2/token"];
        let login = McpLogin {
            upstreams: &[("mcp.stripe.com", &[]), ("access.stripe.com", &auth)],
            at,
            resource: "https://mcp.stripe.com",
            metadata: "https://mcp.stripe.com/.well-known/oauth-protected-resource",
            revoke: &format!("{at}/revoke"),
        };
        let p = &mcp_claim_with("mcp:stripe", &login, "mcp", &["GET /", "POST /"]).pinned;
        assert_eq!(p.login.len(), 2);
        assert!(
            p.login.iter().any(|l| matches!(l, claim::Login::Paste { hint: Some(h), create: None } if h.contains("Stripe agent API key"))),
            "{:?}",
            p.login
        );
        assert_eq!(p.tokens, None, "`tokens.accept` would refuse the browser login's OAuth token too");
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Stripe: ")), "{:?}", p.revoke);
    }

    #[test]
    fn mcp_atlassian_injects_on_its_v2_path_and_logs_in_on_the_host_only_leaving_atlassians_shared_auth_server_alone() {
        let resource = ["DELETE /v2/mcp", "GET /v2/mcp", "POST /v2/mcp"];
        let p = &mcp_resource_claim("mcp:atlassian", "mcp.atlassian.com", &resource).pinned;
        let hosts: Vec<(&str, usize)> = p.upstreams.iter().map(|u| (u.host.as_str(), u.auth_routes.len())).collect();
        assert_eq!(hosts, [("mcp.atlassian.com", 0)], "auth.atlassian.com serves every Atlassian OAuth app's login: never an upstream");
        assert!(p.brokered.is_none(), "no login started in the sandbox is captured");
        let [claim::Login::Browser { client_id: None, authorize_url, token_url, register_url, scope: Some(scope), resource, metadata, broad: false }] =
            &p.login[..]
        else {
            panic!("a browser login only, no paste: a personal API token is Basic, a service account key needs an org admin: {:?}", p.login)
        };
        assert_eq!(
            (authorize_url.as_str(), token_url.as_str(), register_url.as_deref()),
            (
                "https://auth.atlassian.com/authorize",
                "https://auth.atlassian.com/oauth/token",
                Some("https://auth.atlassian.com/VCeDsk8ZHncYF1g234fKtc4lNipbBhu3/dcr/register")
            )
        );
        assert_eq!(
            (resource.as_deref(), metadata.as_deref()),
            (Some("https://mcp.atlassian.com/v2/mcp"), Some("https://mcp.atlassian.com/.well-known/oauth-protected-resource/v2/mcp"))
        );
        assert_eq!(scope, ATLASSIAN_SCOPES, "the metadata's `scopes_supported`, in order");
        assert_eq!(scope.split(' ').count(), 42);
        assert_eq!(p.tokens, None);
        assert!(p.revoke.as_deref().is_some_and(|r| r.starts_with("Atlassian: ")), "{:?}", p.revoke);
    }

    #[test]
    fn the_mcp_claims_versions_are_pinned() {
        for (kind, version) in [
            ("mcp:linear", "bdaac9d4458fab4df2c26e72f835355827966eca8987f756ebaa80f0533a6d64"),
            ("mcp:notion", "1564796807b00eb40ebe1fe972801fce861be0410b56f325d50e526e606ad484"),
            ("mcp:sentry", "2e6cfaa54c3fd96234d71de7cb57fde9e444f8cf3ad6bbd51ea16c65a51afc6c"),
            ("mcp:cloudflare", "1cd313b64c2716932efae339d16727152475a91b166313b902fd312dfe022e3d"),
            ("mcp:intercom", "7933025a43386e3937fe4c96c0510406bf4c034751645dbf9865e4c0e700008f"),
            ("mcp:intercom-eu", "a8c0ad45b216e30ef936039493c62794494f18fb6060a0aa81f0bd7650479c70"),
            ("mcp:paypal", "3d79d246d105dc95055d80082f39411dc413e8bdf470c1ca5112d2489e58fea1"),
            ("mcp:stripe", "b43f12b585d43cedfeb5f26fa0f4dff21a3d9eb4ec1e0e66ee5cb6e51c6936cd"),
            ("mcp:atlassian", "1e6e6e64509c3a49158d0777ef83f60621fff02aa7423a45a199a7782027cca3"),
        ] {
            assert_eq!(
                by_kind(kind).unwrap().version(),
                version,
                "a change to `{kind}`'s JSON or to the canonical form moves every instance's pinned version: \
                 update this only for a change meant to"
            );
        }
    }

    const ATLASSIAN_SCOPES: &str = "read:me read:account offline_access email read:jira:agent-interface write:jira:agent-interface \
        search:jira:agent-interface delete:jira:agent-interface manage:jira:agent-interface read:confluence:agent-interface \
        write:confluence:agent-interface search:confluence:agent-interface search:rovo:agent-interface search:code:agent-interface \
        read:jsm:agent-interface write:jsm:agent-interface read:all:twg write:all:twg read:goals:agent-interface \
        write:goals:agent-interface read:projects:agent-interface write:projects:agent-interface read:bitbucket:agent-interface \
        write:bitbucket:agent-interface read:loom:agent-interface write:loom:agent-interface read:talent:agent-interface \
        write:talent:agent-interface read:jira-align:agent-interface write:jira-align:agent-interface read:teams:agent-interface \
        write:teams:agent-interface read:artifacts:agent-interface write:artifacts:agent-interface \
        read:capacity-planning:agent-interface write:capacity-planning:agent-interface read:focus:agent-interface \
        write:focus:agent-interface read:assets:agent-interface write:assets:agent-interface read:trello:agent-interface \
        write:trello:agent-interface";

    fn live_metadata_names_the_pinned_endpoints(kind: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
        use crate::broker::upstream::Timeouts;
        use crate::credentials::oauth::{Http, metadata};
        let browser = by_kind(kind).unwrap().pinned.login.iter().find(|l| matches!(l, claim::Login::Browser { .. }));
        let Some(claim::Login::Browser { authorize_url, token_url, register_url, resource: Some(resource), metadata: Some(url), .. }) =
            browser
        else {
            panic!("`{kind}` has a browser login checked against its metadata")
        };
        let http = Http::from_host().unwrap().within(Timeouts { connect: metadata::TIMEOUT, idle: metadata::TIMEOUT });
        let pinned = metadata::Pinned { resource, authorize_url, token_url, register_url: register_url.as_deref() };
        match metadata::verify(&http, url, &pinned) {
            Ok(None) => {}
            Ok(Some(unreadable)) => {
                eprintln!("skipping `{kind}`'s live metadata check: {unreadable}");
                return None;
            }
            Err(metadata::Problem::Unreadable(why)) if why.starts_with("cannot read ") => {
                eprintln!("skipping `{kind}`'s live metadata check: {why}");
                return None;
            }
            Err(problem) => panic!("`{kind}`'s live metadata disagrees with its claim, update it: {problem:?}"),
        }
        let json = |url: &str| -> Option<serde_json::Map<String, serde_json::Value>> {
            let (status, _, body) = http.fetch("GET", url, &[], false).unwrap();
            (status == 200).then(|| serde_json::from_slice(&body).unwrap())
        };
        let protected = json(url).unwrap();
        let issuer = metadata::issuer(&protected, resource).unwrap();
        let (rfc8414, openid) = metadata::lookup_urls(&issuer).unwrap();
        let server = json(&rfc8414).or_else(|| json(&openid)).unwrap();
        let brokered = by_kind(kind).unwrap().pinned.brokered.as_ref();
        if let (Some(b), Some(there)) = (brokered, server.get("revocation_endpoint")) {
            assert_eq!(there.as_str(), b.revoke.as_deref(), "`{kind}`'s `brokered.revoke` is the live `revocation_endpoint` ({rfc8414})");
        }
        Some(protected)
    }

    #[test]
    fn mcp_linears_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:linear");
    }

    #[test]
    fn mcp_notions_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:notion");
    }

    #[test]
    fn mcp_sentrys_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:sentry");
    }

    #[test]
    fn mcp_cloudflares_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:cloudflare");
    }

    #[test]
    fn mcp_intercoms_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:intercom");
    }

    #[test]
    fn mcp_intercom_eus_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:intercom-eu");
    }

    #[test]
    fn mcp_paypals_endpoints_match_the_live_server_when_it_is_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:paypal");
    }

    #[test]
    fn mcp_stripes_endpoints_match_the_live_server_and_its_auth_server_on_another_host_when_reachable() {
        live_metadata_names_the_pinned_endpoints("mcp:stripe");
    }

    #[test]
    fn mcp_atlassians_endpoints_match_the_live_server_and_its_auth_server_on_another_host_when_reachable() {
        let Some(protected) = live_metadata_names_the_pinned_endpoints("mcp:atlassian") else { return };
        let live: Vec<&str> = protected["scopes_supported"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        assert_eq!(live.join(" "), ATLASSIAN_SCOPES, "`mcp:atlassian`'s `scope` is the live `scopes_supported`, in order");
    }
}
