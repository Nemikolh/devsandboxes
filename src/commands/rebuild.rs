//! `devsandbox rebuild` (docs/architecture/instances/rebuild-and-drift.md):
//! recreates an instance's container from the current config, keeping its
//! worktree, branch and identity (name and persistent id). Unlike `start`,
//! which falls back to a bare container start, a config that no longer
//! resolves for the instance is an error: re-materializing against a config
//! that doesn't match would rebuild it wrong. `--all` skips those with a note
//! instead, and skips in-flight and failed ones; a named failed instance is
//! always rebuilt, that being how it is retried. `materialize` replaces the
//! state entry and re-applies the config-derived fields, and keeps the
//! recorded env and dispatcher (no `RunExtras` for them). A failure never
//! rolls back: the instance stays `failed`, worktree and branch with it, for
//! another rebuild or an `rm`. `reprobe` re-runs the identity probe and is not
//! drift. A `checkout` switch on the main folder is decided before the
//! container goes (`run::clone::switch`, so a refusal leaves it) and applied
//! to the record before `materialize`, so the record names what the new
//! container binds even when the build fails. So is a move to the runtime
//! the config now pins (`run::pin`).

use std::io::IsTerminal;
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::{container_drift, resolve_instance, run, services};
use run::clone::Switch;
use run::pin::{self, Rehome};

use crate::config::{sandbox_build_inputs, Checkout, Config, ResolvedSandbox};
use crate::runtime::{default_runtime, of, Backend, NAME_PREFIX};
use crate::state::{Instance, Phase, PhaseView, State};

const NOTHING_BUILT: &str = "nothing of it is built; `devsandbox rm` it and `devsandbox run` again to apply a changed config";

pub fn rebuild(dir: &Path, name: Option<String>, all: bool, force: bool, reprobe: bool) -> Result<()> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    let _cancel = run::cancel::catch();
    let mut state = State::load()?;
    let config = Config::load(dir).context("cannot load config to rebuild against")?;
    let project = services::project_id(dir)?;

    if all {
        let mut rebuilt = 0;
        let mut elsewhere = super::Elsewhere::new(default_runtime());
        let keys: Vec<String> = state.instances.keys().cloned().collect();
        for key in keys {
            run::cancel::check()?;
            let info = state.instances.get(&key).expect("key came from state");
            let Some(container) = info.container_ref() else { continue };
            if let Some(why) = super::not_ready(&key, info.phase_view().as_ref()) {
                eprintln!("skipping: {why}");
                continue;
            }
            let sandbox = match resolve(&config, info, &project, &key) {
                Ok(sandbox) => sandbox,
                Err(e) => {
                    eprintln!("skipping `{key}`: {e:#}");
                    continue;
                }
            };
            let rehome = match rehome(dir, &config, &state, &project, &key, &sandbox) {
                Ok(rehome) => rehome,
                Err(e) => {
                    elsewhere.skip(&key, &format!("{e:#}"));
                    continue;
                }
            };
            let runtime = container.runtime;
            let stays = matches!(rehome, Rehome::Stay(_));
            if stays && elsewhere.skips(&key, runtime) {
                continue;
            }
            if stays && !force {
                let needed = needs_rebuild(container.backend(), dir, &container.name, &sandbox);
                if elsewhere.or_skip(&key, runtime, needed)? != Some(true) {
                    continue;
                }
            }
            let switch = match checkout_switch(dir, &state, &key, &sandbox) {
                Ok(switch) => switch,
                Err(e) => {
                    eprintln!("skipping `{key}`: {e:#}");
                    continue;
                }
            };
            match agreed(&key, &state.instances[&key], &rehome) {
                Ok(true) => {}
                Ok(false) => {
                    eprintln!("skipping `{key}`: not moved, nothing was changed");
                    continue;
                }
                Err(e) => {
                    elsewhere.skip(&key, &format!("{e:#}"));
                    continue;
                }
            }
            rebuild_instance(dir, &config, &sandbox, &key, &switch, &rehome, reprobe, &mut state)?;
            rebuilt += 1;
        }
        elsewhere.finish()?;
        if rebuilt == 0 {
            println!("{}", crate::style::Style::stdout().dim("nothing to rebuild"));
        }
        return Ok(());
    }

    let name = name.expect("commands::target fills a name without --all");
    let key = resolve_instance(&state, &name)?;
    let info = state.instances.get(&key).expect("key came from state");
    let container = info.contained(&key, NOTHING_BUILT)?;
    let view = info.phase_view();
    if let Some(why) = super::in_flight(&key, info.progress.as_ref(), view.as_ref()) {
        bail!("{why}");
    }
    let retrying_failed = matches!(view, Some(PhaseView::Failed { .. }));
    if retrying_failed {
        resumable(&key, info)?;
    }
    let sandbox = resolve(&config, info, &project, &key)?;

    let rehome = rehome(dir, &config, &state, &project, &key, &sandbox)?;
    let stays = matches!(rehome, Rehome::Stay(_));
    if stays && !force && !retrying_failed && !needs_rebuild(container.backend(), dir, &container.name, &sandbox)? {
        println!("{}", crate::style::Style::stdout().dim(&format!("no drift for `{key}`; nothing to do (--force overrides)")));
        return Ok(());
    }
    let switch = checkout_switch(dir, &state, &key, &sandbox)?;
    if !agreed(&key, info, &rehome)? {
        eprintln!("`{key}` not moved, nothing was changed");
        return Ok(());
    }
    rebuild_instance(dir, &config, &sandbox, &key, &switch, &rehome, reprobe, &mut state)
}

fn rehome(
    dir: &Path,
    config: &Config,
    state: &State,
    project: &str,
    key: &str,
    sandbox: &ResolvedSandbox,
) -> Result<Rehome> {
    let (info, props) = (&state.instances[key], &sandbox.properties);
    let services = props.services.as_deref().unwrap_or_default();
    let ports = || services::taken_ports(config, project, &info.instance_id, services);
    let rehome = pin::rehome(key, info, project, props.runtime, default_runtime(), ports, pin::ask)?;
    if let Rehome::Move { to, .. } = rehome {
        let refused = || format!("cannot move `{key}` to {}, nothing was changed", of(to).name());
        run::check_rebuild(of(to), dir, props).with_context(refused)?;
        run::check_gpus(of(to), dir, config, props).with_context(refused)?;
    }
    Ok(rehome)
}

fn agreed(key: &str, info: &Instance, rehome: &Rehome) -> Result<bool> {
    let yes = pin::consent(key, rehome, std::io::stdin().is_terminal(), super::confirm)?;
    if yes && matches!(rehome, Rehome::Move { .. }) {
        check_unchanged(key, info, State::load()?.instances.get(key))?;
    }
    Ok(yes)
}

fn check_unchanged(key: &str, before: &Instance, now: Option<&Instance>) -> Result<()> {
    let same = |now: &Instance| {
        now.container == before.container
            && now.runtime == before.runtime
            && now.volumes == before.volumes
            && now.progress == before.progress
    };
    if !now.is_some_and(same) {
        bail!("`{key}` changed since the move was decided, so it was left alone: run the rebuild again");
    }
    Ok(())
}

pub(crate) fn may_move(dir: &Path, name: Option<&str>) -> bool {
    let (Ok(config), Ok(state), Ok(project)) = (Config::load(dir), State::load(), services::project_id(dir)) else {
        return false;
    };
    let asked = name.and_then(|name| resolve_instance(&state, name).ok());
    let wanted = |key: &String| name.is_none() || asked.as_ref() == Some(key);
    !config.pinned_runtimes().is_empty()
        && state.instances.iter().filter(|(key, i)| wanted(key) && i.in_project(&project)).any(|(_, i)| {
            config.resolve_sandbox(&i.sandbox).is_ok_and(|s| pin::moves(i, s.properties.runtime, default_runtime()))
        })
}

fn checkout_switch(dir: &Path, state: &State, key: &str, sandbox: &ResolvedSandbox) -> Result<Switch> {
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let wants_clone = sandbox.properties.checkout.unwrap_or_default() == Checkout::Clone;
    run::clone::switch(state, key, &config_dir, wants_clone)
}

fn needs_rebuild(rt: &dyn Backend, dir: &Path, container: &str, sandbox: &ResolvedSandbox) -> Result<bool> {
    if rt.label(container, "devsandbox.config_hash")?.is_none() {
        return Ok(true);
    }
    crate::features::refresh_oci(sandbox.properties.features.as_ref());
    let build = sandbox_build_inputs(dir, &sandbox.properties);
    let drift = container_drift(rt, container, &sandbox.config_hash, &build)?;
    if let Some(drift) = &drift {
        println!("{}", crate::style::Style::stdout().dim(&format!("`{container}` drifted: {drift}")));
    }
    Ok(drift.is_some())
}

#[allow(clippy::too_many_arguments, reason = "what a rebuild decided before it removes anything")]
fn rebuild_instance(
    dir: &Path,
    config: &Config,
    sandbox: &ResolvedSandbox,
    key: &str,
    switch: &Switch,
    rehome: &Rehome,
    reprobe: bool,
    state: &mut State,
) -> Result<()> {
    let instance_id = state.instances.get(key).expect("key came from state").instance_id.clone();
    let log = crate::build_log::open(&instance_id);
    let _notes = run::notes::Capture::start();
    log.outcome(recreate(dir, config, sandbox, key, switch, rehome, reprobe, state))
}

#[allow(clippy::too_many_arguments, reason = "what a rebuild decided before it removes anything")]
fn recreate(
    dir: &Path,
    config: &Config,
    sandbox: &ResolvedSandbox,
    key: &str,
    switch: &Switch,
    rehome: &Rehome,
    reprobe: bool,
    state: &mut State,
) -> Result<()> {
    let info = state.instances.get(key).expect("key came from state");
    let container = info.contained(key, NOTHING_BUILT)?;
    let instance_id = info.instance_id.clone();
    let on = match rehome {
        Rehome::Stay(on) | Rehome::Move { to: on, .. } => *on,
    };
    let rt = of(on);
    if matches!(rehome, Rehome::Stay(_)) {
        run::check_rebuild(rt, dir, &sandbox.properties)?;
        rt.list(false, NAME_PREFIX).with_context(|| format!("cannot reach {} to rebuild `{key}`", rt.name()))?;
    }
    let mut tracker = run::Tracker::new(&instance_id, Phase::Building);
    let progress = tracker.progress();
    let runtime = if on == container.runtime { info.runtime } else { Some(on) };
    let start = || {
        tracker.record(|i| {
            i.runtime = runtime;
            i.progress = Some(progress);
        })
    };
    let mut moved_from = None;
    run::cancel::check()?;
    match rehome {
        Rehome::Stay(_) => {
            let _ = rt.remove_force(&container.name);
            start()?;
        }
        Rehome::Move { from, to, .. } => {
            let volumes = run::shared_volumes(dir, info, &sandbox.properties);
            let globals = services::globals(config, sandbox.properties.services.as_deref().unwrap_or_default());
            run::notes::line(pin::move_note(key, *from, *to, &volumes, &globals));
            let project = services::project_id(dir)?;
            let old = of(*from);
            let remove = |part| match part {
                pin::Part::Container => drop(old.remove_force(&container.name)),
                pin::Part::ServicesAndNetwork => super::rm::remove_services(old, &project, &instance_id),
            };
            pin::leave(key, info, &project, *from, remove, || old.list(true, NAME_PREFIX), start)?;
            moved_from = Some(*from);
        }
    }
    state.instances.get_mut(key).expect("key came from state").runtime = runtime;

    let result = run::clone::apply(dir, state, key, switch, &tracker).and_then(|()| {
        let info = state.instances.get(key).expect("key came from state");
        let sandbox_name = info.sandbox.clone();
        let source = info.folder.clone();
        let base_folder = info.base_folder.clone();
        let checkout = info.checkout.clone();
        let worktree = info.worktree.clone();
        let branch = info.branch.clone();
        let branch_created = info.branch_created;
        if let Some(checkout) = checkout.as_deref().filter(|_| base_folder.join(".git").is_dir()) {
            run::refresh_clone(&base_folder, checkout);
        }
        run::materialize(
            dir,
            config,
            &sandbox_name,
            sandbox,
            key,
            &instance_id,
            &source,
            &base_folder,
            checkout,
            worktree,
            branch,
            branch_created,
            &run::RunExtras { reprobe, ..Default::default() },
            state,
            &mut tracker,
        )
    });
    if let Err(e) = result {
        debug_assert_eq!(tracker.on_failure(false, &e), run::OnFailure::KeepFailed);
        let back = moved_from.map(|from| format!("; it is on {} now: {}", rt.name(), pin::back(from))).unwrap_or_default();
        if run::cancel::requested() {
            tracker.fail(&anyhow::anyhow!(run::cancel::CANCELLED));
            bail!("rebuild of `{key}` {}; {}{back}", run::cancel::CANCELLED, run::kept_hint(key));
        }
        let e = if back.is_empty() { e } else { anyhow::anyhow!("{e:#}{back}") };
        tracker.fail(&e);
        bail!("{e:#}; {}", run::kept_hint(key));
    }

    println!("{}", crate::style::Style::stdout().ok(&format!("rebuilt {key}")));
    Ok(())
}

fn resumable(key: &str, info: &Instance) -> Result<()> {
    if info.worktree.is_none() && info.folder != info.base_folder {
        bail!(
            "`{key}` was interrupted before its worktree was made; nothing to retry: \
             `devsandbox rm {key}` removes it, then `devsandbox run` again"
        );
    }
    Ok(())
}

fn resolve(
    config: &Config,
    info: &Instance,
    project: &str,
    key: &str,
) -> Result<ResolvedSandbox> {
    if !info.project.is_empty() && info.project != project {
        bail!(
            "`{key}` was created from a different config root; \
             rerun with `-C <root>`"
        );
    }
    config
        .resolve_sandbox(&info.sandbox)
        .with_context(|| format!("sandbox `{}` is gone from the config", info.sandbox))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::state::Instance;

    use super::*;

    fn instance(project: &str) -> Instance {
        Instance {
            sandbox: "web".into(),
            instance_id: "web".into(),
            project: project.into(),
            container: "devsandbox-web".into(),
            runtime: None,
            services_on: None,
            folder: "/home/u/site".into(),
            base_folder: "/home/u/site".into(),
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
        }
    }

    fn config() -> Config {
        toml::from_str(
            r#"
            [sandbox.web]
            folder = "."
            image = "alpine:3.20"
            "#,
        )
        .unwrap()
    }

    #[test]
    fn a_move_is_dropped_when_the_instance_changed_while_the_question_was_open() {
        use crate::runtime::Runtime;
        let before = instance("proj1234");
        assert!(check_unchanged("web", &before, Some(&instance("proj1234"))).is_ok());
        let moved = Instance { runtime: Some(Runtime::Podman), ..instance("proj1234") };
        let building = Instance {
            progress: Some(run::Tracker::new("web", Phase::Building).progress()),
            ..instance("proj1234")
        };
        for now in [None, Some(&moved), Some(&building)] {
            assert!(check_unchanged("web", &before, now).is_err());
        }
    }

    #[test]
    fn resolve_ok_when_project_matches() {
        let cfg = config();
        let info = instance("proj1234");
        assert!(resolve(&cfg, &info, "proj1234", "web").is_ok());
    }

    #[test]
    fn resolve_skips_the_mismatch_check_for_pre_upgrade_state_with_no_recorded_root() {
        let cfg = config();
        let info = instance("");
        assert!(resolve(&cfg, &info, "proj1234", "web").is_ok());
    }

    #[test]
    fn resolve_bails_on_project_mismatch() {
        let cfg = config();
        let info = instance("other-root");
        let err = resolve(&cfg, &info, "proj1234", "web").unwrap_err().to_string();
        assert!(err.contains("different config root"), "{err}");
        assert!(err.contains("-C <root>"), "{err}");
    }

    #[test]
    fn resumable_needs_the_recorded_working_tree() {
        assert!(resumable("web", &instance("p")).is_ok());
        let mut info = instance("p");
        info.folder = "/cfg/.worktrees/web".into();
        info.worktree = Some("/cfg/.worktrees/web".into());
        assert!(resumable("web", &info).is_ok());
        info.worktree = None;
        let err = resumable("web", &info).unwrap_err().to_string();
        assert!(err.contains("devsandbox rm web"), "{err}");
    }

    #[test]
    fn resolve_bails_when_sandbox_gone() {
        let cfg = config();
        let mut info = instance("proj1234");
        info.sandbox = "api".into();
        let err = resolve(&cfg, &info, "proj1234", "api").unwrap_err().to_string();
        assert!(err.contains("gone from the config"), "{err}");
    }
}
