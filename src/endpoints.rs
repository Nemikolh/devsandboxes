//! Instance endpoints: a feature's `customizations.devsandbox.endpoints`
//! (a name and the in-container socket a client reaches through the
//! daemon), recorded per instance at `run`
//! (docs/architecture/instances/images-and-features.md).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_NAME: usize = 63;

/// One declared endpoint, validated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub name: String,
    /// The in-container socket: absolute, without `..`.
    pub socket: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEndpoint {
    socket: String,
}

/// Who an endpoint stream is for. devsandbox writes its [`Caller::line`]
/// before any of the client's bytes, so the endpoint's server can trust it.
#[cfg_attr(not(unix), allow(dead_code))] // only the daemon (unix) opens endpoints
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// The user: a local client of their own daemon.
    User,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl Caller {
    /// The stream's first line, `{"caller":"user"}\n`.
    pub fn line(self) -> String {
        let caller = match self {
            Caller::User => "user",
        };
        format!("{}\n", serde_json::json!({ "caller": caller }))
    }
}

/// `[a-z0-9][a-z0-9-]*`, at most 63 bytes.
pub fn check_name(name: &str) -> Result<()> {
    let lower_alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let ok = name.len() <= MAX_NAME
        && name.bytes().next().is_some_and(lower_alnum)
        && name.bytes().all(|b| lower_alnum(b) || b == b'-');
    if !ok {
        bail!(
            "endpoint name `{}`: lowercase letters, digits and `-`, starting with a letter or digit, at most {MAX_NAME}",
            name.escape_debug()
        );
    }
    Ok(())
}

fn check_socket(socket: &str) -> Result<()> {
    if !socket.starts_with('/') || socket.contains('\0') || socket.split('/').any(|seg| seg == "..") {
        bail!("`socket`: `{}` must be an absolute path without `..`", socket.escape_debug());
    }
    Ok(())
}

/// The feature's `customizations.devsandbox.endpoints`, in name order.
/// `feature` names it in errors.
pub fn from_customizations(feature: &str, customizations: Option<&Value>) -> Result<Vec<Endpoint>> {
    let endpoints = match customizations.and_then(|c| c.pointer("/devsandbox/endpoints")) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(endpoints) => endpoints,
    };
    let Some(map) = endpoints.as_object() else {
        bail!("feature `{feature}`: `customizations.devsandbox.endpoints` must be an object");
    };
    let mut parsed: Vec<Endpoint> = map
        .iter()
        .map(|(name, value)| {
            parse(name, value).with_context(|| format!("feature `{feature}`: endpoint `{}`", name.escape_debug()))
        })
        .collect::<Result<_>>()?;
    parsed.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(parsed)
}

fn parse(name: &str, value: &Value) -> Result<Endpoint> {
    check_name(name)?;
    let raw: RawEndpoint = serde_json::from_value(value.clone())?;
    check_socket(&raw.socket)?;
    Ok(Endpoint { name: name.to_string(), socket: raw.socket })
}

/// An instance's endpoints from its enabled features' (`(feature ref,
/// endpoints)` in config order): one name declared by two features fails,
/// naming both.
pub fn collect<'a>(features: impl IntoIterator<Item = (&'a str, &'a [Endpoint])>) -> Result<Vec<Endpoint>> {
    let mut seen: Vec<(&str, &Endpoint)> = Vec::new();
    for (feature, endpoints) in features {
        for endpoint in endpoints {
            if let Some((other, _)) = seen.iter().find(|(_, e)| e.name == endpoint.name) {
                bail!("endpoint `{}` is declared by both feature `{other}` and feature `{feature}`", endpoint.name);
            }
            seen.push((feature, endpoint));
        }
    }
    let mut all: Vec<Endpoint> = seen.into_iter().map(|(_, e)| e.clone()).collect();
    all.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_json(v: Value) -> Result<Vec<Endpoint>> {
        from_customizations("ghcr.io/x/zidane", Some(&v))
    }

    fn ep(name: &str, socket: &str) -> Endpoint {
        Endpoint { name: name.into(), socket: socket.into() }
    }

    #[test]
    fn valid_endpoints_parse_in_name_order() {
        let got = parse_json(json!({"devsandbox": {"endpoints": {
            "zidane": {"socket": "/run/zidane/agent.sock"},
            "a-1": {"socket": "/tmp/a.sock"},
        }}}))
        .unwrap();
        assert_eq!(got, vec![ep("a-1", "/tmp/a.sock"), ep("zidane", "/run/zidane/agent.sock")]);
    }

    #[test]
    fn absent_endpoints_are_empty() {
        assert!(from_customizations("f", None).unwrap().is_empty());
        assert!(parse_json(json!({"vscode": {}})).unwrap().is_empty());
        assert!(parse_json(json!({"devsandbox": {"updates": []}})).unwrap().is_empty());
        assert!(parse_json(json!({"devsandbox": {"endpoints": null}})).unwrap().is_empty());
    }

    #[test]
    fn bad_declarations_are_refused() {
        let err = |endpoints: Value| {
            format!("{:#}", parse_json(json!({"devsandbox": {"endpoints": endpoints}})).unwrap_err())
        };
        let msg = err(json!({"Zidane": {"socket": "/s"}}));
        assert!(msg.contains("feature `ghcr.io/x/zidane`: endpoint `Zidane`") && msg.contains("lowercase"), "{msg}");
        assert!(err(json!({"-a": {"socket": "/s"}})).contains("lowercase"));
        assert!(err(json!({"": {"socket": "/s"}})).contains("lowercase"));
        assert!(err(json!({ "a".repeat(64): {"socket": "/s"} })).contains("at most 63"));
        assert!(parse_json(json!({"devsandbox": {"endpoints": { "a".repeat(63): {"socket": "/s"} }}})).is_ok());
        assert!(err(json!({"a": {"socket": "run/a.sock"}})).contains("absolute"));
        assert!(err(json!({"a": {"socket": "/run/../etc/a.sock"}})).contains("without `..`"));
        assert!(err(json!({"a": {"socket": "/run/a\u{0}.sock"}})).contains("absolute"));
        assert!(err(json!({"a": {"socket": "/s", "port": 1}})).contains("unknown field `port`"));
        assert!(err(json!({"a": {}})).contains("missing field `socket`"));
        assert!(err(json!(["a"])).contains("must be an object"));
    }

    #[test]
    fn the_user_callers_line_is_one_json_line() {
        assert_eq!(Caller::User.line(), "{\"caller\":\"user\"}\n");
    }

    #[test]
    fn one_name_from_two_features_fails_naming_both() {
        let a = [ep("zidane", "/a.sock")];
        let b = [ep("other", "/o.sock"), ep("zidane", "/b.sock")];
        let msg = format!("{:#}", collect([("feat-a", &a[..]), ("feat-b", &b[..])]).unwrap_err());
        assert!(msg.contains("`zidane`") && msg.contains("`feat-a`") && msg.contains("`feat-b`"), "{msg}");

        let c = [ep("other", "/o.sock")];
        let got = collect([("feat-a", &a[..]), ("feat-c", &c[..])]).unwrap();
        assert_eq!(got, vec![ep("other", "/o.sock"), ep("zidane", "/a.sock")]);
    }
}
