//! `devsandbox stop`: an instance's container and its services, or, for one
//! with no container, the sessions and runs that `on_host` finds, then its
//! services (docs/architecture/instances/lifecycle.md, *What still runs*). `--all` is
//! every instance with something running, of either kind. `--no-host`, the
//! daemon's `stop` for a caller that isn't this user's own command line or
//! dashboard, leaves the second kind alone.

use anyhow::{Context, Result};

use super::resolve_instance;
use crate::runtime::{default_runtime, of, Backend, ContainerRow, NAME_PREFIX};
use crate::state::{Instance, State};

pub fn stop(name: Option<String>, all: bool, no_host: bool) -> Result<()> {
    let state = State::load()?;
    if all {
        let mut stopped = 0;
        let mut elsewhere = super::Elsewhere::new(default_runtime());
        let mut failed = Vec::new();
        for (key, info) in &state.instances {
            let Some(container) = info.container_ref() else {
                if let Some(why) = super::in_flight(key, info.progress.as_ref(), info.phase_view().as_ref()).filter(|_| !no_host) {
                    eprintln!("skipping: {why}");
                    continue;
                }
                match (!no_host).then(|| end_on_host(key, info)) {
                    Some(Ok(true)) => stopped += 1,
                    Some(Err(e)) => failed.push(format!("{e:#}")),
                    Some(Ok(false)) | None => {}
                }
                continue;
            };
            if let Some(why) = super::in_flight(key, info.progress.as_ref(), info.phase_view().as_ref()) {
                eprintln!("skipping: {why}");
                continue;
            }
            if elsewhere.skips(key, container.runtime) {
                continue;
            }
            let rt = container.backend();
            let running = rt.is_running(&container.name);
            if elsewhere.or_skip(key, container.runtime, running)?.flatten() != Some(true) {
                continue;
            }
            let services = service_containers(rt, &info.project, &info.instance_id);
            stop_containers(rt, &container.name, &services);
            crate::git_guard::guard_instance(key, info);
            println!("{}", crate::style::Style::stdout().ok(&format!("stopped {key}")));
            stopped += 1;
        }
        elsewhere.finish()?;
        if !failed.is_empty() {
            anyhow::bail!("{}", failed.join("\n"));
        }
        if stopped == 0 {
            println!("{}", crate::style::Style::stdout().dim("nothing to stop"));
        }
        return Ok(());
    }

    let name = name.expect("commands::target fills a name without --all");
    let key = resolve_instance(&state, &name)?;
    let info = state.instances.get(&key).expect("key came from state");
    if info.on_host() && !no_host {
        if let Some(why) = super::in_flight(&key, info.progress.as_ref(), info.phase_view().as_ref()) {
            anyhow::bail!("{why}");
        }
        if !end_on_host(&key, info)? {
            println!("{}", crate::style::Style::stdout().dim(&format!("nothing runs in {key}")));
        }
        return Ok(());
    }
    let container = info.contained(&key, super::NOT_STOPPED_FROM_ELSEWHERE)?;
    if let Some(why) = super::in_flight(&key, info.progress.as_ref(), info.phase_view().as_ref()) {
        anyhow::bail!("{why}");
    }

    let services = service_containers(container.backend(), &info.project, &info.instance_id);
    stop_containers(container.backend(), &container.name, &services);
    crate::git_guard::guard_instance(&key, info);

    println!("{}", crate::style::Style::stdout().ok(&format!("stopped {key}")));
    Ok(())
}

fn end_on_host(key: &str, info: &Instance) -> Result<bool> {
    let ended = end_processes(key, info)?;
    if let Some(ended) = &ended {
        println!("{}", crate::style::Style::stdout().ok(&format!("stopped {key}: ended {ended}")));
    }
    let stopped = stop_services(info).with_context(|| format!("cannot stop the services of `{key}`"))?;
    if !stopped.is_empty() {
        println!("{}", crate::style::Style::stdout().ok(&format!("stopped the services of {key}: {}", stopped.join(", "))));
    }
    Ok(ended.is_some() || !stopped.is_empty())
}

#[cfg(unix)]
fn end_processes(key: &str, info: &Instance) -> Result<Option<String>> {
    let ended = crate::on_host::end_for(key, &info.instance_id)?;
    super::run::os_sandbox::after(info);
    Ok((!ended.is_empty()).then(|| ended.text()))
}

#[cfg(not(unix))]
fn end_processes(_: &str, _: &Instance) -> Result<Option<String>> {
    Ok(None)
}

fn stop_services(info: &Instance) -> Result<Vec<String>> {
    let Some(rt) = info.services_on.map(of) else { return Ok(Vec::new()) };
    let mut stopped = Vec::new();
    for row in rt.list(true, NAME_PREFIX)? {
        if own_service(&row, &info.project, &info.instance_id) && row.is_running() {
            rt.run_checked(&["stop", &row.name])?;
            stopped.push(row.label("devsandbox.service").unwrap_or(&row.name).to_string());
        }
    }
    Ok(stopped)
}

pub(crate) fn own_service(row: &ContainerRow, project: &str, instance_id: &str) -> bool {
    !project.is_empty()
        && row.label("devsandbox.project") == Some(project)
        && row.label("devsandbox.instance") == Some(instance_id)
}

pub(crate) fn service_containers(rt: &dyn Backend, project: &str, instance_id: &str) -> Vec<String> {
    service_containers_in(|| rt.list(true, NAME_PREFIX), project, instance_id)
}

fn service_containers_in(
    list: impl FnOnce() -> Result<Vec<ContainerRow>>,
    project: &str,
    instance_id: &str,
) -> Vec<String> {
    if project.is_empty() {
        return Vec::new();
    }
    match list() {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| own_service(r, project, instance_id))
            .map(|r| r.name)
            .collect(),
        Err(_) => Vec::new(),
    }
}

pub(crate) fn stop_containers(rt: &dyn Backend, container: &str, services: &[String]) {
    let mut targets: Vec<&str> = Vec::with_capacity(services.len() + 1);
    targets.push(container);
    targets.extend(services.iter().map(String::as_str));
    for target in targets {
        let _ = rt.run_inherit(&["stop", target]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_project_has_no_service_containers_without_asking_the_runtime() {
        let got = service_containers_in(|| panic!("the runtime was asked"), "", "abc123");
        assert!(got.is_empty());
    }
}
