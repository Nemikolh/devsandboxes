//! One line of a runtime's container event stream ([`super::Backend::events_argv`])
//! and whether it can change what the daemon's container poll would list.
//!
//! Docker (`--format {{json .}}`) says `Action` and `Actor.Attributes.name`;
//! podman (`--format json`) says `Status` and `Name`. Both are accepted.
//!
//! `relevant` is a whitelist of the actions that change a container's
//! existence, name or running state (docker says `die`/`destroy`, podman
//! `died`/`remove`), not a blacklist of noise: the daemon's own bridges `exec`
//! into containers and every exec emits events (`exec_create`, `exec_die`,
//! podman `exec`, `exec_died`), so accepting them would make each poll wake
//! the next one. Health checks, `attach` and `top` change nothing either.

use serde::Deserialize;

use super::NAME_PREFIX;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub action: String,
}

#[derive(Debug, Deserialize)]
struct Line {
    #[serde(rename = "Type", default)]
    kind: Option<String>,
    #[serde(rename = "Action", default)]
    action: Option<String>,
    #[serde(rename = "Actor", default)]
    actor: Option<Actor>,
    #[serde(rename = "Status", default)]
    status: Option<String>,
    #[serde(rename = "Name", default)]
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Actor {
    #[serde(rename = "Attributes", default)]
    attributes: Option<std::collections::BTreeMap<String, serde_json::Value>>,
}

pub fn parse(line: &str) -> Option<Event> {
    let line: Line = serde_json::from_str(line.trim()).ok()?;
    if line.kind.as_deref().is_some_and(|k| k != "container") {
        return None;
    }
    let docker_name = || {
        line.actor.as_ref()?.attributes.as_ref()?.get("name")?.as_str().map(str::to_string)
    };
    let name = docker_name().or(line.name.clone()).filter(|n| !n.is_empty())?;
    let action = line.action.clone().or(line.status.clone()).filter(|a| !a.is_empty())?;
    Some(Event { name, action })
}

const RELEVANT: &[&str] = &[
    "create", "start", "restart", "die", "died", "stop", "kill", "destroy", "remove", "rename", "pause", "unpause",
];

pub fn relevant(e: &Event) -> bool {
    e.name.starts_with(NAME_PREFIX) && RELEVANT.contains(&e.action.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docker(action: &str, name: &str) -> String {
        format!(
            r#"{{"status":"{action}","id":"d04ae961","from":"alpine:3.20","Type":"container","Action":"{action}","Actor":{{"ID":"d04ae961475bf93f","Attributes":{{"execDuration":"0","exitCode":"0","image":"alpine:3.20","name":"{name}"}}}},"scope":"local","time":1792236569,"timeNano":1792236569481842333}}"#
        )
    }

    fn podman(status: &str, name: &str) -> String {
        format!(
            r#"{{"ID":"7f3c0b1e9a2d","Image":"docker.io/library/alpine:3.20","Name":"{name}","Status":"{status}","Time":"2026-10-17T10:12:03.123456789+02:00","Type":"container","Attributes":{{"image":"docker.io/library/alpine:3.20","name":"{name}"}}}}"#
        )
    }

    fn accepted(line: &str) -> bool {
        parse(line).is_some_and(|e| relevant(&e))
    }

    #[test]
    fn docker_lines_parse() {
        let e = parse(&docker("die", "devsandbox-web")).unwrap();
        assert_eq!(e, Event { name: "devsandbox-web".into(), action: "die".into() });
        let modern = r#"{"Type":"container","Action":"start","Actor":{"ID":"d04a","Attributes":{"image":"alpine:3.20","name":"devsandbox-x"}},"scope":"local","time":1,"timeNano":1}"#;
        assert_eq!(parse(modern).unwrap(), Event { name: "devsandbox-x".into(), action: "start".into() });
        for action in ["create", "start", "restart", "die", "stop", "kill", "destroy", "rename", "pause", "unpause"] {
            assert!(accepted(&docker(action, "devsandbox-web")), "{action}");
        }
    }

    #[test]
    fn podman_lines_parse() {
        let e = parse(&podman("died", "devsandbox-web")).unwrap();
        assert_eq!(e, Event { name: "devsandbox-web".into(), action: "died".into() });
        for status in ["create", "start", "restart", "died", "stop", "kill", "remove", "rename", "pause", "unpause"] {
            assert!(accepted(&podman(status, "devsandbox-web")), "{status}");
        }
    }

    #[test]
    fn noise_is_rejected() {
        assert!(!accepted(&docker("exec_create: sh -c devsbd bridge", "devsandbox-web")));
        assert!(!accepted(&docker("exec_start: sh -c devsbd bridge", "devsandbox-web")));
        assert!(!accepted(&docker("exec_die", "devsandbox-web")));
        assert!(!accepted(&podman("exec", "devsandbox-web")));
        assert!(!accepted(&podman("exec_died", "devsandbox-web")));
        assert!(!accepted(&docker("health_status: healthy", "devsandbox-web")));
        assert!(!accepted(&podman("health_status", "devsandbox-web")));
        assert!(!accepted(&docker("attach", "devsandbox-web")));
        assert!(!accepted(&docker("top", "devsandbox-web")));
        assert!(!accepted(&podman("cleanup", "devsandbox-web")));
        assert!(!accepted(&docker("start", "postgres")));
        assert!(!accepted(&podman("start", "my-devsandbox-x")));
        assert_eq!(parse(""), None);
        assert_eq!(parse("   "), None);
        assert_eq!(parse("not json"), None);
        assert_eq!(parse("{}"), None);
        assert_eq!(parse(r#"{"Type":"network","Action":"connect","Actor":{"Attributes":{"name":"devsandbox-net"}}}"#), None);
    }
}
