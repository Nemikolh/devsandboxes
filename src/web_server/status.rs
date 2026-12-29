//! How an instance row reads and which verbs it offers, as the page's
//! `web/shared/status.ts` reads them: `POST /api/actions` refuses a verb the
//! page wouldn't offer, and sessions are listed only where a terminal can
//! open: on this host, to a device with the permission only, which is
//! [`super::app`]'s to check. Rows stay the daemon's JSON (`InstanceRow`), read here by field;
//! a `phase` absent or `null` is none.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub label: String,
    pub tone: &'static str,
    pub detail: Option<String>,
}

fn phase(row: &Value) -> Option<(&str, &Value)> {
    let phase = row.get("phase").filter(|p| !p.is_null())?;
    Some((phase["state"].as_str().unwrap_or(""), phase))
}

pub fn on_host(row: &Value) -> bool {
    row["container"].is_null()
}

fn state(row: &Value) -> &str {
    row["status"]["state"].as_str().unwrap_or("unknown")
}

pub fn status(row: &Value) -> Status {
    let text = |v: &Value| v.as_str().map(str::to_string);
    let of = |label: &str, tone, detail| Status { label: label.into(), tone, detail };
    match phase(row) {
        Some(("in-flight", p)) => return of(p["step"].as_str().unwrap_or(""), "busy", None),
        Some(("failed", p)) => {
            let detail = format!("{}: {}", p["step"].as_str().unwrap_or(""), p["error"].as_str().unwrap_or(""));
            return of("failed", "bad", Some(detail));
        }
        _ => {}
    }
    match state(row) {
        "host" => of("host", "ok", Some("on this host, without a container".into())),
        "missing" if on_host(row) => of("folder gone", "bad", None),
        "running" => of("running", "ok", text(&row["status"]["text"])),
        "exited" => of("stopped", "off", text(&row["status"]["text"])),
        "missing" => of("no container", "bad", None),
        _ => of("checking", "unknown", None),
    }
}

pub fn terminal_ready(row: &Value) -> bool {
    phase(row).is_none() && if on_host(row) { row["os_sandbox"] == true && state(row) == "host" } else { state(row) == "running" }
}

pub fn actions(row: &Value) -> &'static [&'static str] {
    if on_host(row) {
        return &[];
    }
    match phase(row) {
        Some(("in-flight", _)) => return &[],
        Some(("failed", _)) => return &["rebuild"],
        _ => {}
    }
    match state(row) {
        "running" => &["stop", "rebuild"],
        "exited" => &["start", "rebuild"],
        "missing" => &["rebuild"],
        _ => &[],
    }
}

#[cfg(test)]
pub fn row(name: &str, extra: Value) -> Value {
    let mut row = serde_json::json!({
        "name": name,
        "sandbox": "web",
        "container": format!("devsandbox-{name}"),
        "status": { "state": "running", "text": "Up 2 minutes" },
        "uptime_secs": 120,
        "folder": "/w",
        "root": "/cfg",
    });
    if let (Some(row), Value::Object(extra)) = (row.as_object_mut(), extra) {
        row.extend(extra);
    }
    row
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn label_and_actions(row: &Value) -> (String, &'static [&'static str]) {
        (status(row).label, actions(row))
    }

    #[test]
    fn each_container_state_offers_what_it_can_take() {
        assert_eq!(label_and_actions(&row("a", json!({}))), ("running".into(), &["stop", "rebuild"][..]));
        let stopped = row("a", json!({"status": {"state": "exited", "text": "Exited (0)"}}));
        assert_eq!(label_and_actions(&stopped), ("stopped".into(), &["start", "rebuild"][..]));
        let missing = row("a", json!({"status": {"state": "missing"}}));
        assert_eq!(label_and_actions(&missing), ("no container".into(), &["rebuild"][..]));
        let unknown = row("a", json!({"status": {"state": "unknown"}}));
        assert_eq!(label_and_actions(&unknown), ("checking".into(), &[][..]));
        assert_eq!(status(&row("a", json!({}))).detail.as_deref(), Some("Up 2 minutes"));
    }

    #[test]
    fn an_instance_on_the_host_offers_nothing_whatever_its_state() {
        for (label, extra) in [
            ("host", json!({"container": null, "status": {"state": "host"}})),
            ("folder gone", json!({"container": null, "status": {"state": "missing"}})),
            ("failed", json!({"container": null, "status": {"state": "host"}, "phase": {"state": "failed", "step": "x", "error": "y"}})),
            ("running", json!({"container": null})),
        ] {
            let row = row("a", extra);
            assert_eq!(label_and_actions(&row), (label.into(), &[][..]));
            assert!(!terminal_ready(&row), "{label}");
        }
    }

    #[test]
    fn a_terminal_on_the_host_opens_only_in_the_os_sandbox_with_its_folder_there() {
        let on_host = |state: &str, extra: Value| {
            let mut on_host = json!({"container": null, "status": {"state": state}});
            on_host.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            terminal_ready(&row("a", on_host))
        };
        assert!(on_host("host", json!({"os_sandbox": true})));
        assert!(!on_host("host", json!({"os_sandbox": false})));
        assert!(!on_host("host", json!({})), "unknown is no");
        assert!(!on_host("missing", json!({"os_sandbox": true})));
        assert!(!on_host("host", json!({"os_sandbox": true, "phase": {"state": "in-flight", "step": "preparing"}})));
    }

    #[test]
    fn a_phase_wins_over_the_container_status() {
        let building = row("a", json!({"phase": {"state": "in-flight", "step": "building"}}));
        assert_eq!(status(&building), Status { label: "building".into(), tone: "busy", detail: None });
        assert!(actions(&building).is_empty());
        let failed = row("a", json!({"phase": {"state": "failed", "step": "postCreateCommand", "error": "exit 1"}}));
        assert_eq!(status(&failed), Status { label: "failed".into(), tone: "bad", detail: Some("postCreateCommand: exit 1".into()) });
        assert_eq!(actions(&failed), ["rebuild"]);
    }

    #[test]
    fn a_terminal_opens_only_in_a_running_instance_without_a_phase() {
        assert!(terminal_ready(&row("a", json!({}))));
        assert!(terminal_ready(&row("a", json!({"phase": null}))));
        assert!(!terminal_ready(&row("a", json!({"phase": {"state": "in-flight", "step": "building"}}))));
        assert!(!terminal_ready(&row("a", json!({"status": {"state": "exited", "text": "Exited"}}))));
    }
}
