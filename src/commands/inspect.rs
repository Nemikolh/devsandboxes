//! `devsandbox inspect`: the runtime's `inspect` JSON, with an instance's
//! browser, profile, helper and cgroup lines on stderr first (the cgroup
//! check is live, so a stopped container gives none). [`render`] is shared
//! with the re-run on a machine (`machines::cli::calls`), [`pretty_inspect`]
//! with the TUI's inspect pane; `--json` is the backend's own document, no
//! envelope: its schema isn't ours.

use anyhow::Result;

use super::resolve_container;
use crate::render::{classify_json_line, JsonLine};
use crate::style::{Role, Style};
use crate::state::{Instance, State};

pub fn inspect(name: &str, json: bool) -> Result<()> {
    let state = State::load()?;
    let container = resolve_container(&state, name)?;
    let rt = container.backend();
    let raw = rt.inspect_json(&container.name)?;
    if let Some(info) = state.instances.values().find(|i| i.container.is(&container.name)) {
        eprintln!("{}", browser_line(info));
        if info.profile.is_some() {
            let allowed = crate::snapshot::allowed_now(&mut Default::default(), info);
            eprintln!("{}", profile_line(info, allowed.as_deref()));
        }
        match helper_line(info) {
            Some(line) => eprintln!("{line}"),
            None => crate::commands::run::cgroup::warn_if_outside(rt, &container.name),
        }
    }
    println!("{}", render(Style::stdout(), &raw, json));
    Ok(())
}

pub(crate) fn render(style: Style, raw: &str, json: bool) -> String {
    if json {
        return pretty_inspect(raw);
    }
    pretty_inspect(raw).lines().map(|l| paint_json_line(style, l)).collect::<Vec<_>>().join("\n")
}

fn browser_line(info: &Instance) -> String {
    if info.browser_sandbox.is_none() && info.tool_env.is_empty() {
        return "browser sandbox: not recorded (created before the userns check; `devsandbox rebuild` checks it)".into();
    }
    use crate::commands::run::tool_env;
    tool_env::summary(tool_env::root_plan(info.remote_user.as_deref()), info.browser_sandbox.as_ref())
}

fn profile_line(info: &Instance, allowed: Option<&[String]>) -> String {
    let profile = info.profile.as_deref().unwrap_or("-");
    match crate::snapshot::profile_disallowed(info.profile.as_deref(), allowed) {
        true => format!("profile: {profile} (no longer allowed by the config)"),
        false => format!("profile: {profile}"),
    }
}

fn helper_line(info: &Instance) -> Option<String> {
    if info.devsbd_arch.is_some() {
        return None;
    }
    let why = info.devsbd_error.as_deref().unwrap_or("no reason recorded");
    Some(format!("helper: unavailable: {why} (`devsandbox stop` + `start` retries the install)"))
}

pub fn pretty_inspect(raw: &str) -> String {
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(v) => match serde_json::to_string_pretty(&v) {
            Ok(pretty) => pretty,
            Err(e) => format!("cannot format inspect JSON: {e}\n{raw}"),
        },
        Err(e) => format!("could not parse inspect JSON: {e}\n{raw}"),
    }
}

fn paint_json_line(style: Style, line: &str) -> String {
    match classify_json_line(line) {
        JsonLine::Structural => style.dim(line),
        JsonLine::KeyValue(split) => {
            let (key, value) = line.split_at(split);
            format!("{}{value}", style.paint(Role::Accent, key))
        }
        JsonLine::Plain => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pretty_inspect_formats_valid_json() {
        assert_eq!(
            pretty_inspect(r#"[{"Id":"abc"}]"#),
            "[\n  {\n    \"Id\": \"abc\"\n  }\n]"
        );
    }

    #[test]
    fn json_mode_is_the_backends_document_unpainted() {
        let raw = r#"[{"Id":"abc"}]"#;
        assert_eq!(render(Style::plain(), raw, true), pretty_inspect(raw));
    }

    #[test]
    fn profile_line_flags_a_disallowed_profile() {
        let state: State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\nprofile = \"work\"\n",
        )
        .unwrap();
        let info = &state.instances["a"];
        assert_eq!(profile_line(info, Some(&["work".into()])), "profile: work");
        assert_eq!(profile_line(info, None), "profile: work", "unknown: not flagged");
        assert_eq!(profile_line(info, Some(&["personal".into()])), "profile: work (no longer allowed by the config)");
    }

    #[test]
    fn helper_line_says_why_there_is_no_helper() {
        let state: State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let mut info = state.instances["a"].clone();
        let retry = " (`devsandbox stop` + `start` retries the install)";
        assert_eq!(helper_line(&info), Some(format!("helper: unavailable: no reason recorded{retry}")));
        info.devsbd_error = Some("devsbd couldn't run in `c`".into());
        assert_eq!(helper_line(&info), Some(format!("helper: unavailable: devsbd couldn't run in `c`{retry}")));
        info.devsbd_arch = Some(crate::devsbd::Arch::X86_64);
        assert_eq!(helper_line(&info), None);
    }

    #[test]
    fn pretty_inspect_keeps_raw_on_parse_failure() {
        let out = pretty_inspect("not json");
        assert!(out.starts_with("could not parse inspect JSON:"), "{out}");
        assert!(out.ends_with("\nnot json"), "{out}");
    }
}
