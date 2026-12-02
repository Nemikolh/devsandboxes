//! Instance endpoints: a feature's `customizations.devsandbox.endpoints`
//! (a name and the in-container socket, or the command spawned per stream,
//! a client reaches through the daemon), recorded per instance at `run`
//! (docs/architecture/instances/images-and-features.md).
//!
//! On a socket endpoint devsandbox writes [`Caller::line`] before any of the
//! client's bytes, so the endpoint's server can trust who the stream is for,
//! unless the endpoint declares `"caller": "none"` ([`CallerLine::None`], for
//! a server whose protocol owns the first bytes, e.g. a WebSocket upgrade).
//! A command endpoint gets [`Caller::word`] in its `DEVSANDBOX_CALLER`
//! instead, so it takes no `caller` key. Names are `[a-z0-9][a-z0-9-]*`, at
//! most 63 bytes; sockets are absolute without `..`; commands follow
//! `devsbd::endpoint::check_command`. Two features declaring one name is an
//! error naming both.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_NAME: usize = 63;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub name: String,
    #[serde(flatten)]
    pub via: Via,
    #[serde(default, skip_serializing_if = "CallerLine::is_line")]
    pub caller: CallerLine,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Socket(String),
    Command(Vec<String>),
}

impl Endpoint {
    #[cfg_attr(not(unix), allow(dead_code, reason = "only the unix daemon writes the caller line"))]
    pub fn writes_caller_line(&self) -> bool {
        matches!(self.via, Via::Socket(_)) && self.caller == CallerLine::Line
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallerLine {
    #[default]
    Line,
    None,
}

impl CallerLine {
    fn is_line(&self) -> bool {
        *self == CallerLine::Line
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEndpoint {
    socket: Option<String>,
    command: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present")]
    caller: Option<CallerLine>,
}

fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<CallerLine>, D::Error> {
    CallerLine::deserialize(d).map(Some)
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the daemon (unix) opens endpoints"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    User,
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the unix daemon writes the caller line"))]
impl Caller {
    pub fn word(self) -> &'static str {
        match self {
            Caller::User => "user",
        }
    }

    pub fn line(self) -> String {
        format!("{}\n", serde_json::json!({ "caller": self.word() }))
    }
}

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
    let via = match (raw.socket, raw.command) {
        (Some(_), Some(_)) => bail!("`socket` and `command` are exclusive: declare one"),
        (None, None) => bail!("needs a `socket` or a `command`"),
        (Some(socket), None) => {
            check_socket(&socket)?;
            Via::Socket(socket)
        }
        (None, Some(command)) => {
            if raw.caller.is_some() {
                bail!("`caller` is for socket endpoints: a command gets its caller in `DEVSANDBOX_CALLER`");
            }
            crate::devsbd::endpoint::check_command(&command).map_err(anyhow::Error::msg)?;
            Via::Command(command)
        }
    };
    Ok(Endpoint { name: name.to_string(), via, caller: raw.caller.unwrap_or_default() })
}

#[cfg_attr(not(unix), allow(dead_code, reason = "endpoints are opened on unix only"))]
pub fn find<'a>(endpoints: &'a [Endpoint], instance: &str, name: &str) -> std::result::Result<&'a Endpoint, String> {
    if let Some(found) = endpoints.iter().find(|e| e.name == name) {
        return Ok(found);
    }
    let declared = match endpoints {
        [] => "it declares none".to_string(),
        all => format!("it declares {}", all.iter().map(|e| format!("`{}`", e.name)).collect::<Vec<_>>().join(", ")),
    };
    Err(format!("`{instance}` has no endpoint `{}`: {declared}", name.escape_debug()))
}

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
        Endpoint { name: name.into(), via: Via::Socket(socket.into()), caller: CallerLine::Line }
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
    fn the_caller_line_is_on_unless_declared_none() {
        let got = parse_json(json!({"devsandbox": {"endpoints": {
            "codex": {"socket": "/run/codex.sock", "caller": "none"},
            "zidane": {"socket": "/run/zidane.sock", "caller": "line"},
        }}}))
        .unwrap();
        let codex = Endpoint { caller: CallerLine::None, ..ep("codex", "/run/codex.sock") };
        assert_eq!(got, vec![codex, ep("zidane", "/run/zidane.sock")]);
    }

    #[test]
    fn a_command_endpoint_parses_and_writes_no_caller_line() {
        let got = parse_json(json!({"devsandbox": {"endpoints": {
            "agent": {"command": ["/usr/local/bin/claude", "-p", "--input-format", "stream-json"]},
        }}}))
        .unwrap();
        let argv = ["/usr/local/bin/claude", "-p", "--input-format", "stream-json"].map(String::from).to_vec();
        assert_eq!(got, vec![Endpoint { name: "agent".into(), via: Via::Command(argv), caller: CallerLine::Line }]);
        assert!(!got[0].writes_caller_line());
        assert!(ep("z", "/z.sock").writes_caller_line());
        assert!(!Endpoint { caller: CallerLine::None, ..ep("z", "/z.sock") }.writes_caller_line());
    }

    #[test]
    fn bad_command_endpoints_are_refused() {
        let err = |endpoint: Value| {
            format!("{:#}", parse_json(json!({"devsandbox": {"endpoints": {"a": endpoint}}})).unwrap_err())
        };
        assert!(err(json!({"socket": "/s", "command": ["/b"]})).contains("exclusive"));
        assert!(err(json!({})).contains("needs a `socket` or a `command`"));
        assert!(err(json!({"command": []})).contains("empty"));
        assert!(err(json!({"command": ["claude", "-p"]})).contains("absolute"));
        assert!(err(json!({"command": ["/b", "a\u{0}b"]})).contains("NUL"));
        assert!(err(json!({"command": "/b"})).contains("invalid type"));
        assert!(err(json!({"command": ["/b", 1]})).contains("invalid type"));
        assert!(err(json!({"command": ["/b"], "caller": "none"})).contains("`DEVSANDBOX_CALLER`"));
        assert!(err(json!({"command": ["/b"], "caller": "line"})).contains("`caller` is for socket endpoints"));
        let many: Vec<String> = std::iter::repeat_n("/b".to_string(), 65).collect();
        assert!(err(json!({"command": many})).contains("at most 64"));
        assert!(err(json!({"command": ["/b", "x".repeat(4097)]})).contains("longer than 4096"));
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
        assert!(err(json!({"a": {}})).contains("needs a `socket`"));
        assert!(err(json!({"a": {"socket": "/s", "caller": "user"}})).contains("unknown variant `user`"));
        assert!(err(json!({"a": {"socket": "/s", "caller": false}})).contains("invalid type"));
        assert!(err(json!({"a": {"socket": "/s", "caller": null}})).contains("invalid type"));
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
