//! UI-independent snapshot collection: joins docker/state/config into a
//! [`Snapshot`] that the dashboard and any machine-readable consumer share
//! verbatim. Plain blocking I/O (the daemon's poll, `ps`); parsing lives in
//! free functions to stay unit-testable without docker.
//!
//! [`Depth`] orders how much of the runtime a collection asks: `Disk` (state
//! and config only), `Listing` (the listing and version, tens of ms), `Full`
//! (stats, which samples twice and dominates, ~1.5s on docker). The daemon
//! walks all three for a newly watched root so the tree renders at once. One
//! [`RuntimeView`] per poll tick serves every watched root, and the runtime's
//! version is asked once per process, as a call per tick would be waste.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::commands::drift_decision;
use crate::commands::services::{isolated_service_container, project_id, service_container};
use crate::config::{
    build_inputs, parse_shorthand, sandbox_build_inputs, BuildInputs, Config, Mount, MountContext, ResolvedSandbox, ServiceScope,
    BUILD_HASH_LABEL, BUILD_PARTS_LABEL, INSTANCE_VARS,
};
use crate::runtime::{backend, ContainerRow, NAME_PREFIX};
use crate::state::{Instance, PhaseView, State};

/// Container liveness. Internally tagged: JSON consumers switch on `state`
/// and read the runtime's raw `Status` text from `text` (absent for `missing`
/// and `unknown`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "text", rename_all = "lowercase")]
pub enum ContainerStatus {
    /// Up; carries the runtime's raw `Status` text (e.g. "Up 3 minutes").
    Running(String),
    /// Stopped; carries the raw `Status` text.
    Exited(String),
    /// No container by that name in the runtime's listing.
    Missing,
    /// The runtime wasn't asked ([`Depth::Disk`]); never in CLI output.
    Unknown,
}

impl ContainerStatus {
    pub fn label(&self) -> &str {
        match self {
            ContainerStatus::Running(_) => "running",
            ContainerStatus::Exited(_) => "exited",
            ContainerStatus::Missing => "missing",
            ContainerStatus::Unknown => "…",
        }
    }
}

/// Where an instance's materialization stands, `Instance::phase_view` as
/// data. `step` is in both variants: `preparing`, `building`, `creating` or a
/// lifecycle step's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum PhaseRow {
    /// A live `run`/`rebuild` is at `step`.
    InFlight { step: String },
    /// Failed (or interrupted: `error` is "interrupted") at `step`.
    Failed { step: String, error: String },
}

impl PhaseRow {
    pub fn label(&self) -> &str {
        match self {
            PhaseRow::InFlight { step } => step,
            PhaseRow::Failed { .. } => "failed",
        }
    }
}

impl From<PhaseView> for PhaseRow {
    fn from(view: PhaseView) -> Self {
        match view {
            PhaseView::InFlight(step) => PhaseRow::InFlight { step },
            PhaseView::Failed { at, error } => PhaseRow::Failed { step: at, error },
        }
    }
}

/// Why a container no longer matches what its current config produces;
/// `rebuild` recreates it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drift {
    pub kind: DriftKind,
    /// The build inputs whose hash changed, sorted: `dockerfile` and feature
    /// references as written in the config (a moved OCI tag, an edited local
    /// feature, one added or removed). Empty when only the config changed or
    /// the container has no `devsandbox.build_parts` label.
    pub parts: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriftKind {
    Config,
    Build,
    Both,
}

impl Drift {
    pub fn merge(self, other: Drift) -> Drift {
        let config = |k| matches!(k, DriftKind::Config | DriftKind::Both);
        let build = |k| matches!(k, DriftKind::Build | DriftKind::Both);
        let kind = match (config(self.kind) || config(other.kind), build(self.kind) || build(other.kind)) {
            (true, true) => DriftKind::Both,
            (true, false) => DriftKind::Config,
            _ => DriftKind::Build,
        };
        let parts: BTreeSet<String> = self.parts.into_iter().chain(other.parts).collect();
        Drift { kind, parts: parts.into_iter().collect() }
    }
}

impl std::fmt::Display for Drift {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.kind {
            DriftKind::Config => "config changed",
            DriftKind::Build => "build changed",
            DriftKind::Both => "config and build changed",
        })?;
        if !self.parts.is_empty() {
            write!(f, " ({})", self.parts.join(", "))?;
        }
        Ok(())
    }
}

/// One instance row, everything the Instances view needs pre-joined.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InstanceRow {
    pub name: String,
    pub sandbox: String,
    pub container: String,
    pub status: ContainerStatus,
    pub uptime_secs: u64,
    pub cpu: Option<String>,
    pub mem: Option<String>,
    pub folder: String,
    pub worktree: bool,
    pub services: Vec<String>,
    pub workspace: String,
    pub remote_user: Option<String>,
    pub remote_env_len: usize,
    pub base_folder: String,
    /// `null` when the container matches what its config produces, is
    /// missing, or its sandbox doesn't resolve.
    pub drift: Option<Drift>,
    /// Persistent id, what `dispatcher` refers to.
    pub instance_id: String,
    /// `instance_id` of the dispatcher that created this instance; may name
    /// an instance that no longer exists (an orphaned child).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<String>,
    /// Marked done: shown dimmed until removed.
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// `profile` is one its sandbox no longer allows: flagged, never moved.
    /// `false` when the sandbox doesn't resolve: unknown isn't disallowed.
    #[serde(default)]
    pub profile_disallowed: bool,
    /// Whether Chromium's sandbox works for its exec user: `on`,
    /// `on (through …)` or `off (<why>)`; `None` when unknown.
    #[serde(default)]
    pub browser_sandbox: Option<String>,
    #[serde(default)]
    pub github_repos: Vec<String>,
    #[serde(default)]
    pub build_notes: Vec<String>,
    /// Endpoint names, sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    /// Still being materialized, or failed; absent once ready. Takes over
    /// the STATUS column from `status` while set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PhaseRow>,
    /// The config root it was made from; `None` for instances older than
    /// that record. A machine's rows are de-duplicated by it.
    #[serde(default)]
    pub root: Option<String>,
    /// The name the membership log signs `root` under, set by the row's own
    /// host; `None` for an unsigned root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_root: Option<String>,
    /// The machine it's on: set only in a federated snapshot, absent for this
    /// host's rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl InstanceRow {
    pub fn status_label(&self) -> &str {
        match &self.phase {
            Some(phase) => phase.label(),
            None => self.status.label(),
        }
    }
}

/// One sandbox row from `devsandboxes.toml`. Every configured sandbox gets
/// one, even with zero instances; one that fails to resolve gets a row with
/// source `?`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxRow {
    pub name: String,
    /// `image X` / `dockerfile Y`, or `?` when the sandbox failed to resolve.
    pub source: String,
    pub folder: Option<String>,
    pub services: Vec<String>,
    /// The `extends` template chain from the raw table.
    pub extends: Vec<String>,
    /// Short config hash of the resolved table, empty when unresolved.
    pub config_hash: String,
    /// Short hash of the build dockerfile's contents, empty when image-based,
    /// without a dockerfile, or unresolved. Drift-only; carried here so the
    /// instance join computes it once per sandbox, not per instance.
    pub build_hash: String,
    #[serde(skip)]
    pub build_parts: BTreeMap<String, String>,
    /// Config-validation problems (folder / mount resolution).
    pub issues: Vec<String>,
    /// The identity findings applying to this sandbox; an older snapshot
    /// without the field reads as none.
    #[serde(default)]
    pub identity: Vec<IdentityNote>,
    /// Whether the sandbox has a `dispatcher` table.
    pub dispatcher: bool,
    /// The resolved `worktree-branch`; `None` when unset or unresolved.
    pub worktree_branch: Option<String>,
    /// The profiles its instances may be in, in preference order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    /// The config root it was read from (canonical when it resolves).
    #[serde(default)]
    pub root: Option<String>,
    /// As [`InstanceRow::mesh_root`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_root: Option<String>,
    /// As [`InstanceRow::machine`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// One identity finding as a sandbox row carries it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityNote {
    /// What `config.ack` takes.
    pub id: String,
    /// One line for a person: the update, or the path to fix by hand.
    pub text: String,
    /// In `state.toml`'s `identity_acks` for the row's root.
    pub acked: bool,
}

/// One service row, everything the Services view needs pre-joined.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServiceRow {
    pub name: String,
    /// `"global"` or `"isolated"`.
    pub scope: String,
    /// `image X` / `dockerfile Y`, or `?` when the service failed to resolve.
    pub source: String,
    pub ports: Vec<String>,
    /// Backing containers (one for global, one per referencing instance for
    /// isolated) with their liveness.
    pub containers: Vec<(String, ContainerStatus)>,
    /// Instance names whose resolved sandbox lists this service.
    pub used_by: Vec<String>,
    /// Number of `env` entries (`0` when unresolved).
    pub env_len: usize,
    pub command: Option<String>,
    /// Short config hash, empty when unresolved.
    pub config_hash: String,
    /// Every backing container's drift merged; `null` when none drifted.
    pub drift: Option<Drift>,
    /// As [`SandboxRow::root`].
    #[serde(default)]
    pub root: Option<String>,
    /// As [`InstanceRow::mesh_root`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_root: Option<String>,
    /// As [`InstanceRow::machine`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// A point-in-time view of instances plus any collection error. Rows are
/// always present from state even when the runtime is down.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub instances: Vec<InstanceRow>,
    /// Sandboxes from `devsandboxes.toml`, in config order; empty when the
    /// config is absent or unreadable.
    pub sandboxes: Vec<SandboxRow>,
    pub services: Vec<ServiceRow>,
    pub sandbox_count: usize,
    /// `docker`, `podman` or `container`.
    pub runtime_name: String,
    /// `None` when the runtime is down or the version probe failed.
    pub runtime_version: Option<String>,
    /// Skipped in JSON: a monotonic `Instant` has no wall-clock meaning
    /// off-process, so a reader gets its arrival time instead.
    #[serde(skip, default = "Instant::now")]
    pub collected_at: Instant,
    /// How far the runtime was asked: what a reader can wait on (`ps` waits
    /// for `full`).
    #[serde(default)]
    pub depth: Depth,
    pub error: Option<String>,
    /// This host has no container runtime installed: nothing was asked of one
    /// and `error` says nothing about it.
    #[serde(default)]
    pub no_runtime: bool,
}

struct ServiceInput {
    name: String,
    resolved: Option<ResolvedServiceInput>,
}

struct ResolvedServiceInput {
    scope: ServiceScope,
    source: String,
    ports: Vec<String>,
    env_len: usize,
    command: Option<String>,
    config_hash: String,
    build: BuildInputs,
}

fn extends_names(value: &toml::Value) -> Vec<String> {
    match value {
        toml::Value::String(s) => vec![s.clone()],
        toml::Value::Array(items) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        _ => Vec::new(),
    }
}

fn service_source(spec: &crate::config::Service) -> String {
    if let Some(image) = &spec.image {
        return format!("image {image}");
    }
    if let Some(dockerfile) = spec.build.as_ref().and_then(|b| b.dockerfile.as_deref()) {
        return format!("dockerfile {dockerfile}");
    }
    "?".into()
}

pub fn service_rows(
    dir: &Path,
    project: &str,
    config: &Config,
    instance_services: &[(String, String, Vec<String>)],
    ps: &[ContainerRow],
) -> (Vec<ServiceRow>, Vec<String>) {
    let mut errors = Vec::new();
    let inputs: Vec<ServiceInput> = config
        .services
        .keys()
        .map(|name| match config.resolve_service(name) {
            Ok(rs) => ServiceInput {
                name: name.clone(),
                resolved: Some(ResolvedServiceInput {
                    scope: rs.spec.scope,
                    source: service_source(&rs.spec),
                    ports: rs.spec.ports.clone(),
                    env_len: rs.spec.env.len(),
                    command: rs.spec.command.as_ref().map(|c| c.to_vec().join(" ")),
                    config_hash: rs.config_hash,
                    build: build_inputs(dir, rs.spec.build.as_ref()),
                }),
            },
            Err(e) => {
                errors.push(format!("service `{name}`: {e:#}"));
                ServiceInput { name: name.clone(), resolved: None }
            }
        })
        .collect();
    let mut rows = build_service_rows(project, &inputs, instance_services, ps);
    let root = root_label(dir);
    for row in &mut rows {
        row.root = Some(root.clone());
    }
    (rows, errors)
}

fn root_label(dir: &Path) -> String {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).to_string_lossy().into_owned()
}

fn build_service_rows(
    project: &str,
    services: &[ServiceInput],
    instance_services: &[(String, String, Vec<String>)],
    ps: &[ContainerRow],
) -> Vec<ServiceRow> {
    services
        .iter()
        .map(|svc| {
            let users: Vec<(&str, &str)> = instance_services
                .iter()
                .filter(|(_, _, list)| list.iter().any(|s| s == &svc.name))
                .map(|(name, id, _)| (name.as_str(), id.as_str()))
                .collect();
            let used_by: Vec<String> = users.iter().map(|(name, _)| name.to_string()).collect();

            let (scope, source, ports, env_len, command, config_hash, build) =
                match &svc.resolved {
                    Some(r) => (
                        r.scope,
                        r.source.clone(),
                        r.ports.clone(),
                        r.env_len,
                        r.command.clone(),
                        r.config_hash.clone(),
                        r.build.clone(),
                    ),
                    None => (
                        ServiceScope::Isolated,
                        "?".to_string(),
                        Vec::new(),
                        0,
                        None,
                        String::new(),
                        BuildInputs::default(),
                    ),
                };

            let containers: Vec<(String, ContainerStatus)> = match scope {
                ServiceScope::Global => {
                    let c = service_container(project, &svc.name);
                    let status = classify(&c, ps);
                    vec![(c, status)]
                }
                ServiceScope::Isolated => users
                    .iter()
                    .map(|(_, id)| {
                        let c = isolated_service_container(project, id, &svc.name);
                        let status = classify(&c, ps);
                        (c, status)
                    })
                    .collect(),
            };

            let drift = containers
                .iter()
                .filter_map(|(name, _)| listed_drift(name, &config_hash, &build, ps))
                .reduce(Drift::merge);

            ServiceRow {
                name: svc.name.clone(),
                scope: match scope {
                    ServiceScope::Global => "global",
                    ServiceScope::Isolated => "isolated",
                }
                .to_string(),
                source,
                ports,
                containers,
                used_by,
                env_len,
                command,
                config_hash,
                drift,
                root: None,
                mesh_root: None,
                machine: None,
            }
        })
        .collect()
}

fn listed_drift(
    container: &str,
    expected_config: &str,
    expected_build: &BuildInputs,
    ps: &[ContainerRow],
) -> Option<Drift> {
    let row = ps.iter().find(|row| row.name == container)?;
    drift_decision(
        row.label("devsandbox.config_hash"),
        expected_config,
        row.label(BUILD_HASH_LABEL),
        row.label(BUILD_PARTS_LABEL),
        expected_build,
    )
}

fn classify(container: &str, ps: &[ContainerRow]) -> ContainerStatus {
    for row in ps {
        if row.name == container {
            if row.is_running() {
                return ContainerStatus::Running(row.status.clone());
            }
            return ContainerStatus::Exited(row.status.clone());
        }
    }
    ContainerStatus::Missing
}

fn validate_sandbox(dir: &Path, sb: &ResolvedSandbox) -> Vec<String> {
    let mut issues = Vec::new();

    if sb.source() == "?" {
        issues.push("no `image` or `build.dockerfile` set".to_string());
    }

    let folder = match sb.folder() {
        None => {
            issues.push("folder: not set".to_string());
            None
        }
        Some(f) => match dir.join(f).canonicalize() {
            Ok(path) => Some(path),
            Err(_) => {
                issues.push(format!("folder `{f}` does not resolve relative to config"));
                None
            }
        },
    };

    if let Some(mounts) = &sb.properties.mounts {
        let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let folder_str = folder.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let basename = folder
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let shared_volumes = config_dir.join("shared-volumes");
        let ctx = MountContext {
            config_dir: &config_dir.to_string_lossy(),
            workspace_folder: &folder_str,
            workspace_folder_basename: &basename,
            shared_volumes: &shared_volumes.to_string_lossy(),
            instance: &sb.name,
            container_env: None,
        };
        for mount in mounts {
            match mount.resolve(&ctx) {
                Ok(rm) if rm.kind == "bind" => {
                    if let Some(source) = &rm.source
                        && !Path::new(source).exists()
                        && !Path::new(source).starts_with(&shared_volumes)
                        && !mount_source_uses_instance(mount)
                    {
                        issues.push(format!(
                            "mount source `{source}` not found on host (run creates it)"
                        ));
                    }
                }
                Ok(_) => {}
                Err(e) => issues.push(format!("mount: {e}")),
            }
        }
    }

    issues.extend(crate::features::feature_issues(dir, sb.properties.features.as_ref()));

    issues
}

fn mount_source_uses_instance(mount: &Mount) -> bool {
    let source = match mount {
        Mount::Shorthand(s) => parse_shorthand(s).ok().and_then(|parts| parts.1),
        Mount::Object(o) => o.source.clone(),
    };
    source.is_some_and(|s| INSTANCE_VARS.iter().any(|v| s.contains(v)))
}

pub fn sandbox_rows(dir: &Path, config: &Config, acked: &BTreeSet<String>) -> (Vec<SandboxRow>, Vec<String>) {
    let mut rows = Vec::with_capacity(config.sandboxes.len());
    let mut errors = Vec::new();
    let root = root_label(dir);
    let findings = crate::config_identity::identity_findings(config);
    for name in config.sandboxes.keys() {
        let identity = identity_notes(&findings, name, acked);
        let extends = config
            .sandboxes
            .get(name)
            .and_then(|t| t.get("extends"))
            .map(extends_names)
            .unwrap_or_default();
        match config.resolve_sandbox(name) {
            Ok(rs) => {
                let services = rs.properties.services.clone().unwrap_or_default();
                let issues = validate_sandbox(dir, &rs);
                let build = sandbox_build_inputs(dir, &rs.properties);
                let profiles = config.allowed_profiles(&rs);
                rows.push(SandboxRow {
                    name: name.clone(),
                    source: rs.source(),
                    folder: rs.folder().map(str::to_string),
                    services,
                    extends,
                    config_hash: rs.config_hash,
                    build_hash: build.hash,
                    build_parts: build.parts,
                    issues,
                    identity,
                    dispatcher: rs.properties.dispatcher.is_some(),
                    worktree_branch: rs.properties.worktree_branch.clone(),
                    profiles,
                    root: Some(root.clone()),
                    mesh_root: None,
                    machine: None,
                });
            }
            Err(e) => {
                errors.push(format!("sandbox `{name}`: {e:#}"));
                rows.push(SandboxRow {
                    name: name.clone(),
                    source: "?".into(),
                    folder: None,
                    services: Vec::new(),
                    extends,
                    config_hash: String::new(),
                    build_hash: String::new(),
                    build_parts: BTreeMap::new(),
                    issues: Vec::new(),
                    identity,
                    dispatcher: false,
                    worktree_branch: None,
                    profiles: Vec::new(),
                    root: Some(root.clone()),
                    mesh_root: None,
                    machine: None,
                });
            }
        }
    }
    (rows, errors)
}

pub fn identity_notes(
    findings: &[crate::config_identity::Finding],
    name: &str,
    acked: &BTreeSet<String>,
) -> Vec<IdentityNote> {
    findings
        .iter()
        .filter(|f| f.sandboxes.iter().any(|s| s == name))
        .map(|f| IdentityNote {
            id: f.id.clone(),
            text: crate::config_identity::edit_line(f, false)
                .unwrap_or_else(|| crate::config_identity::by_hand_line(&f.origin.table(), &f.key, &f.value)),
            acked: acked.contains(&f.id),
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Depth {
    #[default]
    Disk,
    Listing,
    Full,
}

#[derive(Clone, Debug)]
pub struct RuntimeView {
    pub depth: Depth,
    pub ps: Vec<ContainerRow>,
    pub stats: BTreeMap<String, (String, String)>,
    pub runtime_name: String,
    pub runtime_version: Option<String>,
    pub errors: Vec<String>,
    pub at: Instant,
    pub no_runtime: bool,
}

impl RuntimeView {
    pub fn disk() -> Self {
        Self::from_parts(backend(), None, None)
    }

    pub fn driver() -> Self {
        Self { no_runtime: true, ..Self::disk() }
    }

    pub fn gather(depth: Depth) -> Self {
        if depth != Depth::Disk && !crate::runtime::installed::installed() {
            return Self::driver();
        }
        let rt = backend();
        let listing = (depth != Depth::Disk).then(|| rt.list(true, NAME_PREFIX));
        let stats = (depth == Depth::Full).then(|| rt.stats());
        Self::from_parts(rt, listing, stats)
    }

    pub fn from_parts(
        rt: &dyn crate::runtime::Backend,
        listing: Option<anyhow::Result<Vec<ContainerRow>>>,
        stats: Option<anyhow::Result<Vec<crate::runtime::StatsRow>>>,
    ) -> Self {
        let at = Instant::now();
        let mut errors: Vec<String> = Vec::new();
        let listed = listing.is_some();
        let ps = match listing {
            None => Vec::new(),
            Some(Ok(rows)) => rows,
            Some(Err(e)) => {
                errors.push(format!("{} unavailable: {e:#}", rt.name()));
                Vec::new()
            }
        };
        let runtime_version = if listed { runtime_version(rt) } else { None };
        let depth = if listed { Depth::Listing } else { Depth::Disk };
        let mut view = Self {
            depth,
            ps,
            stats: BTreeMap::new(),
            runtime_name: rt.name().to_string(),
            runtime_version,
            errors,
            at,
            no_runtime: false,
        };
        if let Some(stats) = stats {
            view.add_stats(stats);
        }
        view
    }

    pub fn add_stats(&mut self, stats: anyhow::Result<Vec<crate::runtime::StatsRow>>) {
        if self.depth == Depth::Disk {
            return;
        }
        self.depth = Depth::Full;
        match stats {
            Ok(rows) => self.stats = rows.into_iter().map(|s| (s.name, (s.cpu, s.mem))).collect(),
            Err(e) => {
                if self.errors.is_empty() {
                    self.errors.push(format!("{} stats: {e:#}", self.runtime_name));
                }
            }
        }
    }
}

pub fn collect_with(dir: &Path, depth: Depth) -> Snapshot {
    match State::load() {
        Ok(state) => join(dir, Ok(state), &RuntimeView::gather(depth)),
        Err(e) => join(dir, Err(e), &RuntimeView::disk()),
    }
}

pub fn collect_from(dir: &Path, view: &RuntimeView) -> Snapshot {
    join(dir, State::load(), view)
}

fn join(dir: &Path, state: anyhow::Result<State>, view: &RuntimeView) -> Snapshot {
    let collected_at = view.at;
    let now_unix = Instance::now();

    let state = match state {
        Ok(s) => s,
        Err(e) => {
            return Snapshot {
                instances: Vec::new(),
                sandboxes: Vec::new(),
                services: Vec::new(),
                sandbox_count: 0,
                runtime_name: view.runtime_name.clone(),
                runtime_version: None,
                collected_at,
                depth: view.depth,
                error: Some(format!("state: {e:#}")),
                no_runtime: view.no_runtime,
            };
        }
    };

    let mut errors: Vec<String> = view.errors.clone();
    let (ps, stats) = (&view.ps, &view.stats);
    let listed = view.depth != Depth::Disk;

    let config = Config::load(dir);
    let mut resolved: BTreeMap<String, SandboxFacts> = BTreeMap::new();
    let mut sandboxes: Vec<SandboxRow> = Vec::new();
    match &config {
        Ok(cfg) => {
            let acked = project_id(dir)
                .ok()
                .and_then(|p| state.identity_acks.get(&p).cloned())
                .unwrap_or_default();
            let (rows, mut resolve_errors) = sandbox_rows(dir, cfg, &acked);
            errors.append(&mut resolve_errors);
            resolved = resolved_facts(&rows);
            sandboxes = rows;
        }
        Err(e) => errors.push(format!("config: {e:#}")),
    }
    let sandbox_count = sandboxes.len();

    let mut instances = Vec::with_capacity(state.instances.len());
    for (name, inst) in &state.instances {
        let phase = inst.phase_view().map(PhaseRow::from);
        instances.push(instance_row(name, inst, phase, ps, stats, &resolved, now_unix));
    }

    let instance_services: Vec<(String, String, Vec<String>)> = state
        .instances
        .iter()
        .map(|(name, inst)| {
            let services = resolved
                .get(&inst.sandbox)
                .map(|f| f.services.clone())
                .unwrap_or_default();
            (name.clone(), inst.instance_id.clone(), services)
        })
        .collect();

    let mut services = match (&config, project_id(dir)) {
        (Ok(cfg), Ok(project)) => {
            let (rows, mut svc_errors) = service_rows(dir, &project, cfg, &instance_services, ps);
            errors.append(&mut svc_errors);
            rows
        }
        (Ok(_), Err(e)) => {
            errors.push(format!("project id: {e:#}"));
            Vec::new()
        }
        _ => Vec::new(),
    };

    if !listed {
        let statuses = instances.iter_mut().map(|r| &mut r.status);
        let service_statuses = services
            .iter_mut()
            .flat_map(|s| s.containers.iter_mut().map(|(_, st)| st));
        for status in statuses.chain(service_statuses) {
            *status = ContainerStatus::Unknown;
        }
    }

    Snapshot {
        instances,
        sandboxes,
        services,
        sandbox_count,
        runtime_name: view.runtime_name.clone(),
        runtime_version: view.runtime_version.clone(),
        collected_at,
        depth: view.depth,
        error: if errors.is_empty() { None } else { Some(errors.join("; ")) },
        no_runtime: view.no_runtime,
    }
}

fn resolved_facts(rows: &[SandboxRow]) -> BTreeMap<String, SandboxFacts> {
    rows.iter()
        .filter(|r| !r.config_hash.is_empty())
        .map(|row| {
            let facts = SandboxFacts {
                services: row.services.clone(),
                config_hash: row.config_hash.clone(),
                build: BuildInputs { hash: row.build_hash.clone(), parts: row.build_parts.clone() },
                profiles: row.profiles.clone(),
            };
            (row.name.clone(), facts)
        })
        .collect()
}

struct SandboxFacts {
    services: Vec<String>,
    config_hash: String,
    build: BuildInputs,
    profiles: Vec<String>,
}

pub fn profile_disallowed(profile: Option<&str>, allowed: Option<&[String]>) -> bool {
    match (profile, allowed) {
        (Some(p), Some(allowed)) => !allowed.iter().any(|a| a == p),
        _ => false,
    }
}

pub fn allowed_now(
    configs: &mut BTreeMap<std::path::PathBuf, Option<Config>>,
    inst: &crate::state::Instance,
) -> Option<Vec<String>> {
    let dir = inst.config_dir.as_ref()?;
    let config = configs.entry(dir.clone()).or_insert_with(|| Config::load(dir).ok()).as_ref()?;
    let resolved = config.resolve_sandbox(&inst.sandbox).ok()?;
    Some(config.allowed_profiles(&resolved))
}

fn instance_row(
    name: &str,
    inst: &crate::state::Instance,
    phase: Option<PhaseRow>,
    ps: &[ContainerRow],
    stats: &BTreeMap<String, (String, String)>,
    resolved: &BTreeMap<String, SandboxFacts>,
    now_unix: u64,
) -> InstanceRow {
    let status = match inst.runtime() == crate::runtime::default_runtime() {
        true => classify(&inst.container, ps),
        false => ContainerStatus::Unknown,
    };
    let (cpu, mem) = match stats.get(&inst.container) {
        Some((c, m)) => (Some(c.clone()), Some(m.clone())),
        None => (None, None),
    };
    let facts = resolved.get(&inst.sandbox);
    let (services, drift) = match facts {
        Some(f) => (f.services.clone(), listed_drift(&inst.container, &f.config_hash, &f.build, ps)),
        None => (Vec::new(), None),
    };
    let profile_disallowed = profile_disallowed(inst.profile.as_deref(), facts.map(|f| f.profiles.as_slice()));
    InstanceRow {
        name: name.to_string(),
        sandbox: inst.sandbox.clone(),
        container: inst.container.clone(),
        status,
        uptime_secs: now_unix.saturating_sub(inst.created_unix),
        cpu,
        mem,
        folder: inst.folder.display().to_string(),
        worktree: inst.worktree.is_some(),
        services,
        workspace: inst.workspace.clone(),
        remote_user: inst.remote_user.clone(),
        remote_env_len: inst.remote_env.len(),
        base_folder: inst.base_folder.display().to_string(),
        drift,
        instance_id: inst.instance_id.clone(),
        dispatcher: inst.dispatcher.clone(),
        done: inst.done.is_some(),
        profile: inst.profile.clone(),
        profile_disallowed,
        browser_sandbox: inst.browser_sandbox.as_ref().map(|b| {
            crate::commands::run::tool_env::label(crate::commands::run::tool_env::root_plan(inst.remote_user.as_deref()), b)
        }),
        github_repos: inst.github_repos.clone(),
        build_notes: inst.build_notes.clone(),
        endpoints: inst.endpoints.iter().map(|e| e.name.clone()).collect(),
        phase,
        root: inst.config_dir.as_ref().map(|d| d.display().to_string()),
        mesh_root: None,
        machine: None,
    }
}

fn runtime_version(rt: &dyn crate::runtime::Backend) -> Option<String> {
    static CACHED: Mutex<Option<String>> = Mutex::new(None);
    let mut cached = CACHED.lock().unwrap_or_else(|e| e.into_inner());
    if cached.is_none() {
        *cached = rt.server_version().ok().filter(|v| !v.is_empty());
    }
    cached.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unresolved_sandboxes_give_no_facts_so_an_empty_hash_never_flags_phantom_drift() {
        let cfg = Config::parse("[sandbox.web]\nimage = \"node:22\"\n[sandbox.broken]\nextends = \"nope\"\n").unwrap();
        let (rows, _) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &BTreeSet::new());
        assert_eq!(resolved_facts(&rows).keys().collect::<Vec<_>>(), ["web"]);
    }

    #[test]
    fn a_stats_error_never_adds_to_a_listing_error_and_a_disk_view_ignores_stats() {
        let view = |depth: Depth, errors: Vec<String>| RuntimeView {
            depth,
            ps: Vec::new(),
            stats: BTreeMap::new(),
            runtime_name: "docker".into(),
            runtime_version: None,
            errors,
            at: Instant::now(),
            no_runtime: false,
        };
        let mut listing_failed = view(Depth::Listing, vec!["docker unavailable: no".into()]);
        listing_failed.add_stats(Err(anyhow::anyhow!("stats down")));
        assert_eq!(listing_failed.errors, ["docker unavailable: no"]);

        let mut stats_only_failed = view(Depth::Listing, Vec::new());
        stats_only_failed.add_stats(Err(anyhow::anyhow!("stats down")));
        assert_eq!(stats_only_failed.errors, ["docker stats: stats down"]);

        let mut disk = view(Depth::Disk, Vec::new());
        disk.add_stats(Ok(Vec::new()));
        assert_eq!(disk.depth, Depth::Disk);
    }

    #[test]
    fn sandbox_rows_empty_config_is_empty() {
        let cfg = Config::parse("").unwrap();
        let (rows, errors) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &BTreeSet::new());
        assert!(rows.is_empty());
        assert!(errors.is_empty());
    }

    #[test]
    fn sandbox_rows_resolved_and_placeholder() {
        let cfg = Config::parse(
            r#"
[sandbox.web]
image = "node:22"

[sandbox.broken]
extends = "does-not-exist"
"#,
        )
        .unwrap();
        let (rows, errors) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &BTreeSet::new());

        assert_eq!(rows.len(), 2);
        let web = rows.iter().find(|r| r.name == "web").unwrap();
        assert_eq!(web.source, "image node:22");
        assert!(!web.config_hash.is_empty());

        let broken = rows.iter().find(|r| r.name == "broken").unwrap();
        assert_eq!(broken.source, "?");
        assert!(broken.config_hash.is_empty());
        assert_eq!(broken.extends, vec!["does-not-exist".to_string()]);
        assert!(broken.issues.is_empty());

        assert_eq!(errors.len(), 1, "got: {errors:?}");
        assert!(errors[0].contains("sandbox `broken`"), "got: {errors:?}");
    }

    #[test]
    fn sandbox_rows_carry_identity_notes() {
        let cfg = Config::parse(
            "[template.base]\nremoteUser = \"root\"\n\
             [sandbox.web]\nextends = \"base\"\nimage = \"img\"\nmounts = [\"source=/a,target=/root/.a\"]\n\
             [sandbox.api]\nimage = \"img\"\nworkspaceFolder = \"/root/app\"\n\
             [sandbox.ok]\nimage = \"img\"\n",
        )
        .unwrap();
        let findings = crate::config_identity::identity_findings(&cfg);
        let user = findings.iter().find(|f| f.key == "remoteUser").unwrap().id.clone();
        let acked = BTreeSet::from([user.clone()]);
        let (rows, _) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &acked);
        let row = |name: &str| rows.iter().find(|r| r.name == name).unwrap();

        let web: Vec<(&str, bool)> = row("web").identity.iter().map(|n| (n.text.as_str(), n.acked)).collect();
        assert_eq!(
            web,
            vec![
                ("template.base: remove remoteUser = \"root\"", true),
                ("sandbox.web: mounts entry \"source=/a,target=/root/.a\" -> \"source=/a,target=${containerEnv:HOME}/.a\"", false),
            ]
        );
        assert_eq!(row("web").identity[0].id, user);
        assert_eq!(
            row("api").identity.iter().map(|n| n.text.as_str()).collect::<Vec<_>>(),
            vec!["sandbox.api: workspaceFolder = \"/root/app\" is under /root (fix by hand)"]
        );
        assert!(row("ok").identity.is_empty());

        let mut json = serde_json::to_value(row("web")).unwrap();
        let back: SandboxRow = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(back.identity, row("web").identity);
        json.as_object_mut().unwrap().remove("identity");
        assert!(serde_json::from_value::<SandboxRow>(json).unwrap().identity.is_empty());
    }

    #[test]
    fn instance_row_carries_the_done_flag() {
        let mut state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let (ps, stats, resolved) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
        let row = instance_row("a", &state.instances["a"], None, &ps, &stats, &resolved, 0);
        assert!(!row.done);
        assert_eq!(serde_json::to_value(&row).unwrap()["done"], false);
        state.instances.get_mut("a").unwrap().done = Some(5);
        let row = instance_row("a", &state.instances["a"], None, &ps, &stats, &resolved, 0);
        assert!(row.done);
        assert_eq!(serde_json::to_value(&row).unwrap()["done"], true);
    }

    #[test]
    fn instance_row_carries_endpoint_names() {
        let mut state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let (ps, stats, resolved) = (Vec::new(), BTreeMap::new(), BTreeMap::new());
        let row = instance_row("a", &state.instances["a"], None, &ps, &stats, &resolved, 0);
        assert!(row.endpoints.is_empty());
        assert!(serde_json::to_value(&row).unwrap().get("endpoints").is_none());
        let endpoint = |name: &str| crate::endpoints::Endpoint {
            name: name.into(),
            via: crate::endpoints::Via::Socket(format!("/run/{name}.sock")),
            caller: crate::endpoints::CallerLine::Line,
        };
        state.instances.get_mut("a").unwrap().endpoints = vec![endpoint("logs"), endpoint("zidane")];
        let row = instance_row("a", &state.instances["a"], None, &ps, &stats, &resolved, 0);
        assert_eq!(serde_json::to_value(&row).unwrap()["endpoints"], serde_json::json!(["logs", "zidane"]));
    }

    fn facts(services: &[&str], profiles: &[&str]) -> SandboxFacts {
        SandboxFacts {
            services: services.iter().map(|s| s.to_string()).collect(),
            config_hash: "h".into(),
            build: BuildInputs::default(),
            profiles: profiles.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn instance_row_carries_the_profile_and_flags_a_disallowed_one() {
        let mut state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let (ps, stats) = (Vec::new(), BTreeMap::new());
        let row = |state: &crate::state::State, resolved: &BTreeMap<String, SandboxFacts>| {
            instance_row("a", &state.instances["a"], None, &ps, &stats, resolved, 0)
        };
        let allows = |p: &[&str]| BTreeMap::from([("web".to_string(), facts(&[], p))]);

        let none = row(&state, &allows(&["work"]));
        assert_eq!((none.profile.as_deref(), none.profile_disallowed), (None, false));
        assert!(serde_json::to_value(&none).unwrap().get("profile").is_none());

        state.instances.get_mut("a").unwrap().profile = Some("work".into());
        let allowed = row(&state, &allows(&["personal", "work"]));
        assert_eq!((allowed.profile.as_deref(), allowed.profile_disallowed), (Some("work"), false));
        assert_eq!(serde_json::to_value(&allowed).unwrap()["profile"], "work");
        assert!(row(&state, &allows(&["personal"])).profile_disallowed);
        assert!(row(&state, &allows(&[])).profile_disallowed, "no profiles declared any more");
        assert!(!row(&state, &BTreeMap::new()).profile_disallowed, "unresolved: unknown");
    }

    #[test]
    fn allowed_now_reads_the_instance_root() {
        let dir = std::env::temp_dir().join(format!("devsandbox-allowed-now-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("devsandboxes.toml"),
            "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"x\"\nprofiles = [\"work\"]\n",
        )
        .unwrap();
        let mut state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let mut configs = BTreeMap::new();
        assert_eq!(allowed_now(&mut configs, &state.instances["a"]), None, "no root");
        let inst = state.instances.get_mut("a").unwrap();
        inst.config_dir = Some(dir.clone());
        assert_eq!(allowed_now(&mut configs, inst), Some(vec!["work".to_string()]));
        inst.sandbox = "gone".into();
        assert_eq!(allowed_now(&mut configs, inst), None, "not in the config");
        assert_eq!(configs.len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();

        assert!(profile_disallowed(Some("work"), Some(&["personal".to_string()])));
        assert!(!profile_disallowed(Some("work"), None));
        assert!(!profile_disallowed(None, Some(&[])));
    }

    #[test]
    fn instance_row_carries_the_phase() {
        let state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let inst = &state.instances["a"];
        let ps = vec![ps_line("c", "Up 1s", "running")];
        let (stats, resolved) = (BTreeMap::new(), BTreeMap::new());

        let ready = instance_row("a", inst, None, &ps, &stats, &resolved, 0);
        assert_eq!(ready.status_label(), "running");
        assert!(serde_json::to_value(&ready).unwrap().get("phase").is_none());

        let building = PhaseView::InFlight("postCreateCommand".into()).into();
        let row = instance_row("a", inst, Some(building), &ps, &stats, &resolved, 0);
        assert_eq!(row.status_label(), "postCreateCommand");
        assert_eq!(row.status, ContainerStatus::Running("Up 1s".into()), "container status kept");
        assert_eq!(
            serde_json::to_value(&row).unwrap()["phase"],
            serde_json::json!({"state": "in-flight", "step": "postCreateCommand"})
        );

        let failed = PhaseView::Failed { at: "building".into(), error: "interrupted".into() }.into();
        let row = instance_row("a", inst, Some(failed), &[], &stats, &resolved, 0);
        assert_eq!(row.status_label(), "failed");
        assert_eq!(
            serde_json::to_value(&row).unwrap()["phase"],
            serde_json::json!({"state": "failed", "step": "building", "error": "interrupted"})
        );
    }

    #[test]
    fn snapshot_round_trips_through_json() {
        let state: crate::state::State = toml::from_str(
            "[instance.a]\nsandbox = \"web\"\ncontainer = \"c\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n\
             dispatcher = \"d\"\ndone = 5\nprofile = \"work\"\n\
             [instance.b]\nsandbox = \"web\"\ncontainer = \"c2\"\nfolder = \"/f\"\nworkspace = \"/w\"\ncreated_unix = 0\n",
        )
        .unwrap();
        let ps = vec![ps_line("c", "Up 1s", "running")];
        let stats = BTreeMap::from([("c".to_string(), ("1%".to_string(), "2MiB".to_string()))]);
        let resolved = BTreeMap::from([("web".to_string(), facts(&["db"], &["work"]))]);
        let building = Some(PhaseRow::InFlight { step: "building".into() });
        let failed = Some(PhaseRow::Failed { step: "postCreateCommand".into(), error: "exit 1".into() });
        let cfg = Config::parse(
            "[sandbox.web]\nimage = \"node:22\"\nworktree-branch = \"agent/${instance}\"\n[sandbox.broken]\nextends = \"nope\"\n",
        )
        .unwrap();
        let (sandboxes, _) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &BTreeSet::new());
        let mut services = build_service_rows(
            "proj",
            &[ServiceInput { name: "db".into(), resolved: Some(resolved_input()) }, ServiceInput { name: "x".into(), resolved: None }],
            &[("a".into(), "a".into(), vec!["db".into(), "x".into()])],
            &[ps_line("devsandbox-svc-proj-db", "Exited (0) 1s ago", "exited")],
        );
        services[0].containers.push(("gone".into(), ContainerStatus::Missing));
        services[0].containers.push(("asked-not".into(), ContainerStatus::Unknown));
        let snapshot = Snapshot {
            instances: vec![
                instance_row("a", &state.instances["a"], building, &ps, &stats, &resolved, 0),
                instance_row("b", &state.instances["b"], failed, &ps, &stats, &resolved, 0),
            ],
            sandbox_count: sandboxes.len(),
            sandboxes,
            services,
            runtime_name: "docker".into(),
            runtime_version: Some("24.0.7".into()),
            collected_at: Instant::now(),
            depth: crate::snapshot::Depth::Full,
            error: Some("e".into()),
            no_runtime: false,
        };
        let json = serde_json::to_value(&snapshot).unwrap();
        let back: Snapshot = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&back).unwrap(), json);
        assert_eq!(json["depth"], "full", "on the wire: what a reader waits on");
        assert_eq!(json["sandboxes"][1]["worktree_branch"], "agent/${instance}");
        assert_eq!(json["sandboxes"][0]["worktree_branch"], serde_json::Value::Null, "unresolved");
        assert_eq!(json["sandboxes"][1]["dispatcher"], false);
        assert_eq!(json["services"][0]["containers"][2][1], serde_json::json!({"state": "unknown"}));
    }

    fn resolved_input() -> ResolvedServiceInput {
        resolved(ServiceScope::Global, "image postgres:16", &["5432"])
    }

    #[test]
    fn classify_from_rows() {
        let ps = vec![
            ps_line("devsandbox-repo-abc1", "Up 3 minutes", "running"),
            ps_line("devsandbox-repo-xyz2", "Exited (0) 1 hour ago", "exited"),
        ];

        assert_eq!(
            classify("devsandbox-repo-abc1", &ps),
            ContainerStatus::Running("Up 3 minutes".into()),
        );
        assert_eq!(
            classify("devsandbox-repo-xyz2", &ps),
            ContainerStatus::Exited("Exited (0) 1 hour ago".into()),
        );
        assert_eq!(classify("devsandbox-nope", &ps), ContainerStatus::Missing);
    }

    fn ps_line(name: &str, status: &str, state: &str) -> ContainerRow {
        ContainerRow {
            name: name.to_string(),
            status: status.to_string(),
            state: state.to_string(),
            ..Default::default()
        }
    }

    fn resolved(scope: ServiceScope, source: &str, ports: &[&str]) -> ResolvedServiceInput {
        ResolvedServiceInput {
            scope,
            source: source.to_string(),
            ports: ports.iter().map(|p| p.to_string()).collect(),
            env_len: 2,
            command: Some("redis-server".to_string()),
            config_hash: "deadbeef".to_string(),
            build: BuildInputs::default(),
        }
    }

    fn ps_labeled(name: &str, config_hash: &str, build_hash: &str) -> ContainerRow {
        let mut row = ps_line(name, "Up 1s", "running");
        row.labels
            .insert("devsandbox.config_hash".into(), config_hash.into());
        row.labels
            .insert("devsandbox.build_hash".into(), build_hash.into());
        row
    }

    #[test]
    fn listed_drift_matches_by_container_name() {
        let ps = vec![
            ps_labeled("devsandbox-a", "cfg", "bld"),
            ps_labeled("devsandbox-b", "old", "bld"),
        ];
        let bld = BuildInputs { hash: "bld".into(), parts: BTreeMap::new() };
        assert_eq!(listed_drift("devsandbox-a", "cfg", &bld, &ps), None);
        assert_eq!(listed_drift("devsandbox-b", "cfg", &bld, &ps).unwrap().kind, DriftKind::Config);
        assert_eq!(listed_drift("devsandbox-gone", "cfg", &bld, &ps), None, "absent: no drift");
    }

    #[test]
    fn drift_reads_as_its_kind_then_the_moved_parts() {
        let drift = |kind, parts: &[&str]| Drift { kind, parts: parts.iter().map(|p| p.to_string()).collect() };
        assert_eq!(drift(DriftKind::Config, &[]).to_string(), "config changed");
        assert_eq!(drift(DriftKind::Build, &[]).to_string(), "build changed");
        assert_eq!(
            drift(DriftKind::Both, &["dockerfile", "ghcr.io/x/gh:1"]).to_string(),
            "config and build changed (dockerfile, ghcr.io/x/gh:1)"
        );
        assert_eq!(
            drift(DriftKind::Config, &[]).merge(drift(DriftKind::Build, &["b"])).merge(drift(DriftKind::Build, &["a", "b"])),
            drift(DriftKind::Both, &["a", "b"])
        );
        let wire = serde_json::to_value(drift(DriftKind::Build, &["dockerfile"])).unwrap();
        assert_eq!(wire, serde_json::json!({"kind": "build", "parts": ["dockerfile"]}));
    }

    #[test]
    fn global_service_joins_single_container() {
        let inputs = vec![ServiceInput {
            name: "db".into(),
            resolved: Some(resolved(ServiceScope::Global, "image postgres:16", &["5432"])),
        }];
        let instance_services = vec![
            ("repo".to_string(), "repo".to_string(), vec!["db".to_string()]),
            ("other".to_string(), "other".to_string(), vec![]),
        ];
        let ps = vec![ps_line("devsandbox-svc-proj-db", "Up 2 minutes", "running")];

        let rows = build_service_rows("proj", &inputs, &instance_services, &ps);
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.scope, "global");
        assert_eq!(row.source, "image postgres:16");
        assert_eq!(row.used_by, vec!["repo".to_string()]);
        assert_eq!(row.containers.len(), 1);
        assert_eq!(row.containers[0].0, "devsandbox-svc-proj-db");
        assert_eq!(
            row.containers[0].1,
            ContainerStatus::Running("Up 2 minutes".into())
        );
    }

    #[test]
    fn isolated_service_has_one_container_per_user() {
        let inputs = vec![ServiceInput {
            name: "cache".into(),
            resolved: Some(resolved(ServiceScope::Isolated, "image redis:7", &["6379"])),
        }];
        let instance_services = vec![
            ("repo".to_string(), "repo".to_string(), vec!["cache".to_string()]),
            ("renamed".to_string(), "repo-2".to_string(), vec!["cache".to_string()]),
            ("nope".to_string(), "nope".to_string(), vec![]),
        ];
        let ps = vec![
            ps_line("devsandbox-svc-proj-repo-cache", "Up 1s", "running"),
            ps_line(
                "devsandbox-svc-proj-repo-2-cache",
                "Exited (0) 5s ago",
                "exited",
            ),
        ];

        let rows = build_service_rows("proj", &inputs, &instance_services, &ps);
        let row = &rows[0];
        assert_eq!(row.scope, "isolated");
        assert_eq!(row.used_by, vec!["repo".to_string(), "renamed".to_string()]);
        assert_eq!(row.containers.len(), 2);
        assert_eq!(row.containers[0].0, "devsandbox-svc-proj-repo-cache");
        assert_eq!(row.containers[0].1, ContainerStatus::Running("Up 1s".into()));
        assert_eq!(row.containers[1].0, "devsandbox-svc-proj-repo-2-cache");
        assert_eq!(
            row.containers[1].1,
            ContainerStatus::Exited("Exited (0) 5s ago".into())
        );
    }

    #[test]
    fn unresolved_service_renders_placeholder_row() {
        let inputs = vec![ServiceInput { name: "broken".into(), resolved: None }];
        let rows = build_service_rows("proj", &inputs, &[], &[]);
        let row = &rows[0];
        assert_eq!(row.source, "?");
        assert_eq!(row.scope, "isolated");
        assert!(row.containers.is_empty());
        assert!(row.config_hash.is_empty());
        assert_eq!(row.env_len, 0);
        assert!(row.command.is_none());
    }

    #[test]
    fn isolated_service_with_no_users_has_no_containers() {
        let inputs = vec![ServiceInput {
            name: "cache".into(),
            resolved: Some(resolved(ServiceScope::Isolated, "image redis:7", &["6379"])),
        }];
        let rows = build_service_rows("proj", &inputs, &[], &[]);
        assert!(rows[0].used_by.is_empty());
        assert!(rows[0].containers.is_empty());
    }

    #[test]
    fn service_drift_follows_container_labels() {
        let mut input = resolved(ServiceScope::Global, "dockerfile Dockerfile", &["5432"]);
        input.config_hash = "cfg".into();
        input.build = BuildInputs { hash: "bld".into(), parts: BTreeMap::from([("dockerfile".into(), "bld".into())]) };
        let inputs = vec![ServiceInput { name: "db".into(), resolved: Some(input) }];
        let instance_services =
            vec![("repo".to_string(), "repo".to_string(), vec!["db".to_string()])];
        let name = "devsandbox-svc-proj-db";

        let drift = |ps: &[ContainerRow]| build_service_rows("proj", &inputs, &instance_services, ps)[0].drift.clone();
        let ps = vec![ps_labeled(name, "cfg", "bld")];
        assert_eq!(drift(&ps), None);

        let ps = vec![ps_labeled(name, "old", "bld")];
        assert_eq!(drift(&ps).unwrap().kind, DriftKind::Config);

        let mut moved = ps_labeled(name, "cfg", "old");
        moved.labels.insert(BUILD_PARTS_LABEL.into(), "dockerfile=old".into());
        assert_eq!(drift(&[moved]), Some(Drift { kind: DriftKind::Build, parts: vec!["dockerfile".into()] }));

        let ps = vec![ps_line(name, "Up 1s", "running")];
        assert_eq!(drift(&ps), None);

        assert_eq!(drift(&[]), None);
    }

    #[test]
    fn isolated_service_drift_merges_over_containers() {
        let mut input = resolved(ServiceScope::Isolated, "dockerfile Dockerfile", &["6379"]);
        input.config_hash = "cfg".into();
        let inputs = vec![ServiceInput { name: "cache".into(), resolved: Some(input) }];
        let instance_services = vec![
            ("repo".to_string(), "repo".to_string(), vec!["cache".to_string()]),
            ("repo-2".to_string(), "repo-2".to_string(), vec!["cache".to_string()]),
        ];
        let ps = vec![
            ps_labeled("devsandbox-svc-proj-repo-cache", "cfg", ""),
            ps_labeled("devsandbox-svc-proj-repo-2-cache", "old", ""),
        ];
        assert_eq!(build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift.as_ref().unwrap().kind, DriftKind::Config);
    }

    #[test]
    fn validate_sandbox_flags_folder_and_mount_problems() {
        use crate::config::{Mount, ResolvedSandbox, SandboxProperties};

        let root = std::env::temp_dir().join(format!("devsandbox-validate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();

        let mk = |folder: Option<&str>, mounts: Option<Vec<Mount>>| ResolvedSandbox {
            name: "s".into(),
            properties: SandboxProperties {
                image: Some("node:22".into()),
                folder: folder.map(str::to_string),
                mounts,
                ..Default::default()
            },
            config_hash: "h".into(),
        };

        let no_source = ResolvedSandbox {
            name: "s".into(),
            properties: SandboxProperties { folder: Some("repo".into()), ..Default::default() },
            config_hash: "h".into(),
        };
        assert_eq!(
            validate_sandbox(&root, &no_source),
            vec!["no `image` or `build.dockerfile` set".to_string()],
        );

        let ok = mk(
            Some("repo"),
            Some(vec![Mount::Shorthand(format!(
                "source={},target=/data",
                root.join("data").display()
            ))]),
        );
        assert!(validate_sandbox(&root, &ok).is_empty());

        assert_eq!(
            validate_sandbox(&root, &mk(None, None)),
            vec!["folder: not set".to_string()],
        );

        let bad = mk(
            Some("nope"),
            Some(vec![Mount::Shorthand("source=/no/such/path,target=/x".into())]),
        );
        let issues = validate_sandbox(&root, &bad);
        assert_eq!(issues.len(), 2, "got: {issues:?}");
        assert!(issues[0].contains("folder `nope` does not resolve"), "got: {issues:?}");
        assert!(issues[1].contains("not found on host"), "got: {issues:?}");

        let auto = mk(
            Some("repo"),
            Some(vec![
                Mount::Shorthand("source=${sharedVolumes}/agent,target=/a".into()),
                Mount::Shorthand("source=/no/such/${instance}/x,target=/b".into()),
                Mount::Shorthand("source=/no/such/${devcontainerId},target=/c".into()),
            ]),
        );
        assert!(validate_sandbox(&root, &auto).is_empty(), "{:?}", validate_sandbox(&root, &auto));

        let mut feat = mk(Some("repo"), None);
        feat.properties.features = Some(BTreeMap::from([(
            "./features/toolkit".to_string(),
            crate::config::FeatureOptions::Enabled(true),
        )]));
        let issues = validate_sandbox(&root, &feat);
        assert_eq!(issues.len(), 1, "got: {issues:?}");
        assert!(issues[0].contains("feature `./features/toolkit`: folder"), "got: {issues:?}");
        std::fs::create_dir_all(root.join("features/toolkit")).unwrap();
        let issues = validate_sandbox(&root, &feat);
        assert!(issues[0].contains("no devcontainer-feature.json"), "got: {issues:?}");
        std::fs::write(root.join("features/toolkit/devcontainer-feature.json"), "{}").unwrap();
        assert!(validate_sandbox(&root, &feat).is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn join_reads_the_runtime_only_through_the_view() {
        const STATE: &str = r#"
            [instance.web]
            sandbox = "web"
            container = "devsandbox-web"
            folder = "/w/web"
            workspace = "/workspaces/web"
            created_unix = 0
        "#;
        let dir = std::env::temp_dir().join(format!("dsv-join-{}", std::process::id()));
        let view = |depth: Depth| RuntimeView {
            depth,
            ps: if depth == Depth::Disk { Vec::new() } else { vec![ps_line("devsandbox-web", "Up 1s", "running")] },
            stats: if depth == Depth::Full {
                BTreeMap::from([("devsandbox-web".to_string(), ("1%".to_string(), "2MiB".to_string()))])
            } else {
                BTreeMap::new()
            },
            runtime_name: "docker".into(),
            runtime_version: (depth != Depth::Disk).then(|| "27.0".to_string()),
            errors: Vec::new(),
            at: Instant::now(),
            no_runtime: false,
        };
        let load = || toml::from_str::<State>(STATE).unwrap();

        let disk = join(&dir, Ok(load()), &view(Depth::Disk));
        assert_eq!(disk.instances[0].status, ContainerStatus::Unknown);
        assert!(disk.depth == Depth::Disk && disk.runtime_version.is_none());

        let listing = join(&dir, Ok(load()), &view(Depth::Listing));
        assert_eq!(listing.instances[0].status, ContainerStatus::Running("Up 1s".into()));
        assert_eq!((listing.instances[0].cpu.as_deref(), listing.depth), (None, Depth::Listing));
        assert_eq!(listing.runtime_version.as_deref(), Some("27.0"));

        let full = join(&dir, Ok(load()), &view(Depth::Full));
        assert_eq!((full.instances[0].cpu.as_deref(), full.instances[0].mem.as_deref()), (Some("1%"), Some("2MiB")));
        assert_eq!(full.depth, Depth::Full);

        let mut elsewhere = load();
        let default = crate::runtime::default_runtime();
        let other = [crate::runtime::Runtime::Docker, crate::runtime::Runtime::Podman].into_iter().find(|r| *r != default);
        elsewhere.instances.get_mut("web").unwrap().runtime = other;
        let elsewhere = join(&dir, Ok(elsewhere), &view(Depth::Full));
        assert_eq!(elsewhere.instances[0].status, ContainerStatus::Unknown, "the default runtime can't say it's gone");

        let mut down = view(Depth::Listing);
        down.ps.clear();
        down.errors.push("docker unavailable: no".into());
        let down = join(&dir, Ok(load()), &down);
        assert_eq!(down.instances[0].status, ContainerStatus::Missing);
        assert!(down.error.as_deref().unwrap().starts_with("docker unavailable: no"), "{:?}", down.error);

        let broken = join(&dir, Err(anyhow::anyhow!("bad")), &view(Depth::Full));
        assert_eq!((broken.instances.len(), broken.error.as_deref()), (0, Some("state: bad")));
    }

    #[test]
    fn sandbox_rows_carry_the_allowed_profiles_the_join_flags_against() {
        const STATE: &str = r#"
            [instance.a]
            sandbox = "web"
            container = "devsandbox-a"
            folder = "/w/a"
            workspace = "/workspaces/a"
            created_unix = 0
            profile = "work"
            [instance.b]
            sandbox = "broken"
            container = "devsandbox-b"
            folder = "/w/b"
            workspace = "/workspaces/b"
            created_unix = 0
            profile = "work"
            [instance.c]
            sandbox = "any"
            container = "devsandbox-c"
            folder = "/w/c"
            workspace = "/workspaces/c"
            created_unix = 0
            profile = "work"
        "#;
        let dir = std::env::temp_dir().join(format!("dsv-profiles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sandboxes = "[sandbox.web]\nimage = \"x\"\nprofiles = [\"personal\"]\n\
                         [sandbox.any]\nimage = \"x\"\n\
                         [sandbox.broken]\nextends = \"nope\"\nimage = \"x\"\n";
        std::fs::write(dir.join("devsandboxes.toml"), format!("[profiles.work]\n[profiles.personal]\n{sandboxes}")).unwrap();
        let load = || toml::from_str::<State>(STATE).unwrap();
        let snap = join(&dir, Ok(load()), &RuntimeView::disk());
        let row = |snap: &Snapshot, name: &str| snap.sandboxes.iter().find(|r| r.name == name).unwrap().clone();
        assert_eq!(row(&snap, "web").profiles, vec!["personal".to_string()]);
        assert_eq!(row(&snap, "any").profiles, vec!["personal".to_string(), "work".to_string()]);
        assert!(row(&snap, "broken").profiles.is_empty());
        assert!(serde_json::to_value(row(&snap, "broken")).unwrap().get("profiles").is_none());
        assert_eq!(serde_json::to_value(row(&snap, "web")).unwrap()["profiles"], serde_json::json!(["personal"]));
        let flags = |snap: &Snapshot| -> Vec<(String, bool)> {
            snap.instances.iter().map(|i| (i.name.clone(), i.profile_disallowed)).collect()
        };
        assert_eq!(flags(&snap), vec![("a".into(), true), ("b".into(), false), ("c".into(), false)]);

        std::fs::write(dir.join("devsandboxes.toml"), sandboxes.replace("profiles = [\"personal\"]\n", "")).unwrap();
        let snap = join(&dir, Ok(load()), &RuntimeView::disk());
        assert!(row(&snap, "any").profiles.is_empty());
        assert_eq!(flags(&snap), vec![("a".into(), true), ("b".into(), false), ("c".into(), true)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
