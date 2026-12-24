//! Autostart: bring up every `autostart` sandbox of a config root once per
//! host boot (docs/architecture/automations/autostart.md), after
//! `run`/`start`/`rebuild` and at the daemon's startup pass. [`autostart`]
//! never fails its caller: problems are warnings on stderr, and no loadable
//! config or no readable boot id is a silent no-op. The decision
//! ([`actions`]) is pure over state rows and an injected liveness query.
//! The boot id is the key of the once-per-boot record and is also stamped on
//! an instance's `progress` (`state::Progress::view`); it is cached for the
//! process because the snapshot asks once per instance per tick (a `sysctl`
//! spawn on macOS). Where the runtime restarts the container
//! ([`runtime_restarts`]) the in-container boot hook, not the host, owns
//! `postStartCommand` on `start`.

use std::path::Path;

use super::{run, services, start};
use crate::config::{Autostart, Config};
use crate::runtime::{backend, default_runtime, Backend};
use crate::state::State;

pub fn autostart(dir: &Path) {
    let Ok(config) = Config::load(dir) else { return };
    let Some(boot) = boot_id() else { return };
    let Ok(project) = services::project_id(dir) else { return };
    let state = match State::load() {
        Ok(state) => state,
        Err(e) => {
            crate::warning!("autostart: {e:#}");
            return;
        }
    };
    if !due(state.autostart_boot.get(&project).map(String::as_str), &boot) {
        return;
    }

    let sandboxes: Vec<String> = config
        .sandboxes
        .keys()
        .filter(|name| match config.resolve_sandbox(name) {
            Ok(sandbox) => sandbox.properties.autostart.unwrap_or_default() != Autostart::Off,
            Err(_) => false,
        })
        .cloned()
        .collect();
    if sandboxes.is_empty() {
        return;
    }
    if let Err(e) = backend().list(false, crate::runtime::NAME_PREFIX) {
        eprintln!(
            "warning: autostart: {} is not reachable ({e:#}); retried on the next \
             `run`/`start`/`rebuild` or daemon start",
            runtime_label(backend().name())
        );
        return;
    }

    let claimed = State::update(|fresh| {
        let due = due(fresh.autostart_boot.get(&project).map(String::as_str), &boot);
        if due {
            fresh.autostart_boot.insert(project.clone(), boot);
        }
        Ok(due)
    });
    match claimed {
        Ok(true) => {}
        Ok(false) => return,
        Err(e) => {
            crate::warning!("autostart skipped: {e:#}");
            return;
        }
    }

    let rows: Vec<Row> = state
        .instances
        .iter()
        .map(|(key, info)| Row {
            key,
            sandbox: &info.sandbox,
            project: &info.project,
            child: info.dispatcher.is_some(),
            not_ready: info.progress.is_some(),
        })
        .collect();
    let mut elsewhere = super::Elsewhere::new(default_runtime());
    let actions = actions(&project, &sandboxes, &rows, |key| {
        let info = &state.instances[key];
        if let Some(why) = elsewhere.why_down(info.runtime()) {
            crate::warning!("autostart: cannot inspect `{key}`: {why}");
            return Liveness::Unknown;
        }
        match info.backend().is_running(&info.container) {
            Ok(Some(true)) => Liveness::Running,
            Ok(Some(false)) => Liveness::Stopped,
            Ok(None) => Liveness::Missing,
            Err(e) => {
                crate::warning!("autostart: cannot inspect `{key}`: {e:#}");
                Liveness::Unknown
            }
        }
    });

    for action in actions {
        match action {
            Action::Start(key) => {
                println!("autostart: starting {key}");
                let info = &state.instances[&key];
                if let Err(e) = start::start_instance(dir, &key, info) {
                    crate::warning!("autostart: cannot start `{key}`: {e:#}");
                }
            }
            Action::Run(sandbox) => {
                println!("autostart: creating an instance of {sandbox}");
                let extras = Default::default();
                match run::run(dir, Some(sandbox.clone()), None, None, None, extras) {
                    Ok(Some(key)) => println!("{key}"),
                    Ok(None) => {}
                    Err(e) => crate::warning!("autostart: cannot run `{sandbox}`: {e:#}"),
                }
            }
            Action::SkipNotReady(key) => {
                let view = state.instances[&key].phase_view();
                if let Some(why) = super::not_ready(&key, view.as_ref()) {
                    crate::note!("autostart: skipping {why}");
                }
            }
            Action::SkipMissing(key) => {
                eprintln!(
                    "note: autostart: `{key}` has no container; `devsandbox run` recreates it"
                );
            }
        }
    }
}

struct Row<'a> {
    key: &'a str,
    sandbox: &'a str,
    project: &'a str,
    child: bool,
    not_ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Liveness {
    Running,
    Stopped,
    Missing,
    Unknown,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Start(String),
    Run(String),
    SkipMissing(String),
    SkipNotReady(String),
}

fn due(recorded: Option<&str>, boot: &str) -> bool {
    recorded != Some(boot)
}

fn actions(
    project: &str,
    sandboxes: &[String],
    rows: &[Row],
    mut liveness: impl FnMut(&str) -> Liveness,
) -> Vec<Action> {
    let mut out = Vec::new();
    for sandbox in sandboxes {
        let mut any = false;
        for row in rows.iter().filter(|r| r.sandbox == sandbox && r.project == project) {
            any = true;
            if row.child {
                continue;
            }
            if row.not_ready {
                out.push(Action::SkipNotReady(row.key.to_string()));
                continue;
            }
            match liveness(row.key) {
                Liveness::Stopped => out.push(Action::Start(row.key.to_string())),
                Liveness::Missing => out.push(Action::SkipMissing(row.key.to_string())),
                Liveness::Running | Liveness::Unknown => {}
            }
        }
        if !any {
            out.push(Action::Run(sandbox.clone()));
        }
    }
    out
}

const RUNTIME_RESTART: &str = "unless-stopped";

pub(crate) fn restart_decision(
    mode: Option<Autostart>,
    supported: bool,
    backend: &str,
) -> (Option<&'static str>, Vec<String>) {
    if mode != Some(Autostart::Runtime) {
        return (None, Vec::new());
    }
    if !supported {
        let runtime = runtime_label(backend);
        return (
            None,
            vec![format!(
                "autostart = \"runtime\" is unsupported on {runtime}; behaving as `true`"
            )],
        );
    }
    let mut warnings = Vec::new();
    if backend == "podman" {
        warnings.push(
            "autostart = \"runtime\": podman restarts containers at boot only with \
             `podman-restart.service` enabled (devsandbox never installs it)"
                .to_string(),
        );
    }
    (Some(RUNTIME_RESTART), warnings)
}

fn runtime_label(backend: &str) -> &str {
    if backend == "container" { "Apple container" } else { backend }
}

pub(crate) fn runtime_restarts(mode: Option<Autostart>, supported: bool) -> bool {
    mode == Some(Autostart::Runtime) && supported
}

fn restart_update(mode: Option<Autostart>, current: Option<&str>) -> Option<&'static str> {
    let desired = if mode == Some(Autostart::Runtime) { RUNTIME_RESTART } else { "no" };
    let current = current.map(|c| if c.is_empty() { "no" } else { c });
    (current != Some(desired)).then_some(desired)
}

pub(crate) fn apply_restart_policy(rt: &dyn Backend, container: &str, instance: &str, mode: Option<Autostart>) {
    if !rt.supports_restart_policy() {
        return;
    }
    let current = rt.restart_policy(container).ok().flatten();
    let Some(policy) = restart_update(mode, current.as_deref()) else { return };
    if let Err(e) = rt.set_restart_policy(container, policy) {
        eprintln!(
            "warning: cannot change restart policy of {container}: {e:#}; \
             recreate with `devsandbox rebuild --force {instance}`"
        );
    }
}

pub(crate) fn boot_id() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED.get_or_init(read_boot_id).clone()
}

fn read_boot_id() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        parse_linux_boot_id(&text)
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl")
            .args(["-n", "kern.boottime"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_macos_boottime(&String::from_utf8_lossy(&out.stdout))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "only Linux reads `/proc/sys/kernel/random/boot_id`"))]
fn parse_linux_boot_id(text: &str) -> Option<String> {
    let id = text.trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code, reason = "only macOS reads `kern.boottime`"))]
fn parse_macos_boottime(text: &str) -> Option<String> {
    let text = text.trim_start();
    if !text.starts_with('{') {
        return None;
    }
    let end = text.find('}')?;
    Some(text[..=end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row<'a>(key: &'a str, sandbox: &'a str, project: &'a str) -> Row<'a> {
        Row { key, sandbox, project, child: false, not_ready: false }
    }

    fn child<'a>(key: &'a str, sandbox: &'a str, project: &'a str) -> Row<'a> {
        Row { key, sandbox, project, child: true, not_ready: false }
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn due_once_per_boot() {
        assert!(due(None, "b1"));
        assert!(due(Some("b0"), "b1"));
        assert!(!due(Some("b1"), "b1"));
    }

    #[test]
    fn stopped_started_running_skipped_missing_noted() {
        let rows = [row("web", "web", "p"), row("web-2", "web", "p"), row("web-3", "web", "p")];
        let got = actions("p", &names(&["web"]), &rows, |key| match key {
            "web" => Liveness::Running,
            "web-2" => Liveness::Stopped,
            _ => Liveness::Missing,
        });
        assert_eq!(got, [Action::Start("web-2".into()), Action::SkipMissing("web-3".into())]);
    }

    #[test]
    fn no_instance_runs_one() {
        let got = actions("p", &names(&["triage"]), &[], |_| unreachable!());
        assert_eq!(got, [Action::Run("triage".into())]);
    }

    #[test]
    fn other_project_ignored_and_does_not_suppress_run() {
        let rows = [row("web", "web", "other")];
        let got = actions("p", &names(&["web"]), &rows, |_| panic!("not queried"));
        assert_eq!(got, [Action::Run("web".into())]);
    }

    #[test]
    fn non_autostart_sandboxes_ignored() {
        let rows = [row("api", "api", "p")];
        let got = actions("p", &names(&["web"]), &rows, |_| panic!("not queried"));
        assert_eq!(got, [Action::Run("web".into())]);
    }

    #[test]
    fn unknown_liveness_neither_starts_nor_runs() {
        let rows = [row("web", "web", "p")];
        assert!(actions("p", &names(&["web"]), &rows, |_| Liveness::Unknown).is_empty());
    }

    #[test]
    fn stopped_child_not_started_nor_queried() {
        let rows = [child("triage-pr-1", "triage", "p")];
        let got = actions("p", &names(&["triage"]), &rows, |_| panic!("not queried"));
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn only_children_suppress_run() {
        let rows = [child("triage-pr-1", "triage", "p"), child("triage-pr-2", "triage", "p")];
        assert!(actions("p", &names(&["triage"]), &rows, |_| panic!("not queried")).is_empty());
    }

    #[test]
    fn child_and_normal_instance_only_normal_started() {
        let rows = [child("web-pr-1", "web", "p"), row("web", "web", "p")];
        let got = actions("p", &names(&["web"]), &rows, |key| {
            assert_eq!(key, "web", "child queried");
            Liveness::Stopped
        });
        assert_eq!(got, [Action::Start("web".into())]);
    }

    #[test]
    fn in_flight_or_failed_noted_not_queried_and_no_duplicate_run() {
        let rows = [Row { not_ready: true, ..row("web", "web", "p") }];
        let got = actions("p", &names(&["web"]), &rows, |_| panic!("not queried"));
        assert_eq!(got, [Action::SkipNotReady("web".into())]);
    }

    #[test]
    fn parses_linux_boot_id() {
        assert_eq!(parse_linux_boot_id("3f2c-9a\n").as_deref(), Some("3f2c-9a"));
        assert_eq!(parse_linux_boot_id(" \n"), None);
    }

    #[test]
    fn parses_macos_boottime() {
        let out = "{ sec = 1695000000, usec = 123456 } Mon Sep 18 10:00:00 2023\n";
        assert_eq!(
            parse_macos_boottime(out).as_deref(),
            Some("{ sec = 1695000000, usec = 123456 }")
        );
        assert_eq!(parse_macos_boottime("garbage"), None);
        assert_eq!(parse_macos_boottime("{ sec = 1"), None);
    }

    #[test]
    fn macos_boottime_id_ignores_the_locale_dependent_date_suffix() {
        let id = parse_macos_boottime("{ sec = 1695000000, usec = 123456 } Mon Sep 18 10:00:00 2023\n");
        assert_eq!(id, parse_macos_boottime("{ sec = 1695000000, usec = 123456 } lun. 18 sept. 2023\n"));
    }

    #[test]
    fn restart_flag_on_docker_for_runtime_only() {
        assert_eq!(
            restart_decision(Some(Autostart::Runtime), true, "docker"),
            (Some("unless-stopped"), Vec::new())
        );
        for mode in [None, Some(Autostart::Off), Some(Autostart::Devsandbox)] {
            for (supported, name) in [(true, "docker"), (true, "podman"), (false, "container")] {
                assert_eq!(restart_decision(mode, supported, name), (None, Vec::new()));
            }
        }
    }

    #[test]
    fn restart_flag_on_podman_warns_about_service() {
        let (policy, warnings) = restart_decision(Some(Autostart::Runtime), true, "podman");
        assert_eq!(policy, Some("unless-stopped"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("podman-restart.service"), "{warnings:?}");
    }

    #[test]
    fn restart_unsupported_on_apple_falls_back() {
        assert_eq!(
            restart_decision(Some(Autostart::Runtime), false, "container"),
            (
                None,
                vec![
                    "autostart = \"runtime\" is unsupported on Apple container; behaving as `true`"
                        .to_string()
                ]
            )
        );
    }

    #[test]
    fn runtime_restarts_needs_runtime_mode_and_support() {
        assert!(runtime_restarts(Some(Autostart::Runtime), true));
        assert!(!runtime_restarts(Some(Autostart::Runtime), false));
        for mode in [None, Some(Autostart::Off), Some(Autostart::Devsandbox)] {
            assert!(!runtime_restarts(mode, true));
        }
    }

    #[test]
    fn restart_update_only_on_mismatch() {
        let rt = Some(Autostart::Runtime);
        assert_eq!(restart_update(rt, Some("unless-stopped")), None);
        assert_eq!(restart_update(rt, Some("no")), Some("unless-stopped"));
        assert_eq!(restart_update(rt, Some("")), Some("unless-stopped"));
        assert_eq!(restart_update(rt, Some("always")), Some("unless-stopped"));
        assert_eq!(restart_update(rt, None), Some("unless-stopped"));
        for mode in [None, Some(Autostart::Off), Some(Autostart::Devsandbox)] {
            assert_eq!(restart_update(mode, Some("no")), None);
            assert_eq!(restart_update(mode, Some("")), None);
            assert_eq!(restart_update(mode, Some("unless-stopped")), Some("no"));
            assert_eq!(restart_update(mode, None), Some("no"));
        }
    }
}
