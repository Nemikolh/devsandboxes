//! Verb modules and what they share.
//!
//! Every `--json` document is an [`Envelope`] carrying [`SCHEMA`], bumped on
//! any breaking payload change, so consumers gate on it before reading `data`.
//!
//! The phase gates (`not_ready`, `no_container_yet`, `in_flight`) and
//! `resolve_instance` are the one definition every verb checks an instance
//! against and names it by (docs/architecture/instances/lifecycle.md).
//! `resolve_instance` prompts on a TTY; `resolve_instance_noninteractive`
//! is for callers where a prompt is impossible or wrong though stdin is a
//! TTY. Their errors and `instance_matches` are shared with the daemon's
//! `instances.resolve`, so a client prints and offers what the in-process
//! CLI would.
//!
//! There is one drift rule, `drift_decision`, for `rebuild`, `start`,
//! `services` and the snapshot (docs/architecture/instances/rebuild-and-drift.md):
//! a missing label is never drift, which keeps old containers from
//! flapping. `confirm` answers `false` without asking when stdin isn't a
//! terminal, so its callers never block.

#[cfg(unix)]
pub mod access;
pub mod autostart;
pub mod dispatch;
pub mod done;
#[cfg(unix)]
pub mod endpoint;
#[cfg(unix)]
pub mod fetch;
#[cfg(unix)]
pub mod fleet_link;
pub mod exec;
pub mod guard;
pub mod inbox;
pub mod inspect;
#[cfg(unix)]
pub mod install;
#[cfg(unix)]
pub mod login;
pub mod logs;
pub mod ls;
#[cfg(unix)]
pub mod machine;
pub mod port;
pub mod profile;
pub mod ps;
pub mod rebuild;
pub mod rename;
pub mod rm;
pub mod run;
pub mod services;
pub mod start;
pub mod stop;
pub mod subnet;
pub mod target;
#[cfg(unix)]
pub mod tunnel;
pub mod update;
pub mod vscode;
#[cfg(unix)]
pub mod web;

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};

use crate::ask::{self, Answer, Choice};
use crate::config::{decode_build_parts, BuildInputs, BUILD_HASH_LABEL, BUILD_PARTS_LABEL};
use crate::runtime::{default_runtime, Backend, ContainerRef, ContainerRow, Runtime, NAME_PREFIX};
use crate::snapshot::{Drift, DriftKind};
use crate::state::{Instance, PhaseView, Progress, State};

pub(crate) const SCHEMA: u32 = 1;

#[derive(serde::Serialize)]
pub(crate) struct Envelope<T: serde::Serialize> {
    schema: u32,
    data: T,
}

impl<T: serde::Serialize> Envelope<T> {
    pub(crate) fn new(data: T) -> Self {
        Envelope { schema: SCHEMA, data }
    }
}

pub(crate) const NO_LOGS: &str = "there is no container to look at, and no output of one";

pub(crate) const NOTHING_TO_START: &str = "there is nothing to start, `devsandbox exec` runs a command in it";

pub(crate) const NOT_STOPPED_FROM_ELSEWHERE: &str = "only its own user can end what runs in it, from this host's command line or dashboard";

pub(crate) fn not_ready(key: &str, view: Option<&PhaseView>) -> Option<String> {
    match view? {
        PhaseView::InFlight(label) => Some(format!("`{key}` is still {}", doing(label))),
        PhaseView::Failed { at, error } => Some(format!(
            "`{key}` failed at {at}: {error}; `devsandbox rebuild {key}` retries, \
             `devsandbox rm {key}` removes it"
        )),
    }
}

pub(crate) fn no_container_yet(key: &str, view: Option<&PhaseView>) -> Option<String> {
    let pre = |label: &str| matches!(label, "preparing" | "building" | "creating");
    match view? {
        PhaseView::InFlight(label) if pre(label) => Some(format!("`{key}` is still {label}: no container yet")),
        PhaseView::Failed { at, .. } if pre(at) => not_ready(key, view),
        _ => None,
    }
}

pub(crate) fn in_flight(key: &str, progress: Option<&Progress>, view: Option<&PhaseView>) -> Option<String> {
    match (progress, view) {
        (Some(p), Some(PhaseView::InFlight(label))) => Some(format!(
            "`{key}` is still {} (pid {}): wait for it, or Ctrl-C it",
            doing(label),
            p.pid
        )),
        _ => None,
    }
}

pub(crate) fn doing(label: &str) -> String {
    match label {
        "preparing" | "building" | "creating" => label.to_string(),
        step => format!("running {step}"),
    }
}

pub(crate) fn resolve_instance(state: &State, name: &str) -> Result<String> {
    resolve_instance_with(state, name, std::io::stdin().is_terminal())
}

pub(crate) fn resolve_instance_noninteractive(state: &State, name: &str) -> Result<String> {
    resolve_instance_with(state, name, false)
}

fn resolve_instance_with(state: &State, name: &str, interactive: bool) -> Result<String> {
    let mut matches = instance_matches(state, name);
    match matches.len() {
        0 => bail!("{}", no_instance_matches(name)),
        1 => Ok(matches.remove(0)),
        _ => {
            if !interactive {
                bail!("{}", ambiguous_instance(name, &matches));
            }
            let refs: Vec<&str> = matches.iter().map(String::as_str).collect();
            Ok(matches.remove(pick(&ambiguous_prompt(name), &refs)?))
        }
    }
}

pub(crate) const MAX_INSTANCE_NAME: usize = 200;

pub(crate) fn instance_name_chars(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

pub(crate) fn check_instance_name(name: &str) -> Result<(), String> {
    let shown = name.escape_debug();
    if name.is_empty() {
        return Err("an instance name can't be empty".into());
    }
    if name.contains('/') {
        return Err(format!(
            "instance name `{shown}` must not contain `/`: `<machine>/<instance>` names another machine's"
        ));
    }
    if !instance_name_chars(name) {
        return Err(format!(
            "instance name `{shown}` must start with a letter or digit and hold only letters, digits, `_`, `.` and `-`"
        ));
    }
    if name.ends_with('.') || name.contains("..") || name.ends_with(".lock") {
        return Err(format!(
            "instance name `{shown}` must not end with `.` or `.lock` nor hold `..`: git takes it in a branch name"
        ));
    }
    if name.len() > MAX_INSTANCE_NAME {
        return Err(format!("instance name `{shown}` is longer than {MAX_INSTANCE_NAME} bytes"));
    }
    Ok(())
}

pub(crate) fn parse_instance_name(name: &str) -> Result<String, String> {
    check_instance_name(name).map(|()| name.to_string())
}

pub(crate) fn no_instance_matches(name: &str) -> String {
    format!("no sandbox instance matches `{name}` (see `devsandbox ps -a`)")
}

pub(crate) fn ambiguous_instance(name: &str, matches: &[String]) -> String {
    format!("`{name}` is ambiguous: {}", matches.join(", "))
}

pub(crate) fn ambiguous_prompt(name: &str) -> String {
    format!("`{name}` matches multiple instances")
}

pub(crate) fn instance_matches(state: &State, name: &str) -> Vec<String> {
    let keys = |pred: &dyn Fn(&str, &Instance) -> bool| -> Vec<String> {
        let mut keys: Vec<String> = state
            .instances
            .iter()
            .filter(|(instance, info)| pred(instance, info))
            .map(|(instance, _)| instance.clone())
            .collect();
        keys.sort();
        keys
    };
    let matches = keys(&|instance, info| instance == name || info.instance_id == name);
    if !matches.is_empty() {
        return matches;
    }
    keys(&|_, info| info.sandbox == name || info.folder.file_name().is_some_and(|f| f == name))
}

pub(crate) fn resolve_container(state: &State, name: &str) -> Result<ContainerRef> {
    let instance_err = match resolve_instance(state, name) {
        Ok(key) => {
            let info = state.instances.get(&key).expect("key came from state");
            return info.contained(&key, NO_LOGS);
        }
        Err(e) => e,
    };
    let full = if name.starts_with(NAME_PREFIX) { name.to_string() } else { format!("{NAME_PREFIX}{name}") };
    let rt = container_backend(state, &full);
    rt.list(true, NAME_PREFIX)
        .unwrap_or_default()
        .into_iter()
        .find(|row| row.name == name || row.name == full)
        .map(|row| ContainerRef::new(rt.runtime(), row.name))
        .ok_or(instance_err)
}

pub(crate) const LISTING_GRACE: Duration = Duration::from_secs(2);

pub(crate) type Listing = Result<Vec<ContainerRow>>;

pub(crate) fn listings(
    runtimes: &[Runtime],
    within: Duration,
    list: impl Fn(Runtime) -> Listing + Send + Sync + 'static,
) -> Vec<(Runtime, Listing)> {
    let (tx, answered) = mpsc::channel();
    let list = Arc::new(list);
    for &rt in runtimes {
        let (tx, list) = (tx.clone(), Arc::clone(&list));
        std::thread::spawn(move || tx.send((rt, list(rt))));
    }
    drop(tx);
    let deadline = Instant::now() + within;
    let mut answers = BTreeMap::new();
    while let Ok((rt, rows)) = answered.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        answers.insert(rt, rows);
    }
    let answer = |rt: &Runtime| answers.remove(rt).unwrap_or_else(|| Err(anyhow::anyhow!(crate::snapshot::NO_ANSWER)));
    runtimes.iter().copied().zip(runtimes.iter().map(answer)).collect()
}

pub(crate) struct Elsewhere {
    default: Runtime,
    down: BTreeMap<Runtime, Option<String>>,
    skipped: usize,
}

impl Elsewhere {
    pub(crate) fn new(default: Runtime) -> Elsewhere {
        Elsewhere { default, down: BTreeMap::new(), skipped: 0 }
    }

    pub(crate) fn why_down(&mut self, runtime: Runtime) -> Option<String> {
        self.why_down_in(runtime, |rt| rt.list(false, NAME_PREFIX).map(drop))
    }

    fn why_down_in(&mut self, runtime: Runtime, reach: impl FnOnce(&dyn Backend) -> Result<()>) -> Option<String> {
        if runtime == self.default {
            return None;
        }
        let rt = crate::runtime::of(runtime);
        let why = || reach(rt).err().map(|e| format!("{} is not reachable ({e:#})", rt.name()));
        self.down.entry(runtime).or_insert_with(why).clone()
    }

    pub(crate) fn skips(&mut self, key: &str, runtime: Runtime) -> bool {
        let Some(why) = self.why_down(runtime) else { return false };
        self.skip(key, &why);
        true
    }

    pub(crate) fn or_skip<T>(&mut self, key: &str, runtime: Runtime, result: Result<T>) -> Result<Option<T>> {
        match result {
            Err(e) if runtime != self.default => {
                self.skip(key, &format!("{e:#}"));
                Ok(None)
            }
            result => result.map(Some),
        }
    }

    fn skip(&mut self, key: &str, why: &str) {
        crate::warning!("skipping `{key}`: {why}");
        self.skipped += 1;
    }

    pub(crate) fn finish(self) -> Result<()> {
        if self.skipped > 0 {
            bail!("{} instance(s) skipped: see the warnings above", self.skipped);
        }
        Ok(())
    }
}

pub(crate) fn container_backend(state: &State, container: &str) -> &'static dyn Backend {
    let ask = |runtimes: &[Runtime]| listings(runtimes, LISTING_GRACE, |rt| crate::runtime::of(rt).list(true, NAME_PREFIX));
    crate::runtime::of(container_runtime(state, container, default_runtime(), ask))
}

fn container_runtime(
    state: &State,
    container: &str,
    default: Runtime,
    list: impl FnOnce(&[Runtime]) -> Vec<(Runtime, Listing)>,
) -> Runtime {
    let own_service = |i: &Instance| {
        !i.project.is_empty()
            && container.starts_with(&services::isolated_service_container(&i.project, &i.instance_id, ""))
    };
    let own = state.instances.values().find(|i| i.container.is(container));
    let owner = own.or_else(|| {
        state.instances.values().filter(|i| own_service(i)).max_by_key(|i| i.instance_id.len())
    });
    if let Some(runtime) = owner.and_then(Instance::services_runtime) {
        return runtime;
    }
    let project = |i: &&Instance| !i.project.is_empty() && container.starts_with(&services::service_container(&i.project, ""));
    let Some(shared_by) = state.instances.values().find(project) else { return default };
    let runtimes = services::project_runtimes(state, &shared_by.project, default);
    if let [only] = runtimes[..] {
        return only;
    }
    let listed = list(&runtimes);
    let copy = |running: bool| {
        let is_it = |r: &ContainerRow| r.name == container && (r.is_running() || !running);
        listed.iter().find(|(_, rows)| rows.as_ref().is_ok_and(|rows| rows.iter().any(is_it))).map(|(rt, _)| *rt)
    };
    copy(true).or_else(|| copy(false)).unwrap_or(default)
}

pub(crate) fn container_drift(
    rt: &dyn Backend,
    container: &str,
    expected_config: &str,
    expected_build: &BuildInputs,
) -> Result<Option<Drift>> {
    let config_label = rt.label(container, "devsandbox.config_hash")?;
    let build_label = rt.label(container, BUILD_HASH_LABEL)?;
    let parts_label = rt.label(container, BUILD_PARTS_LABEL)?;
    Ok(drift_decision(
        config_label.as_deref(),
        expected_config,
        build_label.as_deref(),
        parts_label.as_deref(),
        expected_build,
    ))
}

pub(crate) fn drift_decision(
    config_label: Option<&str>,
    expected_config: &str,
    build_label: Option<&str>,
    parts_label: Option<&str>,
    expected_build: &BuildInputs,
) -> Option<Drift> {
    let config_drift = config_label.is_some_and(|h| h != expected_config);
    let build_drift =
        !expected_build.hash.is_empty() && build_label.is_some_and(|h| h != expected_build.hash);
    let kind = match (config_drift, build_drift) {
        (false, false) => return None,
        (true, false) => DriftKind::Config,
        (false, true) => DriftKind::Build,
        (true, true) => DriftKind::Both,
    };
    let parts = match parts_label.filter(|_| build_drift) {
        Some(label) => {
            let recorded = decode_build_parts(label);
            let expected = &expected_build.parts;
            let names: std::collections::BTreeSet<&String> = recorded.keys().chain(expected.keys()).collect();
            names.into_iter().filter(|n| recorded.get(*n) != expected.get(*n)).cloned().collect()
        }
        None => Vec::new(),
    };
    Some(Drift { kind, parts })
}

pub(crate) fn confirm(prompt: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    Ok(choose(prompt, &[("Yes", 'y'), ("No", 'n')], 1)? == Some(0))
}

pub(crate) fn pick(prompt: &str, options: &[&str]) -> Result<usize> {
    let choices: Vec<Choice> = options.iter().map(|o| Choice::new(*o)).collect();
    match ask::select(prompt, &choices, 0)? {
        Answer::Picked(i) => Ok(i),
        Answer::Cancelled => bail!("cancelled"),
    }
}

pub(crate) fn choose(question: &str, choices: &[(&str, char)], default: usize) -> Result<Option<usize>> {
    let choices: Vec<Choice> = choices.iter().map(|(label, key)| Choice::new(*label).hotkey(*key)).collect();
    Ok(match ask::select(question, &choices, default)? {
        Answer::Picked(i) => Some(i),
        Answer::Cancelled => None,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn instance_names_are_what_a_container_name_and_a_path_segment_take() {
        for ok in ["web", "web-2", "Web_2.x", "9", &"a".repeat(super::MAX_INSTANCE_NAME)] {
            assert_eq!(super::check_instance_name(ok), Ok(()), "{ok}");
        }
        for bad in ["", "-web", ".web", "_web", "a b", "a\nb", "box/web", "web/", "é", "a:b", "web.", "a..b", "x.lock", &"a".repeat(super::MAX_INSTANCE_NAME + 1)] {
            assert!(super::check_instance_name(bad).is_err(), "{bad:?}");
        }
        assert!(super::check_instance_name("box/web").unwrap_err().contains("must not contain `/`"));
        assert!(super::check_instance_name("a\nb").unwrap_err().contains("a\\nb"), "control characters are escaped in the message");
    }

    use std::collections::BTreeMap;

    use crate::state::{Instance, State};

    use super::{container_runtime, listings, resolve_container, services, ContainerRef, Elsewhere, Listing, NAME_PREFIX};
    use crate::runtime::{ContainerRow, Runtime};
    use super::{drift_decision, BuildInputs, in_flight, no_container_yet, not_ready, instance_matches, resolve_instance, resolve_instance_with};
    use crate::state::{Phase, PhaseView, Progress};

    #[test]
    fn not_ready_says_what_the_instance_is_doing_or_how_it_failed() {
        assert_eq!(not_ready("web", None), None);
        let building = PhaseView::InFlight("building".into());
        assert_eq!(not_ready("web", Some(&building)).unwrap(), "`web` is still building");
        let step = PhaseView::InFlight("postCreateCommand".into());
        assert_eq!(not_ready("web", Some(&step)).unwrap(), "`web` is still running postCreateCommand");
        let failed = PhaseView::Failed { at: "creating".into(), error: "interrupted".into() };
        let why = not_ready("web", Some(&failed)).unwrap();
        assert!(why.starts_with("`web` failed at creating: interrupted;"), "{why}");
        assert!(why.contains("`devsandbox rebuild web` retries"), "{why}");
        assert!(why.contains("`devsandbox rm web` removes it"), "{why}");
    }

    #[test]
    fn exec_waits_only_for_the_container_a_lifecycle_step_leaves_it_there_to_debug() {
        assert_eq!(no_container_yet("web", None), None);
        let building = PhaseView::InFlight("building".into());
        assert_eq!(no_container_yet("web", Some(&building)).unwrap(), "`web` is still building: no container yet");
        let pre = PhaseView::Failed { at: "creating".into(), error: "boom".into() };
        assert!(no_container_yet("web", Some(&pre)).unwrap().starts_with("`web` failed at creating"));
        let step = PhaseView::InFlight("postCreateCommand".into());
        assert_eq!(no_container_yet("web", Some(&step)), None);
        let failed = PhaseView::Failed { at: "postCreateCommand".into(), error: "exit 1".into() };
        assert_eq!(no_container_yet("web", Some(&failed)), None);
    }

    #[test]
    fn only_a_live_in_flight_instance_is_untouchable() {
        let p = Progress { phase: Phase::Building, pid: 4242, boot: None, error: None };
        let live = PhaseView::InFlight("building".into());
        assert_eq!(
            in_flight("web", Some(&p), Some(&live)).unwrap(),
            "`web` is still building (pid 4242): wait for it, or Ctrl-C it"
        );
        let dead = PhaseView::Failed { at: "building".into(), error: "interrupted".into() };
        assert_eq!(in_flight("web", Some(&p), Some(&dead)), None);
        assert_eq!(in_flight("web", None, None), None);
    }

    #[test]
    fn drift_rule_covers_label_presence_and_expected_emptiness() {
        use crate::snapshot::DriftKind::{self, *};
        let cases: &[(Option<&str>, &str, Option<&str>, &str, Option<DriftKind>)] = &[
            (None, "cfg", None, "b", None),
            (None, "cfg", None, "", None),
            (Some("cfg"), "cfg", None, "b", None),
            (Some("old"), "cfg", None, "", Some(Config)),
            (Some("cfg"), "cfg", Some("old"), "b", Some(Build)),
            (Some("old"), "cfg", Some("old"), "b", Some(Both)),
            (Some("cfg"), "cfg", Some("anything"), "", None),
            (Some("cfg"), "cfg", Some("b"), "b", None),
            (Some("cfg"), "cfg", None, "b", None),
        ];
        for &(cfg_label, exp_cfg, build_label, exp_build, want) in cases {
            let expected = BuildInputs { hash: exp_build.into(), parts: Default::default() };
            assert_eq!(
                drift_decision(cfg_label, exp_cfg, build_label, None, &expected).map(|d| d.kind),
                want,
                "cfg_label={cfg_label:?} exp_cfg={exp_cfg} build_label={build_label:?} exp_build={exp_build}"
            );
        }
    }

    #[test]
    fn build_drift_names_the_parts_that_moved_appeared_or_went() {
        let parts = |pairs: &[(&str, &str)]| pairs.iter().map(|(n, h)| (n.to_string(), h.to_string())).collect();
        let recorded = crate::config::encode_build_parts(&parts(&[("dockerfile", "d1"), ("gh:1", "g1"), ("gone:1", "x")]));
        let expected = BuildInputs { hash: "new".into(), parts: parts(&[("dockerfile", "d1"), ("gh:1", "g2"), ("new:1", "y")]) };
        let drift = drift_decision(Some("cfg"), "cfg", Some("old"), Some(&recorded), &expected).unwrap();
        assert_eq!(drift.parts, ["gh:1", "gone:1", "new:1"]);

        let config_only = drift_decision(Some("old"), "cfg", Some("new"), Some(&recorded), &expected).unwrap();
        assert!(config_only.parts.is_empty(), "parts only explain a build drift");
        let unlabeled = drift_decision(Some("cfg"), "cfg", Some("old"), None, &expected).unwrap();
        assert_eq!((unlabeled.kind, unlabeled.parts.len()), (crate::snapshot::DriftKind::Build, 0));
    }

    fn state() -> State {
        let mut state = State::default();
        let mk = |sandbox: &str, folder: &str| Instance {
            sandbox: sandbox.to_string(),
            instance_id: String::new(),
            project: "proj".into(),
            container: "devsandbox-x".into(),
            runtime: None,
            services_on: None,
            folder: folder.into(),
            base_folder: folder.into(),
            checkout: None,
            worktree: None,
            branch: None,
            branch_created: true,
            folders: Vec::new(),
            shell_history: None,
            workspace: "/w".into(),
            workspace_file: None,
            remote_env: BTreeMap::new(),
            remote_user: None,
            home: None,
            browser_sandbox: None,
            tool_env: Default::default(),
            ssh_auth_sock: None,
            devsbd_arch: None,
            devsbd_error: None,
            volumes: Vec::new(),
            bind_dirs: Vec::new(),
            dispatcher: None,
            profile: None,
            placement: None,
            config_dir: None,
            extra_env: Default::default(),
            forwarded_ports: Default::default(),
            ports: Default::default(),
            done: None,
            incarnation: None,
            intercept: None,
            claims: Vec::new(),
            endpoints: Vec::new(),
            os_sandbox: Default::default(),
            progress: None,
            github_repos: Vec::new(),
            resend: None,
            placer_access: None,
            build_notes: Vec::new(),
            git_env: Default::default(),
            created_unix: 0,
        };
        state.instances.insert("web-aaaa".into(), mk("web", "/home/u/site"));
        state.instances.insert("web-bbbb".into(), mk("web", "/home/u/other"));
        state
    }

    #[test]
    fn a_containers_backend_is_its_instances_else_the_default() {
        use crate::runtime::default_runtime;
        let other = if default_runtime() == Runtime::Podman { Runtime::Docker } else { Runtime::Podman };
        let mut s = state();
        for (key, id, runtime) in [("web-aaaa", "web", default_runtime()), ("web-bbbb", "web-b", other)] {
            let i = s.instances.get_mut(key).unwrap();
            (i.instance_id, i.container, i.runtime) = (id.into(), format!("{NAME_PREFIX}{id}").into(), Some(runtime));
        }
        let on = |container: &str| container_runtime(&s, container, default_runtime(), |_| Vec::new());
        assert_eq!(on("devsandbox-web"), default_runtime());
        assert_eq!(on("devsandbox-web-b"), other);
        assert_eq!(on(&services::isolated_service_container("proj", "web", "db")), default_runtime());
        assert_eq!(on(&services::isolated_service_container("proj", "web-b", "db")), other, "the longest id wins");
        assert_eq!(on(&services::service_container("proj", "db")), default_runtime(), "a global one no runtime lists");
        assert_eq!(on("devsandbox-gone"), default_runtime());
        assert_eq!(resolve_container(&s, "web-bbbb").unwrap(), ContainerRef::new(other, "devsandbox-web-b"));
    }

    #[test]
    fn a_global_services_runtime_is_the_one_it_runs_on_asked_only_when_there_are_several() {
        use Runtime::{Docker, Podman};
        let mut s = state();
        for i in s.instances.values_mut() {
            i.runtime = Some(Docker);
        }
        let db = services::service_container("proj", "db");
        let on = |s: &crate::state::State, docker: Listing, podman: Listing| {
            container_runtime(s, &db, Docker, |asked| {
                assert_eq!(asked, [Docker, Podman]);
                vec![(Docker, docker), (Podman, podman)]
            })
        };
        assert_eq!(container_runtime(&s, &db, Docker, |_| panic!("asked")), Docker);
        s.instances.get_mut("web-bbbb").unwrap().runtime = Some(Podman);
        let row = |state: &str| Ok(vec![ContainerRow { name: db.clone(), state: state.into(), ..Default::default() }]);
        let down = || Err(anyhow::anyhow!("no socket"));
        assert_eq!(on(&s, row("running"), row("running")), Docker, "both: the default's");
        assert_eq!(on(&s, row("exited"), row("running")), Podman);
        assert_eq!(on(&s, row("exited"), row("exited")), Docker);
        assert_eq!(on(&s, Ok(Vec::new()), row("exited")), Podman);
        assert_eq!(on(&s, down(), row("running")), Podman);
        assert_eq!(on(&s, down(), down()), Docker);
        let elsewhere = services::service_container("another", "db");
        assert_eq!(container_runtime(&s, &elsewhere, Docker, |_| panic!("asked")), Docker, "no instance of that root");
    }

    #[test]
    fn a_listing_waits_for_no_runtime_that_hangs_and_asks_none_for_none() {
        use std::sync::{mpsc, Mutex};
        use std::time::Duration;
        use Runtime::{Apple, Docker, Podman};
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        let answers = listings(&[Podman, Docker, Apple], Duration::from_secs(1), move |rt| match rt {
            Podman => {
                let _ = held.lock().unwrap().recv();
                Ok(Vec::new())
            }
            Docker => Ok(vec![ContainerRow { name: "c".into(), ..Default::default() }]),
            Apple => anyhow::bail!("not installed"),
        });
        assert_eq!(answers.iter().map(|(rt, _)| *rt).collect::<Vec<_>>(), [Podman, Docker, Apple]);
        assert_eq!(answers[0].1.as_ref().unwrap_err().to_string(), crate::snapshot::NO_ANSWER);
        assert_eq!(answers[1].1.as_ref().unwrap()[0].name, "c");
        assert_eq!(answers[2].1.as_ref().unwrap_err().to_string(), "not installed");
        drop(release);
        assert!(listings(&[], Duration::from_secs(1), |_| panic!("asked")).is_empty());
    }

    #[test]
    fn an_all_loop_skips_a_failing_instance_only_on_another_runtime() {
        use crate::runtime::Runtime::{Docker, Podman};
        let failed = || anyhow::bail!("boom");
        let mut elsewhere = Elsewhere::new(Docker);
        assert!(elsewhere.or_skip::<()>("web", Docker, failed()).is_err(), "the default's failure ends the loop");
        assert_eq!(elsewhere.or_skip("web", Docker, Ok(1)).unwrap(), Some(1));
        assert_eq!(elsewhere.or_skip("api", Podman, Ok(2)).unwrap(), Some(2));
        assert!(Elsewhere::new(Docker).finish().is_ok());
        assert_eq!(elsewhere.or_skip::<()>("api", Podman, failed()).unwrap(), None);
        assert_eq!(elsewhere.finish().unwrap_err().to_string(), "1 instance(s) skipped: see the warnings above");
    }

    #[test]
    fn another_runtime_is_asked_once_whether_it_is_up_and_the_default_never() {
        use crate::runtime::Runtime::{Apple, Docker, Podman};
        let mut elsewhere = Elsewhere::new(Docker);
        assert_eq!(elsewhere.why_down_in(Docker, |_| panic!("asked")), None);
        assert_eq!(elsewhere.why_down_in(Apple, |_| Ok(())), None);
        let why = elsewhere.why_down_in(Podman, |_| anyhow::bail!("no socket"));
        assert_eq!(why.as_deref(), Some("podman is not reachable (no socket)"));
        assert_eq!(elsewhere.why_down_in(Podman, |_| panic!("asked twice")), why);
    }

    #[test]
    fn matches_exact_instance_name() {
        let s = state();
        assert_eq!(resolve_instance(&s, "web-aaaa").unwrap(), "web-aaaa");
    }

    #[test]
    fn matches_unique_sandbox_name() {
        let mut s = State::default();
        s.instances.insert(
            "api-cccc".into(),
            Instance {
                sandbox: "api".into(),
                instance_id: "api-cccc".into(),
                project: "proj".into(),
                container: "devsandbox-x".into(),
                runtime: None,
                services_on: None,
                folder: "/home/u/api".into(),
                base_folder: "/home/u/api".into(),
                checkout: None,
                worktree: None,
                branch: None,
                branch_created: true,
                folders: Vec::new(),
                shell_history: None,
                workspace: "/w".into(),
                workspace_file: None,
                remote_env: BTreeMap::new(),
                remote_user: None,
                home: None,
                browser_sandbox: None,
                tool_env: Default::default(),
                ssh_auth_sock: None,
                devsbd_arch: None,
                devsbd_error: None,
                volumes: Vec::new(),
                bind_dirs: Vec::new(),
                dispatcher: None,
                profile: None,
                placement: None,
                config_dir: None,
                extra_env: Default::default(),
                forwarded_ports: Default::default(),
                ports: Default::default(),
                done: None,
                incarnation: None,
                intercept: None,
                claims: Vec::new(),
                endpoints: Vec::new(),
                os_sandbox: Default::default(),
                progress: None,
                github_repos: Vec::new(),
                resend: None,
                placer_access: None,
                build_notes: Vec::new(),
                git_env: Default::default(),
                created_unix: 0,
            },
        );
        assert_eq!(resolve_instance(&s, "api").unwrap(), "api-cccc");
    }

    #[test]
    fn matches_folder_basename() {
        let s = state();
        assert_eq!(resolve_instance(&s, "site").unwrap(), "web-aaaa");
    }

    #[test]
    fn matches_persistent_id_after_rename() {
        let mut s = State::default();
        let mut info = state().instances.remove("web-aaaa").unwrap();
        info.instance_id = "web-aaaa".into();
        s.instances.insert("new-name".into(), info);
        assert_eq!(resolve_instance(&s, "web-aaaa").unwrap(), "new-name");
    }

    #[test]
    fn no_match_errors() {
        let s = state();
        let err = resolve_instance(&s, "nope").unwrap_err().to_string();
        assert!(err.contains("no sandbox instance matches `nope`"), "{err}");
    }

    #[test]
    fn ambiguous_sandbox_name_errors_without_tty_instead_of_prompting() {
        let s = state();
        let err = resolve_instance_with(&s, "web", false).unwrap_err().to_string();
        assert!(err.contains("is ambiguous"), "{err}");
        assert!(err.contains("web-aaaa"), "{err}");
        assert!(err.contains("web-bbbb"), "{err}");
    }

    #[test]
    fn exact_name_beats_sandbox_name() {
        let mut s = state();
        let a = s.instances.remove("web-aaaa").unwrap();
        let b = s.instances.remove("web-bbbb").unwrap();
        s.instances.insert("web".into(), Instance { instance_id: "web".into(), ..a });
        s.instances.insert("web-2".into(), Instance { instance_id: "web-2".into(), ..b });
        assert_eq!(resolve_instance_with(&s, "web", false).unwrap(), "web");
        assert_eq!(resolve_instance_with(&s, "web", true).unwrap(), "web");
        assert_eq!(resolve_instance_with(&s, "web-2", false).unwrap(), "web-2");
    }

    #[test]
    fn exact_id_beats_folder_basename() {
        let mut s = state();
        let mut a = s.instances.remove("web-aaaa").unwrap();
        a.instance_id = "other".into();
        s.instances.insert("renamed".into(), a);
        assert_eq!(resolve_instance_with(&s, "other", false).unwrap(), "renamed");
    }

    #[test]
    fn exact_tier_tie_is_ambiguous() {
        let mut s = state();
        let mut a = s.instances.remove("web-aaaa").unwrap();
        a.instance_id = "web-bbbb".into();
        s.instances.insert("renamed".into(), a);
        let err = resolve_instance_with(&s, "web-bbbb", false).unwrap_err().to_string();
        assert!(err.contains("is ambiguous: renamed, web-bbbb"), "{err}");
    }

    #[test]
    fn instance_matches_lists_the_winning_tier_sorted() {
        let s = state();
        assert_eq!(instance_matches(&s, "web"), ["web-aaaa", "web-bbbb"]);
        assert_eq!(instance_matches(&s, "web-bbbb"), ["web-bbbb"]);
        assert!(instance_matches(&s, "nope").is_empty());
    }
}
