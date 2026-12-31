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
//! pulled. `build_args` is shared with sandbox image builds. A global
//! service has one container per runtime, and `gc` deletes nothing on a
//! runtime that didn't list its containers.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::{container_drift, listings, subnet, LISTING_GRACE};
use crate::commands::Envelope;
use crate::config::{build_inputs, short_hash, Build, Config, ResolvedService, SandboxProperties, ServiceScope};
use crate::render::Cell;
use crate::style::{Role, Style};
use crate::runtime::installed::installed_on;
use crate::runtime::{default_runtime, of, Backend, ContainerRow, Runtime, ServiceEndpoint, NAME_PREFIX};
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

fn global_labels(project: &str, service: &ResolvedService) -> [String; 4] {
    [
        format!("devsandbox.service={}", service.name),
        format!("devsandbox.project={project}"),
        "devsandbox.scope=global".to_string(),
        format!("devsandbox.config_hash={}", service.config_hash),
    ]
}

type Listed = Vec<(Runtime, Vec<ContainerRow>)>;

#[derive(Default)]
struct OtherRuntimes {
    listed: OnceCell<Listed>,
    rebuilding: bool,
}

impl OtherRuntimes {
    fn listed(&self, rt: Runtime) -> &[(Runtime, Vec<ContainerRow>)] {
        self.listed.get_or_init(|| {
            let mut others = State::load().map(|s| crate::snapshot::runtimes_in_use(default_runtime(), &s)).unwrap_or_default();
            others.retain(|other| *other != rt);
            let answers = listings(&others, LISTING_GRACE, |other| of(other).list(true, ""));
            answers.into_iter().filter_map(|(other, rows)| Some((other, rows.ok()?))).collect()
        })
    }
}

fn second_copy_note(service: &str, container: &str, rt: Runtime, others: &[(Runtime, Vec<ContainerRow>)]) -> Option<String> {
    let there: Vec<&str> = others
        .iter()
        .filter(|(_, rows)| holds(rows, container))
        .map(|(other, _)| of(*other).name())
        .collect();
    (!there.is_empty()).then(|| {
        format!(
            "global service `{service}` already has a container on {}; the one made now, on {}, is a second with its own data",
            there.join(" and "),
            of(rt).name()
        )
    })
}

pub fn ensure_services(
    rt: &dyn Backend,
    config: &Config,
    dir: &Path,
    project: &str,
    instance_id: &str,
    service_names: &[String],
) -> Result<(Vec<String>, Vec<ServiceEndpoint>)> {
    ensure_beside(rt, config, dir, project, instance_id, service_names, &[], &OtherRuntimes::default())
}

pub(crate) fn ensure_for_host(config: &Config, dir: &Path, info: &Instance, sandbox: &SandboxProperties) -> Result<()> {
    let (Some(on), Some(names)) = (info.services_on, &sandbox.services) else { return Ok(()) };
    let given = given_ports(config, sandbox, &info.ports)?;
    ensure_beside(of(on), config, dir, &info.project, &info.instance_id, names, &given, &OtherRuntimes::default()).map(drop)
}

pub(crate) fn containers_of(config: &Config, info: &Instance, names: &[String]) -> Result<Vec<(String, String)>> {
    let container = |name: &String| Ok((name.clone(), service_container_of(&info.project, info, &config.resolve_service(name)?)));
    names.iter().map(container).collect()
}

#[derive(Debug, PartialEq)]
struct GivenPort {
    service: String,
    container: u16,
    host: u16,
}

fn given_ports(config: &Config, sandbox: &SandboxProperties, recorded: &BTreeMap<String, u16>) -> Result<Vec<GivenPort>> {
    let mut given = Vec::new();
    for (var, wanted) in sandbox.port_env.iter().flatten() {
        let (Some(service), Some(host)) = (&wanted.service, recorded.get(var)) else { continue };
        if config.resolve_service(service)?.spec.scope == ServiceScope::Isolated {
            given.push(GivenPort { service: service.clone(), container: wanted.port, host: *host });
        }
    }
    Ok(given)
}

fn with_given(service: &str, ports: &[String], given: &[GivenPort]) -> Vec<String> {
    let own: Vec<&GivenPort> = given.iter().filter(|g| g.service == service).collect();
    let replaced = |spec: &&String| {
        BarePort::parse(spec).is_some_and(|bare| !bare.udp() && own.iter().any(|g| g.container == bare.port))
    };
    let kept = ports.iter().filter(|spec| !replaced(spec)).cloned();
    kept.chain(own.iter().map(|g| format!("127.0.0.1:{}:{}", g.host, g.container))).collect()
}

pub(crate) fn fixed_port(ports: &[String], container: u16) -> Option<u16> {
    ports.iter().find_map(|spec| {
        let host = BarePort::host_side(spec).filter(|host| !host.udp() && matches!(host.ip, None | Some("127.0.0.1" | "0.0.0.0")))?;
        let inside = spec.split('/').next()?.rsplit(':').next()?;
        (inside.parse() == Ok(container)).then_some(host.port)
    })
}

pub(crate) fn fixed_host_ports(ports: &[String]) -> impl Iterator<Item = u16> + '_ {
    ports.iter().filter_map(|spec| BarePort::host_side(spec)).filter(|host| !host.udp()).map(|host| host.port)
}

#[allow(clippy::too_many_arguments, reason = "one instance's services: the runtime, the config, its names, the ports it was given and its neighbours")]
fn ensure_beside(
    rt: &dyn Backend,
    config: &Config,
    dir: &Path,
    project: &str,
    instance_id: &str,
    service_names: &[String],
    given: &[GivenPort],
    others: &OtherRuntimes,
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
                    ensure_network(rt, &global_net)?;
                    used_global = true;
                }
                let container = service_container(project, name);
                ensure_service(rt, dir, project, &container, &global_net, &service, &global_labels(project, &service), &[], others)?;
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
                ensure_service(rt, dir, project, &container, &instance_net, &service, &labels, given, others)?;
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

#[allow(clippy::too_many_arguments, reason = "one service container's runtime, names, definition, labels, given ports and its neighbours")]
fn ensure_service(
    rt: &dyn Backend,
    dir: &Path,
    project: &str,
    container: &str,
    network: &str,
    service: &ResolvedService,
    labels: &[String],
    given: &[GivenPort],
    others: &OtherRuntimes,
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
                || rt.gpu_support(None),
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
            let ports = prefer_same_host_ports(rt, container, &with_given(&service.name, &ports, given))?;
            check_port_conflicts(rt, container, &ports)?;
            if let Some(why) = port_taken_elsewhere(rt.runtime(), container, &ports, host_port_free, || others.listed(rt.runtime())) {
                bail!(why);
            }
            let second = (service.spec.scope == ServiceScope::Global && !others.rebuilding)
                .then(|| second_copy_note(&service.name, container, rt.runtime(), others.listed(rt.runtime())))
                .flatten();
            let image = service_image(rt, dir, project, service)?;
            let labels: Vec<String> = labels.iter().cloned().chain(build.labels()).collect();
            let args = service_run_args(rt, container, network, &image, service, &ports, &labels, &gpu_args);
            crate::key_guard::check_argv(&args)?;
            if let Some(policy) = &policy {
                policy.check_run(&args)?;
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            rt.run_checked(&refs)?;
            if let Some(note) = second {
                crate::note!("{note}");
            }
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

    fn host_side(spec: &str) -> Option<BarePort<'_>> {
        let (body, proto) = spec.split_once('/').map_or((spec, None), |(body, proto)| (body, Some(proto)));
        let (host, _container) = body.rsplit_once(':')?;
        let (ip, port) = host.rsplit_once(':').map_or((None, host), |(ip, port)| (Some(ip), port));
        let ip = ip.map(|ip| ip.strip_prefix('[').and_then(|ip| ip.strip_suffix(']')).unwrap_or(ip));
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
    let kept_for_an_instance: BTreeSet<u16> = State::load()?.instance_ports().collect();
    Ok(ports
        .iter()
        .map(|spec| match BarePort::parse(spec) {
            Some(bare)
                if !published.contains(bare.port.to_string().as_str())
                    && !kept_for_an_instance.contains(&bare.port)
                    && host_port_free(&bare) =>
            {
                bare.pinned()
            }
            _ => spec.clone(),
        })
        .collect())
}

fn host_port_free(bare: &BarePort) -> bool {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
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
    super::run::ports::nothing_listens(addr).unwrap_or(false)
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

pub(crate) fn globals(config: &Config, names: &[String]) -> Vec<String> {
    let global = |name: &&String| config.resolve_service(name).is_ok_and(|s| s.spec.scope == ServiceScope::Global);
    names.iter().filter(global).cloned().collect()
}

#[derive(Debug, PartialEq)]
pub(crate) struct TakenPort {
    pub(crate) service: String,
    pub(crate) container: String,
    pub(crate) port: String,
}

pub(crate) fn taken_ports(config: &Config, project: &str, instance_id: &str, names: &[String]) -> Result<Vec<TakenPort>> {
    taken_ports_in(config, project, instance_id, names, host_port_free)
}

fn taken_ports_in(
    config: &Config,
    project: &str,
    instance_id: &str,
    names: &[String],
    free: impl Fn(&BarePort) -> bool,
) -> Result<Vec<TakenPort>> {
    let mut taken = Vec::new();
    for name in names {
        let service = config.resolve_service(name)?;
        let container = match service.spec.scope {
            ServiceScope::Global => service_container(project, name),
            ServiceScope::Isolated => isolated_service_container(project, instance_id, name),
        };
        let ports = service.spec.ports.iter().filter_map(|p| BarePort::host_side(p)).filter(|p| !free(p));
        taken.extend(ports.map(|p| TakenPort { service: name.clone(), container: container.clone(), port: p.port.to_string() }));
    }
    Ok(taken)
}

fn port_taken_elsewhere<'a>(
    rt: Runtime,
    container: &str,
    ports: &[String],
    free: impl Fn(&BarePort) -> bool,
    others: impl Fn() -> &'a [(Runtime, Vec<ContainerRow>)],
) -> Option<String> {
    ports.iter().filter_map(|p| BarePort::host_side(p)).filter(|p| !free(p)).find_map(|taken| {
        let port = taken.port.to_string();
        let (other, row) = others()
            .iter()
            .flat_map(|(other, rows)| rows.iter().map(move |row| (other, row)))
            .find(|(_, row)| row.is_running() && row.host_ports.contains(&port))?;
        Some(format!(
            "host port {port} (service `{container}`, on {}) is already published by `{}` on {}; leave the host port out \
             of the service `ports` to get a free one, or stop the other container",
            of(rt).name(),
            row.name,
            of(*other).name()
        ))
    })
}

fn service_refs(config: &Config, state: &State, project: &str, running: &Running) -> ServiceRefs {
    let mut refs = ServiceRefs::default();
    for (name, instance) in &state.instances {
        let foreign_config_root = !config.sandboxes.contains_key(&instance.sandbox);
        if foreign_config_root {
            continue;
        }
        let Some(on) = running.get(name) else {
            continue;
        };
        refs.live_instances.insert(instance.instance_id.clone());
        let Ok(sandbox) = config.resolve_sandbox(&instance.sandbox) else {
            continue;
        };
        let Some(services) = &sandbox.properties.services else {
            continue;
        };
        for service in services {
            match config.resolve_service(service).map(|s| s.spec.scope) {
                Ok(ServiceScope::Global) if !instance.in_project(project) => {}
                Ok(ServiceScope::Global) => {
                    let users = on.iter().map(|rt| GlobalUser { runtime: *rt, container: instance.container.name().map(String::from) });
                    refs.global.entry(service.clone()).or_default().extend(users);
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

struct GlobalUser {
    runtime: Runtime,
    container: Option<String>,
}

#[derive(Default)]
struct ServiceRefs {
    global: BTreeMap<String, Vec<GlobalUser>>,
    isolated: BTreeMap<String, BTreeSet<String>>,
    live_instances: BTreeSet<String>,
}

impl ServiceRefs {
    fn uses_global(&self, rt: Runtime, rows: &[ContainerRow], service: Option<&str>) -> bool {
        let maybe_one_engine_under_two_names = |user: &GlobalUser| user.container.as_ref().is_none_or(|c| holds(rows, c));
        self.global
            .iter()
            .filter(|(name, _)| service.is_none_or(|s| s == name.as_str()))
            .flat_map(|(_, users)| users)
            .any(|user| user.runtime == rt || maybe_one_engine_under_two_names(user))
    }
}

pub(crate) fn project_runtimes(state: &State, project: &str, default: Runtime) -> Vec<Runtime> {
    let recorded: BTreeSet<Runtime> =
        state.instances.values().filter(|i| i.project == project).filter_map(Instance::services_runtime).filter(|rt| *rt != default).collect();
    std::iter::once(default).chain(recorded).collect()
}

pub(crate) fn config_runtimes(
    state: &State,
    project: &str,
    config: &Config,
    default: Runtime,
    installed: impl Fn(Runtime) -> bool,
) -> Vec<Runtime> {
    let mut runtimes = project_runtimes(state, project, default);
    let pinned = config.pinned_runtimes().into_iter().filter(|rt| !runtimes.contains(rt) && installed(*rt));
    runtimes.extend(pinned.collect::<Vec<_>>());
    runtimes
}

struct Sweep {
    runtimes: Vec<Runtime>,
    skipped: BTreeSet<Runtime>,
    optional: BTreeSet<Runtime>,
}

impl Sweep {
    fn over(runtimes: Vec<Runtime>) -> Sweep {
        Sweep { runtimes, skipped: BTreeSet::new(), optional: BTreeSet::new() }
    }

    fn needing(mut self, needed: &[Runtime]) -> Sweep {
        self.optional = self.runtimes.iter().copied().filter(|rt| !needed.contains(rt)).collect();
        self
    }

    fn each<T>(&mut self, mut f: impl FnMut(Runtime) -> Result<T>) -> Result<Vec<(Runtime, T)>> {
        let mut done = Vec::new();
        for &rt in self.runtimes.iter().filter(|rt| !self.skipped.contains(rt)).collect::<Vec<_>>() {
            match f(rt) {
                Ok(t) => done.push((rt, t)),
                Err(e) if self.runtimes.len() == 1 => return Err(e),
                Err(e) => {
                    crate::warning!("skipping {}: {e:#}", of(rt).name());
                    self.skipped.insert(rt);
                }
            }
        }
        Ok(done)
    }

    fn on(&self, rt: Runtime) -> String {
        if self.runtimes.len() == 1 { String::new() } else { format!(" on {}", of(rt).name()) }
    }

    fn finish(self) -> Result<()> {
        let names: Vec<&str> = self.skipped.difference(&self.optional).map(|rt| of(*rt).name()).collect();
        if names.is_empty() {
            return Ok(());
        }
        bail!("skipped {}: see the warnings above", names.join(" and "))
    }
}

type Running = BTreeMap<String, BTreeSet<Runtime>>;

fn may_be_on(i: &Instance, swept: &[Runtime]) -> Vec<Runtime> {
    if i.on_host() {
        return i.services_on.into_iter().collect();
    }
    i.runtime.map_or_else(|| swept.to_vec(), |rt| vec![rt])
}

fn holds(rows: &[ContainerRow], container: &str) -> bool {
    rows.iter().any(|r| r.name == container)
}

fn holds_own(rows: &[ContainerRow], i: &Instance) -> bool {
    i.container.name().is_some_and(|c| holds(rows, c))
}

fn maybe_running(
    state: &State,
    swept: &[Runtime],
    listed: &BTreeMap<Runtime, Vec<ContainerRow>>,
    is_running: impl Fn(Runtime, &str) -> Option<bool>,
) -> Running {
    let on = |i: &Instance| -> BTreeSet<Runtime> {
        let running = |rt: &Runtime| i.container.name().and_then(|c| is_running(*rt, c));
        let in_flight = matches!(i.phase_view(), Some(PhaseView::InFlight(_)));
        let maybe = |rt: &Runtime| match listed.get(rt) {
            _ if in_flight || i.on_host() => true,
            None => true,
            Some(rows) if holds_own(rows, i) => running(rt) != Some(false),
            Some(_made_since_the_listing) => running(rt) == Some(true),
        };
        may_be_on(i, swept).into_iter().filter(maybe).collect()
    };
    state.instances.iter().map(|(name, i)| (name.clone(), on(i))).filter(|(_, on)| !on.is_empty()).collect()
}

fn ask_running(rt: Runtime, container: &str) -> Option<bool> {
    of(rt).is_running(container).ok().flatten()
}

fn remove_once(rt: &dyn Backend, container: &str, gone: &mut BTreeSet<String>) -> Result<bool> {
    if gone.contains(container) && !holds(&rt.list(true, container)?, container) {
        return Ok(false);
    }
    if rt.remove_force(container)? != 0 {
        bail!("{} rm {container} failed", rt.name());
    }
    gone.insert(container.to_string());
    Ok(true)
}

fn unused_services<'a>(rt: Runtime, rows: &'a [ContainerRow], project: &str, refs: &ServiceRefs) -> Vec<&'a str> {
    let used = |row: &ContainerRow| {
        let service = row.label("devsandbox.service").unwrap_or_default();
        match row.label("devsandbox.scope") {
            Some("global") => refs.uses_global(rt, rows, Some(service)),
            Some("isolated") => {
                let instance = row.label("devsandbox.instance").unwrap_or_default();
                refs.isolated.get(instance).is_some_and(|s| s.contains(service))
            }
            _ => false,
        }
    };
    let own = rows.iter().filter(|row| row.label("devsandbox.project") == Some(project));
    own.filter(|row| !used(row)).map(|row| row.name.as_str()).collect()
}

fn unused_networks(rt: Runtime, rows: &[ContainerRow], names: Vec<String>, project: &str, refs: &ServiceRefs) -> Vec<String> {
    let global_net = network_name(project);
    let own = format!("{global_net}-");
    let unused = |net: &String| {
        if *net == global_net {
            !refs.uses_global(rt, rows, None)
        } else {
            net.strip_prefix(&own).is_some_and(|instance| !refs.live_instances.contains(instance))
        }
    };
    names.into_iter().filter(unused).collect()
}

fn gc_config(dir: &Path) -> Result<Config> {
    match crate::config::find(dir)? {
        Some(_) => Config::load(dir).context("cannot tell which services are in use, nothing was removed"),
        None => Ok(Config::default()),
    }
}

fn check_services_known(config: &Config, state: &State, project: &str, running: &Running) -> Result<()> {
    let ours = |i: &Instance| i.project == project || (i.in_project(project) && config.sandboxes.contains_key(&i.sandbox));
    for (key, i) in state.instances.iter().filter(|(key, i)| running.contains_key(*key) && ours(i)) {
        let known = config.resolve_sandbox(&i.sandbox).and_then(|sandbox| {
            let services = sandbox.properties.services.unwrap_or_default();
            services.iter().try_for_each(|service| config.resolve_service(service).map(drop))
        });
        known.with_context(|| format!("cannot tell which services `{key}` uses, nothing was removed"))?;
    }
    Ok(())
}

pub fn gc(dir: &Path, force: bool) -> Result<()> {
    let project = project_id(dir)?;
    let config = gc_config(dir)?;

    let state = State::load()?;
    let recorded = project_runtimes(&state, &project, default_runtime());
    let mut sweep = Sweep::over(config_runtimes(&state, &project, &config, default_runtime(), installed_on)).needing(&recorded);
    let listed: BTreeMap<_, _> = sweep.each(|rt| of(rt).list(true, NAME_PREFIX))?.into_iter().collect();
    let state = State::load()?;
    let running = maybe_running(&state, &sweep.runtimes, &listed, ask_running);
    check_services_known(&config, &state, &project, &running)?;
    let refs = service_refs(&config, &state, &project, &running);

    let mut removed = 0;
    let mut gone = BTreeSet::new();
    let suffixes: BTreeMap<Runtime, String> = listed.keys().map(|rt| (*rt, sweep.on(*rt))).collect();
    sweep.each(|runtime| {
        let (rt, rows, on) = (of(runtime), &listed[&runtime], &suffixes[&runtime]);
        for container in unused_services(runtime, rows, &project, &refs) {
            if remove_once(rt, container, &mut gone)? {
                println!("{}", Style::stdout().ok(&format!("removed service {container}{on}")));
                removed += 1;
            }
        }
        for net in unused_networks(runtime, rows, rt.network_names()?, &project, &refs) {
            if network_in_use_or_unknown(rt, &net) {
                continue;
            }
            match rt.output_quiet(&["network", "rm", &net]) {
                Ok(_) => println!("{}", Style::stdout().ok(&format!("removed network {net}{on}"))),
                Err(e) => crate::warning!("cannot remove network `{net}`{on}: {e:#}"),
            }
        }
        Ok(())
    })?;

    if removed == 0 {
        println!("{}", Style::stdout().dim("no unused services to remove"));
    }

    gc_shell_history(dir, &state, force)?;
    gc_caches(dir, &state, force)?;
    gc_bind_dirs(dir, &state, force)?;
    gc_agent_links(&state)?;
    #[cfg(unix)]
    gc_replaced();
    sweep.finish()
}

struct RebuildOn<'a> {
    runtime: Runtime,
    copies: Vec<&'a str>,
    users: Vec<User<'a>>,
    shared: bool,
}

#[derive(Debug, PartialEq)]
struct User<'a> {
    key: &'a str,
    has_container: bool,
}

fn rebuild_plan<'a>(
    config: &Config,
    project: &str,
    service: &ResolvedService,
    state: &'a State,
    sweep: &Sweep,
    listed: &'a BTreeMap<Runtime, Vec<ContainerRow>>,
    running: &Running,
) -> Vec<RebuildOn<'a>> {
    let name = service.name.as_str();
    let global = service.spec.scope == ServiceScope::Global;
    let refs = service_refs(config, state, project, running);
    let own = |row: &&ContainerRow| {
        row.label("devsandbox.project") == Some(project) && row.label("devsandbox.service") == Some(name)
    };
    let on = |(runtime, rows): (Runtime, &'a Vec<ContainerRow>)| {
        let copies: Vec<&str> = rows.iter().filter(own).map(|row| row.name.as_str()).collect();
        let user = |(key, i): (&'a String, &Instance)| {
            let here = running.get(key).is_some_and(|on| on.contains(&runtime));
            let referenced = match service.spec.scope {
                ServiceScope::Global => refs.uses_global(runtime, &[], Some(name)),
                ServiceScope::Isolated => refs.isolated.get(&i.instance_id).is_some_and(|s| s.contains(name)),
            };
            if !here || !referenced || !i.in_project(project) || !refs.live_instances.contains(&i.instance_id) {
                return None;
            }
            let being_made = matches!(i.phase_view(), Some(PhaseView::InFlight(_))) && !holds_own(rows, i);
            let copy = service_container_of(project, i, service);
            (!being_made || copies.contains(&copy.as_str())).then_some(User { key, has_container: !being_made && !i.on_host() })
        };
        let users: Vec<User> = state.instances.iter().filter_map(user).collect();
        let shared = global && !(copies.is_empty() && users.is_empty());
        RebuildOn { runtime, copies, users, shared }
    };
    let mut plan: Vec<RebuildOn> =
        sweep.runtimes.iter().filter_map(|rt| Some((*rt, listed.get(rt)?))).map(on).collect();

    if global && sweep.skipped.is_empty() && !plan.iter().any(|step| step.shared) {
        let default = sweep.runtimes[0];
        let recorded = |i: &Instance| {
            let there = |rt: &Runtime| listed.get(rt).is_some_and(|rows| holds_own(rows, i));
            may_be_on(i, &sweep.runtimes).into_iter().find(there).or(i.runtime).unwrap_or(default)
        };
        let users = state.instances.values().filter(|i| !i.on_host() && i.in_project(project) && super::port::references(config, &i.sandbox, name));
        let mut homes: BTreeSet<Runtime> = users.map(recorded).filter(|rt| listed.contains_key(rt)).collect();
        if homes.is_empty() {
            homes.insert(default);
        }
        for step in &mut plan {
            step.shared = homes.contains(&step.runtime);
        }
    }
    plan
}

fn service_container_of(project: &str, i: &Instance, service: &ResolvedService) -> String {
    match service.spec.scope {
        ServiceScope::Global => service_container(project, &service.name),
        ServiceScope::Isolated => isolated_service_container(project, &i.instance_id, &service.name),
    }
}

fn port_wanted_twice(service: &ResolvedService, plan: &[RebuildOn], listed: &BTreeMap<Runtime, Vec<ContainerRow>>) -> Option<String> {
    let port = service.spec.ports.iter().filter_map(|p| host_port(p)).find(|p| !p.is_empty() && *p != "0")?;
    let made: Vec<&RebuildOn> = plan.iter().filter(|step| step.shared || !step.users.is_empty()).collect();
    let holds_it = |step: &&RebuildOn| {
        let publishes = |row: &ContainerRow| row.is_running() && row.host_ports.iter().any(|p| p == port);
        listed[&step.runtime].iter().any(|row| step.copies.contains(&row.name.as_str()) && publishes(row))
    };
    if made.len() < 2 || made.iter().all(holds_it) {
        return None;
    }
    let runtimes: Vec<&str> = made.iter().map(|step| of(step.runtime).name()).collect();
    Some(format!(
        "service `{}` would run on {}, and only one container can publish its host port {port}; nothing was rebuilt: \
         leave the host port out of the service `ports` to get a free one on each, or stop the instances on all but \
         one, run `devsandbox gc`, then retry",
        service.name,
        runtimes.join(" and ")
    ))
}

pub fn rebuild(dir: &Path, name: &str) -> Result<()> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    let project = project_id(dir)?;
    let config = Config::load(dir)?;
    let service = config.resolve_service(name)?;

    let mut sweep = Sweep::over(project_runtimes(&State::load()?, &project, default_runtime()));
    let listed: BTreeMap<_, _> = sweep.each(|rt| of(rt).list(true, NAME_PREFIX))?.into_iter().collect();
    let state = State::load()?;
    let running = maybe_running(&state, &sweep.runtimes, &listed, ask_running);
    check_services_known(&config, &state, &project, &running)?;
    let plan = rebuild_plan(&config, &project, &service, &state, &sweep, &listed, &running);
    if let Some(why) = port_wanted_twice(&service, &plan, &listed) {
        bail!(why);
    }

    let alone = sweep.runtimes.len() == 1;
    let suffixes: BTreeMap<Runtime, String> = listed.keys().map(|rt| (*rt, sweep.on(*rt))).collect();
    let (mut gone, mut made) = (BTreeSet::new(), BTreeSet::new());
    sweep.each(|runtime| {
        let Some(step) = plan.iter().find(|step| step.runtime == runtime) else { return Ok(()) };
        let (rt, on) = (of(runtime), &suffixes[&runtime]);
        let others = OtherRuntimes { rebuilding: true, ..Default::default() };
        let (mut failures, mut told) = (0, BTreeSet::new());
        let mut go_on = |result: Result<()>| match result {
            Err(e) if !alone => {
                crate::warning!("{e:#}");
                failures += 1;
                Ok(())
            }
            result => result,
        };

        for container in step.copies.iter().filter(|c| !made.contains(**c)) {
            let removed = remove_once(rt, container, &mut gone).map(|removed| {
                if removed {
                    println!("{}", Style::stdout().ok(&format!("removed {container}{on}")));
                }
            });
            go_on(removed)?;
        }
        for User { key, has_container } in &step.users {
            let inst = &state.instances[*key];
            let copy = service_container_of(&project, inst, &service);
            let given = match inst.on_host() {
                true => config.resolve_sandbox(&inst.sandbox).and_then(|s| given_ports(&config, &s.properties, &inst.ports)),
                false => Ok(Vec::new()),
            };
            let ensured = given
                .and_then(|given| ensure_beside(rt, &config, dir, &project, &inst.instance_id, &[name.to_string()], &given, &others));
            let wired = ensured.and_then(|(_, endpoints)| {
                if service.spec.scope == ServiceScope::Isolated {
                    made.insert(copy.clone());
                }
                if !has_container {
                    if told.insert(copy.clone()) {
                        println!("{}", Style::stdout().ok(&format!("recreated {copy}{on}")));
                    }
                    return Ok(());
                }
                let Some(container) = inst.container.name() else { return Ok(()) };
                rt.wire_service_dns(container, &endpoints)
                    .with_context(|| format!("rewiring service `{name}` into `{key}` failed"))?;
                println!("{}", Style::stdout().ok(&format!("recreated {container} (wired into {key})")));
                Ok(())
            });
            go_on(if alone { wired } else { wired.with_context(|| format!("service `{name}` of `{key}`")) })?;
        }
        if step.shared && step.users.is_empty() {
            let global_net = network_name(&project);
            ensure_network(rt, &global_net)?;
            let container = service_container(&project, name);
            let labels = global_labels(&project, &service);
            ensure_service(rt, dir, &project, &container, &global_net, &service, &labels, &[], &others)?;
            println!("{}", Style::stdout().ok(&format!("recreated {container}{on}")));
        }
        if failures > 0 {
            bail!("not all of service `{name}` there was rebuilt");
        }
        Ok(())
    })?;

    sweep.finish()?;
    if plan.iter().all(|step| step.copies.is_empty() && step.users.is_empty() && !step.shared) {
        println!("{}", Style::stdout().dim(&format!("no containers for service `{name}`")));
    }
    Ok(())
}

const LS_HEADERS: [&str; 6] = ["NAME", "SCOPE", "SOURCE", "PORTS", "USED BY", "STATUS"];

pub fn ls(dir: &Path, json: bool) -> Result<()> {
    let config = Config::load(dir)?;
    let project = project_id(dir)?;

    let state = State::load()?;
    let users: Vec<crate::snapshot::ServiceUser> = state
        .instances
        .iter()
        .filter(|(_, inst)| inst.in_project(&project) && config.sandboxes.contains_key(&inst.sandbox))
        .filter_map(|(name, inst)| {
            let runtime = inst.services_runtime()?;
            let services = config
                .resolve_sandbox(&inst.sandbox)
                .ok()
                .and_then(|sb| sb.properties.services.clone())
                .unwrap_or_default();
            Some(crate::snapshot::ServiceUser { instance: name.clone(), id: inst.instance_id.clone(), runtime, services })
        })
        .collect();

    let mut view = crate::snapshot::RuntimeView::disk();
    let own = [(view.default, of(view.default).list(true, NAME_PREFIX))];
    let used: BTreeSet<Runtime> = users.iter().map(|u| u.runtime).filter(|rt| *rt != view.default).collect();
    let others = listings(&Vec::from_iter(used), LISTING_GRACE, |rt| of(rt).list(true, NAME_PREFIX));
    for (rt, rows) in own.into_iter().chain(others) {
        let engine = view.engines.entry(rt).or_default();
        engine.listed(rt, rows, None);
        if let Some(e) = &engine.error {
            eprintln!("{e}");
        }
    }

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

fn network_in_use_or_unknown(rt: &dyn Backend, net: &str) -> bool {
    rt.network_in_use(net).unwrap_or(true)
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
    fn a_given_port_is_published_on_loopback_in_place_of_a_bare_entry() {
        let given = [
            GivenPort { service: "db".into(), container: 5432, host: 5433 },
            GivenPort { service: "cache".into(), container: 6379, host: 6380 },
        ];
        let ports = ["5432", "127.0.0.1::5432/tcp", "5432/udp", "15432:5432", "8080"].map(String::from);
        let published = with_given("db", &ports, &given);
        assert_eq!(published, ["5432/udp", "15432:5432", "8080", "127.0.0.1:5433:5432"]);
        assert_eq!(with_given("other", &ports, &given), ports);

        let svc = service("[services.db]\nimage = \"postgres:16\"\nports = [\"5432\"]");
        let docker = &crate::runtime::Dockerlike::DOCKER;
        let args = service_run_args(docker, "c", "n", "postgres:16", &svc, &with_given("db", &svc.spec.ports, &given), &[], &[]);
        let publishes: Vec<&[String]> = args.windows(2).filter(|w| w[0] == "-p").collect();
        assert_eq!(publishes, [["-p", "127.0.0.1:5433:5432"]]);
    }

    #[test]
    fn the_given_ports_are_the_recorded_ones_of_isolated_services() {
        let config = Config::parse(
            "[services.db]\nimage = \"i\"\n[services.cache]\nimage = \"i\"\nscope = \"global\"\nports = [\"6379:6379\"]\n\
             [sandbox.app]\nfolder = \".\"\nisolation = \"none\"\nservices = [\"db\", \"cache\"]\n\
             port-env = { CACHE = \"cache:6379\", DB = \"db:5432\", LATER = \"db:1\", PORT = 3000 }\n",
        )
        .unwrap();
        let recorded = [("CACHE", 6379), ("DB", 5433), ("PORT", 3000)].map(|(name, port)| (name.to_string(), port)).into();
        let given = given_ports(&config, &config.resolve_sandbox("app").unwrap().properties, &recorded).unwrap();
        assert_eq!(given, [GivenPort { service: "db".into(), container: 5432, host: 5433 }]);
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
            container: format!("devsandbox-{id}").into(),
            runtime: None,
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

        let refs = service_refs(&config, &state, "proj", &running_on(D, &["app-1", "app-2"]));

        assert_eq!(refs.global.keys().collect::<Vec<_>>(), ["cache"]);
        assert_eq!(refs.global["cache"].len(), 2);
        assert_eq!(refs.isolated["app-1"], BTreeSet::from(["db".to_string()]));
        assert_eq!(refs.isolated["app-2"], BTreeSet::from(["db".to_string()]));
        assert_eq!(refs.live_instances, BTreeSet::from(["app-1".to_string(), "app-2".to_string()]));
    }

    const D: Runtime = Runtime::Docker;
    const P: Runtime = Runtime::Podman;

    fn placed(on: &[(&str, Runtime)]) -> State {
        let mut state = refs_state();
        state.instances.retain(|key, _| on.iter().any(|(k, _)| k == key));
        for (key, runtime) in on {
            let i = state.instances.get_mut(*key).unwrap();
            (i.project, i.runtime, i.container) = ("proj".into(), Some(*runtime), format!("{NAME_PREFIX}{key}").into());
        }
        state
    }

    fn row(name: &str, state: &str) -> ContainerRow {
        ContainerRow { name: name.into(), state: state.into(), ..Default::default() }
    }

    fn service_row(service: &str, instance: Option<&str>) -> ContainerRow {
        let name = match instance {
            Some(id) => isolated_service_container("proj", id, service),
            None => service_container("proj", service),
        };
        let mut row = row(&name, "running");
        let scope = if instance.is_some() { "isolated" } else { "global" };
        for (key, value) in [("project", "proj"), ("service", service), ("scope", scope), ("instance", instance.unwrap_or_default())] {
            row.labels.insert(format!("devsandbox.{key}"), value.into());
        }
        row
    }

    fn running_on(runtime: Runtime, keys: &[&str]) -> Running {
        keys.iter().map(|key| (key.to_string(), BTreeSet::from([runtime]))).collect()
    }

    fn swept(state: &State, listed: Listed, is_running: impl Fn(Runtime, &str) -> Option<bool>) -> Vec<(Runtime, Vec<String>, Vec<String>)> {
        let listed: BTreeMap<_, _> = listed.into_iter().collect();
        let running = maybe_running(state, &[D, P], &listed, is_running);
        let refs = service_refs(&Config::parse(REFS_CONFIG).unwrap(), state, "proj", &running);
        let nets = || ["bridge", "devsandbox-net-proj", "devsandbox-net-proj-app-1", "devsandbox-net-proj-app-2", "devsandbox-net-other"];
        listed
            .iter()
            .map(|(rt, rows)| {
                let services = unused_services(*rt, rows, "proj", &refs).into_iter().map(String::from).collect();
                (*rt, services, unused_networks(*rt, rows, nets().map(String::from).to_vec(), "proj", &refs))
            })
            .collect()
    }

    fn up(_: Runtime, _: &str) -> Option<bool> {
        Some(true)
    }

    fn with_db(instance: &str) -> Vec<ContainerRow> {
        vec![row(&format!("{NAME_PREFIX}{instance}"), "running"), service_row("cache", None), service_row("db", Some(instance))]
    }

    fn unrecorded(key: &str) -> State {
        let mut state = placed(&[(key, D)]);
        state.instances.get_mut(key).unwrap().runtime = None;
        state
    }

    #[test]
    fn gc_keeps_the_services_of_a_running_instance_with_no_recorded_runtime_where_it_is_listed() {
        let state = unrecorded("app-1");
        let nothing: Vec<String> = Vec::new();
        let elsewhere = swept(&state, vec![(D, vec![service_row("cache", None)]), (P, with_db("app-1"))], |rt, _| (rt == P).then_some(true));
        assert_eq!(elsewhere[0].1, [service_container("proj", "cache")], "nobody uses the default's copy");
        assert_eq!((&elsewhere[1].1, &elsewhere[1].2), (&nothing, &vec!["devsandbox-net-proj-app-2".to_string()]));

        let stopped = swept(&state, vec![(D, Vec::new()), (P, with_db("app-1"))], |rt, _| (rt == P).then_some(false));
        assert_eq!(stopped[1].1, [service_container("proj", "cache"), isolated_service_container("proj", "app-1", "db")]);

        let podman_failed = swept(&state, vec![(D, vec![service_row("db", Some("app-1"))])], |_, _| None);
        assert_eq!(podman_failed[0].1, nothing, "it may be running where nobody could look");
    }

    fn on_host(key: &str, services_on: Option<Runtime>) -> State {
        let mut state = placed(&[(key, D)]);
        let i = state.instances.get_mut(key).unwrap();
        (i.container, i.runtime, i.services_on) = (crate::state::Container::OnHost, None, services_on);
        state
    }

    #[test]
    fn gc_keeps_the_services_of_an_instance_on_the_host_and_asks_nothing_about_it() {
        let unasked = |_: Runtime, _: &str| -> Option<bool> { panic!("there is no container to ask about") };
        let rows = || vec![service_row("cache", None), service_row("db", Some("app-1")), service_row("db", Some("app-2"))];
        let state = on_host("app-1", Some(P));
        assert_eq!(project_runtimes(&state, "proj", D), [D, P]);
        let podman = &swept(&state, vec![(P, rows())], unasked)[0];
        assert_eq!(podman.1, [isolated_service_container("proj", "app-2", "db")]);
        assert_eq!(podman.2, ["devsandbox-net-proj-app-2"]);

        let without = on_host("app-1", None);
        assert_eq!(project_runtimes(&without, "proj", D), [D]);
        assert_eq!(swept(&without, vec![(D, rows())], unasked)[0].1.len(), 3, "it has none");
    }

    #[test]
    fn a_rebuild_remakes_the_services_of_an_instance_on_the_host_and_wires_nothing() {
        let state = on_host("app-1", Some(P));
        let unasked = |_: Runtime, _: &str| -> Option<bool> { panic!("there is no container to ask about") };
        for (service, copy) in [("db", Some("app-1")), ("cache", None)] {
            planned(service, &state, vec![(D, Vec::new()), (P, vec![service_row(service, copy)])], unasked, |plan| {
                assert!(plan[0].users.is_empty() && plan[0].copies.is_empty(), "{service}");
                assert_eq!(plan[1].users, [User { key: "app-1", has_container: false }], "{service}");
                assert_eq!(plan[1].copies.len(), 1, "{service}");
            });
        }
    }

    #[test]
    fn gc_keeps_what_an_instance_made_during_the_listing_uses() {
        let state = placed(&[("app-1", D)]);
        let before = || vec![(D, vec![service_row("cache", None)])];
        assert!(swept(&state, before(), up)[0].1.is_empty());
        assert_eq!(swept(&state, before(), |_, _| None)[0].1, [service_container("proj", "cache")], "it is gone");
    }

    #[test]
    fn gc_ignores_another_projects_users_of_a_global_service_but_not_those_with_no_project() {
        let mut state = placed(&[("app-1", D)]);
        let cache = |state: &State| swept(state, vec![(D, with_db("app-1"))], up)[0].1.clone();
        state.instances.get_mut("app-1").unwrap().project = "other".into();
        assert_eq!(cache(&state), [service_container("proj", "cache")], "its isolated service, by id, is kept");
        state.instances.get_mut("app-1").unwrap().project = String::new();
        assert!(cache(&state).is_empty());
    }

    fn planned<R>(name: &str, state: &State, listed: Listed, is_running: impl Fn(Runtime, &str) -> Option<bool>, check: impl Fn(&[RebuildOn]) -> R) -> R {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let listed: BTreeMap<_, _> = listed.into_iter().collect();
        let mut sweep = Sweep::over(vec![D, P]);
        sweep.skipped = sweep.runtimes.iter().copied().filter(|rt| !listed.contains_key(rt)).collect();
        let running = maybe_running(state, &sweep.runtimes, &listed, is_running);
        let service = config.resolve_service(name).unwrap();
        check(&rebuild_plan(&config, "proj", &service, state, &sweep, &listed, &running))
    }

    fn steps(plan: &[RebuildOn]) -> Vec<(Runtime, usize, Vec<String>, bool)> {
        plan.iter().map(|s| (s.runtime, s.copies.len(), s.users.iter().map(|u| u.key.to_string()).collect(), s.shared)).collect()
    }

    #[test]
    fn a_rebuild_remakes_each_copy_beside_the_instances_that_run_there() {
        let state = placed(&[("app-1", D), ("app-2", P)]);
        let both = || vec![(D, with_db("app-1")), (P, with_db("app-2"))];
        let users = |key: &str| vec![key.to_string()];
        for service in ["cache", "db"] {
            let shared = service == "cache";
            assert_eq!(planned(service, &state, both(), up, steps), [(D, 1, users("app-1"), shared), (P, 1, users("app-2"), shared)]);
            let unsure = planned(service, &state, both(), |_, _| None, steps);
            assert_eq!(unsure, [(D, 1, users("app-1"), shared), (P, 1, users("app-2"), shared)], "no answer is not stopped");
        }
        let stopped = |_: Runtime, _: &str| Some(false);
        assert_eq!(planned("cache", &state, both(), stopped, steps), [(D, 1, vec![], true), (P, 1, vec![], true)]);
        assert_eq!(planned("db", &state, both(), stopped, steps), [(D, 1, vec![], false), (P, 1, vec![], false)]);
    }

    #[test]
    fn a_rebuild_remakes_the_copy_of_an_instance_with_no_recorded_runtime_where_it_is_listed() {
        let plan = planned("db", &unrecorded("app-1"), vec![(D, Vec::new()), (P, with_db("app-1"))], |rt, _| (rt == P).then_some(true), steps);
        assert_eq!(plan, [(D, 0, vec![], false), (P, 1, vec!["app-1".to_string()], false)]);
    }

    #[test]
    fn a_rebuild_remakes_the_copy_of_an_instance_still_being_made_without_wiring_it() {
        let mut state = placed(&[("app-1", D)]);
        state.instances.get_mut("app-1").unwrap().progress = Some(crate::state::Progress {
            phase: crate::state::Phase::Building,
            pid: std::process::id(),
            boot: crate::commands::autostart::boot_id(),
            error: None,
        });
        let users = |rows: Vec<ContainerRow>| {
            planned("db", &state, vec![(D, rows), (P, Vec::new())], |_, _| None, |plan| {
                plan[0].users.iter().map(|u| (u.key.to_string(), u.has_container)).collect::<Vec<_>>()
            })
        };
        assert_eq!(users(vec![service_row("db", Some("app-1"))]), [("app-1".to_string(), false)]);
        assert_eq!(users(Vec::new()), [], "its own run makes it");
        assert_eq!(users(with_db("app-1")), [("app-1".to_string(), true)]);
    }

    #[test]
    fn a_rebuild_with_no_copy_makes_one_where_the_service_is_used_else_on_the_default() {
        let made = |state: &State, listed: Listed| {
            planned("cache", state, listed, |_, _| Some(false), |plan| {
                plan.iter().filter(|s| s.shared).map(|s| s.runtime).collect::<Vec<_>>()
            })
        };
        let empty = || vec![(D, Vec::new()), (P, Vec::new())];
        assert_eq!(made(&placed(&[]), empty()), [D]);
        assert_eq!(made(&placed(&[("plain-1", P)]), empty()), [D]);
        assert_eq!(made(&placed(&[("app-2", P)]), empty()), [P]);
        assert_eq!(made(&placed(&[("app-1", D), ("app-2", P)]), empty()), [D, P]);
        assert_eq!(made(&unrecorded("app-1"), empty()), [D]);
        assert_eq!(made(&unrecorded("app-1"), vec![(D, Vec::new()), (P, vec![row("devsandbox-app-1", "exited")])]), [P]);
        assert_eq!(made(&placed(&[("app-2", P)]), vec![(D, vec![service_row("cache", None)]), (P, Vec::new())]), [D], "only the one there was");
        assert_eq!(made(&placed(&[("app-1", D)]), vec![(D, Vec::new())]), [], "podman's copy can't be ruled out");
        let mut other = placed(&[("app-2", P)]);
        other.instances.get_mut("app-2").unwrap().project = "other".into();
        assert_eq!(made(&other, empty()), [D]);
    }

    #[test]
    fn a_rebuild_refuses_a_fixed_host_port_two_runtimes_would_publish() {
        let service = |port: &str| {
            let config = Config::parse(&format!("[services.db]\nimage = \"postgres\"\nports = [\"{port}\"]\n")).unwrap();
            config.resolve_service("db").unwrap()
        };
        let copy = service_container("proj", "db");
        let step = |runtime, shared| RebuildOn { runtime, copies: vec![copy.as_str()], users: Vec::new(), shared };
        let publishing = |state: &str| vec![ContainerRow { host_ports: vec!["5432".into()], ..row(&copy, state) }];
        let one_up = BTreeMap::from([(D, publishing("running")), (P, publishing("exited"))]);
        let both_up = BTreeMap::from([(D, publishing("running")), (P, publishing("running"))]);
        let both = || [step(D, true), step(P, true)];

        let why = port_wanted_twice(&service("5432:5432"), &both(), &one_up).unwrap();
        assert!(why.starts_with("service `db` would run on docker and podman, and only one"), "{why}");
        assert!(why.contains("host port 5432; nothing was rebuilt"), "{why}");
        assert!(port_wanted_twice(&service("[::1]:5432:5432"), &both(), &one_up).is_some());
        assert_eq!(port_wanted_twice(&service("5432:5432"), &both(), &both_up), None, "both hold it already");
        assert_eq!(port_wanted_twice(&service("5432"), &both(), &one_up), None, "each gets a free one");
        assert_eq!(port_wanted_twice(&service("5432:5432"), &[step(D, true)], &one_up), None);
        assert_eq!(port_wanted_twice(&service("5432:5432"), &[step(D, true), step(P, false)], &one_up), None, "one is not remade");
    }

    #[test]
    fn gc_keeps_a_global_service_only_on_the_runtimes_its_running_users_are_on() {
        let state = placed(&[("app-1", D), ("app-2", P)]);
        let rows = |instance: &str| vec![row(&format!("{NAME_PREFIX}{instance}"), "running"), service_row("cache", None), service_row("db", Some(instance))];
        let nothing: Vec<String> = Vec::new();
        let both = swept(&state, vec![(D, rows("app-1")), (P, rows("app-2"))], up);
        assert_eq!(both, [(D, nothing.clone(), nothing.clone()), (P, nothing.clone(), nothing.clone())]);

        let stopped = |rt: Runtime, _: &str| Some(rt == D);
        let one = swept(&state, vec![(D, rows("app-1")), (P, rows("app-2"))], stopped);
        assert_eq!(one[0].1, nothing);
        assert_eq!(one[1].1, [service_container("proj", "cache"), isolated_service_container("proj", "app-2", "db")]);
        assert_eq!(one[1].2, ["devsandbox-net-proj", "devsandbox-net-proj-app-2"]);
    }

    #[test]
    fn gc_leaves_alone_what_another_root_or_nobody_labelled() {
        let mut foreign = service_row("cache", None);
        foreign.labels.insert("devsandbox.project".into(), "other".into());
        let rows = vec![foreign, row("devsandbox-web", "running"), service_row("cache", None)];
        assert_eq!(swept(&placed(&[]), vec![(D, rows)], up)[0].1, [service_container("proj", "cache")]);
    }

    #[test]
    fn gc_takes_an_instance_it_cannot_ask_about_as_running() {
        let state = placed(&[("app-1", D), ("app-2", P)]);
        let listed = |rows: Vec<ContainerRow>| BTreeMap::from([(D, rows)]);
        let there = || listed(vec![row("devsandbox-app-1", "running")]);
        let names = |listed: &BTreeMap<Runtime, Vec<ContainerRow>>, answer: Option<bool>| {
            let only_docker_is_asked = |rt: Runtime, _: &str| {
                assert_eq!(rt, D, "podman never answered");
                answer
            };
            maybe_running(&state, &[D, P], listed, only_docker_is_asked).into_keys().collect::<Vec<_>>()
        };
        assert_eq!(names(&there(), Some(true)), ["app-1", "app-2"]);
        assert_eq!(names(&there(), Some(false)), ["app-2"]);
        assert_eq!(names(&there(), None), ["app-1", "app-2"], "listed, then no answer");
        assert_eq!(names(&listed(Vec::new()), None), ["app-2"]);

        let leftovers = vec![service_row("cache", None), service_row("db", Some("app-2"))];
        let docker = swept(&state, vec![(D, leftovers)], |_, _| None);
        assert_eq!(docker.len(), 1, "nothing is decided for podman");
        assert_eq!(docker[0].1, [service_container("proj", "cache")], "podman's user keeps podman's copy, not docker's");
    }

    #[test]
    fn gc_keeps_a_global_service_when_two_runtimes_are_one_engine() {
        let state = placed(&[("app-2", P)]);
        let rows = || vec![row("devsandbox-app-2", "running"), service_row("cache", None)];
        for (rt, services, networks) in swept(&state, vec![(D, rows()), (P, rows())], up) {
            assert!(services.is_empty(), "{rt:?}: {services:?}");
            assert_eq!(networks, ["devsandbox-net-proj-app-1"], "{rt:?}");
        }
    }

    #[test]
    fn a_sweep_goes_on_past_a_runtime_that_fails_and_reports_it_only_with_several() {
        let down = |bad: Runtime| move |rt: Runtime| if rt == bad { anyhow::bail!("no socket") } else { Ok(rt) };
        let mut sweep = Sweep::over(vec![D, P]);
        assert_eq!(sweep.each(down(D)).unwrap(), [(P, P)]);
        assert_eq!(sweep.each(|rt| if rt == D { panic!("asked again") } else { Ok(()) }).unwrap(), [(P, ())]);
        assert_eq!(sweep.on(P), " on podman");
        assert_eq!(sweep.finish().unwrap_err().to_string(), "skipped docker: see the warnings above");

        let mut alone = Sweep::over(vec![D]);
        assert_eq!(alone.each(down(D)).unwrap_err().to_string(), "no socket", "as it always failed");
        assert_eq!(alone.on(D), "");
        assert!(Sweep::over(vec![D, P]).finish().is_ok());

        let mut only_pinned = Sweep::over(vec![D, P]).needing(&[P]);
        assert_eq!(only_pinned.each(down(D)).unwrap(), [(P, P)]);
        assert!(only_pinned.finish().is_ok(), "nothing recorded there: a warning is enough");
        let mut recorded = Sweep::over(vec![D, P]).needing(&[D, P]);
        recorded.each(down(D)).unwrap();
        assert!(recorded.finish().is_err());
    }

    #[test]
    fn the_taken_host_ports_of_a_sandboxes_services() {
        let config = Config::parse(
            "[services.db]\nscope = \"global\"\nimage = \"i\"\nports = [\"5432:5432\", \"6000:6000\", \"7000\"]\n\
             [services.own]\nscope = \"isolated\"\nimage = \"i\"\nports = [\"127.0.0.1:5432:5432\"]\n",
        )
        .unwrap();
        let names = ["db".to_string(), "own".to_string()];
        let taken = taken_ports_in(&config, "proj", "web", &names, |p| p.port != 5432).unwrap();
        let port = |service: &str, container: String| TakenPort { service: service.into(), container, port: "5432".into() };
        assert_eq!(taken, [port("db", service_container("proj", "db")), port("own", isolated_service_container("proj", "web", "own"))]);
        assert!(taken_ports_in(&config, "proj", "web", &["gone".to_string()], |_| true).is_err());
    }

    #[test]
    fn a_projects_runtimes_are_the_default_then_those_its_instances_are_recorded_on() {
        let mut state = placed(&[("app-1", D), ("app-2", P), ("plain-1", P), ("foreign", Runtime::Apple)]);
        state.instances.get_mut("foreign").unwrap().project = "other".into();
        assert_eq!(project_runtimes(&state, "proj", D), [D, P]);
        assert_eq!(project_runtimes(&state, "proj", P), [P, D]);
        assert_eq!(project_runtimes(&state, "proj", Runtime::Apple), [Runtime::Apple, D, P]);
        assert_eq!(project_runtimes(&State::default(), "proj", D), [D]);
    }

    #[test]
    fn a_configs_runtimes_add_the_installed_ones_its_sandboxes_ask_for() {
        let config = |pin: &str| Config::parse(&format!("[sandbox.a]\nimage = \"i\"\nfolder = \".\"\n{pin}")).unwrap();
        let pinned = config("runtime = \"podman\"");
        let state = State::default();
        assert_eq!(config_runtimes(&state, "proj", &pinned, D, |rt| rt == P), [D, P]);
        assert_eq!(config_runtimes(&state, "proj", &pinned, D, |_| false), [D], "never made anything here");
        assert_eq!(config_runtimes(&state, "proj", &pinned, P, |_| panic!("asked")), [P]);
        assert_eq!(config_runtimes(&placed(&[("app-1", P)]), "proj", &pinned, D, |_| panic!("asked")), [D, P]);
        assert_eq!(config_runtimes(&state, "proj", &config(""), D, |_| panic!("asked")), [D]);
    }

    #[test]
    fn a_second_copy_of_a_global_service_is_told_naming_both_runtimes() {
        let db = service_container("proj", "db");
        let note = |others: Listed| second_copy_note("db", &db, P, &others);
        assert_eq!(note(Vec::new()), None);
        assert_eq!(note(vec![(D, vec![row("devsandbox-web", "running")])]), None);
        assert_eq!(
            note(vec![(D, vec![row(&db, "exited")])]).unwrap(),
            "global service `db` already has a container on docker; the one made now, on podman, is a second with its own data"
        );
    }

    #[test]
    fn a_host_port_taken_on_another_runtime_is_refused_naming_who_holds_it() {
        let db = service_container("proj", "db");
        let publishing = |state: &str| ContainerRow { host_ports: vec!["5432".into()], ..row(&db, state) };
        let check = |ports: &[&str], free: bool, others: Listed| {
            let ports: Vec<String> = ports.iter().map(|p| p.to_string()).collect();
            port_taken_elsewhere(P, &db, &ports, |_| free, || others.as_slice())
        };
        let running = || vec![(D, vec![publishing("running")])];
        assert_eq!(
            check(&["80:80", "127.0.0.1:5432:5432/tcp"], false, running()).unwrap(),
            format!(
                "host port 5432 (service `{db}`, on podman) is already published by `{db}` on docker; leave the host port \
                 out of the service `ports` to get a free one, or stop the other container"
            )
        );
        assert_eq!(check(&["5432"], false, running()), None, "the runtime picks a free one");
        assert_eq!(check(&["5432:5432"], false, vec![(D, vec![publishing("exited")])]), None);
        assert_eq!(check(&["5432:5432"], true, running()), None, "an engine on another host");
        let free_ports_ask_nobody = port_taken_elsewhere(P, &db, &["5432:5432".to_string()], |_| true, || panic!("asked"));
        assert_eq!(free_ports_ask_nobody, None);
    }

    #[test]
    fn a_published_ports_host_side_parses() {
        assert_eq!(BarePort::host_side("5432:80"), Some(BarePort { ip: None, port: 5432, proto: None }));
        assert_eq!(BarePort::host_side("127.0.0.1:53:53/udp"), Some(BarePort { ip: Some("127.0.0.1"), port: 53, proto: Some("udp") }));
        assert_eq!(BarePort::host_side("[::1]:5432:5432"), Some(BarePort { ip: Some("::1"), port: 5432, proto: None }));
        for spec in ["5432", "127.0.0.1::5432", "[::1]::5432", "8000-8010:8000-8010", "0:80"] {
            assert_eq!(BarePort::host_side(spec), None, "{spec}");
        }
    }

    #[test]
    fn gc_stops_on_a_config_that_does_not_load_and_does_without_one() {
        let dir = std::env::temp_dir().join(format!("dsv-gc-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(gc_config(&dir).unwrap().sandboxes.is_empty(), "no config file");
        let file = dir.join(crate::config::CONFIG_FILE);
        std::fs::write(&file, REFS_CONFIG).unwrap();
        assert!(gc_config(&dir).unwrap().sandboxes.contains_key("app"));
        std::fs::write(&file, "[sandbox.app\n").unwrap();
        let why = format!("{:#}", gc_config(&dir).unwrap_err());
        assert!(why.starts_with("cannot tell which services are in use, nothing was removed: in "), "{why}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gc_stops_when_a_live_instances_services_do_not_resolve() {
        let state = refs_state();
        let check = |text: &str, keys: &[&str]| {
            check_services_known(&Config::parse(text).unwrap(), &state, "proj", &running_on(Runtime::Docker, keys))
        };
        assert!(check(REFS_CONFIG, &["app-1", "plain-1", "foreign"]).is_ok());
        let no_service = "[sandbox.app]\nimage = \"node\"\nservices = [\"gone\"]\n";
        let no_template = "[sandbox.app]\nextends = \"gone\"\n";
        for broken in [no_service, no_template] {
            let why = format!("{:#}", check(broken, &["app-1"]).unwrap_err());
            assert!(why.starts_with("cannot tell which services `app-1` uses, nothing was removed: "), "{why}");
            assert!(check(broken, &["plain-1"]).is_ok(), "`app-1` is stopped");
        }

        let mut state = refs_state();
        state.instances.get_mut("app-1").unwrap().project = "proj".into();
        state.instances.get_mut("app-2").unwrap().project = "another".into();
        let without = |keys: &[&str]| check_services_known(&Config::default(), &state, "proj", &running_on(Runtime::Docker, keys));
        let why = format!("{:#}", without(&["app-1"]).unwrap_err());
        assert_eq!(why, "cannot tell which services `app-1` uses, nothing was removed: unknown sandbox `app`");
        assert!(without(&["app-2", "foreign"]).is_ok(), "another root's");
        assert!(without(&[]).is_ok(), "all stopped: their services go");
    }

    #[test]
    fn service_refs_skips_non_running_instances() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let state = refs_state();

        let refs = service_refs(&config, &state, "proj", &running_on(D, &["app-1"]));

        assert!(refs.isolated.contains_key("app-1"));
        assert!(!refs.isolated.contains_key("app-2"));
        assert_eq!(refs.live_instances, BTreeSet::from(["app-1".to_string()]));
    }

    #[test]
    fn service_refs_skips_non_referencing_and_foreign_instances() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let state = refs_state();

        let refs = service_refs(&config, &state, "proj", &running_on(D, &["plain-1", "foreign"]));

        assert!(refs.global.is_empty());
        assert!(refs.isolated.is_empty());
        assert_eq!(refs.live_instances, BTreeSet::from(["plain-1".to_string()]));
    }

    #[test]
    fn service_refs_key_by_persistent_id_not_state_key() {
        let config = Config::parse(REFS_CONFIG).unwrap();
        let mut state = State::default();
        state.instances.insert("app-renamed".into(), instance("app", "app-1"));

        let refs = service_refs(&config, &state, "proj", &running_on(D, &["app-renamed"]));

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
