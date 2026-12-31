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
#[cfg(unix)]
pub mod host_logins;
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

pub const ON_HOST_KINDS: [&str; 3] = ["github", "anthropic", "chatgpt"];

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

#[cfg_attr(not(unix), allow(dead_code, reason = "only the home's files (unix) key secrets"))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SecretKey {
    pub name: String,
    pub profile: Option<String>,
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the home's files (unix) key secrets"))]
impl SecretKey {
    pub fn shared(name: &str) -> SecretKey {
        SecretKey { name: name.to_string(), profile: None }
    }

    pub fn of_profile(name: &str, profile: &str) -> SecretKey {
        SecretKey { name: name.to_string(), profile: Some(profile.to_string()) }
    }

    pub fn parse(key: &str) -> Result<SecretKey> {
        let (name, profile) = match key.split_once('@') {
            Some((name, profile)) => (name, Some(profile)),
            None => (key, None),
        };
        check_name(name)?;
        if let Some(p) = profile {
            crate::config::check_profile_name(p)?;
        }
        Ok(SecretKey { name: name.to_string(), profile: profile.map(str::to_string) })
    }
}

impl std::fmt::Display for SecretKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.profile {
            Some(p) => write!(f, "{}@{p}", self.name),
            None => f.write_str(&self.name),
        }
    }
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
    fn secret_keys_parse_at_the_at_and_display_back() {
        for (text, name, profile) in [
            ("anthropic", "anthropic", None),
            ("anthropic@personal", "anthropic", Some("personal")),
            ("mcp:linear@w.o-r_k", "mcp:linear", Some("w.o-r_k")),
        ] {
            let key = SecretKey::parse(text).unwrap();
            assert_eq!((key.name.as_str(), key.profile.as_deref()), (name, profile), "{text}");
            assert_eq!(key.to_string(), text);
        }
        assert_eq!(SecretKey::shared("gh"), SecretKey::parse("gh").unwrap());
        assert_eq!(SecretKey::of_profile("gh", "work").to_string(), "gh@work");
        for (bad, wants) in [
            ("Gh@work", "credential name `Gh`"),
            ("@work", "credential name ``"),
            ("gh@", "profile name ``"),
            ("gh@Work", "profile name `Work`"),
            ("gh@work@home", "profile name `work@home`"),
        ] {
            let err = format!("{:#}", SecretKey::parse(bad).unwrap_err());
            assert!(err.contains(wants), "{bad}: {err}");
        }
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
