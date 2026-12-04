//! The provider claims devsandbox ships (`anthropic`), one per provider,
//! for model access (docs/architecture/credentials/providers.md). Each is
//! a JSON file under `builtin/` in exactly the format of a feature's
//! `customizations.devsandbox.credentials.<kind>`, parsed once by
//! `claim::parse_builtin`, so it obeys every rule a feature's claim does,
//! but holds no wiring: its `phantom` names only the prefix, which is
//! pinned. A feature naming the kind wires it (`claim::parse`). A
//! built-in that fails to parse is absent (`by_kind` answers `None`), never
//! a panic: `tests::every_builtin_parses` keeps that from shipping.

use std::sync::LazyLock;

use anyhow::{Context, Result};

use super::claim::{self, Claim};

const SOURCES: &[(&str, &str)] = &[("anthropic", include_str!("builtin/anthropic.json"))];

static CLAIMS: LazyLock<Vec<Claim>> = LazyLock::new(|| parsed().into_iter().filter_map(Result::ok).collect());

fn parsed() -> Vec<Result<Claim>> {
    SOURCES
        .iter()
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
    SOURCES.iter().any(|(k, _)| *k == kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_builtin_parses() {
        for c in parsed() {
            if let Err(e) = c {
                panic!("{e:#}");
            }
        }
        assert_eq!(all().len(), SOURCES.len());
        for (kind, _) in SOURCES {
            assert_eq!(by_kind(kind).map(|c| c.kind.as_str()), Some(*kind));
            assert!(is_builtin(kind));
        }
        assert!(by_kind("github").is_none() && !is_builtin("github"));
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
        assert!(p.upstreams.iter().all(|u| !u.private));
        let passes: Vec<(&str, String)> =
            p.upstreams.iter().flat_map(|u| u.pass.iter().map(move |r| (u.host.as_str(), r.to_string()))).collect();
        assert_eq!(passes, [("platform.claude.com", "GET /v1/oauth/hello".to_string())], "only the first-start probe");
        assert!(p.prefix.as_deref().is_some_and(|x| x.starts_with("sk-ant-oat")), "Claude Code reads OAuth mode from it");
        assert_eq!(c.wiring, claim::Wiring::default(), "a built-in holds no wiring");
    }
}
