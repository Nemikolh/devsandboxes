//! Services (docs/architecture/instances/services.md): names, networks,
//! `ensure_services`, `gc`, `service rebuild` and `service ls`.
//!
//! `project_id` scopes networks, services and image tags so two config
//! roots don't collide. Isolated containers, labels and networks carry the
//! persistent `instance_id`, never the display name, so they survive
//! renames and `service_refs` keys on it. `ensure_network` moves a new
//! network that overlaps what the host reaches to a free /24, as a rootless
//! runtime can't see the host's routes when it picks. Every service
//! container's final `run` argv goes through the key guard (and a fleet
//! worker's policy); a required GPU fails before the image is built or
//! pulled. `build_args` is shared with sandbox image builds.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::{container_drift, subnet};
use crate::commands::Envelope;
use crate::config::{build_inputs, short_hash, Build, Config, ResolvedService, ServiceScope};
use crate::render::Cell;
use crate::style::{Role, Style};
use crate::runtime::{
    backend, default_runtime, Backend, ContainerRow, Runtime, ServiceEndpoint, NAME_PREFIX, RUNTIME_ENV,
};
use crate::state::{Instance, PhaseView, State};

pub fn project_id(dir: &Path) -> Result<String> {
    let canonical = dir
        .canonicalize()
        .with_context(|| format!("cannot resolve {}", dir.display()))?;
    Ok(short_hash(&canonical.to_string_lossy())[..8].to_string())
}

pub fn network_name(project: &str) -> String {
    format!("{NAME_PREFIX}net-{project}")
}

pub fn instance_network(project: &str, instance: &str) -> String {
    format!("{NAME_PREFIX}net-{project}-{instance}")
}

pub fn service_container(project: &str, name: &str) -> String {
    format!("{NAME_PREFIX}svc-{project}-{name}")
}

pub fn isolated_service_container(project: &str, instance: &str, name: &str) -> String {
    format!("{NAME_PREFIX}svc-{project}-{instance}-{name}")
}

pub fn service_image_tag(project: &str, name: &str) -> String {
    format!("{NAME_PREFIX}img-svc-{project}-{name}")
}

const SUBNET_CANDIDATES_TRIED: usize = 3;

pub fn ensure_network(rt: &dyn Backend, network: &str) -> Result<()> {
    if rt.network_exists(network)? {
        return Ok(());
    }
    rt
        .run_checked(&["network", "create", network])
        .with_context(|| format!("cannot create network `{network}` (services need runtime network support)"))?;
    let host = subnet::host_nets();
    let subnets = rt.network_subnets(&[network]).unwrap_or_default();
    let Some((got, hit)) = subnets
        .iter()
        .filter_map(|s| subnet::Net::parse(s))
        .find_map(|n| subnet::conflict(n, &host, true).map(|hit| (n, hit)))
    else {
        return Ok(());
    };
    rt
        .output_quiet(&["network", "rm", network])
        .with_context(|| format!("network `{network}` got {got}, which overlaps the host's {hit}; removing it failed"))?;

    let names = rt.network_names()?;
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let taken: Vec<subnet::Net> =
        rt.network_subnets(&names)?.iter().filter_map(|s| subnet::Net::parse(s)).collect();
    let mut last = None;
    for candidate in subnet::free_subnets(&taken, &host).take(SUBNET_CANDIDATES_TRIED) {
        let cidr = candidate.to_string();
        match rt.output_quiet(&["network", "create", "--subnet", &cidr, network]) {
            Ok(_) => {
                crate::warning!("network `{network}` got {got}, which overlaps the host's {hit}; recreated on {cidr}");
                return Ok(());
            }
            Err(e) => last = Some(e),
        }
    }
    let why = last.map(|e| format!(" ({e:#})")).unwrap_or_default();
    bail!(
        "network `{network}` got {got}, which overlaps the host's {hit}, and no /24 of {} could replace it{why}; \
         set the runtime's `default-address-pools` to ranges clear of the host's networks",
        subnet::FALLBACK
    )
}

pub(crate) fn check_global(config: &Config, rt: &dyn Backend, names: &[String], instance: &str) -> Result<()> {
    check_global_on(config, rt, backend(), names, instance)
}

fn check_global_on(
    config: &Config,
    rt: &dyn Backend,
    global: &dyn Backend,
    names: &[String],
    instance: &str,
) -> Result<()> {
    if rt.runtime() == global.runtime() {
        return Ok(());
    }
    for name in names {
        if config.resolve_service(name)?.spec.scope == ServiceScope::Global {
            let (own, other) = (rt.name(), global.name());
            bail!(
                "`{instance}` runs on {own}, but its global service `{name}` would run on {other}, and one network \
                 can't join both; `{RUNTIME_ENV}={own}` puts the service on {own} too"
            );
        }
    }
    Ok(())
}

pub fn ensure_services(
    rt: &dyn Backend,
    config: &Config,
    dir: &Path,
    project: &str,
    instance_id: &str,
    service_names: &[String],
) -> Result<(Vec<String>, Vec<ServiceEndpoint>)> {
    let mut endpoints = Vec::with_capacity(service_names.len());
    if service_names.is_empty() {
        return Ok((Vec::new(), endpoints));
    }
    let global_net = network_name(project);
    let instance_net = instance_network(project, instance_id);
    let (mut used_global, mut used_isolated) = (false, false);

    for name in service_names {
        let service = config.resolve_service(name)?;
        match service.spec.scope {
            ServiceScope::Global => {
                if !used_global {
                    ensure_network(backend(), &global_net)?;
                    used_global = true;
                }
                let container = service_container(project, name);
                let labels = [
                    format!("devsandbox.service={name}"),
                    format!("devsandbox.project={project}"),
                    "devsandbox.scope=global".to_string(),
                    format!("devsandbox.config_hash={}", service.config_hash),
                ];
                ensure_service(backend(), dir, project, &container, &global_net, &service, &labels)?;
                endpoints.push(ServiceEndpoint { alias: name.clone(), container });
            }
            ServiceScope::Isolated => {
                if !used_isolated {
                    ensure_network(rt, &instance_net)?;
                    used_isolated = true;
                }
                let container = isolated_service_container(project, instance_id, name);
                let labels = [
                    format!("devsandbox.service={name}"),
                    format!("devsandbox.project={project}"),
                    format!("devsandbox.instance={instance_id}"),
                    "devsandbox.scope=isolated".to_string(),
                    format!("devsandbox.config_hash={}", service.config_hash),
                ];
                ensure_service(rt, dir, project, &container, &instance_net, &service, &labels)?;
                endpoints.push(ServiceEndpoint { alias: name.clone(), container });
            }
        }
    }

    let mut networks = Vec::new();
    if used_global {
        networks.push(global_net);
    }
    if used_isolated {
        networks.push(instance_net);
    }
    Ok((networks, endpoints))
}

fn ensure_service(
    rt: &dyn Backend,
    dir: &Path,
    project: &str,
    container: &str,
    network: &str,
    service: &ResolvedService,
    labels: &[String],
) -> Result<()> {
    let policy = crate::worker_policy::Policy::for_dir(dir)?;
    if let Some(policy) = &policy {
        policy.check_service(service)?;
    }
    let build = build_inputs(dir, service.spec.build.as_ref());
    match rt.is_running(container)? {
        Some(running) => {
            if let Some(drift) = container_drift(rt, container, &service.config_hash, &build)? {
                eprintln!(
                    "warning: service `{}` ({container}) drifted since it started: {drift}; \
                     `devsandbox gc` (or remove the instance) then re-run to recreate",
                    service.name
                );
            }
            if !running {
                rt.run_checked(&["start", container])?;
            }
        }
        None => {
            let (gpu_args, warnings) = super::run::gpu_decision(
                service.spec.host_requirements.as_ref().and_then(|h| h.gpu_need()),
                || rt.gpu_support(),
                policy.as_ref().is_none_or(|p| p.allow.gpus),
                Some(&service.name),
            )?;
            for warning in warnings {
                crate::warning!("{warning}");
            }
            let ports: Vec<String> = match &policy {
                Some(_) => service.spec.ports.iter().map(|p| crate::worker_policy::loopback_publish(p)).collect(),
                None => service.spec.ports.clone(),
            };
            let ports = prefer_same_host_ports(rt, container, &ports)?;
            check_port_conflicts(rt, container, &ports)?;
            let image = service_image(rt, dir, project, service)?;
            let labels: Vec<String> = labels.iter().cloned().chain(build.labels()).collect();
            let args = service_run_args(rt, container, network, &image, service, &ports, &labels, &gpu_args);
            crate::key_guard::check_argv(&args)?;
            if let Some(policy) = &policy {
                policy.check_run(&args)?;
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            rt.run_checked(&refs)?;
        }
    }
    Ok(())
}

fn service_image(rt: &dyn Backend, dir: &Path, project: &str, service: &ResolvedService) -> Result<String> {
    if let Some(image) = &service.spec.image {
        return Ok(image.clone());
    }
    let build = service
        .spec
        .build
        .as_ref()
        .expect("resolve_service validates image xor build");
    let dockerfile = build
        .dockerfile
        .as_deref()
        .with_context(|| format!("service `{}`: `build.dockerfile` is required", service.name))?;
    let tag = service_image_tag(project, &service.name);

    let args = build_args(rt, dir, &tag, dockerfile, build, &format!("service `{}`", service.name));
    crate::key_guard::check_argv(&args)?;
    crate::worker_policy::enforce_argv(dir, &args)?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    rt.run_checked(&refs)?;
    Ok(tag)
}

pub fn build_args(
    rt: &dyn Backend,
    dir: &Path,
    tag: &str,
    dockerfile: &str,
    build: &Build,
    what: &str,
) -> Vec<String> {
    let context = build.context.as_deref().unwrap_or(".");
    let mut args: Vec<String> = vec![
        "build".into(),
        "-t".into(),
        tag.to_string(),
        "-f".into(),
        dir.join(dockerfile).to_string_lossy().into_owned(),
    ];
    if let Some(build_args) = &build.args {
        for (key, value) in build_args {
            args.push("--build-arg".into());
            args.push(format!("{key}={value}"));
        }
    }
    if let Some(target) = &build.target {
        args.extend(["--target".into(), target.clone()]);
    }
    if let Some(cache_from) = &build.cache_from {
        if rt.supports_cache_from() {
            for image in cache_from.to_vec() {
                args.extend(["--cache-from".into(), image.to_string()]);
            }
        } else {
            eprintln!(
                "warning: {what}: `build.cacheFrom` is not supported by {}; ignoring",
                rt.name()
            );
        }
    }
    if let Some(options) = &build.options {
        args.extend(options.iter().cloned());
    }
    args.push(dir.join(context).to_string_lossy().into_owned());
    args
}

#[allow(clippy::too_many_arguments, reason = "one service container's `run` argv from the runtime, names, ports, labels and GPU flags")]
pub fn service_run_args(
    rt: &dyn Backend,
    container: &str,
    network: &str,
    image: &str,
    service: &ResolvedService,
    ports: &[String],
    labels: &[String],
    gpu_args: &[String],
) -> Vec<String> {
    let mut args: Vec<String> = vec!["run".into(), "-d".into(), "--name".into(), container.into()];
    for label in labels {
        args.push("--label".into());
        args.push(label.clone());
    }
    args.push("--network".into());
    args.push(network.to_string());
    args.extend(rt.service_alias_args(&service.name));
    for (key, value) in &service.spec.env {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    for port in ports {
        args.push("-p".into());
        args.push(port.clone());
    }
    args.extend(gpu_args.iter().cloned());
    args.push(image.to_string());
    if let Some(command) = &service.spec.command {
        for part in command.to_vec() {
            args.push(part.to_string());
        }
    }
    args
}

fn host_port(spec: &str) -> Option<&str> {
    let parts: Vec<&str> = spec.split(':').collect();
    (parts.len() >= 2).then(|| parts[parts.len() - 2])
}

#[derive(Debug, PartialEq)]
struct BarePort<'a> {
    ip: Option<&'a str>,
    port: u16,
    proto: Option<&'a str>,
}

impl BarePort<'_> {
    fn parse(spec: &str) -> Option<BarePort<'_>> {
        let (body, proto) = match spec.split_once('/') {
            Some((body, proto)) => (body, Some(proto)),
            None => (spec, None),
        };
        if !matches!(proto, None | Some("tcp") | Some("udp")) {
            return None;
        }
        let parts: Vec<&str> = body.split(':').collect();
        let (ip, port) = match parts[..] {
            [port] => (None, port),
            [ip, "", port] if !ip.is_empty() => (Some(ip), port),
            _ => return None,
        };
        let port = port.parse().ok().filter(|p| *p != 0)?;
        Some(BarePort { ip, port, proto })
    }

    fn udp(&self) -> bool {
        self.proto == Some("udp")
    }

    fn pinned(&self) -> String {
        let ip = self.ip.map(|ip| format!("{ip}:")).unwrap_or_default();
        let proto = self.proto.map(|p| format!("/{p}")).unwrap_or_default();
        format!("{ip}{0}:{0}{proto}", self.port)
    }
}

fn prefer_same_host_ports(rt: &dyn Backend, container: &str, ports: &[String]) -> Result<Vec<String>> {
    if !ports.iter().any(|p| BarePort::parse(p).is_some()) {
        return Ok(ports.to_vec());
    }
    let running = rt.list(false, "")?;
    let published: BTreeSet<&str> = running
        .iter()
        .filter(|r| r.name != container)
        .flat_map(|r| r.host_ports.iter().map(String::as_str))
        .collect();
    Ok(ports
        .iter()
        .map(|spec| match BarePort::parse(spec) {
            Some(bare) if !published.contains(bare.port.to_string().as_str()) && host_port_free(&bare) => {
                bare.pinned()
            }
            _ => spec.clone(),
        })
        .collect())
}

fn host_port_free(bare: &BarePort) -> bool {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
    let ip: IpAddr = match bare.ip {
        Some(ip) => match ip.parse() {
            Ok(ip) => ip,
            Err(_) => return false,
        },
        None => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
    };
    let addr = SocketAddr::new(ip, bare.port);
    if bare.udp() {
        return UdpSocket::bind(addr).is_ok();
    }
    if TcpListener::bind(addr).is_err() {
        return false;
    }
    let target = if ip.is_unspecified() { IpAddr::V4(Ipv4Addr::LOCALHOST) } else { ip };
    TcpStream::connect_timeout(&SocketAddr::new(target, bare.port), std::time::Duration::from_millis(200)).is_err()
}

fn check_port_conflicts(rt: &dyn Backend, container: &str, ports: &[String]) -> Result<()> {
    let wanted: Vec<&str> = ports.iter().filter_map(|p| host_port(p)).collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let running = rt.list(false, "")?;
    for port in wanted {
        let other = running
            .iter()
            .find(|r| r.name != container && r.host_ports.iter().any(|p| p == port));
        if let Some(other) = other.map(|r| &r.name) {
            bail!(
                "host port {port} (service `{container}`) is already published by `{other}`; \
                 change the service `ports` or stop the other container"
            );
        }
    }
    Ok(())
}

fn service_refs(config: &Config, state: &State, running: &BTreeSet<String>) -> ServiceRefs {
    let mut refs = ServiceRefs::default();
    for (name, instance) in &state.instances {
        let foreign_config_root = !config.sandboxes.contains_key(&instance.sandbox);
        if foreign_config_root {
            continue;
        }
        if !running.contains(name) {
            continue;
        }
        refs.live_instances.insert(instance.instance_id.clone());
        let Ok(sandbox) = config.resolve_sandbox(&instance.sandbox) else {
            continue;
        };
        let Some(services) = &sandbox.properties.services else {
            continue;
        };
        for service in services {
            match config.resolve_service(service).map(|s| s.spec.scope) {
                Ok(ServiceScope::Global) => {
                    refs.global.insert(service.clone());
                }
                Ok(ServiceScope::Isolated) => {
                    refs.isolated
                        .entry(instance.instance_id.clone())
                        .or_default()
                        .insert(service.clone());
                }
                Err(_) => {}
            }
        }
    }
    refs
}

#[derive(Default)]
struct ServiceRefs {
    global: BTreeSet<String>,
    isolated: BTreeMap<String, BTreeSet<String>>,
    live_instances: BTreeSet<String>,
}

pub fn gc(dir: &Path, force: bool) -> Result<()> {
    let project = project_id(dir)?;
    let config = Config::load(dir).unwrap_or_default();
    let state = State::load()?;

    let running: BTreeSet<String> = state
        .instances
        .iter()
        .filter(|(_, i)| {
            container_running(i.backend(), &i.container) || matches!(i.phase_view(), Some(PhaseView::InFlight(_)))
        })
        .map(|(name, _)| name.clone())
        .collect();
    let ServiceRefs { global: global_refs, isolated: isolated_refs, live_instances } =
        service_refs(&config, &state, &running);

    let mut removed = 0;
    for row in backend().list(true, NAME_PREFIX)? {
        if row.label("devsandbox.project") != Some(project.as_str()) {
            continue;
        }
        let service = row.label("devsandbox.service").unwrap_or_default();
        let keep = match row.label("devsandbox.scope") {
            Some("global") => global_refs.contains(service),
            Some("isolated") => {
                let instance = row.label("devsandbox.instance").unwrap_or_default();
                isolated_refs.get(instance).is_some_and(|s| s.contains(service))
            }
            _ => false,
        };
        if keep {
            continue;
        }
        let container = &row.name;
        if backend().remove_force(container)? != 0 {
            bail!("{} rm {container} failed", backend().name());
        }
        println!("{}", Style::stdout().ok(&format!("removed service {container}")));
        removed += 1;
    }

    let global_net = network_name(&project);
    for net in backend().network_names()? {
        let drop = if net == global_net {
            global_refs.is_empty()
        } else if let Some(instance) = net.strip_prefix(&format!("{global_net}-")) {
            !live_instances.contains(instance)
        } else {
            false
        };
        if drop && !network_in_use_or_unknown(&net) {
            match backend().output_quiet(&["network", "rm", &net]) {
                Ok(_) => println!("{}", Style::stdout().ok(&format!("removed network {net}"))),
                Err(e) => crate::warning!("cannot remove network `{net}`: {e:#}"),
            }
        }
    }

    if removed == 0 {
        println!("{}", Style::stdout().dim("no unused services to remove"));
    }

    gc_shell_history(dir, &state, force)?;
    gc_caches(dir, &state, force)?;
    gc_bind_dirs(dir, &state, force)?;
    gc_agent_links(&state)?;
    #[cfg(unix)]
    gc_replaced();
    Ok(())
}

fn other_runtimes(state: &State, project: &str, default: Runtime) -> BTreeSet<Runtime> {
    state.instances.values().filter(|i| i.project == project).map(Instance::runtime).filter(|rt| *rt != default).collect()
}

fn remove_service(rt: &dyn Backend, rows: Vec<ContainerRow>, project: &str, name: &str) -> Result<usize> {
    let mut removed = 0;
    for row in rows {
        if row.label("devsandbox.project") != Some(project) || row.label("devsandbox.service") != Some(name) {
            continue;
        }
        let container = &row.name;
        if rt.remove_force(container)? != 0 {
            bail!("{} rm {container} failed", rt.name());
        }
        println!("{}", Style::stdout().ok(&format!("removed {container}")));
        removed += 1;
    }
    Ok(removed)
}

pub fn rebuild(dir: &Path, name: &str) -> Result<()> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    let project = project_id(dir)?;
    let config = Config::load(dir)?;
    let service = config.resolve_service(name)?;
    let state = State::load()?;

    let mut removed = remove_service(backend(), backend().list(true, NAME_PREFIX)?, &project, name)?;
    if service.spec.scope == ServiceScope::Isolated {
        for rt in other_runtimes(&state, &project, default_runtime()).into_iter().map(crate::runtime::of) {
            match rt.list(true, NAME_PREFIX).and_then(|rows| remove_service(rt, rows, &project, name)) {
                Ok(n) => removed += n,
                Err(e) => crate::warning!("cannot remove service `{name}` on {}: {e:#}", rt.name()),
            }
        }
    }

    let running: BTreeSet<String> = state
        .instances
        .iter()
        .filter(|(_, i)| container_running(i.backend(), &i.container))
        .map(|(name, _)| name.clone())
        .collect();
    let refs = service_refs(&config, &state, &running);
    let names = [name.to_string()];
    let mut recreated = 0;
    let mut elsewhere = super::Elsewhere::new(default_runtime());

    for (key, inst) in &state.instances {
        if !refs.live_instances.contains(&inst.instance_id) {
            continue;
        }
        let referenced = match service.spec.scope {
            ServiceScope::Global => refs.global.contains(name),
            ServiceScope::Isolated => {
                refs.isolated.get(&inst.instance_id).is_some_and(|s| s.contains(name))
            }
        };
        if !referenced {
            continue;
        }
        let container = &inst.container;
        let rt = inst.backend();
        let wired = check_global(&config, rt, &names, key).and_then(|()| {
            let (_, endpoints) = ensure_services(rt, &config, dir, &project, &inst.instance_id, &names)?;
            rt.wire_service_dns(container, &endpoints)
                .with_context(|| format!("rewiring service `{name}` into `{key}` failed"))
        });
        if elsewhere.or_skip(key, inst.runtime(), wired)?.is_none() {
            continue;
        }
        println!("{}", Style::stdout().ok(&format!("recreated {container} (wired into {key})")));
        recreated += 1;
    }

    if service.spec.scope == ServiceScope::Global && recreated == 0 {
        let global_net = network_name(&project);
        ensure_network(backend(), &global_net)?;
        let container = service_container(&project, name);
        let labels = [
            format!("devsandbox.service={name}"),
            format!("devsandbox.project={project}"),
            "devsandbox.scope=global".to_string(),
            format!("devsandbox.config_hash={}", service.config_hash),
        ];
        ensure_service(backend(), dir, &project, &container, &global_net, &service, &labels)?;
        println!("{}", Style::stdout().ok(&format!("recreated {container}")));
        recreated += 1;
    }

    elsewhere.finish()?;
    if removed == 0 && recreated == 0 {
        println!("{}", Style::stdout().dim(&format!("no containers for service `{name}`")));
    }
    Ok(())
}

const LS_HEADERS: [&str; 6] = ["NAME", "SCOPE", "SOURCE", "PORTS", "USED BY", "STATUS"];

pub fn ls(dir: &Path, json: bool) -> Result<()> {
    let config = Config::load(dir)?;
    let project = project_id(dir)?;

    let mut view = crate::snapshot::RuntimeView::disk();
    let engine = view.engines.entry(view.default).or_default();
    engine.listed(view.default, backend().list(true, NAME_PREFIX), None);
    if let Some(e) = &engine.error {
        eprintln!("{e}");
    }

    let state = State::load()?;
    let users: Vec<crate::snapshot::ServiceUser> = state
        .instances
        .iter()
        .filter(|(_, inst)| config.sandboxes.contains_key(&inst.sandbox))
        .map(|(name, inst)| {
            let services = config
                .resolve_sandbox(&inst.sandbox)
                .ok()
                .and_then(|sb| sb.properties.services.clone())
                .unwrap_or_default();
            crate::snapshot::ServiceUser { instance: name.clone(), id: inst.instance_id.clone(), runtime: inst.runtime(), services }
        })
        .collect();

    let (rows, errors) = crate::snapshot::service_rows(dir, &project, &config, &users, &view);

    if !json {
        for err in &errors {
            eprintln!("{err}");
        }
    }
    print!("{}", ls_render(Style::stdout(), &rows, json, &crate::config::display_path(dir))?);
    Ok(())
}

pub(crate) fn ls_render(style: Style, rows: &[crate::snapshot::ServiceRow], json: bool, config_file: &Path) -> Result<String> {
    if json {
        let out = serde_json::to_string_pretty(&Envelope::new(rows)).context("serialize services")?;
        return Ok(format!("{out}\n"));
    }
    if rows.is_empty() {
        return Ok(format!("no services defined in {}\n", config_file.display()));
    }

    let opt = |v: &[String]| if v.is_empty() { Cell::new("-", Role::Dim) } else { Cell::from(v.join(", ")) };
    let cells: Vec<[Cell; 6]> = rows
        .iter()
        .map(|row| {
            [
                Cell::new(row.name.as_str(), Role::Name),
                row.scope.to_string().into(),
                row.source.as_str().into(),
                opt(&row.ports),
                opt(&row.used_by),
                ls_status_cell(&row.containers),
            ]
        })
        .collect();
    Ok(crate::render::table(style, &LS_HEADERS, &cells))
}

fn ls_status_cell(containers: &[(String, crate::snapshot::ContainerStatus, crate::runtime::Runtime)]) -> Cell {
    use crate::snapshot::ContainerStatus;
    if containers.is_empty() {
        return Cell::new("-", Role::Dim);
    }
    let known: Vec<&ContainerStatus> = containers.iter().map(|(_, s, _)| s).filter(|s| **s != ContainerStatus::Unknown).collect();
    if known.is_empty() {
        return Cell::new("unknown", Role::Dim);
    }
    if known.iter().all(|s| matches!(s, ContainerStatus::Missing)) {
        return Cell::new("missing", Role::Warn);
    }
    let running = known.iter().filter(|s| matches!(s, ContainerStatus::Running(_))).count();
    let total = known.len();
    if running == total {
        Cell::new("running", Role::Ok)
    } else if running == 0 {
        Cell::new("stopped", Role::Dim)
    } else {
        Cell::new(format!("{running}/{total} running"), Role::Warn)
    }
}

fn gc_shell_history(dir: &Path, state: &State, force: bool) -> Result<()> {
    let volumes = dir.join("shared-volumes");
    let history_dir = volumes.join("history");
    for d in [&volumes, &history_dir] {
        match std::fs::symlink_metadata(d) {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.file_type().is_symlink() => {
                crate::warning!("not reaping shell history: `{}` is a symlink", d.display());
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
    let Ok(entries) = std::fs::read_dir(&history_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            crate::warning!("skipping shell history `{}`: a symlink", path.display());
            continue;
        }
        let is_dir = kind.is_dir();
        let instance = if is_dir {
            name
        } else {
            match name.strip_suffix(".zsh_history") {
                Some(instance) => instance,
                None => continue,
            }
        };
        if state.instances.values().any(|i| i.instance_id == instance) {
            continue;
        }
        if !force && !super::confirm(&format!("delete shell history `{}`?", path.display()))? {
            continue;
        }
        if is_dir {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        }
        .with_context(|| format!("cannot remove {}", path.display()))?;
        println!("{}", Style::stdout().ok(&format!("removed history {}", path.display())));
    }
    Ok(())
}

fn gc_caches(dir: &Path, state: &State, force: bool) -> Result<()> {
    let volumes = dir.join("shared-volumes");
    let caches_dir = volumes.join("caches");
    for d in [&volumes, &caches_dir] {
        match std::fs::symlink_metadata(d) {
            Ok(m) if m.is_dir() => {}
            Ok(m) if m.file_type().is_symlink() => {
                crate::warning!("not reaping caches: `{}` is a symlink", d.display());
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
    let Ok(entries) = std::fs::read_dir(&caches_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            crate::warning!("skipping cache `{}`: a symlink", path.display());
            continue;
        }
        if !kind.is_dir() || state.instances.values().any(|i| i.instance_id == name) {
            continue;
        }
        if !force && !super::confirm(&format!("delete caches `{}`?", path.display()))? {
            continue;
        }
        std::fs::remove_dir_all(&path).with_context(|| format!("cannot remove {}", path.display()))?;
        println!("{}", Style::stdout().ok(&format!("removed caches {}", path.display())));
    }
    Ok(())
}

fn gc_bind_dirs(dir: &Path, state: &State, force: bool) -> Result<()> {
    gc_bind_dirs_at(&crate::bind_dirs::Record::path()?, dir, state, force, super::confirm, State::load)
}

fn gc_bind_dirs_at(
    record: &Path,
    dir: &Path,
    state: &State,
    force: bool,
    confirm: impl Fn(&str) -> Result<bool>,
    reload: impl Fn() -> Result<State>,
) -> Result<()> {
    use super::rm::{inspect_bind_dir, own_hooks_dir, remove_bind_dir, BindDir};
    let root = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let (mut gone, mut refused) = (Vec::new(), Vec::new());
    for entry in crate::bind_dirs::Record::load_at(record)?.entries {
        if !crate::bind_dirs::orphaned(&entry, state) {
            continue;
        }
        let entry_root = entry.root.canonicalize().ok();
        let path = &entry.path;
        let hooks = own_hooks_dir(record, &entry.instance_id);
        match inspect_bind_dir(path, Some(&root), hooks.as_deref()) {
            BindDir::Gone if entry_root.is_some() => {
                gone.push(entry.path);
                continue;
            }
            _ if entry_root.as_ref() != Some(&root) => continue,
            BindDir::Gone => continue,
            BindDir::Unreadable(e) => {
                crate::warning!("not reaping bind dir `{}`: {e}", path.display());
                continue;
            }
            BindDir::Refused(why) => {
                crate::warning!("not reaping bind dir `{}`: {}", path.display(), why.why());
                if why.permanent() {
                    refused.push(entry.path);
                }
                continue;
            }
            BindDir::Removable { .. } => {}
        }
        let prompt = format!("delete bind dir `{}` (instance `{}`)?", path.display(), entry.instance);
        if !force && !confirm(&prompt)? {
            continue;
        }
        if !crate::bind_dirs::orphaned(&entry, &reload()?) {
            continue;
        }
        if remove_bind_dir(path, Some(&root), hooks.as_deref(), |_| println!("{}", Style::stdout().ok(&format!("removed bind dir {}", path.display())))) {
            gone.push(entry.path);
        }
    }
    crate::bind_dirs::drop_at(record, &refused)?;
    crate::bind_dirs::forget_at(record, &gone)
}

#[cfg(unix)]
fn gc_replaced() {
    match super::login::data_dir().and_then(|data| gc_replaced_at(&data, State::load)) {
        Ok(None) => {}
        Ok(Some(why)) => crate::warning!("{why}"),
        Err(e) => crate::warning!("cannot drop the record of replaced tokens of removed instances: {e:#}"),
    }
}

#[cfg(unix)]
fn gc_replaced_at(data: &Path, reload: impl FnOnce() -> Result<State>) -> Result<Option<String>> {
    use crate::credentials::replaced;
    if !replaced::path(data).exists() {
        return Ok(None);
    }
    let state = reload()?;
    replaced::retain(data, |id| state.instances.values().any(|i| i.instance_id == id))
}

fn gc_agent_links(state: &State) -> Result<()> {
    let Some(agent_dir) = crate::commands::run::ssh_agent_dir() else {
        return Ok(());
    };
    gc_agent_links_in(&agent_dir, state)
}

fn gc_agent_links_in(agent_dir: &Path, state: &State) -> Result<()> {
    let Ok(entries) = std::fs::read_dir(agent_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".sock"))
        else {
            continue;
        };
        if state.instances.values().any(|i| i.instance_id == id) {
            continue;
        }
        std::fs::remove_file(&path).with_context(|| format!("cannot remove {}", path.display()))?;
        println!("{}", Style::stdout().ok(&format!("removed agent link {}", path.display())));
    }
    Ok(())
}

fn network_in_use_or_unknown(net: &str) -> bool {
    backend().network_in_use(net).unwrap_or(true)
}

pub(crate) fn container_running(rt: &dyn Backend, container: &str) -> bool {
    rt.is_running(container).ok().flatten() == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn service(toml: &str) -> ResolvedService {
        Config::parse(toml).unwrap().resolve_service("db").unwrap()
    }

    #[test]
    fn project_id_is_stable_per_root_and_differs_across_roots() {
        let base = std::env::temp_dir().join(format!("devsandbox-project-id-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = project_id(&a).unwrap();
        assert_eq!(id.len(), 8);
        assert!(id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "{id}");
        assert_eq!(project_id(&base.join("b/../a")).unwrap(), id);
        assert_ne!(project_id(&b).unwrap(), id);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn service_image_tag_is_scoped_by_project() {
        assert_eq!(service_image_tag("ab12cd34", "db"), "devsandbox-img-svc-ab12cd34-db");
        assert_ne!(service_image_tag("ab12cd34", "db"), service_image_tag("00ff00ff", "db"));
    }

    #[test]
    fn ls_status_cell_summarizes_containers_and_says_missing_not_stopped_when_none_exist() {
        use crate::snapshot::ContainerStatus::{Exited, Missing, Running, Unknown};
        let up = |n: &str| (n.to_string(), Running("Up".into()), default_runtime());
        let down = |n: &str| (n.to_string(), Exited("Exited".into()), default_runtime());
        let gone = |n: &str| (n.to_string(), Missing, default_runtime());

        assert_eq!(ls_status_cell(&[]).text, "-");
        assert_eq!(ls_status_cell(&[up("a")]).text, "running");
        assert_eq!(ls_status_cell(&[down("a")]).text, "stopped");
        assert_eq!(ls_status_cell(&[gone("a")]).text, "missing");
        assert_eq!(ls_status_cell(&[gone("a"), gone("b")]).text, "missing");
        assert_eq!(ls_status_cell(&[up("a"), up("b")]).text, "running");
        assert_eq!(ls_status_cell(&[up("a"), down("b")]).text, "1/2 running");
        assert_eq!(ls_status_cell(&[up("a"), gone("b"), down("c")]).text, "1/3 running");
        let unasked = |n: &str| (n.to_string(), Unknown, default_runtime());
        assert_eq!(ls_status_cell(&[unasked("a")]).text, "unknown");
        assert_eq!(ls_status_cell(&[gone("a"), unasked("b")]).text, "missing");
    }

    #[test]
    fn names_are_deterministic_and_scoped() {
        assert_eq!(network_name("abc123"), "devsandbox-net-abc123");
        assert_eq!(instance_network("abc123", "repo-2"), "devsandbox-net-abc123-repo-2");
        assert_eq!(service_container("abc123", "db"), "devsandbox-svc-abc123-db");
        assert_eq!(
            isolated_service_container("abc123", "repo-2", "db"),
            "devsandbox-svc-abc123-repo-2-db"
        );
    }

    #[test]
    fn service_run_args_wire_network_alias_env_ports_labels() {
        let svc = service(
            r#"
[services.db]
image = "postgres:16"
env = { POSTGRES_PASSWORD = "x" }
ports = ["5432:5432"]
"#,
        );
        let labels = ["devsandbox.service=db".to_string(), "devsandbox.scope=isolated".to_string()];
        let args = service_run_args(
            &crate::runtime::Dockerlike::DOCKER,
            "devsandbox-svc-proj-repo-db",
            "devsandbox-net-proj-repo",
            "postgres:16",
            &svc,
            &svc.spec.ports,
            &labels,
            &[],
        );
        let joined = args.join(" ");
        assert_eq!(args[0], "run");
        assert!(joined.contains("--name devsandbox-svc-proj-repo-db"));
        assert!(joined.contains("--network devsandbox-net-proj-repo"));
        assert!(joined.contains("--network-alias db"));
        assert!(joined.contains("-e POSTGRES_PASSWORD=x"));
        assert!(joined.contains("-p 5432:5432"));
        assert!(joined.contains("--label devsandbox.scope=isolated"));
        assert_eq!(args.last().unwrap(), "postgres:16");
    }

    #[test]
    fn service_run_args_have_no_identity_flags() {
        let svc = service("[services.db]\nimage = \"postgres:16\"\nenv = { A = \"1\" }\nports = [\"5432:5432\"]");
        let docker = crate::runtime::Dockerlike::DOCKER;
        let podman = crate::runtime::Dockerlike::PODMAN;
        let apple = crate::runtime::AppleContainer;
        for rt in [&docker as &dyn Backend, &podman, &apple] {
            let args =
                service_run_args(rt, "devsandbox-svc-p-db", "devsandbox-net-p", "postgres:16", &svc, &svc.spec.ports, &[], &[]);
            for flag in ["--user", "-u", "--userns", "-v", "--mount"] {
                assert!(
                    !args.iter().any(|a| a == flag || a.starts_with(&format!("{flag}="))),
                    "{}: {flag} in {args:?}",
                    rt.name()
                );
            }
            assert!(!args.iter().any(|a| a.contains("devsandbox.identity")), "{args:?}");
        }
    }

    #[test]
    fn service_run_args_apple_has_no_alias() {
        let svc = service("[services.db]\nimage = \"postgres:16\"");
        let args = service_run_args(
            &crate::runtime::AppleContainer,
            "devsandbox-svc-proj-repo-db",
            "devsandbox-net-proj-repo",
            "postgres:16",
            &svc,
            &[],
            &[],
            &[],
        );
        let joined = args.join(" ");
        assert!(joined.contains("--network devsandbox-net-proj-repo"));
        assert!(!joined.contains("--network-alias"));
    }

    #[test]
    fn service_run_args_put_gpu_flags_before_the_image() {
        let svc = service("[services.db]\nimage = \"ollama\"\ncommand = [\"serve\"]\nhostRequirements.gpu = true");
        let gpu = ["--gpus".to_string(), "all".into()];
        let args = service_run_args(
            &crate::runtime::Dockerlike::DOCKER,
            "devsandbox-svc-p-llm",
            "devsandbox-net-p",
            "ollama",
            &svc,
            &[],
            &[],
            &gpu,
        );
        assert_eq!(args[args.len() - 4..], ["--gpus", "all", "ollama", "serve"]);
    }

    #[test]
    fn build_args_drop_cache_from_where_unsupported() {
        let cfg = Config::parse(
            "[services.db]\nbuild = { dockerfile = \"Dockerfile\", cacheFrom = \"reg/db:cache\", target = \"dev\" }",
        )
        .unwrap();
        let svc = cfg.resolve_service("db").unwrap();
        let build = svc.spec.build.as_ref().unwrap();
        let dir = Path::new("/cfg");
        let docker = build_args(&crate::runtime::Dockerlike::DOCKER, dir, "t", "Dockerfile", build, "x");
        assert!(docker.join(" ").contains("--cache-from reg/db:cache"));
        assert!(docker.join(" ").contains("--target dev"));
        assert_eq!(docker.last().unwrap(), "/cfg/.");
        let apple = build_args(&crate::runtime::AppleContainer, dir, "t", "Dockerfile", build, "x");
        assert!(!apple.join(" ").contains("--cache-from"));
        assert!(apple.join(" ").contains("--target dev"));
    }

    #[test]
    fn host_port_parses_forms() {
        assert_eq!(host_port("8080:80"), Some("8080"));
        assert_eq!(host_port("127.0.0.1:8080:80"), Some("8080"));
        assert_eq!(host_port("80"), None);
    }

    #[test]
    fn bare_port_parses_and_pins() {
        let pin = |s: &str| BarePort::parse(s).map(|b| b.pinned());
        assert_eq!(pin("5432").as_deref(), Some("5432:5432"));
        assert_eq!(pin("53/udp").as_deref(), Some("53:53/udp"));
        assert_eq!(pin("80/tcp").as_deref(), Some("80:80/tcp"));
        assert_eq!(pin("127.0.0.1::5432").as_deref(), Some("127.0.0.1:5432:5432"));
        for spec in ["8080:80", "127.0.0.1:8080:80", "8000-8010", "0", "80/sctp", "::80", "x"] {
            assert_eq!(BarePort::parse(spec), None, "{spec}");
        }
    }

    #[test]
    fn host_port_free_sees_loopback_listener() {
        let taken = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = taken.local_addr().unwrap().port();
        assert!(!host_port_free(&BarePort::parse(&port.to_string()).unwrap()));
        assert!(!host_port_free(&BarePort::parse(&format!("127.0.0.1::{port}")).unwrap()));
    }

    #[test]
    #[cfg(unix)]
    fn gc_agent_links_sweeps_orphans_keeps_owned() {
        let agent_dir =
            std::env::temp_dir().join(format!("devsandbox-gc-agent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&agent_dir);
        std::fs::create_dir_all(&agent_dir).unwrap();
        let owned = agent_dir.join("owned-1.sock");
        let orphan = agent_dir.join("orphan-1.sock");
        std::os::unix::fs::symlink("/nonexistent/agent-a.sock", &owned).unwrap();
        std::os::unix::fs::symlink("/nonexistent/agent-b.sock", &orphan).unwrap();

        let mut state = State::default();
        state.instances.insert("owned-1".into(), instance("owned", "owned-1"));

        gc_agent_links_in(&agent_dir, &state).unwrap();

        assert!(std::fs::symlink_metadata(&owned).is_ok(), "owned link removed");
        assert!(std::fs::symlink_metadata(&orphan).is_err(), "orphan link kept");

        std::fs::remove_dir_all(&agent_dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn gc_drops_replaced_tokens_of_instances_gone_from_the_state_read_last() {
        use crate::credentials::replaced;
        let data = std::env::temp_dir().join(format!("devsandbox-gc-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        gc_replaced_at(&data, || panic!("no record: the state isn't read")).unwrap();
        assert!(!replaced::path(&data).exists(), "no record, nothing written");
        for id in ["live-1", "gone-1", "made-meanwhile-1"] {
            replaced::record(&data, id, "inc", "mcp:linear").unwrap();
        }
        let reload = || {
            let mut state = State::default();
            state.instances.insert("live".into(), instance("web", "live-1"));
            state.instances.insert("made-meanwhile".into(), instance("web", "made-meanwhile-1"));
            Ok(state)
        };
        assert_eq!(gc_replaced_at(&data, reload).unwrap(), None);
        let left = replaced::load(&replaced::path(&data)).unwrap();
        let ids: Vec<&str> = left.entries.iter().map(|e| e.instance_id.as_str()).collect();
        assert_eq!(ids, ["live-1", "made-meanwhile-1"]);
        std::fs::write(replaced::path(&data), "{").unwrap();
        assert!(gc_replaced_at(&data, || Ok(State::default())).unwrap().is_some_and(|why| why.contains("invalid")));
        std::fs::remove_dir_all(&data).unwrap();
    }

    fn instance(sandbox: &str, id: &str) -> crate::state::Instance {
        crate::state::Instance {
            sandbox: sandbox.into(),
            instance_id: id.into(),
            project: String::new(),
            container: format!("devsandbox-{id}"),
            runtime: None,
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
            done: None,
            incarnation: None,
            intercept: None,
            claims: Vec::new(),
            endpoints: Vec::new(),
            progress: None,
            github_repos: Vec::new(),
            resend: None,
            placer_access: None,
            build_notes: Vec::new(),
            git_env: Default::default(),
            created_unix: 0,
        }
    }

    const REFS_CONFIG: &str = r#"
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

    fn refs_state() -> State {
        let mut state = State::default();
        state.instances.insert("app-1".into(), instance("app", "app-1"));
        state.instances.insert("app-2".into(), instance("app", "app-2"));
        state.instances.insert("plain-1".into(), instance("plain", "plain-1"));
        state.instances.insert("foreign".into(), instance("elsewhere", "foreign"));
        state
    }

    #[test]
    fn service_refs_splits_isolated_and_global_by_running_instance() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let state = refs_state();
        let running: BTreeSet<String> = ["app-1", "app-2"].iter().map(|s| s.to_string()).collect();

        let refs = service_refs(&config, &state, &running);

        assert_eq!(refs.global, BTreeSet::from(["cache".to_string()]));
        assert_eq!(refs.isolated["app-1"], BTreeSet::from(["db".to_string()]));
        assert_eq!(refs.isolated["app-2"], BTreeSet::from(["db".to_string()]));
        assert_eq!(refs.live_instances, BTreeSet::from(["app-1".to_string(), "app-2".to_string()]));
    }

    #[test]
    fn a_global_service_is_refused_to_an_instance_on_another_runtime() {
        use crate::runtime::of;
        let config = Config::parse(REFS_CONFIG).unwrap();
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let check = |rt, global, list: &[&str]| check_global_on(&config, of(rt), of(global), &names(list), "app-1");
        assert!(check(Runtime::Docker, Runtime::Docker, &["db", "cache"]).is_ok());
        assert!(check(Runtime::Podman, Runtime::Docker, &["db"]).is_ok(), "its own service goes with it");
        assert!(check(Runtime::Podman, Runtime::Docker, &[]).is_ok());
        assert_eq!(
            check(Runtime::Podman, Runtime::Docker, &["db", "cache"]).unwrap_err().to_string(),
            "`app-1` runs on podman, but its global service `cache` would run on docker, and one network can't join \
             both; `DEVSANDBOX_RUNTIME=podman` puts the service on podman too"
        );
    }

    #[test]
    fn the_other_runtimes_are_those_the_projects_instances_are_recorded_on() {
        let mut state = refs_state();
        for (key, project, runtime) in [
            ("app-1", "proj", Runtime::Docker),
            ("app-2", "proj", Runtime::Podman),
            ("plain-1", "proj", Runtime::Podman),
            ("foreign", "other", Runtime::Apple),
        ] {
            let i = state.instances.get_mut(key).unwrap();
            (i.project, i.runtime) = (project.into(), Some(runtime));
        }
        let others = |default| other_runtimes(&state, "proj", default);
        assert_eq!(others(Runtime::Docker), BTreeSet::from([Runtime::Podman]));
        assert_eq!(others(Runtime::Apple), BTreeSet::from([Runtime::Docker, Runtime::Podman]));
    }

    #[test]
    fn service_refs_skips_non_running_instances() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let state = refs_state();
        let running: BTreeSet<String> = ["app-1"].iter().map(|s| s.to_string()).collect();

        let refs = service_refs(&config, &state, &running);

        assert!(refs.isolated.contains_key("app-1"));
        assert!(!refs.isolated.contains_key("app-2"));
        assert_eq!(refs.live_instances, BTreeSet::from(["app-1".to_string()]));
    }

    #[test]
    fn service_refs_skips_non_referencing_and_foreign_instances() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let state = refs_state();
        let running: BTreeSet<String> =
            ["plain-1", "foreign"].iter().map(|s| s.to_string()).collect();

        let refs = service_refs(&config, &state, &running);

        assert!(refs.global.is_empty());
        assert!(refs.isolated.is_empty());
        assert_eq!(refs.live_instances, BTreeSet::from(["plain-1".to_string()]));
    }

    #[test]
    fn service_refs_key_by_persistent_id_not_state_key() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let mut state = State::default();
        state.instances.insert("app-renamed".into(), instance("app", "app-1"));
        let running: BTreeSet<String> = ["app-renamed"].iter().map(|s| s.to_string()).collect();

        let refs = service_refs(&config, &state, &running);

        assert_eq!(refs.isolated["app-1"], BTreeSet::from(["db".to_string()]));
        assert!(!refs.isolated.contains_key("app-renamed"));
        assert_eq!(refs.live_instances, BTreeSet::from(["app-1".to_string()]));
    }

    #[test]
    fn gc_shell_history_never_follows_symlinks() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("dsv-gc-history-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, outside) = (base.join("cfg"), base.join("outside"));
        std::fs::create_dir_all(outside.join("victim")).unwrap();
        std::fs::create_dir_all(cfg.join("shared-volumes")).unwrap();
        symlink(&outside, cfg.join("shared-volumes/history")).unwrap();
        gc_shell_history(&cfg, &State::default(), true).unwrap();
        assert!(outside.join("victim").is_dir());
        std::fs::remove_file(cfg.join("shared-volumes/history")).unwrap();
        std::fs::create_dir_all(cfg.join("shared-volumes/history/orphan")).unwrap();
        symlink(outside.join("victim"), cfg.join("shared-volumes/history/linked")).unwrap();
        gc_shell_history(&cfg, &State::default(), true).unwrap();
        assert!(!cfg.join("shared-volumes/history/orphan").exists());
        assert!(cfg.join("shared-volumes/history/linked").symlink_metadata().is_ok());
        assert!(outside.join("victim").is_dir());
        std::fs::remove_dir_all(cfg.join("shared-volumes")).unwrap();
        std::fs::create_dir_all(outside.join("history/other")).unwrap();
        symlink(&outside, cfg.join("shared-volumes")).unwrap();
        gc_shell_history(&cfg, &State::default(), true).unwrap();
        assert!(outside.join("history/other").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gc_caches_reaps_orphans_and_never_follows_symlinks() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("dsv-gc-caches-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, outside) = (base.join("cfg"), base.join("outside"));
        std::fs::create_dir_all(outside.join("victim")).unwrap();
        std::fs::create_dir_all(cfg.join("shared-volumes")).unwrap();
        symlink(&outside, cfg.join("shared-volumes/caches")).unwrap();
        gc_caches(&cfg, &State::default(), true).unwrap();
        assert!(outside.join("victim").is_dir());
        std::fs::remove_file(cfg.join("shared-volumes/caches")).unwrap();
        let caches = cfg.join("shared-volumes/caches");
        for d in ["orphan/cargo", "app-1/cargo"] {
            std::fs::create_dir_all(caches.join(d)).unwrap();
        }
        symlink(outside.join("victim"), caches.join("linked")).unwrap();
        let mut state = State::default();
        state.instances.insert("app-renamed".into(), instance("app", "app-1"));
        gc_caches(&cfg, &state, true).unwrap();
        assert!(!caches.join("orphan").exists());
        assert!(caches.join("app-1/cargo").is_dir(), "held by an instance");
        assert!(caches.join("linked").symlink_metadata().is_ok());
        assert!(outside.join("victim").is_dir());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gc_bind_dirs_reaps_orphans_of_this_root_asking_each_and_never_follows_symlinks() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("dsv-gc-binds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, other, outside) = (base.join("cfg"), base.join("other"), base.join("outside"));
        for d in [cfg.join("shared-volumes/claude"), other.join("shared-volumes/claude"), outside.join("victim")] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (cfg, other, outside) =
            (cfg.canonicalize().unwrap(), other.canonicalize().unwrap(), outside.canonicalize().unwrap());
        let claude = cfg.join("shared-volumes/claude");
        for id in ["orphan", "declined", "held", "rerun", "renamed", "raced", "foreign", "swapped/inner"] {
            std::fs::create_dir_all(claude.join(id)).unwrap();
            std::fs::write(claude.join(id).join("tok"), "x").unwrap();
        }
        std::fs::remove_dir_all(claude.join("swapped")).unwrap();
        symlink(&outside, claude.join("swapped")).unwrap();
        std::fs::create_dir_all(outside.join("inner")).unwrap();
        symlink(outside.join("victim"), claude.join("linked")).unwrap();
        std::fs::create_dir_all(other.join("shared-volumes/claude/elsewhere")).unwrap();
        let record = base.join("data/bind-dirs.toml");
        let add = |root: &Path, key: &str, id: &str, path: std::path::PathBuf| {
            crate::bind_dirs::add_at(&record, root, key, id, &[path]).unwrap()
        };
        for id in ["orphan", "declined", "held", "rerun", "raced", "linked", "swapped/inner", "gone"] {
            add(&cfg, id, id, claude.join(id));
        }
        add(&cfg, "renamed", "renamed-id", claude.join("renamed"));
        add(&other, "elsewhere", "elsewhere", other.join("shared-volumes/claude/elsewhere"));
        add(&other, "foreign", "foreign", claude.join("foreign"));
        let moved = base.join("moved");
        add(&moved, "moved", "moved", moved.join("shared-volumes/claude/moved"));
        let state_with = |raced: bool| {
            let mut state = State::default();
            let mut holder = instance("web", "holder");
            holder.bind_dirs = vec![claude.join("held")];
            state.instances.insert("holder".into(), holder);
            state.instances.insert("rerun".into(), instance("web", "rerun-2"));
            state.instances.insert("new-name".into(), instance("web", "renamed-id"));
            if raced {
                state.instances.insert("raced".into(), instance("web", "raced-2"));
            }
            state
        };
        let state = state_with(false);
        let reload = || Ok(state_with(true));

        let asked = std::cell::RefCell::new(Vec::new());
        let confirm = |q: &str| {
            asked.borrow_mut().push(q.to_string());
            Ok(!q.contains("declined"))
        };
        gc_bind_dirs_at(&record, &cfg, &state, false, confirm, reload).unwrap();
        assert_eq!(asked.borrow().len(), 3, "{:?}", asked.borrow());
        assert!(!claude.join("orphan").exists());
        for kept in ["declined", "held", "rerun", "renamed", "raced", "foreign"] {
            assert!(claude.join(kept).join("tok").is_file(), "{kept}");
        }
        assert!(claude.join("linked").symlink_metadata().is_ok() && outside.join("victim").is_dir());
        assert!(outside.join("inner").is_dir(), "never through a swapped-in symlink");
        assert!(other.join("shared-volumes/claude/elsewhere").is_dir(), "another root's gc reaps it");
        let left = |record: &Path| -> Vec<String> {
            let entries = crate::bind_dirs::Record::load_at(record).unwrap().entries;
            entries.into_iter().map(|e| e.instance).collect()
        };
        assert_eq!(
            left(&record),
            ["declined", "held", "rerun", "raced", "renamed", "elsewhere", "foreign", "moved"],
            "the reaped, the gone under a root that resolves, and the never reapable leave the record"
        );

        gc_bind_dirs_at(&record, &cfg, &state, true, |_| panic!("--force asks nothing"), reload).unwrap();
        assert!(!claude.join("declined").exists());
        assert!(claude.join("held").is_dir() && outside.join("victim").is_dir() && outside.join("inner").is_dir());
        assert!(claude.join("raced/tok").is_file() && claude.join("foreign/tok").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn gc_reaps_an_orphans_own_hooks_dir_in_the_data_dir_and_nothing_else_there() {
        let base = std::env::temp_dir().join(format!("dsv-gc-hooks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, data) = (base.join("cfg"), base.join("data"));
        std::fs::create_dir_all(&cfg).unwrap();
        for id in ["gone-id", "other-id"] {
            std::fs::create_dir_all(data.join("git-hooks").join(id).join("x/hooks")).unwrap();
        }
        let (cfg, data) = (cfg.canonicalize().unwrap(), data.canonicalize().unwrap());
        let record = data.join("bind-dirs.toml");
        let hooks = data.join("git-hooks");
        crate::bind_dirs::add_at(&record, &cfg, "gone", "gone-id", &[hooks.join("gone-id")]).unwrap();
        crate::bind_dirs::add_at(&record, &cfg, "liar", "liar-id", &[hooks.join("other-id"), hooks.clone()]).unwrap();

        gc_bind_dirs_at(&record, &cfg, &State::default(), true, |_| Ok(true), || Ok(State::default())).unwrap();
        assert!(!hooks.join("gone-id").exists(), "its own hooks dir is reaped");
        assert!(hooks.join("other-id/x/hooks").is_dir(), "another id's is not its own");
        let left: Vec<_> = crate::bind_dirs::Record::load_at(&record).unwrap().entries.into_iter().map(|e| e.path).collect();
        assert_eq!(left, [hooks.join("other-id"), hooks.clone()]);
        let _ = std::fs::remove_dir_all(&base);
    }
}
