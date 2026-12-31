//! Port forwarding route resolution (docs/architecture/daemon/forwards.md,
//! *Routes*): a `(instance?, service?, port)` request to a dial target for
//! the host forwarder. [`plan`] is pure; [`resolver`] (unix-only, as
//! `Route` is) is what the forwarder calls on every (re)spawn, reloading
//! config and state each call so a `service rebuild` or an instance restart
//! heals without restarting the forward.
//!
//! `instance_key` is always an *exact* state key: the caller resolves a
//! user-supplied name via [`super::resolve_instance`] once, up front, never
//! in [`plan`] or the resolver, since that prompts on a TTY and they run on
//! the forwarder's worker thread. The resolver is quiet (failures are its
//! `Err` string) and caches the injection fallback's arch for the forward's
//! lifetime. A sandbox from a foreign config root doesn't resolve, so
//! `references` is also the config-root filter; an unreferenced or
//! not-running service still plans `[Inject]`, leaving the edge to report
//! it. `validate_port_spec` has no unix-only types so the TUI validates as
//! the CLI does. clap fills the optional leading `name` first, so `port
//! --service redis 6379` arrives with `name = "6379"`: `split_target` moves
//! it back. The foreground flow ends on SIGINT, killing the process group
//! so the exec children die with it.

#![cfg_attr(
    not(unix),
    allow(dead_code, reason = "forwarding is unix-only (the mux is): off unix only the planner compiles")
)]

use std::collections::BTreeSet;

use anyhow::Result;

use crate::config::{Config, ServiceScope};
use crate::devsbd::format_procs;
#[cfg(unix)]
use crate::devsbd::forward::HostPort;
use crate::runtime::{default_runtime, ContainerRef, Runtime};
use crate::state::{Instance, State};

use super::services;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Planned {
    Instance { key: String, container: ContainerRef },
    ViaInstance { key: String, container: ContainerRef, alias: String, service_container: ContainerRef },
    Inject { service_container: ContainerRef },
}

const OWN_PORTS: &str = "what it listens on is on this host already, so there is nothing to forward";

fn own_ports(info: &Instance) -> String {
    match crate::render::ports(&info.ports) {
        given if given.is_empty() => OWN_PORTS.to_string(),
        given => format!("{OWN_PORTS}. Its ports: {given}"),
    }
}

pub fn plan(
    config: &Config,
    state: &State,
    running: &BTreeSet<String>,
    project: &str,
    instance_key: Option<&str>,
    service: Option<&str>,
) -> Result<Vec<Planned>, String> {
    match service {
        None => {
            let key = instance_key.ok_or("no instance or service named")?;
            let info = state
                .instances
                .get(key)
                .ok_or_else(|| format!("no sandbox instance `{key}`"))?;
            let container = info.contained(key, &own_ports(info)).map_err(|e| e.to_string())?;
            if !running.contains(key) {
                return Err(format!("instance `{key}` is not running (devsandbox start {key})"));
            }
            Ok(vec![Planned::Instance { key: key.to_string(), container }])
        }
        Some(service) => {
            let scope = config
                .resolve_service(service)
                .map_err(|e| format!("{e:#}"))?
                .spec
                .scope;

            let mut plans = Vec::new();
            match scope {
                ServiceScope::Isolated => {
                    let key = instance_key.ok_or_else(|| {
                        format!("service `{service}` is isolated: name the instance")
                    })?;
                    if let Some(info) = state.instances.get(key) {
                        if !references(config, &info.sandbox, service) {
                            return Err(format!("instance `{key}` doesn't use service `{service}`"));
                        }
                    }
                    if let Some(via) = via_instance(config, state, running, scope, project, key, service) {
                        plans.push(via);
                    }
                    plans.push(Planned::Inject {
                        service_container: service_container_ref(scope, state, project, key, service),
                    });
                }
                ServiceScope::Global => {
                    let runtime = global_runtime(config, state, running, project, instance_key, service, default_runtime());
                    let via = instance_key
                        .and_then(|key| via_instance(config, state, running, scope, project, key, service))
                        .or_else(|| first_referencing(config, state, running, scope, project, runtime, service));
                    if let Some(via) = via {
                        plans.push(via);
                    }
                    plans.push(Planned::Inject {
                        service_container: global_service_ref(runtime, project, service),
                    });
                }
            }
            Ok(plans)
        }
    }
}

fn parse_lsof_f(out: &str) -> Vec<(u32, String)> {
    let mut procs = Vec::new();
    let mut pid: Option<u32> = None;
    for line in out.lines() {
        let Some((tag, rest)) = line.split_at_checked(1) else {
            continue;
        };
        match tag {
            "p" => pid = rest.parse::<u32>().ok(),
            "c" => {
                if let Some(pid) = pid {
                    let pair = (pid, rest.to_string());
                    if !procs.contains(&pair) {
                        procs.push(pair);
                    }
                }
            }
            _ => {}
        }
    }
    procs
}

pub(crate) fn listening_procs(container: &ContainerRef, port: u16) -> Option<String> {
    let out = container
        .backend()
        .output_quiet(&[
            "exec",
            "-u",
            "root",
            &container.name,
            "lsof",
            "-nP",
            &format!("-iTCP:{port}"),
            "-sTCP:LISTEN",
            "-Fpc",
        ])
        .ok()?;
    format_procs(&parse_lsof_f(&out))
}

fn global_service_ref(runtime: Runtime, project: &str, service: &str) -> ContainerRef {
    ContainerRef::new(runtime, services::service_container(project, service))
}

fn global_runtime(
    config: &Config,
    state: &State,
    running: &BTreeSet<String>,
    project: &str,
    key: Option<&str>,
    service: &str,
    default: Runtime,
) -> Runtime {
    let uses = |i: &Instance| i.in_project(project) && references(config, &i.sandbox, service);
    if let Some(named) = key.and_then(|key| state.instances.get(key)).filter(|i| uses(i)).and_then(Instance::services_runtime) {
        return named;
    }
    let users: Vec<(&String, Runtime)> =
        state.instances.iter().filter(|(_, i)| uses(i)).filter_map(|(k, i)| Some((k, i.services_runtime()?))).collect();
    let pick = |up: bool| {
        users.iter().filter(|(k, _)| !up || running.contains(*k)).map(|(_, rt)| *rt).min_by_key(|rt| *rt != default)
    };
    pick(true).or_else(|| pick(false)).unwrap_or(default)
}

fn service_container_ref(scope: ServiceScope, state: &State, project: &str, key: &str, service: &str) -> ContainerRef {
    let recorded = state.instances.get(key);
    let runtime = recorded.and_then(Instance::services_runtime).unwrap_or_else(default_runtime);
    let id = recorded.map_or(key, |i| i.instance_id.as_str());
    match scope {
        ServiceScope::Isolated => ContainerRef::new(runtime, services::isolated_service_container(project, id, service)),
        ServiceScope::Global => global_service_ref(runtime, project, service),
    }
}

fn via_instance(
    config: &Config,
    state: &State,
    running: &BTreeSet<String>,
    scope: ServiceScope,
    project: &str,
    key: &str,
    service: &str,
) -> Option<Planned> {
    let info = state.instances.get(key)?;
    if !running.contains(key) || !references(config, &info.sandbox, service) {
        return None;
    }
    Some(Planned::ViaInstance {
        key: key.to_string(),
        container: info.container_ref()?,
        alias: service.to_string(),
        service_container: service_container_ref(scope, state, project, key, service),
    })
}

fn first_referencing(
    config: &Config,
    state: &State,
    running: &BTreeSet<String>,
    scope: ServiceScope,
    project: &str,
    runtime: Runtime,
    service: &str,
) -> Option<Planned> {
    state.instances.iter().find_map(|(key, info)| {
        let uses = info.in_project(project) && references(config, &info.sandbox, service);
        let container = info.container_ref().filter(|c| uses && c.runtime == runtime && running.contains(key))?;
        Some(Planned::ViaInstance {
            key: key.clone(),
            container,
            alias: service.to_string(),
            service_container: service_container_ref(scope, state, project, key, service),
        })
    })
}

pub(crate) fn uses_service(config: &Config, state: &State, key: Option<&str>, service: &str) -> bool {
    state
        .instances
        .iter()
        .filter(|(k, _)| key.is_none_or(|key| key == k.as_str()))
        .any(|(_, i)| references(config, &i.sandbox, service))
}

pub(crate) fn service_container_for(
    config: &Config,
    state: &State,
    project: &str,
    key: &str,
    service: &str,
) -> Result<ContainerRef, String> {
    let info = state.instances.get(key).ok_or_else(|| format!("no sandbox instance `{key}`"))?;
    if !references(config, &info.sandbox, service) {
        return Err(format!("instance `{key}` doesn't use service `{service}`"));
    }
    let scope = config.resolve_service(service).map_err(|e| format!("{e:#}"))?.spec.scope;
    Ok(service_container_ref(scope, state, project, key, service))
}

pub(super) fn references(config: &Config, sandbox: &str, service: &str) -> bool {
    config
        .resolve_sandbox(sandbox)
        .ok()
        .and_then(|s| s.properties.services)
        .is_some_and(|svcs| svcs.iter().any(|s| s == service))
}

#[cfg(unix)]
pub fn resolver(
    dir: std::path::PathBuf,
    instance_key: Option<String>,
    service: Option<String>,
    port: u16,
) -> Box<dyn Fn() -> Result<crate::devsbd::forward::Route, String> + Send + Sync> {
    resolver_in(dir, instance_key, service, port, default_state())
}

#[cfg(unix)]
pub type LoadState = std::sync::Arc<dyn Fn() -> Result<State, String> + Send + Sync>;

#[cfg(unix)]
pub fn default_state() -> LoadState {
    std::sync::Arc::new(|| State::load().map_err(|e| format!("{e:#}")))
}

#[cfg(unix)]
pub fn resolver_in(
    dir: std::path::PathBuf,
    instance_key: Option<String>,
    service: Option<String>,
    port: u16,
    load: LoadState,
) -> Box<dyn Fn() -> Result<crate::devsbd::forward::Route, String> + Send + Sync> {
    use std::sync::Mutex;

    let inject_arch_cached_across_respawns: Mutex<std::collections::BTreeMap<ContainerRef, crate::devsbd::Arch>> = Mutex::default();

    Box::new(move || {
        let config = Config::load(&dir).map_err(|e| format!("{e:#}"))?;
        let state = load()?;
        let project = services::project_id(&dir).map_err(|e| format!("{e:#}"))?;
        let running: BTreeSet<String> = state
            .instances
            .iter()
            .filter(|(_, i)| i.container_ref().is_some_and(|c| services::container_running(c.backend(), &c.name)))
            .map(|(key, _)| key.clone())
            .collect();

        let plans = plan(
            &config,
            &state,
            &running,
            &project,
            instance_key.as_deref(),
            service.as_deref(),
        )?;

        let mut last_err = "no route".to_string();
        for planned in plans {
            match planned {
                Planned::Instance { key, container } => {
                    let info = state.instances.get(&key).ok_or_else(|| format!("no sandbox instance `{key}`"))?;
                    if let Some(why) = crate::credentials::instance::forward_refusal(&info.claims, info.intercept.as_ref(), &key, port) {
                        return Err(why);
                    }
                    match crate::devsbd::ensure_recorded(&key, info, true) {
                        Some(arch) => {
                            return Ok(crate::devsbd::forward::Route {
                                process_container: container.clone(),
                                container,
                                arch: Some(arch),
                                host: "127.0.0.1".into(),
                                port,
                                label: format!("{key}:{port}"),
                                agent: crate::credentials::instance::git_hosts(&info.claims).is_empty(),
                            });
                        }
                        None => return Err(format!("devsbd couldn't run in `{container}`")),
                    }
                }
                Planned::ViaInstance { key, container, alias, service_container } => {
                    let info = state.instances.get(&key).ok_or_else(|| format!("no sandbox instance `{key}`"))?;
                    match crate::devsbd::ensure_recorded(&key, info, true) {
                        Some(arch) => {
                            return Ok(crate::devsbd::forward::Route {
                                container,
                                arch: Some(arch),
                                host: alias.clone(),
                                port,
                                label: format!("{alias}:{port} (via instance {key})"),
                                process_container: service_container,
                                agent: crate::credentials::instance::git_hosts(&info.claims).is_empty(),
                            });
                        }
                        None => last_err = format!("devsbd couldn't run in `{container}`"),
                    }
                }
                Planned::Inject { service_container } => {
                    if !services::container_running(service_container.backend(), &service_container.name) {
                        let name = service.as_deref().unwrap_or_default();
                        return Err(format!("no running container for service `{name}`"));
                    }
                    let cached = inject_arch_cached_across_respawns.lock().unwrap().get(&service_container).copied();
                    match crate::devsbd::ensure(service_container.backend(), &service_container.name, cached, true) {
                        Some(arch) => {
                            inject_arch_cached_across_respawns.lock().unwrap().insert(service_container.clone(), arch);
                            let alias = service.as_deref().unwrap_or_default();
                            return Ok(crate::devsbd::forward::Route {
                                process_container: service_container.clone(),
                                container: service_container,
                                arch: Some(arch),
                                host: "127.0.0.1".into(),
                                port,
                                label: format!("{alias}:{port}"),
                                agent: true,
                            });
                        }
                        None => {
                            return Err(format!(
                                "devsbd couldn't run in `{service_container}` (image has no /bin/sh?)"
                            ));
                        }
                    }
                }
            }
        }
        Err(last_err)
    })
}

pub fn validate_port_spec(spec: &str) -> Result<(Option<u16>, u16), String> {
    let parse = |s: &str, what: &str| -> Result<u16, String> {
        if s.is_empty() {
            return Err(format!("port spec `{spec}`: {what} is empty"));
        }
        match s.parse::<u16>() {
            Ok(0) => Err(format!("port spec `{spec}`: {what} must not be 0")),
            Ok(p) => Ok(p),
            Err(_) => Err(format!("port spec `{spec}`: {what} `{s}` is not a port number")),
        }
    };
    match spec.split(':').collect::<Vec<_>>().as_slice() {
        [port] => Ok((None, parse(port, "port")?)),
        [host, container] => Ok((Some(parse(host, "host port")?), parse(container, "container port")?)),
        _ => Err(format!("port spec `{spec}`: expected `<port>` or `<host>:<port>`")),
    }
}

#[cfg(unix)]
pub fn parse_port_spec(spec: &str) -> Result<(HostPort, u16), String> {
    match validate_port_spec(spec)? {
        (None, p) => Ok((HostPort::Prefer(p), p)),
        (Some(h), c) => Ok((HostPort::Fixed(h), c)),
    }
}

#[cfg(unix)]
fn state_change_line(
    prev: &crate::devsbd::forward::ForwardState,
    new: &crate::devsbd::forward::ForwardState,
    local_port: u16,
) -> Option<String> {
    use crate::devsbd::forward::ForwardState::*;
    if prev == new {
        return None;
    }
    match new {
        Active => Some(format!("note: {local_port}: reconnected")),
        Connecting => Some(format!("note: {local_port}: reconnecting")),
        Error(reason) => Some(format!("note: {local_port}: {reason}")),
    }
}

#[cfg(unix)]
pub(crate) fn split_target(name: Option<String>, has_service: bool, mut ports: Vec<String>) -> (Option<String>, Vec<String>) {
    match name {
        Some(n) if has_service && parse_port_spec(&n).is_ok() => {
            ports.insert(0, n);
            (None, ports)
        }
        other => (other, ports),
    }
}

#[cfg(unix)]
pub fn port(
    dir: std::path::PathBuf,
    name: Option<String>,
    service: Option<String>,
    address: std::net::IpAddr,
    ports: Vec<String>,
) -> Result<()> {
    use crate::devsbd::forward::local_opener;

    let (name, ports) = split_target(name, service.is_some(), ports);
    let specs = parse_specs(name.is_some(), service.is_some(), &ports)?;

    let instance_key = match &name {
        Some(name) => {
            let state = State::load()?;
            Some(super::resolve_instance(&state, name)?)
        }
        None => None,
    };

    forward_until_interrupted(
        address,
        &specs,
        |container_port| local_opener(resolver(dir.clone(), instance_key.clone(), service.clone(), container_port)),
        || Box::new(listening_procs),
    )
}

#[cfg(unix)]
pub fn port_remote(
    entry: crate::serve::machines::Entry,
    root: std::path::PathBuf,
    name: Option<String>,
    service: Option<String>,
    address: std::net::IpAddr,
    ports: Vec<String>,
) -> Result<()> {
    use std::sync::Arc;

    use super::tunnel::{Request, Via};
    use crate::serve::endpoint;

    let specs = parse_specs(name.is_some(), service.is_some(), &ports)?;
    let dir = endpoint::socket_dir()?;
    let target = Arc::new((entry.name, root, name, service, dir));
    forward_until_interrupted(
        address,
        &specs,
        |container_port| {
            let target = Arc::clone(&target);
            let machine = target.0.clone();
            super::tunnel::remote_opener(
                machine,
                Box::new(move || {
                    let (_, root, name, service, dir) = &*target;
                    let request = Request { root: root.clone(), instance: name.clone(), service: service.clone(), port: container_port };
                    Ok(Via::Fleet { dir: dir.clone(), request })
                }),
            )
        },
        || Box::new(|_: &ContainerRef, _: u16| None),
    )
}

#[cfg(unix)]
fn parse_specs(has_name: bool, has_service: bool, ports: &[String]) -> Result<Vec<(HostPort, u16)>> {
    use anyhow::bail;

    if !has_name && !has_service {
        bail!("name an instance or a service: `devsandbox port <instance> <port>` or `devsandbox port --service <svc> <port>`");
    }
    if ports.is_empty() {
        bail!("give at least one port to forward, e.g. `devsandbox port <instance> 3000`");
    }
    ports.iter().map(|s| parse_port_spec(s)).collect::<Result<_, _>>().map_err(|e| anyhow::anyhow!(e))
}

#[cfg(unix)]
type Probe = crate::devsbd::forward::Probe;

#[cfg(unix)]
fn forward_until_interrupted(
    address: std::net::IpAddr,
    specs: &[(HostPort, u16)],
    open: impl Fn(u16) -> crate::devsbd::forward::Opener,
    probe: impl Fn() -> Probe,
) -> Result<()> {
    use std::time::{Duration, Instant};

    use anyhow::{bail, Context};

    use crate::devsbd::forward::{Forward, ForwardSpec, ForwardState};

    let mut forwards: Vec<Forward> = Vec::with_capacity(specs.len());
    for (host_port, container_port) in specs {
        let open = open(*container_port);
        let probe = probe();
        let forward = Forward::start(ForwardSpec { bind: address, host_port: *host_port, open, probe })
            .with_context(|| match host_port {
                HostPort::Fixed(p) => format!("host port {p} is in use"),
                HostPort::Prefer(p) => format!("binding host port {p}"),
            })?;
        forwards.push(forward);
    }

    let first_outcome_deadline = Instant::now() + Duration::from_secs(20);
    for forward in &forwards {
        loop {
            let status = forward.status();
            match &status.state {
                ForwardState::Active => break,
                ForwardState::Error(reason) => {
                    let label = first_outcome_label(&status);
                    bail!("{label}: {reason}");
                }
                ForwardState::Connecting => {
                    if Instant::now() >= first_outcome_deadline {
                        let label = first_outcome_label(&status);
                        bail!("{label}: timed out waiting to connect");
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
    }

    let style = crate::style::Style::stdout();
    let mut prev_states: Vec<ForwardState> = Vec::with_capacity(forwards.len());
    let mut prev_procs: Vec<Option<String>> = Vec::with_capacity(forwards.len());
    for (forward, (host_port, _)) in forwards.iter().zip(specs) {
        let status = forward.status();
        println!("{}", mapping_line(style, &status, *host_port));
        prev_states.push(status.state.clone());
        prev_procs.push(status.process.clone());
    }
    eprintln!("forwarding; press Ctrl-C to stop");

    loop {
        std::thread::sleep(Duration::from_millis(250));
        for ((forward, (host_port, _)), (prev, prev_proc)) in forwards
            .iter()
            .zip(specs)
            .zip(prev_states.iter_mut().zip(prev_procs.iter_mut()))
        {
            let status = forward.status();
            let local_port = status.local_addr.port();
            if let Some(line) = state_change_line(prev, &status.state, local_port) {
                eprintln!("{line}");
            }
            *prev = status.state.clone();
            if let Some(line) = process_reprint_line(style, prev_proc, &status, *host_port) {
                println!("{line}");
            }
            *prev_proc = status.process.clone();
            for note in forward.drain_notes() {
                crate::note!("{local_port}: {note}");
            }
        }
    }
}

#[cfg(unix)]
fn first_outcome_label(status: &crate::devsbd::forward::ForwardStatus) -> String {
    if status.route_label.is_empty() {
        status.local_addr.to_string()
    } else {
        status.route_label.clone()
    }
}

#[cfg(unix)]
fn mapping_line(style: crate::style::Style, status: &crate::devsbd::forward::ForwardStatus, host_port: HostPort) -> String {
    let local = status.local_addr;
    let base = format!("{} -> {}", style.paint(crate::style::Role::Name, &local.to_string()), status.route_label);
    let base = match host_port {
        HostPort::Prefer(requested) if local.port() != requested => {
            format!("{base} {}", style.warn(&format!("({requested} was in use)")))
        }
        _ => base,
    };
    match &status.process {
        Some(process) => format!("{base} [{}]", style.dim(process)),
        None => base,
    }
}

#[cfg(unix)]
fn process_reprint_line(
    style: crate::style::Style,
    prev: &Option<String>,
    status: &crate::devsbd::forward::ForwardStatus,
    host_port: HostPort,
) -> Option<String> {
    match &status.process {
        Some(new) if prev.as_deref() != Some(new.as_str()) => Some(mapping_line(style, status, host_port)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_instance_on_the_host_is_refused_with_the_ports_it_was_given() {
        let text = |ports: &str| format!("[instance.ios]\nsandbox = \"ios\"\ncontainer = false\nfolder = \"/f\"\nworkspace = \"/f\"\ncreated_unix = 0\n{ports}");
        let refused = |ports: &str| {
            let state: State = toml::from_str(&text(ports)).unwrap();
            plan(&Config::parse("").unwrap(), &state, &BTreeSet::new(), "p", Some("ios"), None).unwrap_err()
        };
        let why = "`ios` runs on this host, without a container: what it listens on is on this host already, so there is nothing to forward";
        assert_eq!(refused(""), why);
        let state: State = toml::from_str(&text("services_on = \"podman\"\ninstance_id = \"i\"\n")).unwrap();
        let config = Config::parse("[services.db]\nimage = \"p\"\n[sandbox.ios]\nfolder = \".\"\nisolation = \"none\"\nservices = [\"db\"]\n").unwrap();
        let service = plan(&config, &state, &BTreeSet::new(), "p", Some("ios"), Some("db")).unwrap();
        let db = ContainerRef::new(Runtime::Podman, services::isolated_service_container("p", "i", "db"));
        assert_eq!(service, [Planned::Inject { service_container: db }], "straight into the service, on its runtime");
        assert_eq!(refused("[instance.ios.ports]\nAPI = 4000\nPORT = 3001\n"), format!("{why}. Its ports: API=4000, PORT=3001"));
    }
    use std::time::Duration;

    const CONFIG: &str = r#"
[services.db]
image = "postgres"
scope = "isolated"

[services.cache]
image = "redis"
scope = "global"

[sandbox.app]
folder = "../app"
image = "node"
services = ["db", "cache"]

[sandbox.plain]
folder = "../plain"
image = "node"
"#;

    const PROJECT: &str = "proj1234";

    #[cfg(unix)]
    #[test]
    fn specs_parse_up_front() {
        let ports = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_specs(true, false, &ports(&["3000", "8000:80"])).unwrap(),
            vec![(HostPort::Prefer(3000), 3000), (HostPort::Fixed(8000), 80)]
        );
        assert!(parse_specs(false, true, &ports(&["6379"])).is_ok());
        assert!(parse_specs(false, false, &ports(&["3000"])).unwrap_err().to_string().starts_with("name an instance or a service"));
        assert!(parse_specs(true, false, &[]).unwrap_err().to_string().starts_with("give at least one port"));
        assert!(parse_specs(true, false, &ports(&["3000", "nope"])).is_err());
    }

    fn other_than_default() -> Runtime {
        if default_runtime() == Runtime::Podman { Runtime::Docker } else { Runtime::Podman }
    }

    fn own(name: &str) -> ContainerRef {
        ContainerRef::new(other_than_default(), name)
    }

    fn on_default(name: &str) -> ContainerRef {
        ContainerRef::new(default_runtime(), name)
    }

    fn config() -> Config {
        Config::parse(CONFIG).unwrap()
    }

    fn instance(sandbox: &str, id: &str) -> Instance {
        Instance {
            sandbox: sandbox.into(),
            instance_id: id.into(),
            project: String::new(),
            container: format!("devsandbox-{id}").into(),
            runtime: Some(other_than_default()),
            services_on: None,
            folder: Default::default(),
            base_folder: Default::default(),
            checkout: None,
            worktree: None,
            branch: None,
            branch_created: true,
            folders: Vec::new(),
            shell_history: None,
            workspace: String::new(),
            workspace_file: None,
            remote_env: Default::default(),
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

    fn state() -> State {
        let mut state = State::default();
        state.instances.insert("app-1".into(), instance("app", "app-1"));
        state.instances.insert("app-2".into(), instance("app", "app-2"));
        state.instances.insert("plain-1".into(), instance("plain", "plain-1"));
        state.instances.insert("foreign".into(), instance("elsewhere", "foreign"));
        state
    }

    fn running(keys: &[&str]) -> BTreeSet<String> {
        keys.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn instance_forward_running_yields_instance() {
        let plans =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, Some("app-1"), None).unwrap();
        assert_eq!(
            plans,
            vec![Planned::Instance { key: "app-1".into(), container: own("devsandbox-app-1") }]
        );
    }

    #[test]
    fn instance_forward_not_running_names_the_fix() {
        let err = plan(&config(), &state(), &running(&[]), PROJECT, Some("app-1"), None).unwrap_err();
        assert_eq!(err, "instance `app-1` is not running (devsandbox start app-1)");
    }

    #[test]
    fn instance_forward_unknown_key_errors() {
        let err =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, Some("ghost"), None).unwrap_err();
        assert_eq!(err, "no sandbox instance `ghost`");
    }

    #[test]
    fn no_instance_and_no_service_errors() {
        let err = plan(&config(), &state(), &running(&[]), PROJECT, None, None).unwrap_err();
        assert_eq!(err, "no instance or service named");
    }

    #[test]
    fn unknown_service_surfaces_config_error() {
        let err =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, Some("app-1"), Some("nope"))
                .unwrap_err();
        assert!(err.contains("unknown service `nope`"), "{err}");
    }

    #[test]
    fn isolated_needs_a_named_instance() {
        let err =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, None, Some("db")).unwrap_err();
        assert_eq!(err, "service `db` is isolated: name the instance");
    }

    #[test]
    fn isolated_running_referencing_instance_via_then_inject() {
        let plans =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, Some("app-1"), Some("db"))
                .unwrap();
        assert_eq!(
            plans,
            vec![
                Planned::ViaInstance {
                    key: "app-1".into(),
                    container: own("devsandbox-app-1"),
                    alias: "db".into(),
                    service_container: own(&services::isolated_service_container(PROJECT, "app-1", "db")),
                },
                Planned::Inject {
                    service_container: own(&services::isolated_service_container(PROJECT, "app-1", "db")),
                },
            ]
        );
    }

    #[test]
    fn isolated_stopped_instance_yields_only_inject() {
        let plans = plan(&config(), &state(), &running(&[]), PROJECT, Some("app-1"), Some("db")).unwrap();
        assert_eq!(
            plans,
            vec![Planned::Inject {
                service_container: own(&services::isolated_service_container(PROJECT, "app-1", "db")),
            }]
        );
    }

    #[test]
    fn isolated_uses_persistent_id_for_container_after_rename() {
        let mut state = State::default();
        state.instances.insert("app-renamed".into(), instance("app", "app-1"));
        let plans = plan(
            &config(),
            &state,
            &running(&["app-renamed"]),
            PROJECT,
            Some("app-renamed"),
            Some("db"),
        )
        .unwrap();
        assert_eq!(
            plans[1],
            Planned::Inject {
                service_container: own(&services::isolated_service_container(PROJECT, "app-1", "db")),
            }
        );
    }

    #[test]
    fn isolated_instance_not_referencing_errors() {
        let err =
            plan(&config(), &state(), &running(&["plain-1"]), PROJECT, Some("plain-1"), Some("db"))
                .unwrap_err();
        assert_eq!(err, "instance `plain-1` doesn't use service `db`");
    }

    #[test]
    fn an_instances_service_container_by_scope() {
        let mut state = state();
        state.instances.insert("app-renamed".into(), instance("app", "app-9"));
        let c = |key: &str, svc: &str| service_container_for(&config(), &state, PROJECT, key, svc);
        assert_eq!(c("app-1", "db").unwrap(), own(&services::isolated_service_container(PROJECT, "app-1", "db")));
        assert_eq!(c("app-renamed", "db").unwrap(), own(&services::isolated_service_container(PROJECT, "app-9", "db")), "by id");
        assert_eq!(c("app-2", "cache").unwrap(), own(&services::service_container(PROJECT, "cache")), "global: the copy on its runtime");
        assert_eq!(c("plain-1", "db").unwrap_err(), "instance `plain-1` doesn't use service `db`");
        assert_eq!(c("foreign", "db").unwrap_err(), "instance `foreign` doesn't use service `db`", "another root's sandbox");
        assert_eq!(c("nope", "db").unwrap_err(), "no sandbox instance `nope`");
    }

    #[test]
    fn global_named_running_referencing_instance_wins() {
        let plans =
            plan(&config(), &state(), &running(&["app-1", "app-2"]), PROJECT, Some("app-2"), Some("cache"))
                .unwrap();
        assert_eq!(
            plans,
            vec![
                Planned::ViaInstance {
                    key: "app-2".into(),
                    container: own("devsandbox-app-2"),
                    alias: "cache".into(),
                    service_container: own(&services::service_container(PROJECT, "cache")),
                },
                Planned::Inject { service_container: own(&services::service_container(PROJECT, "cache")) },
            ]
        );
    }

    #[test]
    fn global_no_instance_falls_to_first_running_referencing_by_key() {
        let plans =
            plan(&config(), &state(), &running(&["app-1", "app-2"]), PROJECT, None, Some("cache"))
                .unwrap();
        assert_eq!(
            plans[0],
            Planned::ViaInstance {
                key: "app-1".into(),
                container: own("devsandbox-app-1"),
                alias: "cache".into(),
                service_container: own(&services::service_container(PROJECT, "cache")),
            }
        );
    }

    #[test]
    fn global_named_stopped_falls_back_to_another_running_referencer() {
        let plans =
            plan(&config(), &state(), &running(&["app-1"]), PROJECT, Some("app-2"), Some("cache"))
                .unwrap();
        assert_eq!(
            plans[0],
            Planned::ViaInstance {
                key: "app-1".into(),
                container: own("devsandbox-app-1"),
                alias: "cache".into(),
                service_container: own(&services::service_container(PROJECT, "cache")),
            }
        );
    }

    #[test]
    fn global_no_running_referencer_yields_only_inject() {
        let plans = plan(&config(), &state(), &running(&["plain-1"]), PROJECT, None, Some("cache")).unwrap();
        assert_eq!(
            plans,
            vec![Planned::Inject { service_container: own(&services::service_container(PROJECT, "cache")) }]
        );
    }

    #[test]
    fn a_global_service_is_reached_on_the_named_instances_runtime_else_the_defaults_first() {
        let mut state = state();
        state.instances.get_mut("app-2").unwrap().runtime = Some(default_runtime());
        let cache = |runtime| ContainerRef::new(runtime, services::service_container(PROJECT, "cache"));
        let routes = |up: &[&str], named: Option<&str>| {
            let plans = plan(&config(), &state, &running(up), PROJECT, named, Some("cache")).unwrap();
            let via = plans.iter().find_map(|p| match p {
                Planned::ViaInstance { key, service_container, .. } => Some((key.clone(), service_container.clone())),
                _ => None,
            });
            let Some(Planned::Inject { service_container }) = plans.last() else { panic!("{plans:?}") };
            if let Some((_, through)) = &via {
                assert_eq!(through, service_container, "both routes reach one copy");
            }
            (via.map(|(key, _)| key), service_container.clone())
        };
        let (here, other) = (default_runtime(), other_than_default());
        let both = ["app-1", "app-2"];
        assert_eq!(routes(&both, Some("app-1")), (Some("app-1".into()), cache(other)));
        assert_eq!(routes(&both, Some("app-2")), (Some("app-2".into()), cache(here)));
        assert_eq!(routes(&["app-2"], Some("app-1")), (None, cache(other)), "never another runtime's data");
        assert_eq!(routes(&both, None), (Some("app-2".into()), cache(here)));
        assert_eq!(routes(&["app-1"], None), (Some("app-1".into()), cache(other)));
        assert_eq!(routes(&[], None), (None, cache(here)));
        let nobody = plan(&config(), &State::default(), &running(&[]), PROJECT, None, Some("cache")).unwrap();
        assert_eq!(nobody, [Planned::Inject { service_container: cache(here) }]);

        state.instances.remove("app-2");
        state.instances.get_mut("app-1").unwrap().project = "another".into();
        let foreign = plan(&config(), &state, &running(&["app-1"]), PROJECT, None, Some("cache")).unwrap();
        assert_eq!(foreign, [Planned::Inject { service_container: cache(here) }], "another root's sandbox of that name");
    }

    #[test]
    fn global_named_non_referencing_still_finds_another_referencer() {
        let plans = plan(
            &config(),
            &state(),
            &running(&["plain-1", "app-1"]),
            PROJECT,
            Some("plain-1"),
            Some("cache"),
        )
        .unwrap();
        assert_eq!(
            plans[0],
            Planned::ViaInstance {
                key: "app-1".into(),
                container: own("devsandbox-app-1"),
                alias: "cache".into(),
                service_container: own(&services::service_container(PROJECT, "cache")),
            }
        );
    }

    #[test]
    fn split_target_moves_a_leading_port_to_ports_only_with_service() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(split_target(Some("6379".into()), true, vec![]), (None, s(&["6379"])));
        assert_eq!(split_target(Some("1:2".into()), true, s(&["3"])), (None, s(&["1:2", "3"])));
        assert_eq!(split_target(Some("api".into()), true, s(&["5432"])), (Some("api".into()), s(&["5432"])));
        assert_eq!(split_target(Some("3000".into()), false, vec![]), (Some("3000".into()), vec![]));
    }

    #[test]
    fn parse_port_spec_table() {
        use HostPort::{Fixed, Prefer};

        let ok: &[(&str, (HostPort, u16))] = &[
            ("3000", (Prefer(3000), 3000)),
            ("8080:3000", (Fixed(8080), 3000)),
            ("1:65535", (Fixed(1), 65535)),
        ];
        for (spec, want) in ok {
            assert_eq!(parse_port_spec(spec), Ok(*want), "spec `{spec}`");
        }

        let err: &[&str] = &[
            "",
            "0",
            "8080:0",
            "0:3000",
            "abc",
            "8080:abc",
            "8080:3000:1",
            ":3000",
            "8080:",
            "70000",
        ];
        for spec in err {
            assert!(parse_port_spec(spec).is_err(), "spec `{spec}` should be rejected");
        }
    }

    #[test]
    fn state_change_line_transitions() {
        use crate::devsbd::forward::ForwardState::*;

        assert_eq!(state_change_line(&Active, &Active, 3000), None);
        assert_eq!(state_change_line(&Connecting, &Connecting, 3000), None);

        assert_eq!(
            state_change_line(&Active, &Connecting, 3000),
            Some("note: 3000: reconnecting".to_string())
        );
        assert_eq!(
            state_change_line(&Connecting, &Active, 3000),
            Some("note: 3000: reconnected".to_string())
        );
        assert_eq!(
            state_change_line(&Active, &Error("dead".into()), 5432),
            Some("note: 5432: dead".to_string())
        );
    }

    #[test]
    fn parse_lsof_f_table_ignores_other_fields_dedupes_v4_and_v6_and_drops_a_c_line_without_a_p() {
        assert_eq!(parse_lsof_f(""), Vec::<(u32, String)>::new());

        assert_eq!(
            parse_lsof_f("p412\ncnode\nf5\nn127.0.0.1:3000\n"),
            vec![(412, "node".to_string())]
        );

        assert_eq!(
            parse_lsof_f("p1\ncnginx\np2\ncredis\n"),
            vec![(1, "nginx".to_string()), (2, "redis".to_string())]
        );

        assert_eq!(
            parse_lsof_f("p412\ncnode\nfIPv4\np412\ncnode\nfIPv6\n"),
            vec![(412, "node".to_string())]
        );

        assert_eq!(parse_lsof_f("cghost\np7\ncsh\n"), vec![(7, "sh".to_string())]);
    }

    #[test]
    fn format_procs_table() {
        assert_eq!(format_procs(&[]), None);
        assert_eq!(format_procs(&[(412, "node".into())]), Some("node (pid 412)".to_string()));
        assert_eq!(
            format_procs(&[(1, "nginx".into()), (2, "redis".into())]),
            Some("nginx (pid 1), redis (pid 2)".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn mapping_line_says_why_a_prefer_fallback_port_differs() {
        use crate::devsbd::forward::{ForwardState, ForwardStatus};
        use std::net::{Ipv4Addr, SocketAddr};

        let status = ForwardStatus {
            local_addr: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 3001),
            route_label: "api:3000".into(),
            state: ForwardState::Active,
            open_conns: 0,
            idle_since: None,
            process: None,
        };
        let plain = crate::style::Style::plain();
        assert_eq!(mapping_line(plain, &status, HostPort::Prefer(3000)), "127.0.0.1:3001 -> api:3000 (3000 was in use)");
        assert_eq!(mapping_line(plain, &status, HostPort::Fixed(3001)), "127.0.0.1:3001 -> api:3000");
        let on = crate::style::Style { on: true };
        assert_eq!(
            mapping_line(on, &status, HostPort::Prefer(3000)),
            "\x1b[1;36m127.0.0.1:3001\x1b[0m -> api:3000 \x1b[33m(3000 was in use)\x1b[0m"
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_reprint_line_only_on_new_some() {
        use crate::devsbd::forward::{ForwardState, ForwardStatus};
        use std::net::{Ipv4Addr, SocketAddr};

        let status = |process: Option<&str>| ForwardStatus {
            local_addr: SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 3000),
            route_label: "api:3000".into(),
            state: ForwardState::Active,
            open_conns: 0,
            idle_since: None,
            process: process.map(str::to_string),
        };
        let hp = HostPort::Prefer(3000);
        let plain = crate::style::Style::plain();

        assert_eq!(
            process_reprint_line(plain, &None, &status(Some("node (pid 412)")), hp),
            Some("127.0.0.1:3000 -> api:3000 [node (pid 412)]".to_string())
        );
        assert_eq!(
            process_reprint_line(plain, &Some("node (pid 412)".into()), &status(Some("node (pid 412)")), hp),
            None
        );
        assert_eq!(
            process_reprint_line(plain, &Some("node (pid 412)".into()), &status(Some("node (pid 999)")), hp),
            Some("127.0.0.1:3000 -> api:3000 [node (pid 999)]".to_string())
        );
        assert_eq!(process_reprint_line(plain, &Some("node (pid 412)".into()), &status(None), hp), None);
    }

    #[test_utils::docker_test]
    fn listening_procs_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();

        let with = format!("devsandbox-lsof-yes-{stamp}");
        let without = format!("devsandbox-lsof-no-{stamp}");
        let cleanup = || {
            for n in [&with, &without] {
                let _ = crate::test_support::runtime_cmd().args(["rm", "-f", n]).output();
            }
        };
        let run_ok = |args: &[&str]| matches!(crate::test_support::runtime_cmd().args(args).output(), Ok(o) if o.status.success());

        crate::test_support::with_cleanup(cleanup, || {
            assert!(run_ok(&["run", "-d", "--name", &with, "alpine:3.20", "sleep", "300"]));
            if !run_ok(&["exec", "-u", "root", &with, "apk", "add", "--no-cache", "lsof", "netcat-openbsd"]) {
                return Err("apk add failed (no network?)");
            }
            if !run_ok(&["exec", "-d", "-u", "root", &with, "nc", "-lk", "-s", "127.0.0.1", "-p", "8080"]) {
                return Err("could not start nc listener");
            }
            let mut found = None;
            for _ in 0..50 {
                if let Some(p) = listening_procs(&on_default(&with), 8080) {
                    found = Some(p);
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let found = found.ok_or("listening process never found")?;
            assert!(found.contains("nc"), "expected nc, got `{found}`");
            assert!(found.contains("pid "), "expected a pid, got `{found}`");

            assert!(run_ok(&["run", "-d", "--name", &without, "alpine:3.20", "sleep", "300"]));
            assert_eq!(listening_procs(&on_default(&without), 8080), None, "no lsof → None");
            Ok(())
        })
    }
}
