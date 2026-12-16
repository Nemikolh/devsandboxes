//! Platform-neutral, but for the home's files ([`home`], [`store`],
//! [`ca`], [`answers`], [`open_asks`], [`replaced`]), which take `serve::locked_file`'s
//! unix write discipline, and the logins that fill them ([`oauth`]), which
//! open URLs as `open` does.

#[cfg(unix)]
pub mod answers;
pub mod builtin;
#[cfg(unix)]
pub mod ca;
pub mod claim;
pub mod fence;
pub mod git;
#[cfg(unix)]
pub mod home;
pub mod instance;
pub mod jwt;
#[cfg(unix)]
pub mod oauth;
#[cfg(unix)]
pub mod open_asks;
#[cfg(unix)]
pub mod replaced;
pub mod review;
#[cfg(unix)]
pub mod store;
#[cfg(unix)]
pub mod tokens;
#[cfg(unix)]
pub mod trust;

use anyhow::{Result, bail};

const MAX_NAME: usize = 64;

pub fn check_name(name: &str) -> Result<()> {
    let part = name.strip_prefix(claim::MCP_NAMESPACE).unwrap_or(name);
    if name.len() > MAX_NAME
        || !part.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        || !part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
    {
        bail!(
            "credential name `{name}`: lowercase letters, digits, `_` and `-`, starting with a letter or digit, \
             optionally after `{}`, at most {MAX_NAME} bytes",
            claim::MCP_NAMESPACE
        );
    }
    Ok(())
}

pub fn check_name_of(name: &str, kind: &str) -> Result<()> {
    let ns = claim::MCP_NAMESPACE;
    if name.starts_with(ns) && !kind.starts_with(ns) {
        bail!("credential `{name}`: a name in the `{ns}` namespace is for an `{ns}` kind, not `{kind}`");
    }
    Ok(())
}

pub fn toml_key(key: &str) -> String {
    if !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        return key.to_string();
    }
    let mut out = String::from("\"");
    for c in key.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_mcp_name_is_of_an_mcp_kind() {
        for (name, kind) in [("mcp:linear", "mcp:linear"), ("mcp:work", "mcp:notion"), ("linear-acme", "mcp:linear"), ("s", "sentry")] {
            check_name_of(name, kind).unwrap();
        }
        let e = format!("{:#}", check_name_of("mcp:work", "sentry").unwrap_err());
        assert!(e.contains("credential `mcp:work`: a name in the `mcp:` namespace is for an `mcp:` kind, not `sentry`"), "{e}");
    }

    #[test]
    fn toml_keys_are_bare_when_they_can_be() {
        for (key, want) in [
            ("sentry-work", "sentry-work"),
            ("a_B9", "a_B9"),
            ("mcp:linear", "\"mcp:linear\""),
            ("", "\"\""),
            ("a b", "\"a b\""),
            ("a\"\\\n", "\"a\\\"\\\\\\u000A\""),
        ] {
            assert_eq!(toml_key(key), want, "{key:?}");
        }
        let doc = format!("[{}]\nx = 1\n", toml_key("mcp:li\"n\\e\n"));
        let parsed: toml::Table = toml::from_str(&doc).unwrap();
        assert!(parsed.contains_key("mcp:li\"n\\e\n"), "{doc}");
    }

    #[test]
    fn names() {
        for good in ["sentry-work", "github", "0", "a_b", "mcp:linear", "mcp:linear-work", "mcp:0_a"] {
            check_name(good).unwrap();
        }
        let long_mcp = format!("mcp:{}", "x".repeat(61));
        let bad_mcp = ["mcp:", "mcp:Linear", "mcp:-x", "foo:bar", "mcp:a:b", ":x", "mcp:mcp:x", &long_mcp];
        for bad in ["", "Sentry", "-x", "_x", "a.b", "a b", "a/b", &"x".repeat(65)].into_iter().chain(bad_mcp) {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }
}
