//! Docker-CLI-compatible runtimes: `docker` and `podman`. Same subcommands and
//! flags, Go-template `--format`, `--filter`, `network connect`,
//! `--network-alias`, `top`. Podman's `ps --format {{json .}}` differs slightly
//! in field types (arrays/maps where docker emits strings); the parsers accept
//! both.
//!
//! The `ps` template names only the fields [`PsLine`] reads, never
//! `{{json .}}`: a template touching `.Size` makes the docker CLI request
//! `size=1`, so the daemon computes every listed container's disk usage on
//! each call (~300ms and a dockerd CPU spike per TUI tick, vs ~20ms). The
//! `name=` filter is a plain prefix (docker matches it as a regex against
//! `/name`, podman against the bare name) and is enforced again on the
//! parsed rows. Events carry no `event=` filter, since docker says `die`
//! where podman says `died`: [`super::events::relevant`] whitelists
//! instead. A process list prefers `exec ps` (container-namespace pids, so a
//! signal sent to the shown pid reaches it) and falls back to `top` for
//! images without `ps`, whose host pids can't be signalled from inside.
//! The identity canary binds its dir with `-v`, since `--mount` has no SELinux
//! relabel, so a dir holding `:` or `,` (`-v`'s separators) is refused.

use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use super::gpu;
use super::gvisor;
use super::identity::{self, Canary, FastPath, Ids};
use super::names;
use super::{
    split_kv, without_self_ps, Backend, ContainerRow, ProcList, Runtime, ServiceEndpoint, StatsRow,
    PROC_PS_ARGS,
};

pub struct Dockerlike {
    runtime: Runtime,
    name: &'static str,
    bin: &'static str,
}

impl Dockerlike {
    pub const DOCKER: Dockerlike = Dockerlike { runtime: Runtime::Docker, name: "docker", bin: "docker" };
    pub const PODMAN: Dockerlike = Dockerlike { runtime: Runtime::Podman, name: "podman", bin: "podman" };

    fn inspect_template(&self, name: &str, template: &str) -> Result<Option<String>> {
        let out = self
            .command()
            .args(["inspect", "-f", template, name])
            .output()
            .map_err(|e| anyhow::anyhow!("failed to run {} (is it installed?): {e}", self.bin))?;
        if !out.status.success() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&out.stdout).trim().to_string()))
    }

    fn info(&self, format: &str, within: Option<Duration>) -> Result<String> {
        let args = ["info", "--format", format];
        match within {
            Some(limit) => super::output_within(self.command().args(args), limit),
            None => self.output_quiet(&args),
        }
    }

    fn inspected(&self, container: &str) -> Result<names::Inspected> {
        let format = if self.name == "podman" { names::PODMAN_INSPECT_FORMAT } else { names::INSPECT_FORMAT };
        names::Inspected::parse(&self.output_quiet(&["inspect", "--format", format, container])?)
    }

    fn write_hosts_ahead_of_dns(&self, container: &str, endpoints: &[ServiceEndpoint]) -> Result<()> {
        let sandbox = self.inspected(container)?;
        let mut services = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            services.push((endpoint.alias.as_str(), self.inspected(&endpoint.container)?));
        }
        let script = super::fixed_path(&names::hosts_script_of_reachable(&sandbox, &services)?);
        self.output_quiet(&["exec", "-u", "root", container, super::SH, "-c", &script])
            .context("cannot write their addresses into its /etc/hosts")?;
        Ok(())
    }
}

impl Backend for Dockerlike {
    fn runtime(&self) -> Runtime {
        self.runtime
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn bin(&self) -> &'static str {
        self.bin
    }

    fn is_running(&self, container: &str) -> Result<Option<bool>> {
        Ok(self
            .inspect_template(container, "{{.State.Running}}")?
            .map(|v| v == "true"))
    }

    fn label(&self, container: &str, key: &str) -> Result<Option<String>> {
        let template = format!("{{{{index .Config.Labels \"{key}\"}}}}");
        Ok(self
            .inspect_template(container, &template)?
            .filter(|v| !v.is_empty()))
    }

    fn network_exists(&self, network: &str) -> Result<bool> {
        Ok(self.inspect_template(network, "{{.Id}}")?.is_some())
    }

    fn network_names(&self) -> Result<Vec<String>> {
        let out = self.output_quiet(&["network", "ls", "--format", "{{.Name}}"])?;
        Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect())
    }

    fn network_subnets(&self, networks: &[&str]) -> Result<Vec<String>> {
        if networks.is_empty() {
            return Ok(Vec::new());
        }
        let mut args = vec!["network", "inspect"];
        args.extend_from_slice(networks);
        parse_network_subnets(&self.output_quiet(&args)?)
    }

    fn network_in_use(&self, network: &str) -> Result<bool> {
        let filter = format!("network={network}");
        Ok(!self.output_quiet(&["ps", "--all", "--quiet", "--filter", &filter])?.is_empty())
    }

    fn inspect_json(&self, container: &str) -> Result<String> {
        self.output_quiet(&["inspect", container])
    }

    fn events_argv(&self) -> Option<Vec<&'static str>> {
        let format = if self.name == "podman" { "json" } else { "{{json .}}" };
        Some(vec!["events", "--filter", "type=container", "--format", format])
    }

    fn list(&self, all: bool, name_prefix: &str) -> Result<Vec<ContainerRow>> {
        let mut args = vec!["ps"];
        if all {
            args.push("--all");
        }
        let filter = format!("name={name_prefix}");
        if !name_prefix.is_empty() {
            args.extend(["--filter", &filter]);
        }
        args.extend(["--format", PS_FORMAT]);
        let out = self.output_quiet(&args)?;
        Ok(parse_ps(&out)
            .into_iter()
            .filter(|row| row.name.starts_with(name_prefix))
            .collect())
    }

    fn stats(&self) -> Result<Vec<StatsRow>> {
        let out = self.output_quiet(&["stats", "--no-stream", "--format", "{{json .}}"])?;
        Ok(parse_stats(&out))
    }

    fn server_version(&self) -> Result<String> {
        self.output_quiet(&["version", "--format", "{{.Server.Version}}"])
    }

    fn logs_tail(&self, container: &str, n: usize) -> Result<String> {
        self.output_merged(&["logs", "--tail", &n.to_string(), container])
    }

    fn proc_list(&self, container: &str) -> Result<ProcList> {
        let mut exec = vec!["exec", container];
        exec.extend_from_slice(&PROC_PS_ARGS);
        match self.output_quiet(&exec) {
            Ok(text) => Ok(ProcList { text: without_self_ps(&text), container_pids: true }),
            Err(_) => {
                let text = self.output_quiet(&["top", container, "-eo", "pid,ppid,args"])?;
                Ok(ProcList { text, container_pids: false })
            }
        }
    }

    fn remove_force(&self, container: &str) -> Result<i32> {
        self.run_inherit(&["rm", "-f", container])
    }

    fn network_run_args(&self, networks: &[String]) -> Vec<String> {
        match networks.first() {
            Some(first) => vec!["--network".into(), first.clone()],
            None => Vec::new(),
        }
    }

    fn connect_networks(&self, container: &str, networks: &[String]) -> Result<()> {
        for network in networks.iter().skip(1) {
            self.run_checked(&["network", "connect", network, container])?;
        }
        Ok(())
    }

    fn service_alias_args(&self, alias: &str) -> Vec<String> {
        vec!["--network-alias".into(), alias.to_string()]
    }

    fn wire_service_dns(&self, container: &str, endpoints: &[ServiceEndpoint]) -> Result<()> {
        if endpoints.is_empty() {
            return Ok(());
        }
        if self.name == "podman" {
            if let Err(e) = self.write_hosts_ahead_of_dns(container, endpoints) {
                crate::warning!("`{container}` finds its services through podman's DNS only: {e:#}");
            }
            return Ok(());
        }
        let sandbox = self.inspected(container)?;
        if !sandbox.under_gvisor() {
            return Ok(());
        }
        let mut entries = Vec::with_capacity(endpoints.len());
        for endpoint in endpoints {
            let service = self.inspected(&endpoint.container)?;
            if !service.shares_a_network_with(&sandbox) {
                crate::warning!(
                    "`{container}` can't reach service `{}`: it was created before the config asked for it, and gVisor \
                     only sees the networks it was created on; `devsandbox rebuild` adds it",
                    endpoint.alias
                );
                continue;
            }
            let ip = service.ipv4_shared_with(&sandbox).with_context(|| {
                format!("service `{}` has no address: is it running? (`docker logs {}`)", endpoint.alias, endpoint.container)
            })?;
            entries.push(names::hosts_entry(ip, &endpoint.alias)?);
        }
        let argv = resolv_argv(&sandbox.image);
        let given = self
            .output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>())
            .and_then(|text| names::resolv_conf(&text))
            .with_context(|| format!("cannot take nameservers for `{container}` from docker's default network"))?;
        let script = super::fixed_path(&format!("{}{}", names::hosts_script(&entries), names::RESOLV_CONF_FROM_STDIN));
        self.run_with_stdin(&["exec", "-i", "-u", "root", container, super::SH, "-c", &script], given.as_bytes())
            .with_context(|| format!("cannot write the services' addresses and nameservers into `{container}`"))
    }

    fn supports_cache_from(&self) -> bool {
        true
    }

    fn supports_file_binds(&self) -> bool {
        true
    }

    fn supports_nested_binds(&self) -> bool {
        true
    }

    fn supports_privileged(&self) -> bool {
        true
    }

    fn supports_restart_policy(&self) -> bool {
        true
    }

    fn restart_policy(&self, container: &str) -> Result<Option<String>> {
        self.inspect_template(container, "{{.HostConfig.RestartPolicy.Name}}")
    }

    fn set_restart_policy(&self, container: &str, policy: &str) -> Result<()> {
        self.output_quiet(&["update", "--restart", policy, container])?;
        Ok(())
    }

    fn image_entrypoint(&self, image: &str) -> Result<Vec<String>> {
        let out = self.output_quiet(&[
            "image",
            "inspect",
            "--format",
            "{{json .Config.Entrypoint}}",
            image,
        ])?;
        parse_entrypoint(&out)
    }

    fn image_user(&self, image: &str) -> Result<Option<String>> {
        let out = self.output_quiet(&["image", "inspect", "--format", "{{json .Config.User}}", image])?;
        parse_image_user(&out)
    }

    fn image_env(&self, image: &str) -> Result<Vec<(String, String)>> {
        let out = self.output_quiet(&["image", "inspect", "--format", "{{json .Config.Env}}", image])?;
        parse_image_env(&out)
    }

    fn image_id(&self, image: &str) -> Result<Option<String>> {
        let out = self.output_quiet(&["image", "inspect", "--format", "{{.Id}}", image])?;
        Ok(Some(out).filter(|id| !id.is_empty()))
    }

    fn image_created(&self, image: &str) -> Result<Option<u64>> {
        let out = self.output_quiet(&["image", "inspect", "--format", "{{json .Created}}", image])?;
        parse_created(&out)
    }

    fn image_labels(&self, image: &str) -> Result<Option<BTreeMap<String, String>>> {
        let out = self.output_quiet(&["image", "inspect", "--format", "{{json .Config.Labels}}", image])?;
        parse_image_labels(&out).map(Some)
    }

    fn image_passwd(&self, image: &str, isolation_args: &[String]) -> Result<Option<String>> {
        let args = passwd_argv(image, isolation_args);
        let out = self
            .command()
            .args(&args)
            .stdin(std::process::Stdio::null())
            .output()
            .with_context(|| format!("failed to run {} (is it installed?)", self.bin))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        passwd_outcome(out.status.code(), &String::from_utf8_lossy(&out.stdout), &stderr)
            .with_context(|| format!("cannot read /etc/passwd from `{image}`"))
    }

    fn remove_volume(&self, name: &str) -> Result<bool> {
        match self.output_quiet(&["volume", "rm", name]) {
            Ok(_) => Ok(true),
            Err(e) if super::is_missing_volume(&e.to_string()) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn identity_fast_path(&self) -> Result<FastPath> {
        let linux = cfg!(target_os = "linux");
        let var = |key| std::env::var(key).ok().filter(|v| !v.is_empty());
        if self.name == "podman" {
            let out = self.output_quiet(&["info", "--format", "json"])?;
            identity::podman_fast_path(&out, var("CONTAINER_HOST").as_deref(), linux)
        } else {
            let out = self.output_quiet(&["info", "--format", "{{json .}}"])?;
            identity::docker_fast_path(&out, var("DOCKER_HOST").as_deref(), linux)
        }
    }

    fn engine_info(&self, within: Duration) -> Result<identity::EngineInfo> {
        let linux = cfg!(target_os = "linux");
        let var = |key| std::env::var(key).ok().filter(|v| !v.is_empty());
        if self.name == "podman" {
            let out = self.info("json", Some(within))?;
            identity::podman_engine_info(&out, var("CONTAINER_HOST").as_deref(), linux)
        } else {
            let out = self.info("{{json .}}", Some(within))?;
            identity::docker_engine_info(&out, var("DOCKER_HOST").as_deref(), linux)
        }
    }

    fn gpu_support(&self, within: Option<Duration>) -> Result<gpu::GpuSupport> {
        let linux = cfg!(target_os = "linux");
        let var = |key| std::env::var(key).ok().filter(|v| !v.is_empty());
        if self.name == "podman" {
            let out = self.info("json", within)?;
            let native = identity::podman_engine_info(&out, var("CONTAINER_HOST").as_deref(), linux)?.native;
            Ok(gpu::podman(native, gpu::read_cdi_dir))
        } else {
            let out = self.info("{{json .}}", within)?;
            let native = identity::docker_engine_info(&out, var("DOCKER_HOST").as_deref(), linux)?.native;
            gpu::docker(&out, native, gpu::read_cdi_dir)
        }
    }

    fn gvisor_support(&self) -> Result<gvisor::GvisorSupport> {
        if self.name == "podman" {
            let under_gvisor = self.output_quiet(&["info", "--runtime", gvisor::PODMAN_RUNTIME, "--format", "json"]);
            return gvisor::podman(under_gvisor, || self.output_quiet(&["info", "--format", "json"]));
        }
        gvisor::docker(&self.output_quiet(&["info", "--format", "{{json .}}"])?)
    }

    fn under_gvisor(&self, container: &str) -> Result<bool> {
        Ok(self.inspected(container)?.under_gvisor())
    }

    #[cfg(unix)]
    fn gvisor_containers(&self) -> Result<Vec<(String, bool)>> {
        let ids = self.output_quiet(&["ps", "--all", "--quiet", "--no-trunc"])?;
        let ids: Vec<&str> = ids.split_whitespace().collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (field, runtime) =
            if self.name == "podman" { (".OCIRuntime", gvisor::PODMAN_RUNTIME) } else { (".HostConfig.Runtime", gvisor::RUNTIME) };
        let format = format!("{{{{{field}}}}} {{{{.State.Running}}}} {{{{.Name}}}}");
        let mut args = vec!["container", "inspect", "--format", format.as_str()];
        args.extend(ids);
        Ok(containers_on(runtime, &self.output_quiet(&args)?))
    }

    fn identity_canary(
        &self,
        image: &str,
        dir: &std::path::Path,
        relabel: bool,
        isolation_args: &[String],
    ) -> Result<Canary> {
        let host_dir = dir.to_str().context("identity canary dir is not UTF-8")?;
        if host_dir.contains([':', ',']) {
            bail!("identity canary dir `{host_dir}` has a `:` or `,`");
        }
        let root = Ids { uid: 0, gid: 0 };
        for user in [root, identity::ASSUMED] {
            let args = canary_argv(image, host_dir, user, relabel, isolation_args);
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            self.output_quiet(&refs)
                .with_context(|| format!("identity canary as uid {} from `{image}` (it needs {})", user.uid, super::SH))?;
        }
        Ok(Canary { as_root: owner(&dir.join("0"))?, as_1000: owner(&dir.join(identity::ASSUMED.uid.to_string()))? })
    }
}

#[cfg(unix)]
fn containers_on(runtime: &str, lines: &str) -> Vec<(String, bool)> {
    let container = |line: &str| {
        let mut words = line.split_whitespace();
        let (on, running, name) = (words.next()?, words.next()?, words.next()?);
        (on == runtime).then(|| (name.trim_start_matches('/').to_string(), running == "true"))
    };
    lines.lines().filter_map(container).collect()
}

fn parse_network_subnets(json: &str) -> Result<Vec<String>> {
    let nets: Vec<serde_json::Value> = serde_json::from_str(json).context("unexpected `network inspect` JSON")?;
    let mut out = Vec::new();
    for net in &nets {
        let (list, key) = match net.pointer("/IPAM/Config") {
            Some(config) => (config, "Subnet"),
            None => (net.get("subnets").unwrap_or(&serde_json::Value::Null), "subnet"),
        };
        let subnets = list.as_array().into_iter().flatten().filter_map(|c| c.get(key)?.as_str());
        out.extend(subnets.map(str::to_string));
    }
    Ok(out)
}

fn parse_created(json: &str) -> Result<Option<u64>> {
    let created: String = serde_json::from_str(json).context("unexpected `image inspect` created date")?;
    Ok(crate::broker::lfs::parse_rfc3339(&created))
}

fn parse_image_labels(json: &str) -> Result<BTreeMap<String, String>> {
    let labels: Option<BTreeMap<String, String>> =
        serde_json::from_str(json).context("unexpected `image inspect` labels")?;
    Ok(labels.unwrap_or_default())
}

const CANARY_TARGET: &str = "/devsandbox-probe";

fn canary_argv(image: &str, host_dir: &str, user: Ids, relabel: bool, isolation_args: &[String]) -> Vec<String> {
    let relabel = if relabel { ":z" } else { "" };
    let mut args: Vec<String> = ["run", "--rm", "--pull=never", "--network=none"].map(String::from).into();
    args.extend(isolation_args.iter().cloned());
    args.extend([
        "--user".into(),
        format!("{}:{}", user.uid, user.gid),
        "--entrypoint".into(),
        super::SH.into(),
        "-v".into(),
        format!("{host_dir}:{CANARY_TARGET}{relabel}"),
        image.into(),
        "-c".into(),
        format!(": > {CANARY_TARGET}/{}", user.uid),
    ]);
    args
}

fn passwd_argv(image: &str, isolation_args: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--rm", "--pull=never", "--network=none"].map(String::from).into();
    args.extend(isolation_args.iter().cloned());
    args.extend(["--user", "0:0", "--entrypoint", super::SH, image, "-c", "cat /etc/passwd"].map(String::from));
    args
}

fn resolv_argv(image: &str) -> Vec<String> {
    let mut args: Vec<String> = ["run", "--rm", "--pull=never"].map(String::from).into();
    args.extend(gvisor::GvisorSupport::Runsc.run_args());
    args.extend(["--user", "0:0", "--entrypoint", super::SH, image, "-c", "cat /etc/resolv.conf"].map(String::from));
    args
}

fn passwd_outcome(code: Option<i32>, stdout: &str, stderr: &str) -> Result<Option<String>> {
    match code {
        Some(0) => Ok(Some(stdout.to_string())),
        Some(126 | 127) => Ok(None),
        _ => bail!("{}", stderr.lines().next().unwrap_or("non-zero exit").trim()),
    }
}

#[cfg(unix)]
fn owner(path: &std::path::Path) -> Result<Ids> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path).with_context(|| {
        format!(
            "identity canary file {} isn't on this host: the engine sees another filesystem \
             (a remote engine, or a VM share not covering it)",
            path.display()
        )
    })?;
    Ok(Ids { uid: meta.uid(), gid: meta.gid() })
}

#[cfg(not(unix))]
fn owner(_path: &std::path::Path) -> Result<Ids> {
    bail!("the identity canary needs a unix host")
}

fn parse_entrypoint(out: &str) -> Result<Vec<String>> {
    let value: Option<Vec<String>> = serde_json::from_str(out.trim())
        .with_context(|| format!("unexpected image entrypoint `{}`", out.trim()))?;
    Ok(value.unwrap_or_default())
}

fn parse_image_user(out: &str) -> Result<Option<String>> {
    let value: Option<String> = serde_json::from_str(out.trim())
        .with_context(|| format!("unexpected image user `{}`", out.trim()))?;
    Ok(value.filter(|u| !u.is_empty()))
}

fn parse_image_env(out: &str) -> Result<Vec<(String, String)>> {
    let value: Option<Vec<String>> = serde_json::from_str(out.trim())
        .with_context(|| format!("unexpected image env `{}`", out.trim()))?;
    Ok(super::split_env(value.unwrap_or_default()))
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    fn first(self) -> String {
        match self {
            Self::One(s) => s,
            Self::Many(v) => v.into_iter().next().unwrap_or_default(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LabelsField {
    Csv(String),
    Map(BTreeMap<String, String>),
}

impl LabelsField {
    fn into_map(self) -> BTreeMap<String, String> {
        match self {
            Self::Map(m) => m,
            Self::Csv(s) => s
                .split(',')
                .filter(|p| !p.trim().is_empty())
                .map(split_kv)
                .collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct PsLine {
    #[serde(rename = "Names")]
    names: StringOrList,
    #[serde(rename = "Image", default)]
    image: String,
    #[serde(rename = "Status", default)]
    status: String,
    #[serde(rename = "State", default)]
    state: String,
    #[serde(rename = "Labels", default)]
    labels: Option<LabelsField>,
    #[serde(rename = "Ports", default)]
    ports: Option<serde_json::Value>,
}

const PS_FORMAT: &str = concat!(
    r#"{"Names":{{json .Names}},"Image":{{json .Image}},"Status":{{json .Status}},"#,
    r#""State":{{json .State}},"Labels":{{json .Labels}},"Ports":{{json .Ports}}}"#,
);

fn parse_ps(out: &str) -> Vec<ContainerRow> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<PsLine>(l).ok())
        .map(|line| ContainerRow {
            name: line.names.first(),
            image: line.image,
            status: line.status,
            state: line.state,
            labels: line.labels.map(LabelsField::into_map).unwrap_or_default(),
            host_ports: host_ports(line.ports.as_ref()),
        })
        .collect()
}

fn host_ports(ports: Option<&serde_json::Value>) -> Vec<String> {
    let mut out = Vec::new();
    match ports {
        Some(serde_json::Value::String(s)) => {
            for part in s.split(',') {
                let Some((host, _)) = part.trim().split_once("->") else { continue };
                if let Some(port) = host.rsplit(':').next()
                    && !port.is_empty()
                {
                    out.push(port.to_string());
                }
            }
        }
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(port) = item.get("host_port").and_then(|p| p.as_u64()) {
                    out.push(port.to_string());
                }
            }
        }
        _ => {}
    }
    out.sort();
    out.dedup();
    out
}

#[derive(Debug, Deserialize)]
struct StatsLine {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "CPUPerc")]
    cpu: String,
    #[serde(rename = "MemUsage")]
    mem: String,
}

fn parse_stats(out: &str) -> Vec<StatsRow> {
    out.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<StatsLine>(l).ok())
        .map(|s| StatsRow { name: s.name, cpu: s.cpu, mem: s.mem })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_format_names_its_fields_so_docker_computes_no_disk_usage_per_container() {
        for field in ["Names", "Image", "Status", "State", "Labels", "Ports"] {
            assert!(PS_FORMAT.contains(&format!("\"{field}\":{{{{json .{field}}}}}")), "{field}");
        }
        assert!(!PS_FORMAT.contains("Size") && !PS_FORMAT.contains("json .}}"));
    }

    #[test]
    fn parse_ps_docker_shape() {
        let out = concat!(
            r#"{"Names":"devsandbox-repo","Image":"node:22","Status":"Up 3 minutes","State":"running","Labels":"devsandbox.sandbox=repo,devsandbox.instance=repo","Ports":"0.0.0.0:5432->5432/tcp, :::5432->5432/tcp"}"#,
            "\n",
            r#"{"Names":"devsandbox-x","Image":"alpine","Status":"Exited (0) 1 hour ago","State":"exited","Labels":"","Ports":""}"#,
            "\n",
            "not json\n",
        );
        let rows = parse_ps(out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "devsandbox-repo");
        assert!(rows[0].is_running());
        assert_eq!(rows[0].label("devsandbox.sandbox"), Some("repo"));
        assert_eq!(rows[0].host_ports, vec!["5432"]);
        assert!(!rows[1].is_running());
        assert!(rows[1].labels.is_empty());
    }

    #[test]
    fn parse_ps_podman_shape() {
        let out = r#"{"Names":["devsandbox-repo"],"Image":"node:22","Status":"Up 5 seconds ago","State":"running","Labels":{"devsandbox.sandbox":"repo"},"Ports":[{"host_ip":"","container_port":80,"host_port":8080,"range":1,"protocol":"tcp"}]}"#;
        let rows = parse_ps(out);
        assert_eq!(rows[0].name, "devsandbox-repo");
        assert_eq!(rows[0].label("devsandbox.sandbox"), Some("repo"));
        assert_eq!(rows[0].host_ports, vec!["8080"]);
    }

    #[test]
    fn parse_stats_maps_fields() {
        let out = concat!(
            r#"{"Name":"devsandbox-repo","CPUPerc":"1.20%","MemUsage":"50MiB / 2GiB"}"#,
            "\n",
            "garbage\n",
        );
        let stats = parse_stats(out);
        assert_eq!(
            stats,
            vec![StatsRow {
                name: "devsandbox-repo".into(),
                cpu: "1.20%".into(),
                mem: "50MiB / 2GiB".into(),
            }]
        );
    }

    #[test]
    fn parse_entrypoint_null_or_array() {
        assert!(parse_entrypoint("null\n").unwrap().is_empty());
        assert!(parse_entrypoint("[]").unwrap().is_empty());
        assert_eq!(
            parse_entrypoint(r#"["/usr/bin/tini","--"]"#).unwrap(),
            ["/usr/bin/tini", "--"]
        );
        assert!(parse_entrypoint("garbage").is_err());
    }

    #[test]
    fn parse_image_env_splits_at_the_first_equals() {
        let out = "[\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\",\"OPTS=a=b\"]\n";
        assert_eq!(
            parse_image_env(out).unwrap(),
            [
                ("PATH".to_string(), "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()),
                ("OPTS".into(), "a=b".into())
            ]
        );
        assert!(parse_image_env("null").unwrap().is_empty());
        assert!(parse_image_env("garbage").is_err());
    }

    #[test]
    fn parse_image_user_empty_is_none() {
        assert_eq!(parse_image_user("\"vscode\"\n").unwrap().as_deref(), Some("vscode"));
        assert_eq!(parse_image_user("\"1000:1000\"").unwrap().as_deref(), Some("1000:1000"));
        assert_eq!(parse_image_user("\"\"").unwrap(), None);
        assert_eq!(parse_image_user("null").unwrap(), None);
        assert!(parse_image_user("garbage").is_err());
    }

    #[test_utils::docker_test]
    fn remove_volume_reports_missing() -> Result<(), &'static str> {
        let name = format!(
            "devsandbox-vol-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        crate::runtime::backend().run_checked(&["volume", "create", &name]).map_err(|_| "volume create failed")?;
        assert!(crate::runtime::backend().remove_volume(&name).unwrap());
        assert!(!crate::runtime::backend().remove_volume(&name).unwrap());
        Ok(())
    }

    #[test]
    fn canary_argv_per_user() {
        let root = canary_argv("devsandbox-web:abc", "/home/u/.local/share/devsandbox/identity-probe-7", Ids { uid: 0, gid: 0 }, false, &[]);
        assert_eq!(
            root,
            [
                "run", "--rm", "--pull=never", "--network=none", "--user", "0:0", "--entrypoint", "/bin/sh", "-v",
                "/home/u/.local/share/devsandbox/identity-probe-7:/devsandbox-probe", "devsandbox-web:abc", "-c",
                ": > /devsandbox-probe/0",
            ]
        );
        let user = canary_argv("img", "/d", identity::ASSUMED, true, &[]);
        assert_eq!(user[5], "1000:1000");
        assert_eq!(user[9], "/d:/devsandbox-probe:z");
        assert_eq!(user[12], ": > /devsandbox-probe/1000");
        let isolated = canary_argv("img", "/d", identity::ASSUMED, false, &gvisor::GvisorSupport::Runsc.run_args());
        assert_eq!(isolated[..6], ["run", "--rm", "--pull=never", "--network=none", "--runtime", "runsc"]);
        assert_eq!(isolated[6..], canary_argv("img", "/d", identity::ASSUMED, false, &[])[4..]);
    }

    #[test]
    fn passwd_run_and_outcome() {
        assert_eq!(
            passwd_argv("img", &[]),
            ["run", "--rm", "--pull=never", "--network=none", "--user", "0:0", "--entrypoint", "/bin/sh", "img", "-c", "cat /etc/passwd"]
        );
        assert_eq!(
            passwd_argv("img", &gvisor::GvisorSupport::Runsc.run_args())[3..8],
            ["--network=none", "--runtime", "runsc", "--user", "0:0"]
        );
        assert_eq!(passwd_outcome(Some(0), "root:x:0:0::/root:/bin/sh\n", "").unwrap().as_deref(), Some("root:x:0:0::/root:/bin/sh\n"));
        assert_eq!(passwd_outcome(Some(127), "", "exec: \"/bin/sh\": stat /bin/sh: no such file").unwrap(), None);
        assert_eq!(passwd_outcome(Some(126), "", "").unwrap(), None);
        let err = passwd_outcome(Some(125), "", "Error: No such image: img\nmore").unwrap_err();
        assert_eq!(err.to_string(), "Error: No such image: img");
        assert!(passwd_outcome(None, "", "").is_err());
    }

    #[test]
    fn nameservers_are_read_on_dockers_default_network_from_the_sandboxs_own_image() {
        assert_eq!(
            resolv_argv("sha256:ab"),
            [
                "run", "--rm", "--pull=never", "--runtime", "runsc", "--user", "0:0", "--entrypoint", "/bin/sh", "sha256:ab",
                "-c", "cat /etc/resolv.conf",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn containers_under_gvisor_are_told_from_the_others() {
        let docker = "runsc true /devsandbox-a\nrunc true /b\n\nrunsc false /c\n";
        assert_eq!(containers_on("runsc", docker), [("devsandbox-a".to_string(), true), ("c".to_string(), false)]);
        assert_eq!(containers_on("devsandbox-gvisor", "devsandbox-gvisor false p\nrunsc true theirs\ncrun true q"), [("p".to_string(), false)]);
    }

    #[test]
    fn nothing_to_wire_runs_nothing() {
        assert!(Dockerlike::DOCKER.wire_service_dns("no-such-container", &[]).is_ok());
        assert!(Dockerlike::PODMAN.wire_service_dns("no-such-container", &[]).is_ok());
    }

    #[test]
    fn podman_failing_to_write_hosts_fails_nothing_since_its_dns_still_answers() {
        let endpoint = ServiceEndpoint { alias: "db".into(), container: "no-such-container".into() };
        assert!(Dockerlike::PODMAN.wire_service_dns("no-such-container", &[endpoint]).is_ok());
    }

    #[test_utils::docker_test]
    fn image_passwd_and_id_from_alpine() -> Result<(), &'static str> {
        let image = "alpine:3.20";
        if crate::runtime::backend().image_id(image).ok().flatten().is_none() {
            crate::runtime::backend().output_quiet(&["pull", "-q", image]).map_err(|_| "cannot pull alpine:3.20")?;
        }
        let passwd = crate::runtime::backend().image_passwd(image, &[]).unwrap().expect("alpine has sh");
        assert_eq!(identity::account(&passwd, "root").map(|a| (a.uid, a.home)), Some((0, "/root".into())));
        let id = crate::runtime::backend().image_id(image).unwrap().expect("an id");
        let hex = id.strip_prefix("sha256:").unwrap_or(&id);
        assert!(hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert!(crate::runtime::backend().image_id("devsandbox-no-such-image:never").is_err());
        let created = crate::runtime::backend().image_created(image).unwrap().expect("a date");
        assert!(created > 1_600_000_000, "{created}");
        Ok(())
    }

    #[test]
    fn created_dates() {
        assert_eq!(parse_created(r#""2024-02-29T12:00:00.123456789Z""#).unwrap(), Some(1_709_208_000));
        assert_eq!(parse_created(r#""2024-02-29T14:00:00+02:00""#).unwrap(), Some(1_709_208_000));
        assert_eq!(parse_created(r#""0001-01-01T00:00:00Z""#).unwrap(), None);
        assert!(parse_created("null").is_err());
    }

    #[test]
    fn image_labels() {
        assert!(parse_image_labels("null").unwrap().is_empty());
        let labels = parse_image_labels(r#"{"a":"1","devsandbox.updates":"[]"}"#).unwrap();
        assert_eq!(labels["devsandbox.updates"], "[]");
        assert!(parse_image_labels("").is_err());
    }

    #[cfg(unix)]
    #[test_utils::docker_test]
    fn canary_agrees_with_the_fast_path() -> Result<(), &'static str> {
        use std::os::unix::fs::PermissionsExt;
        let rt = crate::runtime::backend();
        let expected = rt.identity_fast_path().map_err(|_| "no fast path")?.mode.map_err(|_| "fast path ambiguous")?;
        let image = "alpine:3.20";
        if rt.image_id(image).ok().flatten().is_none() {
            rt.output_quiet(&["pull", "-q", image]).map_err(|_| "cannot pull alpine:3.20")?;
        }
        let dir = std::env::temp_dir().join(format!("devsandbox-canary-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let canary = crate::test_support::with_cleanup(
            || drop(std::fs::remove_dir_all(&dir)),
            || crate::runtime::backend().identity_canary(image, &dir, false, &[]),
        )
        .unwrap();
        let host = Ids { uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() } };
        let engine = if rt.name() == "podman" { identity::Engine::Podman } else { identity::Engine::Docker };
        let mode = identity::classify(host, canary.as_root, canary.as_1000, engine);
        assert_eq!(mode, Some(expected), "{canary:?}");
        Ok(())
    }

    #[test]
    fn network_args_first_at_run_rest_connected() {
        let nets = vec!["a".to_string(), "b".to_string()];
        assert_eq!(Dockerlike::DOCKER.network_run_args(&nets), vec!["--network", "a"]);
        assert!(Dockerlike::DOCKER.network_run_args(&[]).is_empty());
    }

    #[test_utils::docker_test]
    fn network_names_subnets_and_use() -> Result<(), &'static str> {
        let rt = crate::runtime::backend();
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let (net, ctr) = (format!("devsandbox-net-test-{nanos}"), format!("devsandbox-nettest-{nanos}"));
        if rt.image_id("alpine:3.20").ok().flatten().is_none() {
            rt.output_quiet(&["pull", "-q", "alpine:3.20"]).map_err(|_| "cannot pull alpine:3.20")?;
        }
        rt.output_quiet(&["network", "create", "--subnet", "10.251.7.0/24", &net]).map_err(|_| "network create failed")?;
        crate::test_support::with_cleanup(
            || {
                let _ = rt.output_quiet(&["rm", "-f", &ctr]);
                let _ = rt.output_quiet(&["network", "rm", &net]);
            },
            || {
                assert!(rt.network_names().unwrap().contains(&net));
                assert_eq!(rt.network_subnets(&[&net]).unwrap(), ["10.251.7.0/24"]);
                assert!(!rt.network_in_use(&net).unwrap());
                rt.output_quiet(&["create", "--name", &ctr, "--network", &net, "alpine:3.20", "true"]).unwrap();
                assert!(rt.network_in_use(&net).unwrap(), "a stopped container is attached");
            },
        );
        Ok(())
    }

    #[test]
    fn network_subnets_parse_docker_and_podman() {
        let docker = r#"[{"Name":"a","IPAM":{"Config":[{"Subnet":"192.168.0.0/20","Gateway":"192.168.0.1"},{"Subnet":"fd00::/64"}]}},
                        {"Name":"none","IPAM":{"Config":null}}]"#;
        assert_eq!(parse_network_subnets(docker).unwrap(), ["192.168.0.0/20", "fd00::/64"]);
        let podman = r#"[{"name":"b","subnets":[{"subnet":"10.89.0.0/24","gateway":"10.89.0.1"}]},{"name":"host"}]"#;
        assert_eq!(parse_network_subnets(podman).unwrap(), ["10.89.0.0/24"]);
        assert!(parse_network_subnets("nope").is_err());
    }
}
