//! `devsandbox start` (docs/architecture/instances/lifecycle.md, *start and
//! stop*): restarts a stopped instance. When its sandbox resolves in this
//! config root (not an orphan, not another root's) the full path runs; else
//! only its containers start, services first so they are reachable when the
//! instance comes up. Exit codes of those starts are ignored: an
//! already-running or missing container must not fail the start. An instance
//! still being materialized or failed is refused, and skipped with a note by
//! `--all`. One on the host has only its services to start; `no_host` leaves
//! those alone. Ordering that matters: remote claims refresh before the container
//! starts (an `access forget` since applies to it), the CA refresh before
//! `postStartCommand` (which may already call a claimed host), and the
//! ssh-agent rules read the arch `ensure_recorded` just established, not the
//! possibly stale pre-start record.

use std::path::Path;

use anyhow::{bail, Context, Result};

use super::stop::own_service;
use super::{autostart, resolve_instance, run, services, stop};
use crate::config::{Config, ResolvedSandbox, SandboxProperties};
use crate::features::{FeatureSource, ResolvedFeature};
use crate::runtime::{default_runtime, of, Backend, ContainerRow, NAME_PREFIX};
use crate::state::{Instance, State, NOT_FROM_ELSEWHERE};

pub fn start(dir: &Path, name: Option<String>, all: bool, no_host: bool) -> Result<()> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    let state = State::load()?;
    if all {
        let mut started = 0;
        let mut elsewhere = super::Elsewhere::new(default_runtime());
        for (key, info) in &state.instances {
            let Some(container) = info.container_ref() else {
                let Some(on) = info.services_on.filter(|_| !no_host) else { continue };
                if let Some(why) = run::host::not_enterable(key, info) {
                    eprintln!("skipping: {why}");
                    continue;
                }
                if elsewhere.skips(key, on) {
                    continue;
                }
                let listed = of(on).list(true, NAME_PREFIX);
                if let Some(rows) = elsewhere.or_skip(key, on, listed)?
                    && start_services(dir, key, info, of(on), &rows)?
                {
                    started += 1;
                }
                continue;
            };
            if let Some(why) = super::not_ready(key, info.phase_view().as_ref()) {
                eprintln!("skipping: {why}");
                continue;
            }
            if elsewhere.skips(key, container.runtime) {
                continue;
            }
            let running = container.backend().is_running(&container.name);
            if elsewhere.or_skip(key, container.runtime, running)?.flatten() == Some(false) {
                start_one(dir, key, info)?;
                started += 1;
            }
        }
        elsewhere.finish()?;
        if started == 0 {
            println!("{}", crate::style::Style::stdout().dim("nothing to start"));
        }
        return Ok(());
    }

    let name = name.expect("commands::target fills a name without --all");
    let key = resolve_instance(&state, &name)?;
    let info = state.instances.get(&key).expect("key came from state");
    if let Some(rt) = info.services_on.map(of) {
        if no_host {
            info.contained(&key, NOT_FROM_ELSEWHERE)?;
        }
        if let Some(why) = run::host::not_enterable(&key, info) {
            bail!("{why}");
        }
        let rows = rt.list(true, NAME_PREFIX).with_context(|| format!("cannot start the services of `{key}`"))?;
        if !start_services(dir, &key, info, rt, &rows)? {
            println!("{}", crate::style::Style::stdout().dim(&format!("nothing to start: the services of {key} are running")));
        }
        return Ok(());
    }
    let container = info.contained(&key, super::NOTHING_TO_START)?;
    if let Some(why) = super::not_ready(&key, info.phase_view().as_ref()) {
        bail!("{why}");
    }
    if container.backend().is_running(&container.name)?.is_none() {
        bail!("`{key}` has no container (see `devsandbox ps -a`); `devsandbox run` recreates it");
    }
    start_one(dir, &key, info)
}

fn start_services(dir: &Path, key: &str, info: &Instance, rt: &dyn Backend, rows: &[ContainerRow]) -> Result<bool> {
    let up = |container: &str| rows.iter().any(|r| r.name == container && r.is_running());
    let resolved = resolved_sandbox(dir, info).filter(|(_, sandbox)| sandbox.on_host());
    let started = match resolved {
        Some((config, sandbox)) => {
            let names = sandbox.properties.services.as_deref().unwrap_or_default();
            let down = services::containers_of(&config, info, names)?.into_iter().filter(|(_, container)| !up(container));
            let down: Vec<String> = down.map(|(service, _)| service).collect();
            if !down.is_empty() {
                services::ensure_for_host(&config, dir, info, &sandbox.properties)?;
            }
            down
        }
        None => {
            let own: Vec<&ContainerRow> = rows.iter().filter(|r| own_service(r, &info.project, &info.instance_id)).collect();
            if own.is_empty() {
                bail!("cannot start the services of `{key}`: none is left, and its sandbox `{}` isn't in this config", info.sandbox);
            }
            let mut started = Vec::new();
            for row in own.into_iter().filter(|r| !r.is_running()) {
                rt.run_checked(&["start", &row.name])?;
                started.push(row.label("devsandbox.service").unwrap_or(&row.name).to_string());
            }
            started
        }
    };
    if !started.is_empty() {
        println!("{}", crate::style::Style::stdout().ok(&format!("started the services of {key}: {}", started.join(", "))));
    }
    Ok(!started.is_empty())
}

pub(crate) fn start_instance(dir: &Path, key: &str, info: &Instance) -> Result<()> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    start_one(dir, key, info)
}

fn start_one(dir: &Path, key: &str, info: &Instance) -> Result<()> {
    let log = crate::build_log::open(&info.instance_id);
    let capture = run::notes::Capture::start();
    let result = start_logged(dir, key, info);
    let notes = capture.finish();
    let saved = State::update(|state| {
        if let Some(i) = state.instances.values_mut().find(|i| i.instance_id == info.instance_id) {
            i.build_notes = notes;
        }
        Ok(())
    });
    if let Err(e) = saved {
        crate::warning!("cannot record the start's notes in state: {e:#}");
    }
    log.outcome(result)
}

fn start_logged(dir: &Path, key: &str, info: &Instance) -> Result<()> {
    let container = info.contained(key, super::NOTHING_TO_START)?;
    let (rt, container) = (container.backend(), container.name.as_str());
    run::ssh_agent_refresh(info);
    run::lock_instance_worktrees(info);
    run::remotes::refresh(key);
    crate::git_guard::guard_instance(key, info);
    match resolved_sandbox(dir, info) {
        Some((config, sandbox)) => {
            run::check_start(sandbox.properties.isolation, || rt.under_gvisor(container), key)?;
            run::isolation_on(rt, sandbox.properties.isolation)?;
            crate::deps::report_nothing_missing();
            run::warn_on_drift(rt, dir, container, &sandbox)?;
            let project = services::project_id(dir)?;
            let service_names = sandbox.properties.services.clone().unwrap_or_default();
            rt.run_checked(&["start", container])?;
            autostart::apply_restart_policy(rt, container, key, sandbox.properties.autostart);
            let established_arch = crate::devsbd::ensure_recorded(key, info, false);
            if established_arch.is_some() {
                run::cgroup::warn_if_outside(rt, container);
            }
            #[cfg(unix)]
            run::refresh_trust(key, info);
            #[cfg(unix)]
            run::claims::warn_replaced_on_start(key, info, &sandbox.properties);
            let (_, endpoints) =
                services::ensure_services(rt, &config, dir, &project, &info.instance_id, &service_names)?;
            rt.wire_service_dns(container, &endpoints)?;
            let mut with_arch = info.clone();
            with_arch.devsbd_arch = established_arch;
            warn_git(&with_arch, !run::signs_git(&sandbox.properties));
            let host_agent = crate::commands::exec::has_host_agent();
            let ssh_auth_sock = crate::commands::exec::ssh_auth_sock_env(&with_arch, host_agent);
            let props = &sandbox.properties;
            let exec_env = info.exec_env();
            let (features, warnings) =
                post_start_features(props, |_, source| crate::features::resolve_cached(source, dir));
            for warning in warnings {
                run::notes::warn(warning);
            }
            let steps = run::hook_steps(run::Hook::PostStart, &features, props);
            let cmds: Vec<_> = steps.iter().map(|s| s.cmd).collect();
            let boot = run::boot_spec_for(
                rt,
                props.autostart,
                established_arch.is_some(),
                &cmds,
                &info.workspace,
                Some(&exec_env),
                info.remote_user.as_deref(),
                ssh_auth_sock,
            );
            crate::devsbd::sync_boot(rt, container, boot.as_ref(), false);
            let runtime = autostart::runtime_restarts(props.autostart, rt.supports_restart_policy());
            let on_host = !steps.is_empty() && {
                let hooked = runtime
                    && rt.label(container, run::BOOT_HOOK_LABEL)?.is_some();
                match post_start_runner(runtime, hooked) {
                    PostStart::Hook => false,
                    PostStart::HostPredatesHook => {
                        run::notes::warn(format_args!(
                            "{key} predates the runtime boot hook; recreate with \
                             `devsandbox rebuild --force {key}`"
                        ));
                        true
                    }
                    PostStart::Host => true,
                }
            };
            if on_host {
                #[cfg(unix)]
                let _agent_relay = (crate::devsbd::relay_mode(&with_arch) && host_agent)
                    .then(|| crate::commands::exec::AgentRelay::ready(key, container));
                for step in &steps {
                    run::exec_lifecycle(
                        rt,
                        container,
                        &info.workspace,
                        Some(&exec_env),
                        info.remote_user.as_deref(),
                        ssh_auth_sock,
                        step.cmd,
                    )
                    .with_context(|| format!("{} failed", step.label))?;
                }
            }
        }
        None => {
            crate::deps::report_nothing_missing();
            let services = stop::service_containers(rt, &info.project, &info.instance_id);
            start_containers(rt, container, &services);
            let established_arch = crate::devsbd::ensure_recorded(key, info, false);
            if established_arch.is_some() {
                run::cgroup::warn_if_outside(rt, container);
            }
            #[cfg(unix)]
            run::refresh_trust(key, info);
            let signing_key_unknown_without_config = false;
            warn_git(&Instance { devsbd_arch: established_arch, ..info.clone() }, signing_key_unknown_without_config);
        }
    }
    println!("{}", crate::style::Style::stdout().ok(&format!("started {key}")));
    Ok(())
}

fn warn_git(info: &Instance, no_signing_key: bool) {
    for w in run::git_check(info, no_signing_key) {
        run::notes::warn(w);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PostStart {
    Host,
    Hook,
    HostPredatesHook,
}

fn post_start_runner(runtime_restarts: bool, boot_hook_labelled: bool) -> PostStart {
    match (runtime_restarts, boot_hook_labelled) {
        (false, _) => PostStart::Host,
        (true, true) => PostStart::Hook,
        (true, false) => PostStart::HostPredatesHook,
    }
}

fn post_start_features(
    props: &SandboxProperties,
    resolve: impl FnMut(&str, &FeatureSource) -> Result<ResolvedFeature>,
) -> (Vec<ResolvedFeature>, Vec<String>) {
    let mut warnings = Vec::new();
    let mut resolved = Vec::new();
    for (_, feature) in run::enabled_features(props, resolve) {
        match feature {
            Ok(feature) => resolved.push(feature),
            Err(e) => warnings.push(format!("{e:#} (its postStartCommand, if any, is skipped)")),
        }
    }
    match crate::features::install_order(resolved) {
        Ok(ordered) => (ordered, warnings),
        Err(e) => {
            warnings.push(format!("{e:#} (the features' postStartCommands are skipped)"));
            (Vec::new(), warnings)
        }
    }
}

fn resolved_sandbox(dir: &Path, info: &Instance) -> Option<(Config, ResolvedSandbox)> {
    let config = Config::load(dir).ok()?;
    let project = services::project_id(dir).ok()?;
    if !info.project.is_empty() && info.project != project {
        return None;
    }
    let sandbox = config.resolve_sandbox(&info.sandbox).ok()?;
    Some((config, sandbox))
}

pub(crate) fn start_containers(rt: &dyn Backend, container: &str, services: &[String]) {
    let mut targets: Vec<&str> = services.iter().map(String::as_str).collect();
    targets.push(container);
    for target in targets {
        let _ = rt.run_inherit(&["start", target]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend;

    #[test]
    fn post_start_runner_a_boot_hook_label_means_nothing_when_the_runtime_does_not_restart() {
        assert_eq!(post_start_runner(false, false), PostStart::Host);
        assert_eq!(post_start_runner(false, true), PostStart::Host);
        assert_eq!(post_start_runner(true, true), PostStart::Hook);
        assert_eq!(post_start_runner(true, false), PostStart::HostPredatesHook);
    }

    fn fake_resolve(reference: &str, source: &FeatureSource) -> Result<ResolvedFeature> {
        let json = match reference {
            "ghcr.io/x/f/a:1" => r#"{"id": "a", "installsAfter": ["ghcr.io/x/f/b"], "postStartCommand": "a-up"}"#,
            "ghcr.io/x/f/b:1" => r#"{"id": "b", "postStartCommand": ["b-up"]}"#,
            "ghcr.io/x/f/quiet:1" => r#"{"id": "quiet"}"#,
            "ghcr.io/x/f/gone:1" => bail!("feature `{reference}`: not in the feature cache"),
            other => panic!("`{other}` resolved"),
        };
        Ok(ResolvedFeature { source: source.clone(), dir: Default::default(), metadata: serde_json::from_str(json).unwrap() })
    }

    #[test]
    fn post_start_features_skip_disabled_ones_warn_on_unresolved_ones_and_keep_install_order() {
        let props: SandboxProperties = toml::from_str(
            r#"features = { "ghcr.io/x/f/a:1" = true, "ghcr.io/x/f/b:1" = {}, "ghcr.io/x/f/off:1" = false, "ghcr.io/x/f/gone:1" = true, "ghcr.io/x/f/quiet:1" = "2" }"#,
        )
        .unwrap();
        let (features, warnings) = post_start_features(&props, fake_resolve);
        assert_eq!(
            warnings,
            ["feature `ghcr.io/x/f/gone:1`: not in the feature cache (its postStartCommand, if any, is skipped)"]
        );
        let steps = run::hook_steps(run::Hook::PostStart, &features, &props);
        let labels: Vec<&str> = steps.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(labels, ["postStartCommand (b)", "postStartCommand (a)"]);

        let cmds: Vec<_> = steps.iter().map(|s| s.cmd).collect();
        let boot = run::boot_spec_for(backend(), Some(crate::config::Autostart::Runtime), true, &cmds, "/w", None, None, None);
        if backend().supports_restart_policy() {
            let argvs = boot.expect("features' commands alone write a boot file").cmds;
            assert_eq!(argvs, [vec!["b-up".to_string()], vec!["sh".into(), "-c".into(), "a-up".into()]]);
        } else {
            assert!(boot.is_none());
        }
        assert!(run::boot_spec_for(backend(), Some(crate::config::Autostart::Runtime), true, &[], "/w", None, None, None).is_none());
        assert!(run::boot_spec_for(backend(), Some(crate::config::Autostart::Runtime), false, &cmds, "/w", None, None, None).is_none());
    }

    #[test]
    fn post_start_features_an_install_order_cycle_warns_and_keeps_only_the_sandboxs() {
        let props: SandboxProperties = toml::from_str(
            "postStartCommand = \"own\"\nfeatures = { \"ghcr.io/x/f/a:1\" = true, \"ghcr.io/x/f/b:1\" = true }",
        )
        .unwrap();
        let (features, warnings) = post_start_features(&props, |reference, source| {
            let mut feature = fake_resolve(reference, source)?;
            if reference == "ghcr.io/x/f/b:1" {
                feature.metadata.installs_after = vec!["ghcr.io/x/f/a".into()];
            }
            Ok(feature)
        });
        assert!(features.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].ends_with("(the features' postStartCommands are skipped)"), "{warnings:?}");
        let steps = run::hook_steps(run::Hook::PostStart, &features, &props);
        assert_eq!(steps.iter().map(|s| s.label.as_str()).collect::<Vec<_>>(), ["postStartCommand"]);
    }
}
