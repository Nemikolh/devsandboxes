//! UI-independent snapshot collection: joins docker/state/config into a
//! [`Snapshot`] that the dashboard and any machine-readable consumer share
//! verbatim. Plain blocking I/O (the daemon's poll, `ps`); parsing lives in
//! free functions to stay unit-testable without docker.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::commands::drift_decision;
use crate::commands::services::{isolated_service_container, project_id, service_container};
use crate::config::{
    build_hash, parse_shorthand, sandbox_build_hash, Config, Mount, MountContext, ResolvedSandbox, ServiceScope,
    INSTANCE_VARS,
};
use crate::runtime::{backend, ContainerRow, NAME_PREFIX};
use crate::state::{Instance, PhaseView, State};

/// Container liveness, joined from `docker ps` against the state's instance list.
/// Serializes as an internally-tagged object so JSON consumers switch on
/// `state` and read the runtime text from `text` (absent for `missing`).
/// Deserializes too: the dashboard reads it back from `instances.snapshot`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "text", rename_all = "lowercase")]
pub enum ContainerStatus {
    /// Container exists and is up. Carries docker's raw `Status` text (e.g.
    /// "Up 3 minutes").
    Running(String),
    /// Container exists but is stopped. Carries the raw `Status` text.
    Exited(String),
    /// No container by that name in `docker ps --all`.
    Missing,
    /// The runtime wasn't asked yet ([`Depth::Disk`]); never in CLI output.
    Unknown,
}

impl ContainerStatus {
    /// Short label for the STATUS column.
    pub fn label(&self) -> &str {
        match self {
            ContainerStatus::Running(_) => "running",
            ContainerStatus::Exited(_) => "exited",
            ContainerStatus::Missing => "missing",
            ContainerStatus::Unknown => "…",
        }
    }
}

/// Where an instance's materialization stands (docs/architecture/instances/lifecycle.md),
/// `Instance::phase_view` as data. Internally tagged on `state`, with
/// `step` in both variants so a consumer reads it the same way:
/// `{"state":"in-flight","step":"building"}`,
/// `{"state":"failed","step":"postCreateCommand","error":"…"}`. `step`
/// is `preparing`, `building`, `creating` or a lifecycle step's name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum PhaseRow {
    /// A live `run`/`rebuild` is at `step`.
    InFlight { step: String },
    /// Failed (or interrupted: `error` is "interrupted") at `step`.
    Failed { step: String, error: String },
}

impl PhaseRow {
    /// Short label for a STATUS column: the step in flight, else `failed`.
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
    pub drift: bool,
    /// Persistent id (`state::Instance::instance_id`), what `dispatcher`
    /// refers to.
    pub instance_id: String,
    /// `instance_id` of the dispatcher that created this instance
    /// (docs/architecture/automations/dispatchers.md), `None` for user-created ones. May name an
    /// instance that no longer exists (an orphaned child).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatcher: Option<String>,
    /// Marked done (`state::Instance::done`): shown dimmed until removed.
    pub done: bool,
    /// Its profile (`state::Instance::profile`,
    /// docs/architecture/instances/profiles.md); `None` when it has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// `profile` is one its sandbox no longer allows (the config changed
    /// since): flagged, never moved ([`profile_disallowed`]). `false` when
    /// the sandbox doesn't resolve: unknown isn't disallowed.
    #[serde(default)]
    pub profile_disallowed: bool,
    /// Whether Chromium's sandbox works for its exec user
    /// (`commands::run::tool_env::label` of `state::Instance::browser_sandbox`):
    /// `on`, `on (through …)` or `off (<why>)`; `None` when unknown (no
    /// helper, or not checked yet).
    #[serde(default)]
    pub browser_sandbox: Option<String>,
    /// The GitHub fence's recorded repos (`state::Instance::github_repos`).
    #[serde(default)]
    pub github_repos: Vec<String>,
    /// What its last `run`/`rebuild`/`start` printed worth keeping
    /// (`state::Instance::build_notes`).
    #[serde(default)]
    pub build_notes: Vec<String>,
    /// The names of its endpoints (`state::Instance::endpoints`), sorted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    /// Still being materialized, or failed; absent once ready. Takes over
    /// the STATUS column from `status` while set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PhaseRow>,
    /// The config root it was made from (`state::Instance::config_dir`);
    /// `None` for instances older than that record. A machine's rows are
    /// de-duplicated by it (docs/architecture/daemon/machines.md, *Federated snapshots*).
    #[serde(default)]
    pub root: Option<String>,
    /// The name the membership log signs `root` under (the authority's
    /// binding, or a member's exact copy: `serve::fleet::mesh::root_id`,
    /// docs/decisions/0049-the-authority-signs-a-config-every-member-runs.md);
    /// set by the row's own host (`serve::api::InstancesList::of`), `None`
    /// for an unsigned root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mesh_root: Option<String>,
    /// The machine it's on: set only in a federated snapshot
    /// (`instances.watch {machines: true}`), absent for this host's rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl InstanceRow {
    /// STATUS column text: the phase while set, else the container's.
    pub fn status_label(&self) -> &str {
        match &self.phase {
            Some(phase) => phase.label(),
            None => self.status.label(),
        }
    }
}

/// One sandbox row from `devsandboxes.toml`, everything the Instances tree needs to
/// render a sandbox node. Every configured sandbox gets one, even with zero
/// instances; a sandbox that fails to resolve still gets a row with source `?`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SandboxRow {
    pub name: String,
    /// Like `ResolvedSandbox::source`: `image X` / `dockerfile Y`, or `?` when
    /// the sandbox failed to resolve.
    pub source: String,
    pub folder: Option<String>,
    pub services: Vec<String>,
    /// `extends` template chain from the raw table (`-` list empty when none).
    pub extends: Vec<String>,
    /// Short config hash of the resolved table, empty when unresolved.
    pub config_hash: String,
    /// Short hash of the build dockerfile's contents, empty when the sandbox is
    /// image-based, has no dockerfile, or failed to resolve. Drift-only; carried
    /// here so the instance join computes it once per sandbox, not per instance.
    pub build_hash: String,
    /// Config-validation problems for this sandbox (folder / mount resolution),
    /// shown in the Detail panel. Empty when the sandbox validates or failed to
    /// resolve at all (the resolve error is reported separately).
    pub issues: Vec<String>,
    /// The identity findings applying to this sandbox
    /// (`config_identity::identity_findings`): what breaks under
    /// `identity = "host"` because it uses `/root`. Shown in Detail; the
    /// un-acked ones count in the dashboard's header.
    #[serde(default)]
    pub identity: Vec<IdentityNote>,
    /// Whether the sandbox has a `dispatcher` table (the TUI's TYPE column).
    pub dispatcher: bool,
    /// The resolved `worktree-branch`, for `run --branch` completion; `None`
    /// when unset or the sandbox failed to resolve.
    pub worktree_branch: Option<String>,
    /// The profiles its instances may be in (`Config::allowed_profiles`), in
    /// preference order: what the instance join flags a profile against and
    /// what the dashboard's profile switch offers. Empty when the config
    /// declares no profiles or the sandbox failed to resolve.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<String>,
    /// The config root it was read from (canonical when it resolves), so a
    /// federated snapshot's rows say which of a machine's roots they're in.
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
    /// The finding's id (`config.findings`' `id`, what `config.ack` takes).
    pub id: String,
    /// One line for a person: the update (`config_identity::edit_line`), or
    /// the path to fix by hand.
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
    /// Like `ResolvedSandbox::source`: `image X` / `dockerfile Y`, or `?` when
    /// the service failed to resolve.
    pub source: String,
    pub ports: Vec<String>,
    /// Backing containers (one for global, one per referencing instance for
    /// isolated) with their liveness.
    pub containers: Vec<(String, ContainerStatus)>,
    /// Instance names whose resolved sandbox lists this service.
    pub used_by: Vec<String>,
    /// Number of `env` entries in the service spec (`0` when unresolved).
    pub env_len: usize,
    pub command: Option<String>,
    /// Short config hash, empty when unresolved.
    pub config_hash: String,
    /// True when any backing container drifted from the current config or
    /// dockerfile (OR over `containers`). Computed in the pure join from the
    /// labels the `ps` listing already carries, so it costs zero extra docker
    /// calls. `service ls --json` serializes it for free.
    pub drift: bool,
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

/// A point-in-time view of instances plus any collection error (docker/config
/// unavailable). Rows are always present from state even when docker is down.
/// Deserializes too (the dashboard and `ps` read `instances.snapshot`
/// pushes): the skipped field then says when it arrived; the daemon already
/// carried cpu/mem over, so the reader installs it as is.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Snapshot {
    pub instances: Vec<InstanceRow>,
    /// Sandboxes from `devsandboxes.toml`, in config order. Empty when config is
    /// absent or unreadable. Roots of the Instances tree.
    pub sandboxes: Vec<SandboxRow>,
    pub services: Vec<ServiceRow>,
    /// Number of sandboxes defined in `devsandboxes.toml` (0 when config is absent or
    /// unreadable). Feeds the header totals line.
    pub sandbox_count: usize,
    /// Runtime name for the header (`docker`, `podman`, `container`).
    pub runtime_name: String,
    /// Runtime server version (e.g. `24.0.7`), or `None` when it is down or
    /// the version probe failed. Feeds the header totals line.
    pub runtime_version: Option<String>,
    /// When collection finished. Drives the staleness indicator in the header.
    /// Skipped in JSON: it is a monotonic `Instant` with no wall-clock meaning
    /// off-process; a JSON consumer prints at collection time itself.
    #[serde(skip, default = "Instant::now")]
    pub collected_at: Instant,
    /// How far the runtime was asked for it: what a reader can wait on
    /// (`ps` waits for `full`). The daemon's poll collects cpu/mem on a
    /// slower cadence and carries the last values over in between, so its
    /// listing-only pass on a root that has had stats says `full` too.
    #[serde(default)]
    pub depth: Depth,
    pub error: Option<String>,
    /// This host has no container runtime (its binary isn't on `PATH`,
    /// `runtime::installed`): a driver. Nothing was asked of a runtime and
    /// `error` says nothing about it.
    #[serde(default)]
    pub no_runtime: bool,
}

/// Pre-extracted service definition fed into [`build_service_rows`]. Keeping the
/// join pure (no docker, no `ResolvedService`) makes it unit-testable: `collect_from`
/// fills these from `Config::resolve_service`, tests construct them directly.
struct ServiceInput {
    name: String,
    /// `Some` when the service resolved; `None` when it failed (row renders with
    /// source `?`, scope defaulting to isolated).
    resolved: Option<ResolvedServiceInput>,
}

/// The resolved half of a [`ServiceInput`].
struct ResolvedServiceInput {
    scope: ServiceScope,
    source: String,
    ports: Vec<String>,
    env_len: usize,
    command: Option<String>,
    config_hash: String,
    /// Short hash of the service's dockerfile contents, empty when image-based or
    /// no dockerfile. Drift-only; resolved once per service by `service_rows` (it
    /// has the `dir`) so the pure join can apply the shared drift rule.
    build_hash: String,
}

/// The `extends` template chain from a raw sandbox table value, as a name list
/// (same shape as `commands::ls::extends_names`, but returning a `Vec`). A bare
/// string is a single-element chain; anything else yields an empty chain.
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

/// Source description for a service, mirroring `ResolvedSandbox::source`.
fn service_source(spec: &crate::config::Service) -> String {
    if let Some(image) = &spec.image {
        return format!("image {image}");
    }
    if let Some(dockerfile) = spec.build.as_ref().and_then(|b| b.dockerfile.as_deref()) {
        return format!("dockerfile {dockerfile}");
    }
    "?".into()
}

/// Resolve every configured service into [`ServiceInput`]s and join them against
/// docker state, returning the rows plus one message per service that failed to
/// resolve (`?` placeholder rows still render). The config resolution is the only
/// impure-ish part (pure config work, no docker); the docker listing `ps` and the
/// `instance_services` pairing are passed in so `collect_from` and `commands::services::ls`
/// build the Services view identically and cannot drift. `dir` is the config
/// root, used to hash each service's dockerfile for drift. `project` scopes
/// container names; `instance_services` is `(display name, persistent id,
/// services of the resolved sandbox)` per relevant instance — container names
/// join on the id, `used_by` shows the name.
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
                    build_hash: build_hash(dir, rs.spec.build.as_ref()),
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

/// A row's `root`: `dir` canonical when it resolves, else as given.
fn root_label(dir: &Path) -> String {
    dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf()).to_string_lossy().into_owned()
}

/// Join config services against docker state. Pure: all docker/config I/O is
/// done by the caller and passed in. `project` scopes container names;
/// `instance_services` is `(display name, persistent id, services)` per live
/// instance — isolated container names derive from the id (they survive
/// renames), while `used_by` reports the display name.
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

            let (scope, source, ports, env_len, command, config_hash, build_hash) =
                match &svc.resolved {
                    Some(r) => (
                        r.scope,
                        r.source.clone(),
                        r.ports.clone(),
                        r.env_len,
                        r.command.clone(),
                        r.config_hash.clone(),
                        r.build_hash.clone(),
                    ),
                    None => (
                        ServiceScope::Isolated,
                        "?".to_string(),
                        Vec::new(),
                        0,
                        None,
                        String::new(),
                        String::new(),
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

            // Drift: OR the shared drift rule over every backing container found
            // in the `ps` listing. The labels are already on the row (`gc` reads
            // them the same way), so this join adds no docker calls. A missing
            // container or missing label contributes nothing — the lenient rule
            // shared with the instance drift path.
            let drift = containers.iter().any(|(name, _)| {
                listed_drifted(name, &config_hash, &build_hash, ps)
            });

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

/// Whether one instance or service container drifted, applying the shared
/// [`drift_decision`] rule against the labels the `ps` listing already carries.
/// A container absent from `ps` (never created, or removed) is not drift — you
/// can't be stale against a config you were never built from. Zero docker calls:
/// the labels ride along on the listing rows.
fn listed_drifted(
    container: &str,
    expected_config: &str,
    expected_build: &str,
    ps: &[ContainerRow],
) -> bool {
    match ps.iter().find(|row| row.name == container) {
        Some(row) => drift_decision(
            row.label("devsandbox.config_hash"),
            expected_config,
            row.label("devsandbox.build_hash"),
            expected_build,
        ),
        None => false,
    }
}

/// Classify a container by name against the runtime's listing. Treat
/// `running` as up, every other state (created/exited/stopped/…) as stopped.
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

/// Validate a resolved sandbox's host-facing paths, mirroring what
/// `commands::run` does at run time but reporting instead of acting:
///
/// - **source**: must have an `image` or a `build.dockerfile` (i.e. the same
///   condition that makes [`ResolvedSandbox::source`] return `?`).
/// - **folder**: must be set and resolve relative to the config dir
///   (`dir.join(folder).canonicalize()`).
/// - **mounts**: each must resolve (`${…}` substitution + a source for binds);
///   a bind source that does not exist on the host is flagged as a warning
///   (`run` would create it — see `ensure_bind_source`), except under
///   `${sharedVolumes}` or templated on the instance id: those are expected to
///   be absent until an instance has run, and the instance path is only a guess
///   here anyway.
/// - **features**: refs must parse, and local-folder ones must exist relative
///   to the config dir with a readable `devcontainer-feature.json`
///   ([`crate::features::feature_issues`]).
///
/// Returns one message per problem, in check order; empty means it validates.
fn validate_sandbox(dir: &Path, sb: &ResolvedSandbox) -> Vec<String> {
    let mut issues = Vec::new();

    // Source: neither `image` nor a `build.dockerfile` — the same condition that
    // renders `?` in the source column. Tie the red line to that marker so the
    // user sees what is missing rather than just the `?`.
    if sb.source() == "?" {
        issues.push("no `image` or `build.dockerfile` set".to_string());
    }

    // Folder: presence + resolution relative to the config dir. On success the
    // canonical path + basename anchor the mount context below.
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

    // Mounts: only when the sandbox declares any. `${configDir}` /
    // `${localWorkspaceFolder}` mirror the run-time context; a folder that did
    // not resolve leaves the workspace vars empty, so those mounts still surface
    // as unresolved rather than silently passing.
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
            // The sandbox name doubles as the default first-instance name; a
            // real instance name only exists at run time.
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

/// Whether a mount's unsubstituted source references the instance id.
fn mount_source_uses_instance(mount: &Mount) -> bool {
    let source = match mount {
        Mount::Shorthand(s) => parse_shorthand(s).ok().and_then(|parts| parts.1),
        Mount::Object(o) => o.source.clone(),
    };
    source.is_some_and(|s| INSTANCE_VARS.iter().any(|v| s.contains(v)))
}

/// Build one [`SandboxRow`] per configured sandbox, in config order. A sandbox
/// that resolves gets its real source/folder/services/hash plus any
/// [`validate_sandbox`] issues; one that fails to resolve gets a placeholder row
/// (source `?`, empty everything) and its resolve error is returned alongside so
/// the caller can surface it (`collect_from` folds these into `Snapshot.error`; `ls
/// --json` ignores them, the `?` row is the signal). Every row gets its
/// identity notes ([`identity_notes`]), `acked` being the root's acked
/// finding ids (`State::identity_acks`, read by the caller). Pure config work — no
/// docker — shared verbatim by [`collect_from`] and `commands::ls`.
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
                let build_hash = sandbox_build_hash(dir, &rs.properties);
                let profiles = config.allowed_profiles(&rs);
                rows.push(SandboxRow {
                    name: name.clone(),
                    source: rs.source(),
                    folder: rs.folder().map(str::to_string),
                    services,
                    extends,
                    config_hash: rs.config_hash,
                    build_hash,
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

/// The notes of `findings` applying to sandbox `name`, in findings order.
/// A finding fixed by hand (no automatic edit) reads `<table>: <key> =
/// "<value>" is under /root (fix by hand)`.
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
            text: crate::config_identity::edit_line(f, false).unwrap_or_else(|| {
                format!("{}: {} = \"{}\" is under /root (fix by hand)", f.origin.table(), f.key, f.value)
            }),
            acked: acked.contains(&f.id),
        })
        .collect()
}

/// How much of the runtime a [`collect_with`] asks, cheapest first. The daemon
/// walks all three for a newly watched root (a disk snapshot at once, then its
/// poll's passes) so the tree renders at once and the runtime data fills in
/// as it arrives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Depth {
    /// State + config only, no runtime calls: every container status is
    /// [`ContainerStatus::Unknown`], no drift, cpu/mem or runtime version.
    #[default]
    Disk,
    /// Plus the listing + version (tens of ms): statuses and drift, no cpu/mem.
    Listing,
    /// Plus `stats --no-stream`, which samples twice and dominates collection
    /// time (~1.5s on docker).
    Full,
}

/// What one pass over the runtime saw: the half of a collection that doesn't
/// depend on the config root, so the daemon's poll asks the runtime once per
/// tick and joins every watched root against it ([`collect_from`]).
#[derive(Clone, Debug)]
pub struct RuntimeView {
    /// [`Depth::Disk`]: nothing asked; `Listing`: `ps` (+ version); `Full`:
    /// stats too.
    pub depth: Depth,
    /// Every devsandbox container (`list(true, NAME_PREFIX)`); empty when
    /// not listed or the listing failed.
    pub ps: Vec<ContainerRow>,
    /// Container name → (cpu, mem); empty below [`Depth::Full`].
    pub stats: BTreeMap<String, (String, String)>,
    pub runtime_name: String,
    pub runtime_version: Option<String>,
    /// The runtime's failures, as the snapshot's `error` reports them.
    pub errors: Vec<String>,
    /// When the runtime was asked: the snapshots' `collected_at`.
    pub at: Instant,
    /// No runtime installed ([`RuntimeView::driver`]).
    pub no_runtime: bool,
}

impl RuntimeView {
    /// No runtime call ([`Depth::Disk`]).
    pub fn disk() -> Self {
        Self::from_parts(backend(), None, None)
    }

    /// A host with no runtime installed (`runtime::installed`): a
    /// [`Depth::Disk`] view that asked nothing and reports no error.
    pub fn driver() -> Self {
        Self { no_runtime: true, ..Self::disk() }
    }

    /// Ask the runtime down to `depth`: one listing, one stats call; nothing
    /// when none is installed ([`RuntimeView::driver`]).
    pub fn gather(depth: Depth) -> Self {
        if depth != Depth::Disk && !crate::runtime::installed::installed() {
            return Self::driver();
        }
        let rt = backend();
        let listing = (depth != Depth::Disk).then(|| rt.list(true, NAME_PREFIX));
        let stats = (depth == Depth::Full).then(|| rt.stats());
        Self::from_parts(rt, listing, stats)
    }

    /// A view from answers already in hand (`None`: not asked). The depth
    /// is what was asked; stats without a listing count as a listing's
    /// absence (Disk). The version is asked here, once per process.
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
        // Runtime version for the header; best-effort (None when down). Asked
        // once per process: the daemon's poll would otherwise spend a docker
        // call per tick on it.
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

    /// Stats on top of a listing ([`Depth::Full`]); ignored on a view that
    /// didn't list (Disk).
    pub fn add_stats(&mut self, stats: anyhow::Result<Vec<crate::runtime::StatsRow>>) {
        if self.depth == Depth::Disk {
            return;
        }
        self.depth = Depth::Full;
        match stats {
            Ok(rows) => self.stats = rows.into_iter().map(|s| (s.name, (s.cpu, s.mem))).collect(),
            // Only report a stats error if the listing succeeded; otherwise that
            // error already covers "runtime is down".
            Err(e) => {
                if self.errors.is_empty() {
                    self.errors.push(format!("{} stats: {e:#}", self.runtime_name));
                }
            }
        }
    }
}

/// A fresh [`Snapshot`] down to `depth` (see [`Depth`]):
/// [`RuntimeView::gather`] + [`collect_from`]. Blocking. A state that won't
/// load answers before the runtime is asked.
///
/// State is the source of truth for which rows exist; the runtime enriches them
/// with liveness and resource usage. When it or config is unavailable the rows
/// still render (status `Missing`, no cpu/mem) and `error` is set.
pub fn collect_with(dir: &Path, depth: Depth) -> Snapshot {
    match State::load() {
        Ok(state) => join(dir, Ok(state), &RuntimeView::gather(depth)),
        Err(e) => join(dir, Err(e), &RuntimeView::disk()),
    }
}

/// Config root `dir`'s snapshot from a runtime pass already made: the state
/// and config are read here, the runtime isn't asked. Every root the daemon
/// polls for shares one `view`.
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

    // Load config once; resolve every sandbox for the tree, services + drift
    // hash. `resolved` maps sandbox name → its facts for the instance join.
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
            // The instance join needs each sandbox's services + hash; take them
            // from the rows so nothing is resolved twice. Placeholder rows (empty
            // hash) are skipped: comparing a container's hash label against ""
            // would flag phantom drift (and keeps an unresolved sandbox's profile
            // unknown, never disallowed).
            for row in rows.iter().filter(|r| !r.config_hash.is_empty()) {
                resolved.insert(
                    row.name.clone(),
                    SandboxFacts {
                        services: row.services.clone(),
                        config_hash: row.config_hash.clone(),
                        build_hash: row.build_hash.clone(),
                        profiles: row.profiles.clone(),
                    },
                );
            }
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

    // Services view: (instance name, persistent id, service list of its
    // resolved sandbox), then the config services resolved into pure inputs for
    // the join. Built from state so the id — which container names derive from
    // — rides along with the display name.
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
        // No config already reported above; a project_id failure (e.g. dir does
        // not resolve) means no services either. Report it once.
        (Ok(_), Err(e)) => {
            errors.push(format!("project id: {e:#}"));
            Vec::new()
        }
        _ => Vec::new(),
    };

    // Not listed: the empty `ps` above classified everything `Missing`, which
    // would be a lie.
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

/// What the instance join needs of one resolved sandbox.
struct SandboxFacts {
    services: Vec<String>,
    config_hash: String,
    build_hash: String,
    /// `Config::allowed_profiles`.
    profiles: Vec<String>,
}

/// Whether an instance's `profile` is one its sandbox no longer allows
/// (config drift: flagged, never moved; docs/architecture/instances/profiles.md).
/// `allowed` is the sandbox's `Config::allowed_profiles`, `None` when it
/// couldn't be told (the sandbox doesn't resolve): unknown, never flagged.
pub fn profile_disallowed(profile: Option<&str>, allowed: Option<&[String]>) -> bool {
    match (profile, allowed) {
        (Some(p), Some(allowed)) => !allowed.iter().any(|a| a == p),
        _ => false,
    }
}

/// The profiles `inst`'s sandbox allows in its config root's config as it
/// is now, for `ps` and `inspect`, which read no config otherwise; `configs`
/// caches each root's load. `None` when that can't be told: no recorded
/// root, an unreadable config, a sandbox that doesn't resolve.
pub fn allowed_now(
    configs: &mut BTreeMap<std::path::PathBuf, Option<Config>>,
    inst: &crate::state::Instance,
) -> Option<Vec<String>> {
    let dir = inst.config_dir.as_ref()?;
    let config = configs.entry(dir.clone()).or_insert_with(|| Config::load(dir).ok()).as_ref()?;
    let resolved = config.resolve_sandbox(&inst.sandbox).ok()?;
    Some(config.allowed_profiles(&resolved))
}

/// Join one state entry with its phase (`Instance::phase_view`, passed in so
/// the join stays free of pid/boot probes), the runtime listing, stats and its
/// resolved sandbox (`resolved`: name → [`SandboxFacts`]).
fn instance_row(
    name: &str,
    inst: &crate::state::Instance,
    phase: Option<PhaseRow>,
    ps: &[ContainerRow],
    stats: &BTreeMap<String, (String, String)>,
    resolved: &BTreeMap<String, SandboxFacts>,
    now_unix: u64,
) -> InstanceRow {
    let status = classify(&inst.container, ps);
    let (cpu, mem) = match stats.get(&inst.container) {
        Some((c, m)) => (Some(c.clone()), Some(m.clone())),
        None => (None, None),
    };
    let facts = resolved.get(&inst.sandbox);
    let (services, drift) = match facts {
        Some(f) => (f.services.clone(), listed_drifted(&inst.container, &f.config_hash, &f.build_hash, ps)),
        None => (Vec::new(), false),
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

/// The runtime's server version, cached for the process once it answers (a
/// failure is retried next collection, so a runtime that starts late still
/// shows up).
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
    fn sandbox_rows_empty_config_is_empty() {
        let cfg = Config::parse("").unwrap();
        let (rows, errors) = sandbox_rows(std::env::temp_dir().as_path(), &cfg, &BTreeSet::new());
        assert!(rows.is_empty());
        assert!(errors.is_empty());
    }

    #[test]
    fn sandbox_rows_resolved_and_placeholder() {
        // One sandbox with an image (resolves) and one that references a missing
        // template (fails to resolve ⇒ `?` placeholder row + one error).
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

    /// Each row carries the identity findings reaching it, `acked` from the
    /// set passed in; an older snapshot without the field reads as none.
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

    /// Names only, and absent from the JSON when there are none.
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
        let endpoint = |name: &str| crate::endpoints::Endpoint { name: name.into(), socket: format!("/run/{name}.sock") };
        state.instances.get_mut("a").unwrap().endpoints = vec![endpoint("logs"), endpoint("zidane")];
        let row = instance_row("a", &state.instances["a"], None, &ps, &stats, &resolved, 0);
        assert_eq!(serde_json::to_value(&row).unwrap()["endpoints"], serde_json::json!(["logs", "zidane"]));
    }

    fn facts(services: &[&str], profiles: &[&str]) -> SandboxFacts {
        SandboxFacts {
            services: services.iter().map(|s| s.to_string()).collect(),
            config_hash: "h".into(),
            build_hash: String::new(),
            profiles: profiles.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// The profile rides along (absent from the JSON when none); one the
    /// sandbox no longer allows is flagged, one whose sandbox didn't
    /// resolve isn't.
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

    /// `allowed_now` reads the instance's own root, once per root; no root
    /// or a sandbox that doesn't resolve can't be told.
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

    /// The phase rides along as given, takes over the STATUS label, and is
    /// serialized only while set.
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

    /// What `instances.list` sends reads back as the same JSON, every
    /// status and phase variant included (`missing`/`unknown` carry no
    /// `text`); the skipped fields come back as now and no stats.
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
            build_hash: String::new(),
        }
    }

    /// A `ps` row carrying the two drift labels, mirroring what the runtime
    /// listing attaches at container-create time.
    fn ps_labeled(name: &str, config_hash: &str, build_hash: &str) -> ContainerRow {
        let mut row = ps_line(name, "Up 1s", "running");
        row.labels
            .insert("devsandbox.config_hash".into(), config_hash.into());
        row.labels
            .insert("devsandbox.build_hash".into(), build_hash.into());
        row
    }

    /// Instance drift reads the matching `ps` row's labels, not its neighbours'.
    #[test]
    fn listed_drifted_matches_by_container_name() {
        let ps = vec![
            ps_labeled("devsandbox-a", "cfg", "bld"),
            ps_labeled("devsandbox-b", "old", "bld"),
        ];
        assert!(!listed_drifted("devsandbox-a", "cfg", "bld", &ps));
        assert!(listed_drifted("devsandbox-b", "cfg", "bld", &ps));
        assert!(!listed_drifted("devsandbox-gone", "cfg", "bld", &ps), "absent: no drift");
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
        // Global container name is devsandbox-svc-<project>-<name>.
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
        // `renamed` was created as `repo-2` then renamed: containers keep the
        // id-derived name while `used_by` shows the display name.
        let instance_services = vec![
            ("repo".to_string(), "repo".to_string(), vec!["cache".to_string()]),
            ("renamed".to_string(), "repo-2".to_string(), vec!["cache".to_string()]),
            ("nope".to_string(), "nope".to_string(), vec![]),
        ];
        // repo's container is running, repo-2's is exited, none for `nope`.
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
        assert_eq!(row.scope, "isolated"); // default when unresolved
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

    /// Drift builder: a global service whose container's `config_hash` label
    /// differs from the resolved hash flags drift; matching labels do not; a
    /// missing label (pre-upgrade container) stays lenient; and a differing
    /// build hash flags even when the config hash matches.
    #[test]
    fn service_drift_follows_container_labels() {
        let mut input = resolved(ServiceScope::Global, "dockerfile Dockerfile", &["5432"]);
        input.config_hash = "cfg".into();
        input.build_hash = "bld".into();
        let inputs = vec![ServiceInput { name: "db".into(), resolved: Some(input) }];
        let instance_services =
            vec![("repo".to_string(), "repo".to_string(), vec!["db".to_string()])];
        let name = "devsandbox-svc-proj-db";

        let ps = vec![ps_labeled(name, "cfg", "bld")];
        assert!(!build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift);

        let ps = vec![ps_labeled(name, "old", "bld")];
        assert!(build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift);

        let ps = vec![ps_labeled(name, "cfg", "old")];
        assert!(build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift);

        // No labels at all (pre-upgrade container) → lenient, no drift.
        let ps = vec![ps_line(name, "Up 1s", "running")];
        assert!(!build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift);

        // Container absent from ps → no drift (nothing to be stale against).
        assert!(!build_service_rows("proj", &inputs, &instance_services, &[])[0].drift);
    }

    /// Isolated drift ORs over every backing container: one stale instance
    /// container flags the whole row.
    #[test]
    fn isolated_service_drift_ors_over_containers() {
        let mut input = resolved(ServiceScope::Isolated, "dockerfile Dockerfile", &["6379"]);
        input.config_hash = "cfg".into();
        input.build_hash = String::new();
        let inputs = vec![ServiceInput { name: "cache".into(), resolved: Some(input) }];
        let instance_services = vec![
            ("repo".to_string(), "repo".to_string(), vec!["cache".to_string()]),
            ("repo-2".to_string(), "repo-2".to_string(), vec!["cache".to_string()]),
        ];
        // repo current, repo-2 stale on config.
        let ps = vec![
            ps_labeled("devsandbox-svc-proj-repo-cache", "cfg", ""),
            ps_labeled("devsandbox-svc-proj-repo-2-cache", "old", ""),
        ];
        assert!(build_service_rows("proj", &inputs, &instance_services, &ps)[0].drift);
    }

    #[test]
    fn validate_sandbox_flags_folder_and_mount_problems() {
        use crate::config::{Mount, ResolvedSandbox, SandboxProperties};

        let root = std::env::temp_dir().join(format!("devsandbox-validate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("repo")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();

        // `mk` gives a valid source (image) so cases isolate folder/mount checks.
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

        // No image and no build ⇒ the source issue (matches the `?` column).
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

        // Bogus folder + missing bind source ⇒ both messages, in check order.
        let bad = mk(
            Some("nope"),
            Some(vec![Mount::Shorthand("source=/no/such/path,target=/x".into())]),
        );
        let issues = validate_sandbox(&root, &bad);
        assert_eq!(issues.len(), 2, "got: {issues:?}");
        assert!(issues[0].contains("folder `nope` does not resolve"), "got: {issues:?}");
        assert!(issues[1].contains("not found on host"), "got: {issues:?}");

        // Auto-created sources (shared volumes, per-instance paths) never warn.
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

    /// One runtime pass joined per root: the view's depth decides statuses,
    /// cpu/mem and the `stats` flag; its errors reach the snapshot.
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

        let mut down = view(Depth::Listing);
        down.ps.clear();
        down.errors.push("docker unavailable: no".into());
        let down = join(&dir, Ok(load()), &down);
        assert_eq!(down.instances[0].status, ContainerStatus::Missing);
        assert!(down.error.as_deref().unwrap().starts_with("docker unavailable: no"), "{:?}", down.error);

        let broken = join(&dir, Err(anyhow::anyhow!("bad")), &view(Depth::Full));
        assert_eq!((broken.instances.len(), broken.error.as_deref()), (0, Some("state: bad")));
    }

    /// Sandbox rows carry their allowed profiles (none when unresolved, left
    /// out of the JSON), and the instance join flags against them: an
    /// unresolved sandbox's instance stays unflagged, one in a config that
    /// declares no profiles any more is flagged.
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

        // No `[profiles.*]` any more (web's `profiles` would name an undeclared one).
        std::fs::write(dir.join("devsandboxes.toml"), sandboxes.replace("profiles = [\"personal\"]\n", "")).unwrap();
        let snap = join(&dir, Ok(load()), &RuntimeView::disk());
        assert!(row(&snap, "any").profiles.is_empty());
        assert_eq!(flags(&snap), vec![("a".into(), true), ("b".into(), false), ("c".into(), true)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
