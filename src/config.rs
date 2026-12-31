//! The config schema (`[template.*]`, `[sandbox.*]`, `[services.*]`, TOML or
//! YAML) and its resolution (docs/architecture/config.md).
//!
//! Template and sandbox bodies stay free-form tables so `extends` can
//! deep-merge them: nested tables merge recursively, arrays concatenate
//! (base first, so a sandbox adds to a template's `mounts` without
//! restating them), scalars are replaced. YAML lands in the same
//! `toml::Table`s, so merging and hashes behave identically across formats.
//! Both parsers run the checks over the whole file, so every consumer sees
//! them.
//!
//! The config hash leaves out the keys that apply without recreating the
//! container, and the build hash covers the dockerfile's contents, not its
//! path, so an edit registers (docs/architecture/config.md, *Hashing*;
//! drift itself is `commands::drift_decision`). Unknown `${…}`
//! expressions are left verbatim, and under a fleet root so is a worker env
//! name `member.toml` doesn't allow.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use crate::runtime::identity::Identity;
use crate::runtime::Runtime;

pub const CONFIG_FILE: &str = "devsandboxes.toml";
const CONFIG_FILES: [&str; 3] = [CONFIG_FILE, "devsandboxes.yaml", "devsandboxes.yml"];
const LEGACY_CONFIG_FILE: &str = "config.toml";

pub fn candidates(dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    CONFIG_FILES.iter().chain([&LEGACY_CONFIG_FILE]).map(move |f| dir.join(f))
}

#[cfg(unix)]
pub fn names_in(dir: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    CONFIG_FILES.iter().map(move |f| dir.join(f))
}

pub fn find(dir: &Path) -> Result<Option<PathBuf>> {
    let present: Vec<PathBuf> =
        CONFIG_FILES.iter().map(|f| dir.join(f)).filter(|p| p.is_file()).collect();
    match present.as_slice() {
        [] => Ok(legacy(dir)),
        [one] => Ok(Some(one.clone())),
        many => bail!(
            "several config files in {}: {}; keep only one",
            dir.display(),
            many.iter().filter_map(|p| p.file_name()?.to_str()).collect::<Vec<_>>().join(", ")
        ),
    }
}

pub fn display_path(dir: &Path) -> PathBuf {
    find(dir).ok().flatten().unwrap_or_else(|| dir.join(CONFIG_FILE))
}

fn legacy(dir: &Path) -> Option<PathBuf> {
    let path = dir.join(LEGACY_CONFIG_FILE);
    let table: Table = toml::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    ["sandbox", "template", "services"]
        .iter()
        .any(|k| table.contains_key(*k))
        .then_some(path)
}

pub fn migrate_legacy(dir: &Path) -> Result<Option<PathBuf>> {
    let Some(old) = find(dir)? else { return Ok(None) };
    if old.file_name().and_then(|n| n.to_str()) != Some(LEGACY_CONFIG_FILE) {
        return Ok(None);
    }
    let new = dir.join(CONFIG_FILE);
    std::fs::rename(&old, &new)
        .with_context(|| format!("cannot rename {} to {}", old.display(), new.display()))?;
    Ok(Some(new))
}

/// Raw `devsandboxes.toml` (or `.yaml`) contents (TOML or YAML, same schema). Template and sandbox bodies are kept as
/// free-form tables so `extends` can deep-merge them; the merged result is
/// validated into [`SandboxProperties`] by `resolve_sandbox`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub services: BTreeMap<String, Table>,
    #[serde(default, rename = "template")]
    pub templates: BTreeMap<String, Table>,
    #[serde(default, rename = "sandbox")]
    pub sandboxes: BTreeMap<String, Table>,
    /// `[profiles.<name>]`: the profiles a sandbox's instances may be in
    /// (docs/architecture/instances/profiles.md). Names are checked by
    /// [`check_profile_name`] at parse.
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    /// `[updates]`: per feature update, by name, how often it runs
    /// (`"never"` or a duration), overriding the feature's `every`. Root
    /// level, so never in a sandbox's `config_hash`.
    #[serde(default)]
    pub updates: BTreeMap<String, crate::updates::Interval>,
}

/// A `[profiles.<name>]` table. Empty: any key in it is an error until
/// profiles carry settings of their own.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {}

pub fn check_profile_name(name: &str) -> Result<()> {
    let lower_alnum = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut chars = name.chars();
    let ok = chars.next().is_some_and(lower_alnum) && chars.all(|c| lower_alnum(c) || matches!(c, '_' | '.' | '-'));
    if !ok {
        bail!(
            "profile name `{}`: lowercase letters, digits, `_`, `.` and `-`, starting with a letter or digit",
            name.escape_debug()
        );
    }
    Ok(())
}

/// A sandbox's config as text ([`Config::sandbox_text`]): what the
/// dashboard's config view shows, and the daemon's `sandboxes.get` answer.
#[cfg_attr(not(unix), allow(dead_code, reason = "only the dashboard and daemon (unix) use it"))]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct SandboxText {
    /// `[sandbox.<name>]` as written, `extends` included.
    pub original: String,
    /// The merged table (`extends` resolved and dropped), or why it doesn't merge.
    pub resolved: String,
    /// The merged table's config hash; empty when it doesn't merge.
    pub hash: String,
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the dashboard and daemon (unix) use it"))]
pub fn table_text(table: &Table) -> String {
    match toml::to_string_pretty(table) {
        Ok(s) => s,
        Err(e) => format!("cannot serialize config: {e}"),
    }
}

/// The exact set of properties a sandbox accepts: the devcontainer.json
/// schema plus the devsandbox extras (`extends`, `folder`, `services`,
/// `caches`, `persist-shell-history`). Unknown keys are a hard error (`deny_unknown_fields`);
/// valid-but-unimplemented ones are surfaced by [`Self::ignored`] so `run`
/// can warn before creating the container.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SandboxProperties {
    pub folder: Option<String>,
    pub services: Option<Vec<String>>,
    /// Package-manager caches to persist (e.g. `["pnpm", { name = "cargo",
    /// scope = "global" }]`), per instance unless `scope = "global"`. Each
    /// expands into a bind mount plus the env vars that point the tool at it.
    /// Read through [`Self::caches`]. See [`known_cache`].
    pub caches: Option<Vec<CacheEntry>>,
    /// When true, provision a per-instance `.zsh_history` on the host and
    /// bind-mount it, so shell history survives rebuilds without being shared
    /// between concurrent instances.
    #[serde(rename = "persist-shell-history")]
    pub persist_shell_history: Option<bool>,
    /// Branch for a worktree instance (created unless it exists, see
    /// `create_worktree`). A pattern supporting the same `${…}` variables as
    /// `mounts` (notably `${instance}`); defaults to `sandbox/${instance}`
    /// when unset. A `run --branch` overrides it.
    #[serde(rename = "worktree-branch")]
    pub worktree_branch: Option<String>,
    /// Start point for a worktree instance's branch (any commit-ish, e.g.
    /// `origin/develop`). Unset: the remote's default branch is detected
    /// after a fetch. A `run --base` overrides it.
    #[serde(rename = "worktree-base")]
    pub worktree_base: Option<String>,
    /// Extra `.worktreeinclude` patterns (gitignore syntax): gitignored files
    /// copied from the base repo into each worktree, on `run` and every
    /// `rebuild` (never overwriting). Applied after the
    /// repo's own `.worktreeinclude`, so they can negate its patterns.
    #[serde(rename = "worktree-include")]
    pub worktree_include: Option<Vec<String>>,
    /// Repo-relative gitignored paths shared live by every instance: kept in
    /// `shared-files/<repo>-<hash>/` (one per base folder, shared by every
    /// sandbox on it) and symlinked into each working tree, the
    /// store mounted at its host path (docs/architecture/instances/worktrees.md).
    #[serde(rename = "worktree-link")]
    pub worktree_link: Option<Vec<String>>,
    /// Host shell snippets (relative to the config dir, `${…}` variables as in
    /// `mounts`) sourced by the container's interactive `~/.zshrc` and
    /// `~/.bashrc`. Each file is bind-mounted read-only via its parent dir and
    /// a guarded `. <file>` line is appended to both rc files once at create.
    /// Arrays concatenate under `extends`, so a template's aliases and a
    /// sandbox's additions are all sourced.
    #[serde(rename = "shell-rc")]
    pub shell_rc: Option<Vec<String>>,
    /// Extra VS Code workspace roots: container path -> host folder (relative
    /// to the config dir). Each entry is bind-mounted at its key and listed in
    /// the generated `.code-workspace` file after `workspaceFolder`. A value is
    /// the host dir, or a table adding its `worktree` mode (docs/architecture/instances/worktrees.md).
    pub folders: Option<BTreeMap<String, FolderEntry>>,
    /// Bring this sandbox's instances up once per host boot (docs/architecture/automations/autostart.md).
    /// Excluded from `config_hash` so toggling it never marks instances drifted.
    pub autostart: Option<Autostart>,
    /// Makes this sandbox a dispatcher: its instances may create and manage
    /// child instances over the control API (docs/architecture/automations/dispatchers.md). Read from
    /// config on every request and baked into nothing, so it's excluded from
    /// `config_hash` like `autostart`.
    pub dispatcher: Option<Dispatcher>,
    /// `inbox = true` lets this sandbox's instances own Inbox threads
    /// (`devsbd thread put|rm|ls`, `devsbd events`; docs/architecture/inbox/threads-and-feed.md,
    /// _Ownership_). Separate from `dispatcher`, which only grants child ops.
    /// Checked on every request, so excluded from `config_hash`.
    pub inbox: Option<bool>,
    /// `placement = "home"` pins the sandbox to the host whose config names
    /// it: a `run --place` runs it here (reported as a tie by
    /// `serve::fleet::code::ties`). Host-side only, so excluded from
    /// `config_hash`.
    pub placement: Option<Placement>,
    /// The `[profiles.*]` this sandbox's instances may be in, in preference
    /// order (docs/architecture/instances/profiles.md); unset: every declared
    /// one ([`Config::allowed_profiles`]). Deduplicated and checked against
    /// the declared profiles by `resolve_sandbox`. Host-side only, so
    /// excluded from `config_hash`.
    pub profiles: Option<Vec<String>>,
    /// `access.<kind>`: what this sandbox asks of the home's credential of
    /// that claim kind (docs/architecture/credentials/broker.md, *Policy*).
    /// Policy the broker reads per call from the host's config, baked into
    /// nothing, so excluded from `config_hash`, but for [`Access::enabled`].
    pub access: Option<BTreeMap<String, Access>>,
    /// The host agent's keys the relay offers while a git-host claim
    /// applies (docs/architecture/helper/ssh-agent.md, *Key filtering*);
    /// none by default. Read per agent connection, so excluded from
    /// `config_hash`.
    #[serde(rename = "ssh-keys")]
    pub ssh_keys: Option<Vec<SshKey>>,
    /// `git-guard = false` turns the git guard off for the checkouts this
    /// sandbox binds (a `folders` entry's own `git-guard` wins for it), once
    /// every running instance binding a checkout says off; the record is
    /// still kept (docs/architecture/instances/mounts-and-state.md, *Git
    /// guard*). Read at each check, so excluded from `config_hash`.
    #[serde(rename = "git-guard")]
    pub git_guard: Option<bool>,
    /// `checkout = "clone"` binds a clone devsandbox keeps under the config
    /// root's `.worktrees/`, seeded from `folder`'s checkout at its first
    /// `run`, so the sandbox never holds your checkout's `.git`; `"bind"`
    /// (the default) binds the checkout itself (docs/architecture/instances/worktrees.md,
    /// *Clones*). A `folders` entry's own `checkout` decides for it. Hashed:
    /// switching it is drift.
    pub checkout: Option<Checkout>,

    pub image: Option<String>,
    pub build: Option<Build>,
    pub workspace_folder: Option<String>,
    pub container_env: Option<BTreeMap<String, String>>,
    pub remote_env: Option<BTreeMap<String, String>>,
    pub initialize_command: Option<LifecycleCommand>,
    pub on_create_command: Option<LifecycleCommand>,
    pub update_content_command: Option<LifecycleCommand>,
    pub post_create_command: Option<LifecycleCommand>,
    pub post_start_command: Option<LifecycleCommand>,
    pub post_attach_command: Option<LifecycleCommand>,
    pub customizations: Option<Customizations>,
    /// devcontainer `features`: a map of feature ref (e.g.
    /// `"ghcr.io/devcontainers/features/node:1"`) to its options.
    pub features: Option<BTreeMap<String, FeatureOptions>>,
    /// Run the container `--privileged`. OR-ed with any enabled feature's
    /// `privileged` (as the official CLI does), so `false` cannot veto a
    /// feature that needs it.
    pub privileged: Option<bool>,
    /// What must stand between the container and the host, or that there is no
    /// container (`"none"`, see [`Self::os_sandbox`]). A requirement: a host that can't give it refuses
    /// the `run`
    /// (`commands::run::isolation_on`), and so does `privileged`, the
    /// sandbox's or a feature's. Unset: the runtime's ordinary container.
    /// Changes how the container is created, so it stays in `config_hash`.
    pub isolation: Option<Isolation>,
    /// With `isolation = "none"`, the OS's own sandbox (bubblewrap,
    /// Seatbelt) around all devsandbox starts for an instance. On unless
    /// `false`, which the `[sandbox.*]` has to say itself. Decided at `run`
    /// and recorded (`commands::run::os_sandbox`).
    #[serde(rename = "os-sandbox")]
    pub os_sandbox: Option<bool>,
    /// Paths that sandbox lets an instance write besides its folder and git
    /// dir. `~`, `${…}` and paths relative to the config dir are resolved at
    /// `run`; one that holds or is inside what the sandbox hides is refused.
    #[serde(rename = "os-sandbox-write")]
    pub os_sandbox_write: Option<Vec<String>>,
    /// With `isolation = "none"`, env var name to preferred port, or to a
    /// port of one of its `services`. Each instance gets that port, or the
    /// next free one, at `run`, and keeps it (`commands::run::ports`).
    #[serde(rename = "port-env")]
    pub port_env: Option<BTreeMap<String, EnvPort>>,
    /// The container runtime an instance is created on, or, with
    /// `isolation = "none"`, its `services`; says nothing about safety. Unset: `DEVSANDBOX_RUNTIME`, else the host's default. A host
    /// without it refuses the `run`, and a `rebuild` moves the instance to it
    /// (`commands::run::pin`). In `config_hash`, so changing it is drift.
    pub runtime: Option<Runtime>,
    /// Ports the daemon forwards to the host while their owner runs
    /// (docs/architecture/daemon/forwards.md, _Configured forwards (`forwardPorts`)_). Host-side only, so
    /// excluded from `config_hash`.
    pub forward_ports: Option<Vec<ForwardPort>>,
    pub mounts: Option<Vec<Mount>>,
    pub container_user: Option<String>,
    pub remote_user: Option<String>,
    /// Who you are inside: `host` adopts the image's user at the host
    /// uid/gid, `image` takes users literally. Read through [`Self::identity`]; changes how the container
    /// is created, so it stays in `config_hash`.
    pub identity: Option<Identity>,
    /// devcontainer's knob, read as a hint for [`Self::identity`]: `false`
    /// means `identity = "image"`. Hashed like `identity`.
    #[serde(rename = "updateRemoteUserUID")]
    pub update_remote_user_uid: Option<bool>,
    /// Let unprivileged processes create user namespaces (what a browser's
    /// sandbox needs): on docker, `run` passes devsandbox's seccomp profile
    /// (`runtime::seccomp`). Read through [`Self::userns`]; changes create
    /// args, so it stays in `config_hash`.
    pub userns: Option<bool>,
    pub init: Option<bool>,

    pub name: Option<Value>,
    pub app_port: Option<Value>,
    pub ports_attributes: Option<Value>,
    pub other_ports_attributes: Option<Value>,
    pub run_args: Option<Value>,
    pub workspace_mount: Option<Value>,
    pub override_feature_install_order: Option<Value>,
    pub user_env_probe: Option<Value>,
    pub override_command: Option<Value>,
    pub shutdown_action: Option<Value>,
    pub cap_add: Option<Value>,
    pub security_opt: Option<Value>,
    /// devcontainer `hostRequirements`: `gpu` decides the run's GPU flags
    /// (`commands::run::gpu_decision`); every other set key is
    /// [`Self::ignored`].
    pub host_requirements: Option<HostRequirements>,
    pub wait_for: Option<Value>,
    pub secrets: Option<Value>,
}

/// `autostart` mode: `false` / `true` / `"runtime"`. `Runtime` also gets the
/// devsandbox-driven pass; on backends with restart policies its containers
/// additionally carry `--restart unless-stopped` (`commands::autostart`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Autostart {
    #[default]
    Off,
    /// The first devsandbox process after a boot starts the instances.
    Devsandbox,
    /// The container runtime restarts the containers on boot.
    Runtime,
}

/// `checkout`: what a sandbox's folder binds, the checkout or a clone of it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Checkout {
    /// The checkout itself, read-write, `.git` included.
    #[default]
    Bind,
    /// A clone of the checkout, seeded once and kept until you delete it.
    Clone,
}

/// `isolation`: the boundary around a sandbox's container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Isolation {
    /// No container at all: straight on the host, as its user. No boundary, so
    /// it is only taken from the sandbox itself, never from what it extends.
    None,
    /// A userspace kernel per container (gVisor's `runsc`), on docker or rootless podman.
    Gvisor,
    /// A VM per sandbox. Not built: refused at resolve.
    Vm,
}

impl Isolation {
    pub fn as_str(self) -> &'static str {
        match self {
            Isolation::None => "none",
            Isolation::Gvisor => "gvisor",
            Isolation::Vm => "vm",
        }
    }

    pub fn unsupported(self) -> anyhow::Error {
        anyhow!("`isolation = \"{}\"`: {}", self.as_str(), crate::NOT_SUPPORTED_YET)
    }
}

/// `placement`: where a placed `run` may put the sandbox. Only `"home"`
/// (the host whose config names it) exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Placement {
    Home,
}

/// `[sandbox.<name>.access.<kind>]`. Arrays concatenate under `extends`
/// (deduplicated at resolve), so a template's scopes reach every sandbox
/// extending it and a sandbox can only add to them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Access {
    /// Scopes allowed outright.
    #[serde(default)]
    pub scopes: Vec<String>,
    /// Scopes held for an answer instead of denied.
    #[serde(default)]
    pub ask: Vec<String>,
    /// The home's credential to take (`sentry-work`) instead of picking one
    /// by profile, within its `profiles` grant: on a profile it neither
    /// grants nor holds a secret for, the claim has no credential.
    pub credential: Option<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub branches: Vec<String>,
    /// Narrows the credential's `orgs`, for a claim with an org fence.
    #[serde(default)]
    pub orgs: Vec<String>,
    /// The token kind to take the credential as (`user` | `app`), within
    /// what the home offers (`credentials::tokens::pick`).
    #[serde(rename = "as")]
    pub as_: Option<String>,
    /// For a native claim's kind only: `false` keeps devsandbox's own wiring
    /// of it off; `true` wires it past the conditions under which `run`
    /// would skip it for changing the sandbox's own proxy or CA settings.
    /// Changes the container, so it alone of `access` is in `config_hash`.
    /// With `isolation = "none"` it takes `github` and `anthropic` instead:
    /// `false` keeps the user's own login in the sandbox's `exec`.
    pub enabled: Option<bool>,
}

/// One `ssh-keys` entry: `{ key, destinations, signing-only }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "RawSshKey")]
pub struct SshKey {
    pub key: KeyRef,
    /// `None`: any host, GitHub over ssh included. Hosts as `known_hosts`
    /// names them (`host`, `[host]:port`).
    pub destinations: Option<Vec<String>>,
    pub signing_only: bool,
}

/// How an `ssh-keys` entry names an agent key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyRef {
    /// `SHA256:<base64>` as `ssh-add -l` prints it; holds the base64.
    Fingerprint(String),
    /// The key blob of a public key line (`ssh-ed25519 AAAA… comment`).
    Blob(Vec<u8>),
}

impl KeyRef {
    pub fn matches(&self, blob: &[u8]) -> bool {
        match self {
            KeyRef::Blob(b) => b == blob,
            KeyRef::Fingerprint(fp) => *fp == fingerprint_b64(blob),
        }
    }
}

pub fn fingerprint_b64(blob: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let full = crate::broker::redact::base64(&Sha256::digest(blob));
    String::from_utf8_lossy(&full).trim_end_matches('=').to_string()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSshKey {
    key: String,
    destinations: Option<Vec<String>>,
    #[serde(default, rename = "signing-only")]
    signing_only: bool,
}

impl TryFrom<RawSshKey> for SshKey {
    type Error = String;

    fn try_from(raw: RawSshKey) -> Result<SshKey, String> {
        let key = parse_key_ref(raw.key.trim())?;
        match &raw.destinations {
            Some(_) if raw.signing_only => {
                return Err("`ssh-keys`: a `signing-only` key logs in nowhere, so it takes no `destinations`".into());
            }
            Some(d) if d.is_empty() => {
                return Err("`ssh-keys`: `destinations` is empty: name hosts, or leave it out for every host".into());
            }
            Some(d) if d.iter().any(|h| h.is_empty() || h.contains(char::is_whitespace) || h.starts_with('-')) => {
                return Err("`ssh-keys`: a destination is a host as `known_hosts` names it (`host`, `[host]:port`)".into());
            }
            _ => {}
        }
        Ok(SshKey { key, destinations: raw.destinations, signing_only: raw.signing_only })
    }
}

fn parse_key_ref(s: &str) -> Result<KeyRef, String> {
    if let Some(fp) = s.strip_prefix("SHA256:") {
        let padded = format!("{fp}{}", "=".repeat((4 - fp.len() % 4) % 4));
        return match crate::broker::redact::base64_decode(padded.as_bytes()) {
            Some(digest) if digest.len() == 32 => Ok(KeyRef::Fingerprint(fp.to_string())),
            _ => Err(format!("`ssh-keys`: `{s}` isn't a SHA256 fingerprint as `ssh-add -l` prints it")),
        };
    }
    let mut words = s.split_whitespace();
    let (Some(kind), Some(b64)) = (words.next(), words.next()) else {
        return Err(format!("`ssh-keys`: `{s}` is neither a `SHA256:` fingerprint nor a public key line"));
    };
    let blob = crate::broker::redact::base64_decode(b64.as_bytes())
        .ok_or_else(|| format!("`ssh-keys`: the public key line for `{kind}` has bad base64"))?;
    let named = blob.get(..4).map(|n| u32::from_be_bytes([n[0], n[1], n[2], n[3]]) as usize);
    if named.and_then(|n| blob.get(4..4 + n)) != Some(kind.as_bytes()) {
        return Err(format!("`ssh-keys`: the public key line's blob isn't a `{kind}` key"));
    }
    Ok(KeyRef::Blob(blob))
}

/// `dispatcher = { spawn = [...], max-instances = N }`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dispatcher {
    /// Sandboxes of this config root the dispatcher may instantiate;
    /// [`Dispatcher::ANY`] allows every one.
    #[serde(default)]
    pub spawn: Vec<String>,
    /// Cap on the dispatcher's children (all recorded ones, stopped included);
    /// unset = [`Dispatcher::DEFAULT_MAX_INSTANCES`] (see [`Dispatcher::cap`]).
    #[serde(rename = "max-instances")]
    pub max_instances: Option<u32>,
}

impl Dispatcher {
    pub const ANY: &'static str = "*";

    pub const DEFAULT_MAX_INSTANCES: u32 = 10;

    pub fn cap(&self) -> u32 {
        self.max_instances.unwrap_or(Self::DEFAULT_MAX_INSTANCES)
    }

    pub fn may_spawn(&self, sandbox: &str) -> bool {
        self.spawn.iter().any(|s| s == Self::ANY || s == sandbox)
    }
}

/// A `folders` value: `"<host dir>"` or `{ path = "<host dir>", worktree = … }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    untagged,
    expecting = "a host dir string or { path = \"…\", worktree = \"auto\" | \"always\" | \"never\", checkout = \"bind\" | \"clone\" }"
)]
pub enum FolderEntry {
    Path(String),
    Table(FolderTable),
}

/// Table form of a [`FolderEntry`]. A separate struct because
/// `deny_unknown_fields` is a container attribute, so typos like `wroktree`
/// error instead of silently defaulting the mode.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FolderTable {
    pub path: String,
    #[serde(default)]
    pub worktree: Option<FolderWorktree>,
    /// This entry's checkout's `git-guard`, over the sandbox's. Excluded
    /// from `config_hash`.
    #[serde(default, rename = "git-guard")]
    pub git_guard: Option<bool>,
    /// This entry's `checkout`, over the sandbox's. Hashed.
    #[serde(default)]
    pub checkout: Option<Checkout>,
}

/// When a `folders` entry gets its own git worktree (docs/architecture/instances/worktrees.md).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FolderWorktree {
    /// Worktree only when the checkout is owned or directly mounted elsewhere.
    #[default]
    Auto,
    /// Always a worktree; the folder must be a git repo root.
    Always,
    /// Always the live host dir.
    Never,
}

impl FolderEntry {
    pub fn path(&self) -> &str {
        match self {
            Self::Path(path) => path,
            Self::Table(table) => &table.path,
        }
    }

    pub fn worktree_mode(&self) -> FolderWorktree {
        match self {
            Self::Path(_) => FolderWorktree::Auto,
            Self::Table(table) => table.worktree.unwrap_or_default(),
        }
    }

    pub fn git_guard(&self) -> Option<bool> {
        match self {
            Self::Path(_) => None,
            Self::Table(table) => table.git_guard,
        }
    }

    pub fn checkout(&self, sandbox: Option<Checkout>) -> Checkout {
        let own = match self {
            Self::Path(_) => None,
            Self::Table(table) => table.checkout,
        };
        own.or(sandbox).unwrap_or_default()
    }
}

/// devcontainer `hostRequirements`, on a sandbox or (a devsandbox extension)
/// a `[services.*]` table. Spelled as the spec spells it.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostRequirements {
    pub gpu: Option<GpuRequirement>,
    pub cpus: Option<Value>,
    pub memory: Option<Value>,
    pub storage: Option<Value>,
}

/// `hostRequirements.gpu`: `true` | `false` | `"optional"` |
/// `{ cores, memory }` (the table form counts as required).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuRequirement {
    /// `false`: no GPU asked for.
    No,
    Required,
    Optional,
    /// The spec's minimums; parsed, not enforced.
    Min { cores: Option<u64>, memory: Option<String> },
}

/// What a sandbox or service needs of a GPU, from [`HostRequirements::gpu_need`].
/// Serde is the `fleet.place` wire's (`"required"` | `"optional"`); the
/// config parses [`GpuRequirement`] instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuNeed {
    Required,
    Optional,
}

impl HostRequirements {
    pub fn gpu_need(&self) -> Option<GpuNeed> {
        match self.gpu.as_ref()? {
            GpuRequirement::No => None,
            GpuRequirement::Required | GpuRequirement::Min { .. } => Some(GpuNeed::Required),
            GpuRequirement::Optional => Some(GpuNeed::Optional),
        }
    }

    fn set_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(GpuRequirement::Min { cores, memory }) = &self.gpu {
            if cores.is_some() {
                out.push("hostRequirements.gpu.cores".to_string());
            }
            if memory.is_some() {
                out.push("hostRequirements.gpu.memory".into());
            }
        }
        for (set, name) in [
            (self.cpus.is_some(), "cpus"),
            (self.memory.is_some(), "memory"),
            (self.storage.is_some(), "storage"),
        ] {
            if set {
                out.push(format!("hostRequirements.{name}"));
            }
        }
        out
    }
}

impl<'de> Deserialize<'de> for GpuRequirement {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Min {
            cores: Option<u64>,
            memory: Option<String>,
        }
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = GpuRequirement;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("`true`, `false`, `\"optional\"` or `{ cores = …, memory = \"…\" }`")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<GpuRequirement, E> {
                Ok(if v { GpuRequirement::Required } else { GpuRequirement::No })
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<GpuRequirement, E> {
                match v {
                    "optional" => Ok(GpuRequirement::Optional),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
                }
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> std::result::Result<GpuRequirement, A::Error> {
                let Min { cores, memory } =
                    Min::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(GpuRequirement::Min { cores, memory })
            }
        }
        de.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for Autostart {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = Autostart;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("`true`, `false` or `\"runtime\"`")
            }
            fn visit_bool<E: serde::de::Error>(self, v: bool) -> std::result::Result<Autostart, E> {
                Ok(if v { Autostart::Devsandbox } else { Autostart::Off })
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Autostart, E> {
                match v {
                    "runtime" => Ok(Autostart::Runtime),
                    _ => Err(E::invalid_value(serde::de::Unexpected::Str(v), &self)),
                }
            }
        }
        de.deserialize_any(V)
    }
}

impl SandboxProperties {
    pub fn caches(&self) -> Vec<(&str, CacheScope)> {
        let mut out: Vec<(&str, CacheScope)> = Vec::new();
        for entry in self.caches.iter().flatten() {
            out.retain(|(name, _)| *name != entry.name());
            out.push((entry.name(), entry.scope()));
        }
        out
    }

    pub fn cache_hosts(&self) -> Vec<String> {
        let hosts: std::collections::BTreeSet<&str> =
            self.caches().into_iter().flat_map(|(name, _)| cache_hosts(name).iter().copied()).collect();
        hosts.into_iter().map(str::to_string).collect()
    }

    pub fn identity(&self) -> Identity {
        match (self.identity, self.update_remote_user_uid) {
            (Some(identity), _) => identity,
            (None, Some(false)) => Identity::Image,
            (None, _) => Identity::Host,
        }
    }

    pub fn userns(&self) -> bool {
        self.userns != Some(false)
    }

    fn needing_a_container(&self) -> Vec<&'static str> {
        let SandboxProperties {
            folder: _,
            worktree_branch: _,
            worktree_base: _,
            worktree_include: _,
            worktree_link: _,
            placement: _,
            profiles: _,
            checkout: _,
            container_env: _,
            remote_env: _,
            initialize_command: _,
            on_create_command: _,
            update_content_command: _,
            post_create_command: _,
            post_start_command: _,
            post_attach_command: _,
            isolation: _,
            os_sandbox: _,
            os_sandbox_write: _,
            port_env: _,
            runtime: _,
            name: _,
            services: _,
            caches,
            persist_shell_history,
            shell_rc,
            folders,
            autostart,
            dispatcher,
            inbox,
            access: _,
            ssh_keys,
            git_guard,
            image,
            build,
            workspace_folder,
            customizations,
            features,
            privileged,
            forward_ports,
            mounts,
            container_user,
            remote_user,
            identity,
            update_remote_user_uid,
            userns,
            init,
            app_port,
            ports_attributes,
            other_ports_attributes,
            run_args,
            workspace_mount,
            override_feature_install_order,
            user_env_probe,
            override_command,
            shutdown_action,
            cap_add,
            security_opt,
            host_requirements,
            wait_for,
            secrets,
        } = self;
        [
            ("image", image.is_some()),
            ("build", build.is_some()),
            ("features", features.is_some()),
            ("mounts", mounts.is_some()),
            ("caches", caches.is_some()),
            ("folders", folders.is_some()),
            ("workspaceFolder", workspace_folder.is_some()),
            ("forwardPorts", forward_ports.is_some()),
            ("persist-shell-history", persist_shell_history.is_some()),
            ("shell-rc", shell_rc.is_some()),
            ("autostart", autostart.is_some()),
            ("dispatcher", dispatcher.is_some()),
            ("inbox", inbox.is_some()),
            ("ssh-keys", ssh_keys.is_some()),
            ("git-guard", git_guard.is_some()),
            ("customizations", customizations.is_some()),
            ("privileged", privileged.is_some()),
            ("containerUser", container_user.is_some()),
            ("remoteUser", remote_user.is_some()),
            ("identity", identity.is_some()),
            ("updateRemoteUserUID", update_remote_user_uid.is_some()),
            ("userns", userns.is_some()),
            ("init", init.is_some()),
            ("appPort", app_port.is_some()),
            ("portsAttributes", ports_attributes.is_some()),
            ("otherPortsAttributes", other_ports_attributes.is_some()),
            ("runArgs", run_args.is_some()),
            ("workspaceMount", workspace_mount.is_some()),
            ("overrideFeatureInstallOrder", override_feature_install_order.is_some()),
            ("userEnvProbe", user_env_probe.is_some()),
            ("overrideCommand", override_command.is_some()),
            ("shutdownAction", shutdown_action.is_some()),
            ("capAdd", cap_add.is_some()),
            ("securityOpt", security_opt.is_some()),
            ("hostRequirements", host_requirements.is_some()),
            ("waitFor", wait_for.is_some()),
            ("secrets", secrets.is_some()),
        ]
        .into_iter()
        .filter_map(|(key, set)| set.then_some(key))
        .collect()
    }

    pub fn ignored(&self) -> Vec<String> {
        let mut out = Vec::new();
        macro_rules! flag {
            ($($field:ident => $name:literal),* $(,)?) => {
                $(if self.$field.is_some() { out.push($name.to_string()); })*
            };
        }
        flag!(
            name => "name",
            app_port => "appPort",
            ports_attributes => "portsAttributes",
            other_ports_attributes => "otherPortsAttributes",
            run_args => "runArgs",
            workspace_mount => "workspaceMount",
            override_feature_install_order => "overrideFeatureInstallOrder",
            user_env_probe => "userEnvProbe",
            override_command => "overrideCommand",
            shutdown_action => "shutdownAction",
            cap_add => "capAdd",
            security_opt => "securityOpt",
            wait_for => "waitFor",
            secrets => "secrets",
        );
        if let Some(host) = &self.host_requirements {
            out.extend(host.set_keys());
        }
        if let Some(customizations) = &self.customizations {
            if let Some(vscode) = &customizations.vscode {
                if vscode.settings.is_some() {
                    out.push("customizations.vscode.settings".into());
                }
                for key in vscode.other.keys() {
                    out.push(format!("customizations.vscode.{key}"));
                }
            }
            for tool in customizations.other.keys() {
                out.push(format!("customizations.{tool}"));
            }
        }
        out
    }

    pub fn vscode_extensions(&self) -> Option<&[String]> {
        self.customizations
            .as_ref()?
            .vscode
            .as_ref()?
            .extensions
            .as_deref()
    }
}

/// A `forwardPorts` entry, `[host:][service:]port`: `3000`, `"8080:3000"`,
/// `"db:5432"` (the devcontainer form for a service port), `"15432:db:5432"`.
/// A leading number is always the host port; the host port forms are a
/// devsandbox extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardPort {
    /// Host port to start the search from; the target port when unset.
    pub host: Option<u16>,
    /// Service whose port is forwarded; the instance's own port when unset.
    pub service: Option<String>,
    pub port: u16,
}

impl ForwardPort {
    pub fn parse(entry: &str) -> std::result::Result<ForwardPort, String> {
        let port = |s: &str| match s.parse::<u16>() {
            Ok(0) | Err(_) => Err(format!("forwardPorts entry `{entry}`: `{s}` is not a port number")),
            Ok(p) => Ok(p),
        };
        let service = |s: &str| {
            if s.is_empty() || s.parse::<u16>().is_ok() {
                Err(format!("forwardPorts entry `{entry}`: `{s}` is not a service name"))
            } else {
                Ok(s.to_string())
            }
        };
        match entry.split(':').collect::<Vec<_>>()[..] {
            [p] => Ok(ForwardPort { host: None, service: None, port: port(p)? }),
            [a, p] if a.parse::<u16>().is_ok() => Ok(ForwardPort { host: Some(port(a)?), service: None, port: port(p)? }),
            [s, p] => Ok(ForwardPort { host: None, service: Some(service(s)?), port: port(p)? }),
            [h, s, p] => Ok(ForwardPort { host: Some(port(h)?), service: Some(service(s)?), port: port(p)? }),
            _ => Err(format!("forwardPorts entry `{entry}`: expected `[host:][service:]port`")),
        }
    }

    pub fn key(&self) -> String {
        let mut key = String::new();
        if let Some(host) = self.host {
            key.push_str(&format!("{host}:"));
        }
        if let Some(service) = &self.service {
            key.push_str(&format!("{service}:"));
        }
        key.push_str(&self.port.to_string());
        key
    }

    pub fn base(&self) -> u16 {
        self.host.unwrap_or(self.port)
    }
}

impl<'de> Deserialize<'de> for ForwardPort {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = ForwardPort;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a port number or a `[host:][service:]port` string")
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<ForwardPort, E> {
                ForwardPort::parse(&v.to_string()).map_err(E::custom)
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<ForwardPort, E> {
                ForwardPort::parse(&v.to_string()).map_err(E::custom)
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<ForwardPort, E> {
                ForwardPort::parse(v).map_err(E::custom)
            }
        }
        de.deserialize_any(V)
    }
}

/// A `port-env` value: a port of the instance's own, `3000`, or one of a
/// service's, `"db:5432"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvPort {
    /// Service that listens on the port; the instance itself when unset.
    pub service: Option<String>,
    /// The preferred port on this host, and, for a service, the one in its
    /// container.
    pub port: u16,
}

impl EnvPort {
    fn parse(value: &Value) -> Option<EnvPort> {
        let port = |n: i64| u16::try_from(n).ok().filter(|p| *p != 0);
        match value {
            Value::Integer(n) => Some(EnvPort { service: None, port: port(*n)? }),
            Value::String(s) => {
                let (service, n) = s.split_once(':')?;
                let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
                (!service.is_empty() && digits).then_some(())?;
                Some(EnvPort { service: Some(service.to_string()), port: port(n.parse().ok()?)? })
            }
            _ => None,
        }
    }
}

const ENV_PORT_FORMS: &str = "a port is a number from 1 to 65535, or for a port of a service, `\"<service>:<port>\"`";

impl<'de> Deserialize<'de> for EnvPort {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> std::result::Result<Self, D::Error> {
        EnvPort::parse(&Value::deserialize(de)?).ok_or_else(|| serde::de::Error::custom(ENV_PORT_FORMS))
    }
}

/// Options for a single `features` entry: an options table, a bare string
/// (devcontainer shorthand for the `version` option), or a bool (`true` = no
/// options).
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum FeatureOptions {
    Options(BTreeMap<String, Value>),
    Version(String),
    Enabled(bool),
}

/// A `mounts` entry: the docker `--mount` shorthand string
/// (`source=…,target=…,type=bind`) or the devcontainer object form.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Mount {
    Shorthand(String),
    Object(MountObject),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct MountObject {
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub source: Option<String>,
    pub target: String,
    pub readonly: Option<bool>,
    /// `"file"` or `"dir"`: what `run` creates for a missing bind source,
    /// instead of guessing from the source template's basename. Bind mounts
    /// only; never passed to the runtime. Shorthand: `source-kind=file|dir`.
    pub source_kind: Option<String>,
}

#[derive(Clone, Copy)]
pub struct MountContext<'a> {
    pub config_dir: &'a str,
    pub workspace_folder: &'a str,
    pub workspace_folder_basename: &'a str,
    pub shared_volumes: &'a str,
    pub instance: &'a str,
    pub container_env: Option<&'a ContainerEnv>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerEnv {
    pub sandbox: BTreeMap<String, String>,
    pub image: Vec<(String, String)>,
    pub home: String,
}

impl ContainerEnv {
    fn get(&self, name: &str) -> Option<String> {
        match self.sandbox.get(name) {
            Some(v) => Some(v.clone()),
            None => self.from_image(name),
        }
    }

    fn from_image(&self, name: &str) -> Option<String> {
        match self.image.iter().rev().find(|(k, _)| k == name) {
            Some((_, v)) => Some(v.clone()),
            None if name == "HOME" => Some(self.home.clone()),
            None => None,
        }
    }

    pub fn resolve(
        sandbox_env: Option<&BTreeMap<String, String>>,
        image: Vec<(String, String)>,
        home: String,
        ctx: &MountContext,
    ) -> ContainerEnv {
        let mut env = ContainerEnv { sandbox: BTreeMap::new(), image, home };
        let image_only = MountContext { container_env: Some(&env), ..*ctx };
        let resolved = sandbox_env
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), substitute(value, &image_only)))
            .collect();
        env.sandbox = resolved;
        env
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedMount {
    pub kind: String,
    pub source: Option<String>,
    pub target: String,
    pub readonly: bool,
    pub per_instance: bool,
    pub instance_source: bool,
    pub source_is_file: bool,
}

pub(crate) const INSTANCE_VARS: [&str; 2] = ["${instance}", "${devcontainerId}"];

impl Mount {
    pub fn resolve(&self, ctx: &MountContext) -> Result<ResolvedMount> {
        let ((kind, source, target, readonly), source_kind) = match self {
            Mount::Shorthand(s) => parse_shorthand_with_source_kind(s)?,
            Mount::Object(o) => (
                (o.kind.clone(), o.source.clone(), o.target.clone(), o.readonly.unwrap_or(false)),
                o.source_kind.as_deref().map(parse_source_kind).transpose()?,
            ),
        };
        let kind = kind.unwrap_or_else(|| "bind".to_string());
        if source_kind.is_some() && kind != "bind" {
            bail!("mount to `{target}`: a source kind applies to bind mounts only, not `{kind}`");
        }
        let source_is_file =
            source_kind.unwrap_or_else(|| source.as_deref().is_some_and(template_names_file));
        let instance_source = source
            .as_deref()
            .is_some_and(|s| INSTANCE_VARS.iter().any(|v| s.contains(v)));
        let per_instance = kind == "volume" && instance_source;
        let source = source.map(|s| substitute(&s, ctx));
        let target = substitute(&target, ctx);
        if kind == "bind" && source.is_none() {
            bail!("bind mount to `{target}` is missing a source");
        }
        Ok(ResolvedMount {
            kind,
            source,
            target,
            readonly,
            per_instance,
            instance_source,
            source_is_file,
        })
    }
}

fn parse_source_kind(value: &str) -> Result<bool> {
    match value {
        "file" => Ok(true),
        "dir" => Ok(false),
        other => bail!("unknown mount source kind `{other}`; expected `file` or `dir`"),
    }
}

fn template_names_file(template: &str) -> bool {
    let mut literal = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("${") {
        literal.push_str(&rest[..start]);
        match rest[start..].find('}') {
            Some(end) => {
                literal.push('v');
                rest = &rest[start + end + 1..];
            }
            None => {
                literal.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    literal.push_str(rest);
    if literal.ends_with('/') {
        return false;
    }
    Path::new(&literal)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.trim_start_matches('.').contains('.'))
}

impl ResolvedMount {
    pub fn to_arg(&self) -> String {
        let mut arg = format!("type={}", self.kind);
        if let Some(source) = &self.source {
            arg.push_str(&format!(",source={source}"));
        }
        arg.push_str(&format!(",target={}", self.target));
        if self.readonly {
            arg.push_str(",readonly");
        }
        arg
    }
}

pub(crate) type MountParts = (Option<String>, Option<String>, String, bool);

pub(crate) fn parse_shorthand(spec: &str) -> Result<MountParts> {
    parse_shorthand_with_source_kind(spec).map(|(parts, _)| parts)
}

pub(crate) fn parse_shorthand_with_source_kind(spec: &str) -> Result<(MountParts, Option<bool>)> {
    let (mut kind, mut source, mut target, mut readonly, mut source_kind) = (None, None, None, false, None);
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (key, value) = match part.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim().to_string())),
            None => (part, None),
        };
        match key {
            "type" => kind = value,
            "source" | "src" => source = value,
            "target" | "destination" | "dst" => target = value,
            "readonly" | "ro" => readonly = value.as_deref() != Some("false"),
            "source-kind" => {
                let value = value.with_context(|| format!("mount `{spec}`: `source-kind` needs a value"))?;
                source_kind = Some(parse_source_kind(&value)?);
            }
            "consistency" | "bind-propagation" => {}
            other => bail!("unknown mount field `{other}` in `{spec}`"),
        }
    }
    let target = target.with_context(|| format!("mount `{spec}` is missing a target"))?;
    Ok(((kind, source, target, readonly), source_kind))
}

pub const SUPPORTED_CACHES: &[&str] = &["pnpm", "cargo", "npm", "yarn", "go", "pip"];

pub fn known_cache(name: &str) -> Option<(&'static str, &'static str, &'static [&'static str])> {
    Some(match name {
        "pnpm" => (
            "pnpm-store",
            "/var/cache/devsandbox/pnpm-store",
            &["npm_config_store_dir", "pnpm_config_store_dir"],
        ),
        "cargo" => ("cargo", "/var/cache/devsandbox/cargo", &["CARGO_HOME"]),
        "npm" => ("npm", "/var/cache/devsandbox/npm", &["npm_config_cache"]),
        "yarn" => ("yarn", "/var/cache/devsandbox/yarn", &["YARN_CACHE_FOLDER"]),
        "go" => ("go-mod", "/var/cache/devsandbox/go-mod", &["GOMODCACHE"]),
        "pip" => ("pip", "/var/cache/devsandbox/pip", &["PIP_CACHE_DIR"]),
        _ => return None,
    })
}

pub fn cache_hosts(name: &str) -> &'static [&'static str] {
    match name {
        "pnpm" | "npm" => &["registry.npmjs.org"],
        "yarn" => &["registry.npmjs.org", "registry.yarnpkg.com"],
        "cargo" => &["index.crates.io", "static.crates.io"],
        _ => &[],
    }
}

pub fn substitute(input: &str, ctx: &MountContext) -> String {
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find('}') {
            Some(end) => {
                let expr = &after[..end];
                match resolve_var(expr, ctx) {
                    Some(value) => out.push_str(&value),
                    None => out.push_str(&rest[start..start + 2 + end + 1]),
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                return out;
            }
        }
    }
    out.push_str(rest);
    out
}

fn resolve_var(expr: &str, ctx: &MountContext) -> Option<String> {
    resolve_var_with(
        expr,
        ctx,
        |name| crate::worker_policy::local_env_allowed(Path::new(ctx.config_dir), name),
        |name| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned()),
    )
}

fn resolve_var_with(
    expr: &str,
    ctx: &MountContext,
    local_env_allowed: impl Fn(&str) -> bool,
    local_env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(rest) = expr.strip_prefix("localEnv:") {
        let (name, default) = env_name_and_default(rest);
        if !local_env_allowed(name) {
            return None;
        }
        return Some(local_env(name).unwrap_or_else(|| default.to_string()));
    }
    if let Some(rest) = expr.strip_prefix("containerEnv:") {
        let (name, default) = env_name_and_default(rest);
        return ctx.container_env.map(|env| env.get(name).unwrap_or_else(|| default.to_string()));
    }
    match expr {
        "configDir" => Some(ctx.config_dir.to_string()),
        "localWorkspaceFolder" => Some(ctx.workspace_folder.to_string()),
        "localWorkspaceFolderBasename" => Some(ctx.workspace_folder_basename.to_string()),
        "sharedVolumes" => Some(ctx.shared_volumes.to_string()),
        "instance" | "devcontainerId" => Some(ctx.instance.to_string()),
        _ => None,
    }
}

fn env_name_and_default(body: &str) -> (&str, &str) {
    body.split_once(':').unwrap_or((body, ""))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Build {
    pub dockerfile: Option<String>,
    pub context: Option<String>,
    pub args: Option<BTreeMap<String, String>>,
    pub target: Option<String>,
    pub cache_from: Option<StringOrList>,
    pub options: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct Customizations {
    pub vscode: Option<VscodeCustomizations>,
    #[serde(flatten)]
    pub other: Table,
}

#[derive(Debug, Deserialize)]
pub struct VscodeCustomizations {
    pub extensions: Option<Vec<String>>,
    pub settings: Option<Value>,
    #[serde(flatten)]
    pub other: Table,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StringOrList {
    One(String),
    Many(Vec<String>),
}

impl StringOrList {
    pub fn to_vec(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

/// devcontainer lifecycle command: a shell string, an argv array, or a named
/// map of either.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum LifecycleCommand {
    Simple(SimpleCommand),
    Parallel(BTreeMap<String, SimpleCommand>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum SimpleCommand {
    Shell(String),
    Args(Vec<String>),
}

impl SimpleCommand {
    fn argv(&self) -> Vec<String> {
        match self {
            Self::Shell(s) => vec!["sh".into(), "-c".into(), s.clone()],
            Self::Args(a) => a.clone(),
        }
    }
}

impl LifecycleCommand {
    pub fn commands(&self) -> Vec<Vec<String>> {
        match self {
            Self::Simple(c) => vec![c.argv()],
            Self::Parallel(map) => map.values().map(SimpleCommand::argv).collect(),
        }
    }
}

#[derive(Debug)]
pub struct ResolvedSandbox {
    pub name: String,
    pub properties: SandboxProperties,
    pub config_hash: String,
}

pub fn says_on_host(sandbox: &toml::Table) -> bool {
    sandbox.get("isolation").and_then(Value::as_str) == Some(Isolation::None.as_str())
}

impl ResolvedSandbox {
    pub fn folder(&self) -> Option<&str> {
        self.properties.folder.as_deref()
    }

    pub fn on_host(&self) -> bool {
        self.properties.isolation == Some(Isolation::None)
    }

    pub fn source(&self) -> String {
        if self.on_host() {
            return "this host, no container".into();
        }
        if let Some(image) = &self.properties.image {
            return format!("image {image}");
        }
        if let Some(dockerfile) = self
            .properties
            .build
            .as_ref()
            .and_then(|b| b.dockerfile.as_deref())
        {
            return format!("dockerfile {dockerfile}");
        }
        "?".into()
    }
}

/// A `caches` value: `"<name>"` (per instance) or `{ name = "…", scope = … }`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "a cache name or { name = \"…\", scope = \"instance\" | \"global\" }")]
pub enum CacheEntry {
    Name(String),
    Table(CacheTable),
}

/// Table form of a [`CacheEntry`], separate for `deny_unknown_fields` (as
/// [`FolderTable`]).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheTable {
    pub name: String,
    #[serde(default)]
    pub scope: CacheScope,
}

/// Who shares a cache. `instance` (the default) gives each instance its own;
/// `global` is one dir for every sandbox of the config root that lists it
/// globally, any of which can plant code the others run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheScope {
    #[default]
    Instance,
    Global,
}

impl CacheEntry {
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Table(table) => &table.name,
        }
    }

    pub fn scope(&self) -> CacheScope {
        match self {
            Self::Name(_) => CacheScope::Instance,
            Self::Table(table) => table.scope,
        }
    }
}

/// How a service is shared. `isolated` (the default) gives every sandbox
/// instance its own container; `global` is a single container shared across the
/// whole config root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceScope {
    #[default]
    Isolated,
    Global,
}

/// A service definition (`[services.<name>]`). Backed by an `image` or a
/// `build`. Free-form beyond the fields devsandbox acts on; unknown keys are
/// rejected so typos surface.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    #[serde(default)]
    pub scope: ServiceScope,
    pub image: Option<String>,
    pub build: Option<Build>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub command: Option<StringOrList>,
    /// The sandbox key, on a service (a devsandbox extension); in the
    /// service's `config_hash` like every key. Only `gpu` is acted on
    /// (`commands::run::gpu_decision`); the other keys are ignored,
    /// unwarned.
    #[serde(default, rename = "hostRequirements")]
    pub host_requirements: Option<HostRequirements>,
}

#[derive(Debug)]
pub struct ResolvedService {
    pub name: String,
    pub spec: Service,
    pub config_hash: String,
}

impl Config {
    pub fn parse(contents: &str) -> Result<Self> {
        let config: Self = toml::from_str(contents).context("invalid config")?;
        config.validate()
    }

    fn validate(self) -> Result<Self> {
        for name in self.profiles.keys() {
            check_profile_name(name).context("invalid config")?;
        }
        for name in self.updates.keys() {
            crate::updates::check_name(name).context("invalid config: `updates`")?;
        }
        Ok(self)
    }

    pub fn parse_yaml(contents: &str) -> Result<Self> {
        let config: Option<Self> =
            serde_saphyr::from_str(contents).map_err(|e| anyhow!("{e}")).context("invalid config")?;
        config.unwrap_or_default().validate()
    }

    pub fn resolve_service(&self, name: &str) -> Result<ResolvedService> {
        let table = self
            .services
            .get(name)
            .with_context(|| format!("unknown service `{name}`"))?;
        let config_hash = config_hash(table);
        let spec: Service = table
            .clone()
            .try_into()
            .map_err(|e| anyhow!("service `{name}`: {e}"))?;
        match (&spec.image, &spec.build) {
            (Some(_), Some(_)) => bail!("service `{name}`: set only one of `image` or `build`"),
            (None, None) => bail!("service `{name}`: needs an `image` or a `build`"),
            _ => {}
        }
        Ok(ResolvedService {
            name: name.to_string(),
            spec,
            config_hash,
        })
    }

    fn check_service_ports(&self, sandbox: &SandboxProperties) -> Result<()> {
        let services = sandbox.services.as_deref().unwrap_or_default();
        for (var, EnvPort { service, port }) in sandbox.port_env.iter().flatten() {
            let Some(service) = service else { continue };
            let entry = format!("`{var} = \"{service}:{port}\"`");
            if !services.contains(service) {
                bail!("{entry} names `{service}`, which isn't in its `services`");
            }
            let spec = self.resolve_service(service).with_context(|| entry.clone())?.spec;
            if spec.scope == ServiceScope::Global && crate::commands::services::fixed_port(&spec.ports, *port).is_none() {
                bail!(
                    "{entry}: `{service}` is one container for every instance (`scope = \"global\"`), so its port on this \
                     host has to be fixed: write `ports = [\"127.0.0.1:{port}:{port}\"]` in `[services.{service}]`"
                );
            }
        }
        Ok(())
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = find(dir)?.unwrap_or_else(|| dir.join(CONFIG_FILE));
        let contents = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let parsed = match path.extension().and_then(|e| e.to_str()) {
            Some("yaml" | "yml") => Self::parse_yaml(&contents),
            _ => Self::parse(&contents),
        };
        parsed.with_context(|| format!("in {}", path.display()))
    }

    pub fn resolve_sandbox(&self, name: &str) -> Result<ResolvedSandbox> {
        let sandbox = self
            .sandboxes
            .get(name)
            .with_context(|| format!("unknown sandbox `{name}`"))?;

        let mut properties = self.resolve_extends(sandbox, &mut Vec::new())?;
        properties.remove("extends");

        let config_hash = sandbox_hash(&properties);
        check_port_env(&properties).with_context(|| format!("sandbox `{name}`"))?;
        let mut properties: SandboxProperties = properties
            .try_into()
            .map_err(|e| anyhow!("sandbox `{name}`: {e}"))?;
        if let Some(forwards) = &mut properties.forward_ports {
            let mut seen = std::collections::BTreeSet::new();
            forwards.retain(|f| seen.insert(f.key()));
            let services = properties.services.as_deref().unwrap_or_default();
            for f in forwards.iter() {
                if let Some(svc) = &f.service
                    && !services.contains(svc)
                {
                    bail!("sandbox `{name}`: forwardPorts entry `{}` names `{svc}`, which isn't in its `services`", f.key());
                }
            }
        }
        self.check_service_ports(&properties).with_context(|| format!("sandbox `{name}`: `port-env`"))?;
        if let Some(profiles) = &mut properties.profiles {
            let mut seen = std::collections::BTreeSet::new();
            profiles.retain(|p| seen.insert(p.clone()));
            if let Some(p) = profiles.iter().find(|p| !self.profiles.contains_key(*p)) {
                bail!("sandbox `{name}`: profile `{p}` in `profiles` isn't declared (no [profiles.{p}])");
            }
        }
        if let Some(runtime) = properties.runtime {
            let key = format!("`runtime = \"{}\"`", runtime.key());
            match (properties.isolation, crate::runtime::gvisor::never_on(runtime)) {
                (Some(Isolation::None), _) if properties.services.as_ref().is_none_or(Vec::is_empty) => bail!(
                    "sandbox `{name}`: `isolation = \"none\"` runs no container, so {key} can't go with it unless it has \
                     `services`; drop one of the two"
                ),
                (Some(Isolation::Gvisor), Some(why)) => {
                    bail!("sandbox `{name}`: `isolation = \"gvisor\"` can't go with {key}: {why}")
                }
                _ => {}
            }
        }
        match properties.isolation {
            Some(Isolation::None) => {
                let own = |key: &str| sandbox.get(key).is_some();
                if !says_on_host(sandbox) {
                    bail!(
                        "sandbox `{name}`: `isolation = \"none\"` comes from what it extends, and it takes the \
                         container away: write it on `[sandbox.{name}]` itself"
                    );
                }
                let refused: Vec<String> = properties
                    .needing_a_container()
                    .into_iter()
                    .map(|key| if own(key) { format!("`{key}`") } else { format!("`{key}` (from what it extends)") })
                    .collect();
                if !refused.is_empty() {
                    let has_its_own = properties.caches.is_some() && properties.os_sandbox != Some(false);
                    let hint = if has_its_own { ". Installs there already have a cache of the instance's own: drop `caches`" } else { "" };
                    bail!("sandbox `{name}`: `isolation = \"none\"` runs no container, so {} can't go with it{hint}", refused.join(", "));
                }
            }
            Some(Isolation::Vm) => bail!("sandbox `{name}`: {}", Isolation::Vm.unsupported()),
            Some(Isolation::Gvisor) if properties.privileged == Some(true) => bail!(
                "sandbox `{name}`: `privileged = true` can't go with `isolation = \"gvisor\"`: a privileged container \
                 is given the host's devices; drop one of the two"
            ),
            Some(Isolation::Gvisor) | None => {}
        }
        let on_host = properties.isolation == Some(Isolation::None);
        let os_keys = [("os-sandbox", properties.os_sandbox.is_some()), ("os-sandbox-write", properties.os_sandbox_write.is_some())];
        if let Some((key, _)) = os_keys.iter().find(|(_, set)| *set && !on_host) {
            bail!("sandbox `{name}`: `{key}` only goes with `isolation = \"none\"`: a container has its own boundary");
        }
        if properties.os_sandbox == Some(false) && sandbox.get("os-sandbox").is_none() {
            bail!(
                "sandbox `{name}`: `os-sandbox = false` comes from what it extends, and it takes the OS's sandbox away: \
                 write it on `[sandbox.{name}]` itself"
            );
        }
        for (kind, access) in properties.access.iter_mut().flatten() {
            let key = crate::credentials::toml_key(kind);
            let wired_here = on_host && crate::credentials::ON_HOST_KINDS.contains(&kind.as_str());
            if on_host && !wired_here {
                let [others @ .., last] = &crate::credentials::ON_HOST_KINDS.map(|k| format!("`{k}`"));
                bail!(
                    "sandbox `{name}`: `access.{key}`: with `isolation = \"none\"` devsandbox gives a sandbox its {} and {last} \
                     logins only",
                    others.join(", ")
                );
            }
            crate::credentials::claim::check_kind(kind).with_context(|| format!("sandbox `{name}`: `access.{key}`"))?;
            if let Some(c) = &access.credential {
                if let Some((n, p)) = c.split_once('@') {
                    bail!(
                        "sandbox `{name}`: `access.{key}.credential = \"{c}\"`: name the credential, `{n}`: the instance's \
                         profile picks its secret (`{c}` on profile `{p}`)"
                    );
                }
                crate::credentials::check_name(c).with_context(|| format!("sandbox `{name}`: `access.{key}.credential`"))?;
            }
            if let Some(a) = &access.as_ {
                crate::credentials::claim::TokenKind::parse(a).with_context(|| format!("sandbox `{name}`: `access.{key}.as`"))?;
            }
            if access.enabled.is_some() && !wired_here && !crate::credentials::builtin::native().any(|c| c.kind == *kind) {
                let natives: Vec<String> = crate::credentials::builtin::native().map(|c| format!("`{}`", c.kind)).collect();
                bail!("sandbox `{name}`: `access.{key}.enabled`: only devsandbox's native claims take it ({})", natives.join(", "));
            }
            for list in [&mut access.scopes, &mut access.ask, &mut access.repos, &mut access.branches, &mut access.orgs] {
                let mut seen = std::collections::BTreeSet::new();
                list.retain(|s| seen.insert(s.clone()));
            }
        }

        Ok(ResolvedSandbox {
            name: name.to_string(),
            properties,
            config_hash,
        })
    }

    pub fn pinned_runtimes(&self) -> BTreeSet<Runtime> {
        self.sandboxes.keys().filter_map(|name| self.resolve_sandbox(name).ok()?.properties.runtime).collect()
    }

    pub fn sandbox_table(&self, name: &str) -> Result<&Table> {
        self.sandboxes
            .get(name)
            .with_context(|| format!("unknown sandbox `{name}`"))
    }

    pub fn resolved_table(&self, name: &str) -> Result<(Table, String)> {
        let sandbox = self.sandbox_table(name)?;
        let mut properties = self.resolve_extends(sandbox, &mut Vec::new())?;
        properties.remove("extends");
        let hash = sandbox_hash(&properties);
        Ok((properties, hash))
    }

    #[cfg_attr(not(unix), allow(dead_code, reason = "only the dashboard and daemon (unix) use it"))]
    pub fn sandbox_text(&self, name: &str) -> SandboxText {
        let original = match self.sandbox_table(name) {
            Ok(t) => table_text(t),
            Err(e) => format!("{e:#}"),
        };
        let (resolved, hash) = match self.resolved_table(name) {
            Ok((t, hash)) => (table_text(&t), hash),
            Err(e) => (format!("{e:#}"), String::new()),
        };
        SandboxText { original, resolved, hash }
    }

    #[cfg_attr(not(unix), allow(dead_code, reason = "only the dashboard and daemon (unix) use it"))]
    pub fn service_text(&self, name: &str) -> Option<String> {
        self.services.get(name).map(table_text)
    }

    fn resolve_extends(&self, table: &Table, stack: &mut Vec<String>) -> Result<Table> {
        self.merge_extends(table, stack, &mut Vec::new())
    }

    pub fn extends_chain(&self, table: &Table) -> Result<Vec<String>> {
        let mut chain = Vec::new();
        self.merge_extends(table, &mut Vec::new(), &mut chain)?;
        Ok(chain)
    }

    fn merge_extends(&self, table: &Table, stack: &mut Vec<String>, chain: &mut Vec<String>) -> Result<Table> {
        let names = match table.get("extends") {
            None => Vec::new(),
            Some(Value::String(name)) => vec![name.clone()],
            Some(Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str().map(str::to_string).ok_or_else(|| {
                        anyhow!("`extends` array must contain template names (strings)")
                    })
                })
                .collect::<Result<Vec<_>>>()?,
            Some(other) => bail!(
                "`extends` must be a template name or an array of names, got {}",
                other.type_str()
            ),
        };

        let mut merged = Table::new();
        for name in names {
            if stack.contains(&name) {
                bail!("cyclic `extends`: {} -> {name}", stack.join(" -> "));
            }
            let template = self
                .templates
                .get(&name)
                .with_context(|| format!("extends unknown template `{name}`"))?;
            stack.push(name.clone());
            let resolved = self.merge_extends(template, stack, chain)?;
            stack.pop();
            chain.push(name);
            merged = deep_merge(merged, resolved);
        }

        let mut body = table.clone();
        body.remove("extends");
        Ok(deep_merge(merged, body))
    }

    pub fn allowed_profiles(&self, sandbox: &ResolvedSandbox) -> Vec<String> {
        match &sandbox.properties.profiles {
            Some(listed) => listed.clone(),
            None => self.profiles.keys().cloned().collect(),
        }
    }

    pub fn resolve_all(&self) -> Result<Vec<ResolvedSandbox>> {
        let all = self
            .sandboxes
            .keys()
            .map(|name| self.resolve_sandbox(name))
            .collect::<Result<Vec<_>>>()?;
        for sandbox in &all {
            self.validate_dispatcher(sandbox)?;
        }
        Ok(all)
    }

    pub fn validate_dispatcher(&self, sandbox: &ResolvedSandbox) -> Result<()> {
        let Some(dispatcher) = &sandbox.properties.dispatcher else {
            return Ok(());
        };
        for entry in &dispatcher.spawn {
            if entry != Dispatcher::ANY && !self.sandboxes.contains_key(entry) {
                bail!(
                    "sandbox `{}`: `dispatcher.spawn` names unknown sandbox `{entry}`",
                    sandbox.name
                );
            }
        }
        Ok(())
    }
}

pub fn short_hash(text: &str) -> String {
    fnv_hex(text.as_bytes())
}

fn fnv_hex(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

pub fn build_hash(dir: &Path, build: Option<&Build>) -> String {
    let Some(dockerfile) = build.and_then(|b| b.dockerfile.as_deref()) else {
        return String::new();
    };
    match std::fs::read(dir.join(dockerfile)) {
        Ok(bytes) => short_hash(&String::from_utf8_lossy(&bytes)),
        Err(_) => String::new(),
    }
}

pub const BUILD_HASH_LABEL: &str = "devsandbox.build_hash";
pub const BUILD_PARTS_LABEL: &str = "devsandbox.build_parts";
const DOCKERFILE_PART: &str = "dockerfile";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BuildInputs {
    pub hash: String,
    pub parts: BTreeMap<String, String>,
}

impl BuildInputs {
    pub fn labels(&self) -> [String; 2] {
        [
            format!("{BUILD_HASH_LABEL}={}", self.hash),
            format!("{BUILD_PARTS_LABEL}={}", encode_build_parts(&self.parts)),
        ]
    }
}

pub fn build_inputs(dir: &Path, build: Option<&Build>) -> BuildInputs {
    let hash = build_hash(dir, build);
    let mut parts = BTreeMap::new();
    if !hash.is_empty() {
        parts.insert(DOCKERFILE_PART.to_string(), hash.clone());
    }
    BuildInputs { hash, parts }
}

pub fn sandbox_build_inputs(dir: &Path, props: &SandboxProperties) -> BuildInputs {
    sandbox_build_inputs_in(dir, props, crate::features::cache_root().ok().as_deref())
}

fn sandbox_build_inputs_in(dir: &Path, props: &SandboxProperties, feature_cache: Option<&Path>) -> BuildInputs {
    let mut inputs = build_inputs(dir, props.build.as_ref());
    inputs.hash = sandbox_build_hash_in(dir, props, feature_cache);
    let features = crate::features::feature_fingerprints(dir, feature_cache, props.features.as_ref());
    inputs.parts.extend(features.into_iter().map(|(reference, bytes)| (reference, fnv_hex(&bytes))));
    inputs
}

pub fn encode_build_parts(parts: &BTreeMap<String, String>) -> String {
    let escape = |name: &str| name.replace('%', "%25").replace(';', "%3B").replace(',', "%2C");
    parts.iter().map(|(name, hash)| format!("{}={hash}", escape(name))).collect::<Vec<_>>().join(";")
}

pub fn decode_build_parts(label: &str) -> BTreeMap<String, String> {
    let unescape = |name: &str| name.replace("%2C", ",").replace("%3B", ";").replace("%25", "%");
    label
        .split(';')
        .filter_map(|entry| entry.rsplit_once('='))
        .map(|(name, hash)| (unescape(name), hash.to_string()))
        .collect()
}

fn sandbox_build_hash_in(dir: &Path, props: &SandboxProperties, feature_cache: Option<&Path>) -> String {
    let build = build_hash(dir, props.build.as_ref());
    let features = props.features.as_ref();
    let local = crate::features::local_features_fingerprint(dir, features);
    let oci = feature_cache.and_then(|cache| crate::features::oci_features_fingerprint(cache, features));
    if local.is_none() && oci.is_none() {
        return build;
    }
    let mut bytes = local.unwrap_or_default();
    if let Some(oci) = oci {
        bytes.extend_from_slice(b"oci\0");
        bytes.extend_from_slice(&oci);
    }
    bytes.extend_from_slice(build.as_bytes());
    fnv_hex(&bytes)
}

fn check_port_env(sandbox: &Table) -> Result<()> {
    let Some(entries) = sandbox.get("port-env") else { return Ok(()) };
    if !says_on_host(sandbox) {
        bail!(
            "`port-env` only goes with `isolation = \"none\"`: a container has ports of its own, and `forwardPorts` \
             forwards them to free ones on this host"
        );
    }
    let entries = entries.as_table().context("`port-env` is a table, such as `{ PORT = 3000 }`")?;
    for (name, port) in entries {
        if let Err(why) = crate::commands::run::ports::check_name(name) {
            bail!("`port-env`: `{name}` {why}");
        }
        if EnvPort::parse(port).is_none() {
            bail!("`port-env`: `{name} = {port}`: {ENV_PORT_FORMS}");
        }
        for key in ["containerEnv", "remoteEnv"] {
            if sandbox.get(key).and_then(|env| env.get(name)).is_some() {
                bail!("`port-env`: `{name}` is in `{key}` too: drop one of the two");
            }
        }
    }
    Ok(())
}

fn config_hash(table: &Table) -> String {
    short_hash(&toml::to_string(table).unwrap_or_default())
}

fn sandbox_hash(table: &Table) -> String {
    let mut table = table.clone();
    table.remove("autostart");
    table.remove("placement");
    table.remove("dispatcher");
    table.remove("inbox");
    table.remove("forwardPorts");
    table.remove("profiles");
    if let Some(enabled) = table.remove("access").as_ref().and_then(access_enabled) {
        table.insert("access".into(), enabled);
    }
    table.remove("ssh-keys");
    table.remove("git-guard");
    drop_checkout(&mut table, "bind");
    let checkout = table.get("checkout").and_then(toml::Value::as_str).unwrap_or("bind").to_string();
    if let Some(toml::Value::Table(folders)) = table.get_mut("folders") {
        normalize_folders(folders, &checkout);
    }
    config_hash(&table)
}

fn access_enabled(access: &toml::Value) -> Option<toml::Value> {
    let kept: Table = access
        .as_table()?
        .iter()
        .filter_map(|(kind, a)| {
            let enabled = a.get("enabled")?.clone();
            Some((kind.clone(), toml::Value::Table(Table::from_iter([("enabled".to_string(), enabled)]))))
        })
        .collect();
    (!kept.is_empty()).then_some(toml::Value::Table(kept))
}

fn normalize_folders(folders: &mut Table, sandbox_checkout: &str) {
    for (_, entry) in folders.iter_mut() {
        let toml::Value::Table(t) = entry else { continue };
        t.remove("git-guard");
        drop_checkout(t, sandbox_checkout);
        let Some(toml::Value::String(path)) = t.get("path") else { continue };
        let default_mode = match t.get("worktree") {
            None => true,
            Some(toml::Value::String(mode)) => mode == "auto",
            Some(_) => false,
        };
        if default_mode && t.len() == 1 + usize::from(t.contains_key("worktree")) {
            *entry = toml::Value::String(path.clone());
        }
    }
}

fn drop_checkout(table: &mut Table, inherited: &str) {
    if table.get("checkout").and_then(toml::Value::as_str) == Some(inherited) {
        table.remove("checkout");
    }
}

fn deep_merge(base: Table, over: Table) -> Table {
    let mut merged = base;
    for (key, value) in over {
        match (merged.remove(&key), value) {
            (Some(Value::Table(base_table)), Value::Table(over_table)) => {
                merged.insert(key, Value::Table(deep_merge(base_table, over_table)));
            }
            (Some(Value::Array(mut base_arr)), Value::Array(over_arr)) => {
                base_arr.extend(over_arr);
                merged.insert(key, Value::Array(base_arr));
            }
            (_, value) => {
                merged.insert(key, value);
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
[services.database]
image = "postgres"

[template.base-sandbox]
caches = ["pnpm"]
build.args = { A = "1", B = "2" }

[sandbox.repository-1]
extends = "base-sandbox"
folder = "../repository-1"
image = "node-22"

[sandbox.repository-2]
extends = "base-sandbox"
folder = "../repository-2"
services = ["database"]
build.dockerfile = "./Dockerfile"
build.args = { B = "3" }
"#;

    #[test]
    fn parses_example() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.services.len(), 1);
        assert_eq!(config.templates.len(), 1);
        assert_eq!(config.sandboxes.len(), 2);
    }

    const EXAMPLE_YAML: &str = r#"
services:
  database:
    image: postgres

template:
  base-sandbox:
    caches: [pnpm]
    build:
      args: { A: "1", B: "2" }

sandbox:
  repository-1:
    extends: base-sandbox
    folder: ../repository-1
    image: node-22
  repository-2:
    extends: base-sandbox
    folder: ../repository-2
    services: [database]
    build:
      dockerfile: ./Dockerfile
      args: { B: "3" }
"#;

    #[test]
    fn yaml_resolves_and_hashes_like_toml() {
        let toml = Config::parse(EXAMPLE).unwrap();
        let yaml = Config::parse_yaml(EXAMPLE_YAML).unwrap();
        for name in ["repository-1", "repository-2"] {
            let (t, t_hash) = toml.resolved_table(name).unwrap();
            let (y, y_hash) = yaml.resolved_table(name).unwrap();
            assert_eq!(t, y, "{name}");
            assert_eq!(t_hash, y_hash, "{name}");
        }
        assert_eq!(
            toml.resolve_service("database").unwrap().config_hash,
            yaml.resolve_service("database").unwrap().config_hash
        );
    }

    #[test]
    fn yaml_empty_and_invalid_and_null_is_refused_as_toml_has_none() {
        assert!(Config::parse_yaml("").unwrap().sandboxes.is_empty());
        assert!(Config::parse_yaml("# nothing yet\n").unwrap().sandboxes.is_empty());
        assert!(Config::parse_yaml("sandbox: [").is_err());
        assert!(Config::parse_yaml("sandbox: {s: {image: ~}}").is_err());
    }

    #[test]
    fn a_misspelled_top_level_table_is_an_error() {
        let toml = Config::parse("[sandboxx.a]\nimage = \"x\"\n").unwrap_err();
        assert!(format!("{toml:#}").contains("unknown field `sandboxx`"), "{toml:#}");
        let yaml = Config::parse_yaml("sandboxx: {a: {image: x}}\n").unwrap_err();
        assert!(format!("{yaml:#}").contains("sandboxx"), "{yaml:#}");
    }

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsandbox-cfgfile-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn load_picks_format_by_extension() {
        let dir = scratch("ext");
        std::fs::write(dir.join("devsandboxes.yml"), EXAMPLE_YAML).unwrap();
        assert_eq!(Config::load(&dir).unwrap().sandboxes.len(), 2);
        std::fs::write(dir.join("devsandboxes.toml"), EXAMPLE).unwrap();
        let err = format!("{:#}", Config::load(&dir).unwrap_err());
        assert!(err.contains("devsandboxes.toml, devsandboxes.yml"), "{err}");
        std::fs::remove_file(dir.join("devsandboxes.yml")).unwrap();
        assert_eq!(Config::load(&dir).unwrap().sandboxes.len(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_config_is_read_then_migrated() {
        let dir = scratch("legacy");
        std::fs::write(dir.join("config.toml"), EXAMPLE).unwrap();
        assert_eq!(Config::load(&dir).unwrap().sandboxes.len(), 2);
        assert_eq!(migrate_legacy(&dir).unwrap(), Some(dir.join(CONFIG_FILE)));
        assert!(!dir.join("config.toml").exists());
        assert_eq!(Config::load(&dir).unwrap().sandboxes.len(), 2);
        assert_eq!(migrate_legacy(&dir).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn several_config_files_in_one_dir_are_an_error_not_a_silent_precedence_pick() {
        let dir = std::env::temp_dir().join(format!("devsandbox-several-configs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("devsandboxes.toml"), "").unwrap();
        std::fs::write(dir.join("devsandboxes.yaml"), "").unwrap();
        let err = find(&dir).unwrap_err().to_string();
        assert!(err.contains("several config files") && err.contains("devsandboxes.toml, devsandboxes.yaml"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unrelated_config_toml_is_left_alone() {
        let dir = scratch("unrelated");
        std::fs::write(dir.join("config.toml"), "baseURL = \"https://example.org\"\n").unwrap();
        assert_eq!(migrate_legacy(&dir).unwrap(), None);
        assert!(dir.join("config.toml").exists());
        assert!(Config::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_merges_template() {
        let config = Config::parse(EXAMPLE).unwrap();
        let sandbox = config.resolve_sandbox("repository-1").unwrap();
        assert_eq!(sandbox.folder(), Some("../repository-1"));
        assert_eq!(sandbox.source(), "image node-22");
        assert_eq!(sandbox.properties.caches(), [("pnpm", CacheScope::Instance)]);
    }

    #[test]
    fn resolve_deep_merges_nested_tables_template_a_kept_and_b_overridden() {
        let config = Config::parse(EXAMPLE).unwrap();
        let sandbox = config.resolve_sandbox("repository-2").unwrap();
        assert_eq!(sandbox.source(), "dockerfile ./Dockerfile");
        let args = sandbox.properties.build.as_ref().unwrap().args.as_ref().unwrap();
        assert_eq!(args["A"], "1");
        assert_eq!(args["B"], "3");
    }

    #[test]
    fn folders_parses_and_merges_through_extends() {
        let config = Config::parse(
            r#"
[template.base]
folders = { "/workspaces/.shared" = "../.shared" }

[sandbox.app]
extends = "base"
folder = "../app"
image = "img"
folders = { "/workspaces/docs" = "../docs", "/workspaces/lib" = { path = "../lib", worktree = "always" }, "/workspaces/scratch" = { path = "../scratch", worktree = "never" }, "/workspaces/other" = { path = "../other" } }
"#,
        )
        .unwrap();
        let sandbox = config.resolve_sandbox("app").unwrap();
        assert!(!sandbox.config_hash.is_empty());
        let folders = sandbox.properties.folders.as_ref().unwrap();
        let entry = |k: &str| (folders[k].path(), folders[k].worktree_mode());
        assert_eq!(entry("/workspaces/.shared"), ("../.shared", FolderWorktree::Auto));
        assert_eq!(entry("/workspaces/docs"), ("../docs", FolderWorktree::Auto));
        assert_eq!(entry("/workspaces/lib"), ("../lib", FolderWorktree::Always));
        assert_eq!(entry("/workspaces/scratch"), ("../scratch", FolderWorktree::Never));
        assert_eq!(entry("/workspaces/other"), ("../other", FolderWorktree::Auto));
    }

    #[test]
    fn folders_reject_bad_table_entries() {
        for bad in [
            r#"{ path = "../lib", worktree = "sometimes" }"#,
            r#"{ path = "../lib", wroktree = "never" }"#,
            r#"{ worktree = "never" }"#,
            "1",
        ] {
            let result = Config::parse(&format!(
                "[sandbox.app]\nfolder = \"../app\"\nimage = \"img\"\nfolders = {{ \"/workspaces/lib\" = {bad} }}\n"
            ))
            .and_then(|c| c.resolve_sandbox("app"));
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("host dir string"), "{bad}: {err}");
        }
    }

    #[test]
    fn folders_worktree_mode_changes_config_hash_but_restating_the_default_does_not() {
        let hash = |entry: &str| {
            Config::parse(&format!(
                "[sandbox.app]\nfolder = \"../app\"\nimage = \"img\"\nfolders = {{ \"/workspaces/lib\" = {entry} }}\n"
            ))
            .unwrap()
            .resolve_sandbox("app")
            .unwrap()
            .config_hash
        };
        let plain = hash(r#""../lib""#);
        assert_ne!(plain, hash(r#"{ path = "../lib", worktree = "never" }"#));
        assert_ne!(plain, hash(r#"{ path = "../lib", worktree = "always" }"#));
        assert_eq!(plain, hash(r#"{ path = "../lib" }"#));
        assert_eq!(plain, hash(r#"{ path = "../lib", worktree = "auto" }"#));
        assert_ne!(plain, hash(r#"{ path = "../other" }"#));
        assert_eq!(plain, hash(r#"{ path = "../lib", git-guard = false }"#));
        assert_eq!(hash(r#"{ path = "../lib", worktree = "never" }"#), hash(r#"{ path = "../lib", worktree = "never", git-guard = true }"#));
        assert_eq!(plain, hash(r#"{ path = "../lib", checkout = "bind" }"#));
        assert_ne!(plain, hash(r#"{ path = "../lib", checkout = "clone" }"#));
    }

    #[test]
    fn checkout_is_inherited_per_entry_and_drift() {
        let config = Config::parse(
            "[template.base]\ncheckout = \"clone\"\n\n[sandbox.app]\nextends = \"base\"\nfolder = \"../app\"\n\
             folders = { \"/workspaces/lib\" = { path = \"../lib\", checkout = \"bind\" }, \"/workspaces/doc\" = \"../doc\" }\n",
        )
        .unwrap();
        let app = config.resolve_sandbox("app").unwrap();
        assert_eq!(app.properties.checkout, Some(Checkout::Clone));
        let folders = app.properties.folders.as_ref().unwrap();
        assert_eq!(folders["/workspaces/lib"].checkout(app.properties.checkout), Checkout::Bind);
        assert_eq!(folders["/workspaces/doc"].checkout(app.properties.checkout), Checkout::Clone);
        assert_eq!(folders["/workspaces/doc"].checkout(None), Checkout::Bind);

        let hash = sandbox_hash_of;
        assert_eq!(hash(""), hash("checkout = \"bind\""), "restating the default");
        let (bound, cloned) = (hash(""), hash("checkout = \"clone\""));
        assert_ne!(bound, cloned);
        assert!(crate::commands::drift_decision(Some(&bound), &cloned, None, None, &BuildInputs::default()).is_some(), "a switch is drift");
        let entry = |sandbox: &str, entry: &str| hash(&format!("{sandbox}folders = {{ \"/w/lib\" = {entry} }}\n"));
        let clone = "checkout = \"clone\"\n";
        assert_eq!(entry(clone, r#""../lib""#), entry(clone, r#"{ path = "../lib", checkout = "clone" }"#), "restating the sandbox's");
        assert_ne!(entry(clone, r#""../lib""#), entry(clone, r#"{ path = "../lib", checkout = "bind" }"#), "overriding it");
        assert!(Config::parse("[sandbox.s]\nfolder = \".\"\ncheckout = \"copy\"\n").and_then(|c| c.resolve_sandbox("s")).is_err());
    }

    #[test]
    fn isolation_is_inherited_drift_and_refuses_what_it_cant_give() {
        let resolve = |template: &str, sandbox: &str| {
            Config::parse(&format!(
                "[template.t]\nimage = \"i\"\n{template}\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\n{sandbox}\n"
            ))
            .unwrap()
            .resolve_sandbox("app")
        };
        let gvisor = "isolation = \"gvisor\"";
        let plain = resolve("", "").unwrap();
        assert_eq!(plain.properties.isolation, None);
        let inherited = resolve(gvisor, "").unwrap();
        assert_eq!(inherited.properties.isolation, Some(Isolation::Gvisor));
        assert_ne!(plain.config_hash, inherited.config_hash);
        assert_eq!(inherited.config_hash, resolve("", gvisor).unwrap().config_hash);

        let err = |template: &str, sandbox: &str| format!("{:#}", resolve(template, sandbox).unwrap_err());
        let e = err("", "isolation = \"vm\"");
        assert!(e.contains("sandbox `app`: `isolation = \"vm\"`") && e.contains(crate::NOT_SUPPORTED_YET), "{e}");
        assert!(resolve("", "isolation = \"GVisor\"").is_err());
        assert!(resolve("", "isolation = true").is_err());
        let e = err(gvisor, "privileged = true");
        assert!(e.contains("`privileged = true`") && e.contains(gvisor), "{e}");
        assert!(resolve(gvisor, "privileged = false").is_ok());
        assert!(resolve("", "privileged = true").is_ok());
    }

    #[test]
    fn a_sandbox_on_the_host_takes_no_key_that_needs_a_container() {
        let resolve = |template: &str, sandbox: &str| {
            Config::parse(&format!("[profiles.work]\n[template.t]\n{template}\n[sandbox.app]\nfolder = \".\"\n{sandbox}\n"))
                .unwrap()
                .resolve_sandbox("app")
        };
        const NONE: &str = "isolation = \"none\"";
        const HERE: &str = "extends = \"t\"\nisolation = \"none\"";
        let fine = "worktree-branch = \"b\"\nworktree-base = \"main\"\nworktree-include = [\".env\"]\nprofiles = [\"work\"]\n\
                    containerEnv = { A = \"1\" }\nremoteEnv = { B = \"2\" }\ninitializeCommand = \"true\"\nonCreateCommand = \"true\"\n\
                    updateContentCommand = \"true\"\npostCreateCommand = \"true\"\npostStartCommand = \"true\"";
        let got = resolve(fine, HERE).unwrap();
        assert!(got.on_host() && got.source() == "this host, no container");

        let err = |template: &str, sandbox: &str| format!("{:#}", resolve(template, sandbox).unwrap_err());
        for (key, line) in [
            ("image", "image = \"i\""),
            ("build", "build.dockerfile = \"Dockerfile\""),
            ("features", "features = { \"ghcr.io/a/b:1\" = {} }"),
            ("mounts", "mounts = [\"source=v,target=/v,type=volume\"]"),
            ("runArgs", "runArgs = [\"--init\"]"),
            ("forwardPorts", "forwardPorts = [3000]"),
            ("remoteUser", "remoteUser = \"dev\""),
            ("containerUser", "containerUser = \"dev\""),
            ("privileged", "privileged = false"),
            ("autostart", "autostart = true"),
            ("inbox", "inbox = true"),
            ("workspaceFolder", "workspaceFolder = \"/w\""),
            ("userns", "userns = true"),
            ("caches", "caches = [\"npm\"]"),
        ] {
            let e = err("", &format!("{NONE}\n{line}"));
            assert!(e.contains(&format!("`{key}` can't go with it")), "{key}: {e}");
            let e = err(line, HERE);
            assert!(e.contains(&format!("`{key}` (from what it extends) can't go with it")), "{key}: {e}");
        }
        let access = "access.github.repos = [\"o/r\"]\naccess.github.enabled = true\naccess.anthropic.enabled = false\naccess.chatgpt.enabled = false";
        let got = resolve("", &format!("{NONE}\n{access}")).unwrap().properties.access.unwrap();
        assert_eq!((got["github"].enabled, got["anthropic"].enabled), (Some(true), Some(false)));
        let e = err("", &format!("{NONE}\naccess.sentry.credential = \"s\""));
        assert!(e.contains("`access.sentry`") && e.contains("its `github`, `anthropic` and `chatgpt` logins only"), "{e}");
        let e = err("", "image = \"i\"\naccess.github.enabled = false");
        assert!(e.contains("only devsandbox's native claims take it"), "{e}");
        let e = err("", &format!("{NONE}\nruntime = \"docker\""));
        assert!(e.contains("`runtime = \"docker\"` can't go with it"), "{e}");
        let already = "Installs there already have a cache of the instance's own";
        assert!(err("", &format!("{NONE}\ncaches = [\"npm\"]")).contains(already));
        assert!(!err("", &format!("{NONE}\nos-sandbox = false\ncaches = [\"npm\"]")).contains(already), "they use the user's there");
    }

    #[test]
    fn only_the_sandbox_itself_takes_its_container_away() {
        let config = "[template.t]\nisolation = \"none\"\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\n";
        let e = format!("{:#}", Config::parse(config).unwrap().resolve_sandbox("app").unwrap_err());
        assert!(e.contains("write it on `[sandbox.app]` itself"), "{e}");
        let over = config.replace("folder", "isolation = \"gvisor\"\nimage = \"i\"\nfolder");
        assert!(!Config::parse(&over).unwrap().resolve_sandbox("app").unwrap().on_host());
    }

    #[test]
    fn only_a_sandbox_on_the_host_has_the_oss_sandbox_and_only_it_can_drop_it() {
        let resolve = |template: &str, sandbox: &str| {
            Config::parse(&format!("[template.t]\n{template}\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\n{sandbox}\n"))
                .unwrap()
                .resolve_sandbox("app")
        };
        let err = |template: &str, sandbox: &str| format!("{:#}", resolve(template, sandbox).unwrap_err());
        const NONE: &str = "isolation = \"none\"";
        assert_eq!(resolve("", NONE).unwrap().properties.os_sandbox, None);
        assert_eq!(resolve("", &format!("{NONE}\nos-sandbox = false")).unwrap().properties.os_sandbox, Some(false));
        let e = err("os-sandbox = false", NONE);
        assert!(e.contains("`os-sandbox = false` comes from what it extends") && e.contains("`[sandbox.app]` itself"), "{e}");
        assert!(resolve("os-sandbox = false", &format!("{NONE}\nos-sandbox = true")).is_ok());
        assert!(resolve("os-sandbox = true", NONE).is_ok());
        let write = "os-sandbox-write = [\"~/a\"]";
        let both = resolve(write, &format!("{NONE}\nos-sandbox-write = [\"~/b\"]")).unwrap();
        assert_eq!(both.properties.os_sandbox_write.unwrap(), ["~/a", "~/b"]);
        for (key, line) in [("os-sandbox", "os-sandbox = true"), ("os-sandbox-write", write)] {
            let e = err("", &format!("image = \"i\"\n{line}"));
            assert!(e.contains(&format!("`{key}` only goes with `isolation = \"none\"`")), "{e}");
        }
    }

    #[test]
    fn port_env_is_for_a_sandbox_on_the_host_and_merges_by_name() {
        let resolve = |template: &str, sandbox: &str| {
            Config::parse(&format!("[template.t]\n{template}\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\n{sandbox}\n"))
                .unwrap()
                .resolve_sandbox("app")
        };
        const NONE: &str = "isolation = \"none\"";
        let ports = |template: &str, sandbox: &str| resolve(template, &format!("{NONE}\n{sandbox}")).unwrap().properties.port_env;
        assert_eq!(ports("", ""), None);
        let merged = ports("port-env = { PORT = 3000, API_PORT = 4000 }", "port-env = { PORT = 5000, WEB = 4000 }").unwrap();
        let want = [("API_PORT", 4000), ("PORT", 5000), ("WEB", 4000)];
        assert_eq!(merged, want.map(|(name, port)| (name.to_string(), EnvPort { service: None, port })).into());

        let err = |template: &str, sandbox: &str| format!("{:#}", resolve(template, sandbox).unwrap_err());
        for e in [err("", "image = \"i\"\nport-env = { PORT = 3000 }"), err("port-env = { PORT = 3000 }", "image = \"i\"")] {
            assert!(e.contains("sandbox `app`: `port-env` only goes with `isolation = \"none\"`") && e.contains("`forwardPorts`"), "{e}");
        }
        for (entry, why) in [
            ("PORT = 0", "`PORT = 0`: a port is a number from 1 to 65535"),
            ("PORT = 65536", "`PORT = 65536`: a port is"),
            ("PORT = -1", "`PORT = -1`: a port is"),
            ("PORT = \"3000\"", "`PORT = \"3000\"`: a port is"),
            ("PORT = \"db:0\"", "`PORT = \"db:0\"`: a port is"),
            ("PORT = \"db:65536\"", "`PORT = \"db:65536\"`: a port is"),
            ("PORT = \"db:+1\"", "`PORT = \"db:+1\"`: a port is"),
            ("PORT = \":5432\"", "`PORT = \":5432\"`: a port is"),
            ("PORT = \"1:db:5432\"", "`PORT = \"1:db:5432\"`: a port is"),
            ("PORT = true", "`PORT = true`: a port is"),
            ("\"A-B\" = 1", "`A-B` isn't a valid env var name"),
            ("PATH = 1", "`PATH` is a variable the system or devsandbox sets"),
            ("DEVSANDBOX_X = 1", "`DEVSANDBOX_X` is a variable"),
        ] {
            let e = err("", &format!("{NONE}\nport-env = {{ {entry} }}"));
            assert!(e.contains(&format!("sandbox `app`: `port-env`: {why}")), "{entry}: {e}");
        }
        for key in ["containerEnv", "remoteEnv"] {
            let e = err(&format!("{key} = {{ PORT = \"1\" }}"), &format!("{NONE}\nport-env = {{ PORT = 3000 }}"));
            assert!(e.contains(&format!("sandbox `app`: `port-env`: `PORT` is in `{key}` too")), "{e}");
        }
        assert!(err("", &format!("{NONE}\nport-env = 3000")).contains("`port-env` is a table"));
    }

    #[test]
    fn a_sandbox_on_the_host_has_services_and_a_port_env_for_theirs() {
        let resolve = |template: &str, sandbox: &str, global: &str| {
            Config::parse(&format!(
                "[services.db]\nimage = \"i\"\nscope = \"isolated\"\n[services.cache]\nimage = \"i\"\nscope = \"global\"\n{global}\n\
                 [template.t]\n{template}\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\nisolation = \"none\"\n{sandbox}\n"
            ))
            .unwrap()
            .resolve_sandbox("app")
        };
        let both = "services = [\"db\", \"cache\"]";
        for (template, sandbox) in [(both, ""), ("", both)] {
            let got = resolve(template, &format!("{sandbox}\nruntime = \"podman\"\nport-env = {{ DB = \"db:5432\", PORT = 3000 }}"), "").unwrap();
            assert!(got.on_host() && got.properties.runtime == Some(Runtime::Podman));
            assert_eq!(got.properties.services.unwrap(), ["db", "cache"]);
            let want = [("DB", EnvPort { service: Some("db".into()), port: 5432 }), ("PORT", EnvPort { service: None, port: 3000 })];
            assert_eq!(got.properties.port_env.unwrap(), want.map(|(name, port)| (name.to_string(), port)).into());
        }

        let err = |sandbox: &str, global: &str| format!("{:#}", resolve("", sandbox, global).unwrap_err());
        let e = err("services = []\nruntime = \"docker\"", "");
        assert!(e.contains("`runtime = \"docker\"` can't go with it unless it has `services`"), "{e}");
        let e = err("services = [\"cache\"]\nport-env = { DB = \"db:5432\" }", "");
        assert!(e.contains("sandbox `app`: `port-env`: `DB = \"db:5432\"` names `db`, which isn't in its `services`"), "{e}");
        let e = err("services = [\"gone\"]\nport-env = { DB = \"gone:5432\" }", "");
        assert!(e.contains("unknown service `gone`"), "{e}");

        let cache = format!("{both}\nport-env = {{ CACHE = \"cache:6379\" }}");
        for unfixed in ["", "ports = [\"6379\"]", "ports = [\"7000:7000\"]", "ports = [\"192.0.2.1:6379:6379\", \"6379:6379/udp\"]"] {
            let e = err(&cache, unfixed);
            assert!(e.contains("`cache` is one container for every instance") && e.contains("`ports = [\"127.0.0.1:6379:6379\"]` in `[services.cache]`"), "{e}");
        }
        for fixed in ["ports = [\"6379:6379\"]", "ports = [\"127.0.0.1:16379:6379\"]"] {
            assert!(resolve("", &cache, fixed).is_ok(), "{fixed}");
        }
    }

    #[test]
    fn a_runtime_pin_is_inherited_is_drift_and_refuses_an_isolation_it_cant_give() {
        let config = |template: &str, sandbox: &str| {
            Config::parse(&format!(
                "[template.t]\nimage = \"i\"\n{template}\n[sandbox.app]\nextends = \"t\"\nfolder = \".\"\n{sandbox}\n\
                 [sandbox.other]\nimage = \"i\"\nfolder = \".\"\n"
            ))
            .unwrap()
        };
        let resolve = |template: &str, sandbox: &str| config(template, sandbox).resolve_sandbox("app");
        let pin = |rt: Runtime| format!("runtime = \"{}\"", rt.key());
        let plain = resolve("", "").unwrap();
        assert_eq!(plain.properties.runtime, None);
        assert_eq!(plain.config_hash, short_hash("folder = \".\"\nimage = \"i\"\n"), "no key, no change to the hash");
        assert!(config("", "").pinned_runtimes().is_empty());
        for rt in Runtime::ALL {
            let pinned = resolve("", &pin(rt)).unwrap();
            assert_eq!(pinned.properties.runtime, Some(rt));
            assert_ne!(pinned.config_hash, plain.config_hash);
            assert_eq!(pinned.config_hash, resolve(&pin(rt), "").unwrap().config_hash, "inherited");
            assert!(pinned.properties.ignored().is_empty());
            assert_eq!(config("", &pin(rt)).pinned_runtimes(), BTreeSet::from([rt]));
        }
        assert_eq!(resolve(&pin(Runtime::Podman), &pin(Runtime::Docker)).unwrap().properties.runtime, Some(Runtime::Docker));

        let err = |template: &str, sandbox: &str| format!("{:#}", resolve(template, sandbox).unwrap_err());
        for unknown in ["lxc", "container", "Docker"] {
            let e = err("", &format!("runtime = \"{unknown}\""));
            assert!(e.contains("sandbox `app`") && Runtime::ALL.iter().all(|rt| e.contains(&format!("`{}`", rt.key()))), "{e}");
        }
        let gvisor = "isolation = \"gvisor\"";
        let (apple, never) = (pin(Runtime::Apple), crate::runtime::gvisor::never_on(Runtime::Apple).unwrap());
        let e = err(gvisor, &apple);
        assert!(e.contains(gvisor) && e.contains(&apple) && e.contains(&never), "{e}");
        assert!(resolve(gvisor, &pin(Runtime::Docker)).is_ok() && resolve(gvisor, &pin(Runtime::Podman)).is_ok());
        for rt in Runtime::ALL {
            let e = err("isolation = \"none\"", &pin(rt));
            assert!(e.contains("`isolation = \"none\"`") && e.contains(&pin(rt)), "{e}");
        }
    }

    #[test]
    fn git_guard_is_inherited_read_per_entry_and_never_drift() {
        let config = Config::parse(
            "[template.base]\ngit-guard = false\n\n[sandbox.app]\nextends = \"base\"\nfolder = \"../app\"\n\
             folders = { \"/workspaces/lib\" = { path = \"../lib\", git-guard = true }, \"/workspaces/doc\" = \"../doc\" }\n\n\
             [sandbox.bare]\nfolder = \"../app\"\nfolders = { \"/workspaces/lib\" = \"../lib\", \"/workspaces/doc\" = \"../doc\" }\n",
        )
        .unwrap();
        let app = config.resolve_sandbox("app").unwrap();
        assert_eq!(app.properties.git_guard, Some(false));
        let folders = app.properties.folders.as_ref().unwrap();
        assert_eq!(folders["/workspaces/lib"].git_guard(), Some(true));
        assert_eq!(folders["/workspaces/doc"].git_guard(), None);
        assert_eq!(app.config_hash, config.resolve_sandbox("bare").unwrap().config_hash);
        assert!(Config::parse("[sandbox.s]\nfolder = \".\"\ngit-guard = \"no\"\n").and_then(|c| c.resolve_sandbox("s")).is_err());
    }

    #[test]
    fn config_hash_is_stable_and_sensitive() {
        let config = Config::parse(EXAMPLE).unwrap();
        let a = config.resolve_sandbox("repository-1").unwrap().config_hash;
        let b = config.resolve_sandbox("repository-1").unwrap().config_hash;
        assert_eq!(a, b, "same config must hash identically");
        let c = config.resolve_sandbox("repository-2").unwrap().config_hash;
        assert_ne!(a, c, "different configs must hash differently");
    }

    fn identity_props(body: &str) -> Result<SandboxProperties> {
        let config = Config::parse(&format!("[sandbox.app]\nfolder = \"../app\"\n{body}"))?;
        Ok(config.resolve_sandbox("app")?.properties)
    }

    #[test]
    fn identity_parses_and_the_hint_applies_unless_identity_is_explicit() {
        let cases = [
            ("", Identity::Host),
            ("identity = \"host\"\n", Identity::Host),
            ("identity = \"image\"\n", Identity::Image),
            ("updateRemoteUserUID = true\n", Identity::Host),
            ("updateRemoteUserUID = false\n", Identity::Image),
            ("identity = \"host\"\nupdateRemoteUserUID = false\n", Identity::Host),
            ("identity = \"image\"\nupdateRemoteUserUID = true\n", Identity::Image),
        ];
        for (body, want) in cases {
            let props = identity_props(body).unwrap();
            assert_eq!(props.identity(), want, "{body:?}");
            assert!(props.ignored().is_empty(), "{body:?}: {:?}", props.ignored());
        }
    }

    #[test]
    fn identity_rejects_other_values() {
        let err = format!("{:#}", identity_props("identity = \"root\"\n").unwrap_err());
        assert!(err.contains("host") && err.contains("image"), "{err}");
        assert!(identity_props("updateRemoteUserUID = \"false\"\n").is_err());
    }

    #[test]
    fn identity_parses_from_yaml() {
        let props = |yaml: &str| {
            Config::parse_yaml(yaml).unwrap().resolve_sandbox("app").unwrap().properties.identity()
        };
        assert_eq!(props("sandbox:\n  app:\n    identity: image\n"), Identity::Image);
        assert_eq!(props("sandbox:\n  app:\n    updateRemoteUserUID: false\n"), Identity::Image);
        assert_eq!(props("sandbox:\n  app:\n    identity: host\n"), Identity::Host);
        let toml = Config::parse("[sandbox.app]\nidentity = \"image\"\n").unwrap();
        let yaml = Config::parse_yaml("sandbox:\n  app:\n    identity: image\n").unwrap();
        assert_eq!(toml.resolved_table("app").unwrap(), yaml.resolved_table("app").unwrap());
    }

    #[test]
    fn identity_and_hint_change_config_hash() {
        let hash = |body: &str| {
            Config::parse(&format!("[sandbox.app]\nfolder = \"../app\"\n{body}"))
                .unwrap()
                .resolve_sandbox("app")
                .unwrap()
                .config_hash
        };
        let plain = hash("");
        assert_eq!(plain, hash(""));
        assert_ne!(plain, hash("identity = \"image\"\n"));
        assert_ne!(hash("identity = \"host\"\n"), hash("identity = \"image\"\n"));
        assert_ne!(plain, hash("updateRemoteUserUID = false\n"));
        assert_ne!(hash("updateRemoteUserUID = true\n"), hash("updateRemoteUserUID = false\n"));
    }

    #[test]
    fn userns_defaults_on_and_changes_config_hash() {
        assert!(identity_props("").unwrap().userns());
        assert!(identity_props("userns = true\n").unwrap().userns());
        assert!(!identity_props("userns = false\n").unwrap().userns());
        assert!(identity_props("userns = \"no\"\n").is_err());
        let hash = |body: &str| {
            Config::parse(&format!("[sandbox.app]\nfolder = \"../app\"\n{body}"))
                .unwrap()
                .resolve_sandbox("app")
                .unwrap()
                .config_hash
        };
        assert_ne!(hash(""), hash("userns = false\n"));
        assert_ne!(hash("userns = true\n"), hash("userns = false\n"));
    }

    fn autostart_of(value: &str) -> Result<Option<Autostart>> {
        let config = Config::parse(&format!(
            "[sandbox.app]\nfolder = \"../app\"\nautostart = {value}\n"
        ))?;
        Ok(config.resolve_sandbox("app")?.properties.autostart)
    }

    #[test]
    fn autostart_parses_bool_and_runtime() {
        assert_eq!(autostart_of("true").unwrap(), Some(Autostart::Devsandbox));
        assert_eq!(autostart_of("false").unwrap(), Some(Autostart::Off));
        assert_eq!(autostart_of("\"runtime\"").unwrap(), Some(Autostart::Runtime));
        let unset = Config::parse(EXAMPLE).unwrap().resolve_sandbox("repository-1").unwrap();
        assert_eq!(unset.properties.autostart, None);
    }

    #[test]
    fn autostart_rejects_other_values() {
        for bad in ["\"bogus\"", "1"] {
            let err = format!("{:#}", autostart_of(bad).unwrap_err());
            assert!(err.contains("runtime") && err.contains("true"), "{bad}: {err}");
        }
    }

    #[test]
    fn autostart_excluded_from_config_hash() {
        let base = "[sandbox.app]\nfolder = \"../app\"\n";
        let plain = Config::parse(base).unwrap();
        let with = Config::parse(&format!("{base}autostart = true\n")).unwrap();
        let hash = plain.resolve_sandbox("app").unwrap().config_hash;
        assert_eq!(hash, with.resolve_sandbox("app").unwrap().config_hash);
        let (table, table_hash) = with.resolved_table("app").unwrap();
        assert_eq!(table_hash, hash);
        assert!(table.contains_key("autostart"));
    }

    #[test]
    fn dispatcher_parses_and_rejects_unknown_keys_including_snake_case_max_instances() {
        let config = Config::parse(
            "[sandbox.d]\nfolder = \".\"\ndispatcher = { spawn = [\"web\", \"*\"], max-instances = 3 }\n\
             [sandbox.web]\nfolder = \".\"\n",
        )
        .unwrap();
        let d = config.resolve_sandbox("d").unwrap().properties.dispatcher.unwrap();
        assert_eq!(d.spawn, vec!["web", "*"]);
        assert_eq!(d.max_instances, Some(3));
        assert_eq!(d.cap(), 3);
        assert_eq!(Dispatcher::default().cap(), Dispatcher::DEFAULT_MAX_INSTANCES);
        assert!(d.may_spawn("anything"));
        assert_eq!(config.resolve_sandbox("web").unwrap().properties.dispatcher, None);

        let bad = Config::parse("[sandbox.d]\ndispatcher = { spawn = [], max = 3 }\n").unwrap();
        let err = format!("{:#}", bad.resolve_sandbox("d").unwrap_err());
        assert!(err.contains("max"), "{err}");
        let bad = Config::parse("[sandbox.d]\ndispatcher = { max_instances = 3 }\n").unwrap();
        assert!(bad.resolve_sandbox("d").is_err());
    }

    #[test]
    fn dispatcher_spawn_list_is_checked_by_resolve_all() {
        let ok = Config::parse(
            "[sandbox.d]\ndispatcher = { spawn = [\"web\", \"*\", \"d\"] }\n[sandbox.web]\n",
        )
        .unwrap();
        assert!(ok.resolve_all().is_ok());
        let d = ok.resolve_sandbox("d").unwrap().properties.dispatcher.unwrap();
        assert!(d.may_spawn("web") && d.may_spawn("d"));

        let bad = Config::parse("[sandbox.d]\ndispatcher = { spawn = [\"nope\"] }\n").unwrap();
        let err = bad.resolve_all().unwrap_err().to_string();
        assert!(err.contains("unknown sandbox `nope`"), "{err}");
        let only = bad.resolve_sandbox("d").unwrap().properties.dispatcher.unwrap();
        assert!(!only.may_spawn("web"));
    }

    #[test]
    fn dispatcher_excluded_from_config_hash() {
        let base = "[sandbox.app]\nfolder = \"../app\"\n";
        let plain = Config::parse(base).unwrap();
        let with = Config::parse(&format!("{base}dispatcher = {{ spawn = [\"app\"] }}\n")).unwrap();
        let hash = plain.resolve_sandbox("app").unwrap().config_hash;
        assert_eq!(hash, with.resolve_sandbox("app").unwrap().config_hash);
        assert_eq!(with.resolved_table("app").unwrap().1, hash);
    }

    #[test]
    fn inbox_parses_merges_and_is_not_drift() {
        let config = Config::parse(
            "[template.owner]\ninbox = true\n\
             [sandbox.a]\nfolder = \".\"\nextends = [\"owner\"]\n\
             [sandbox.b]\nfolder = \".\"\nextends = [\"owner\"]\ninbox = false\n\
             [sandbox.c]\nfolder = \".\"\n",
        )
        .unwrap();
        assert_eq!(config.resolve_sandbox("a").unwrap().properties.inbox, Some(true));
        assert_eq!(config.resolve_sandbox("b").unwrap().properties.inbox, Some(false));
        assert_eq!(config.resolve_sandbox("c").unwrap().properties.inbox, None);
        let hash = |s| config.resolve_sandbox(s).unwrap().config_hash;
        assert_eq!(hash("a"), hash("c"));
        assert_eq!(hash("b"), hash("c"));
        let bad = Config::parse("[sandbox.a]\ninbox = \"yes\"\n").unwrap();
        assert!(bad.resolve_sandbox("a").is_err());
    }

    #[test]
    fn placement_parses_merges_and_is_not_drift() {
        let config = Config::parse(
            "[template.pinned]\nplacement = \"home\"\n\
             [sandbox.a]\nfolder = \".\"\nextends = [\"pinned\"]\n\
             [sandbox.b]\nfolder = \".\"\nplacement = \"home\"\n\
             [sandbox.c]\nfolder = \".\"\n",
        )
        .unwrap();
        let placement = |s| config.resolve_sandbox(s).unwrap().properties.placement;
        assert_eq!(placement("a"), Some(Placement::Home));
        assert_eq!(placement("b"), Some(Placement::Home));
        assert_eq!(placement("c"), None);
        let hash = |s| config.resolve_sandbox(s).unwrap().config_hash;
        assert_eq!(hash("a"), hash("c"));
        assert_eq!(hash("b"), hash("c"));
        let bad = Config::parse("[sandbox.a]\nplacement = \"anywhere\"\n").unwrap();
        let err = format!("{:#}", bad.resolve_sandbox("a").unwrap_err());
        assert!(err.contains("anywhere") && err.contains("home"), "{err}");
    }

    #[test]
    fn forward_ports_excluded_from_config_hash() {
        let base = "[sandbox.app]\nfolder = \"../app\"\n";
        let plain = Config::parse(base).unwrap();
        let with = Config::parse(&format!("{base}forwardPorts = [3000]\n")).unwrap();
        let hash = plain.resolve_sandbox("app").unwrap().config_hash;
        assert_eq!(hash, with.resolve_sandbox("app").unwrap().config_hash);
        assert_eq!(with.resolved_table("app").unwrap().1, hash);
    }

    #[test]
    fn forward_port_entries_parse() {
        let fp = |host, service: Option<&str>, port| ForwardPort { host, service: service.map(str::to_string), port };
        assert_eq!(ForwardPort::parse("3000"), Ok(fp(None, None, 3000)));
        assert_eq!(ForwardPort::parse("8080:3000"), Ok(fp(Some(8080), None, 3000)));
        assert_eq!(ForwardPort::parse("db:5432"), Ok(fp(None, Some("db"), 5432)));
        assert_eq!(ForwardPort::parse("15432:db:5432"), Ok(fp(Some(15432), Some("db"), 5432)));
        for bad in ["", "0", "x", "70000", "8080:0", ":3000", "1:2:3", "db:", "a:b:c:d"] {
            assert!(ForwardPort::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(fp(Some(15432), Some("db"), 5432).key(), "15432:db:5432");
        assert_eq!(fp(Some(15432), Some("db"), 5432).base(), 15432);
        assert_eq!(fp(None, Some("db"), 5432).base(), 5432);
    }

    #[test]
    fn forward_ports_accept_numbers_and_strings_dedupe_and_check_services() {
        let config = Config::parse(
            r#"
[services.db]
image = "postgres"

[template.t]
forwardPorts = [3000]

[sandbox.app]
extends = "t"
services = ["db"]
forwardPorts = ["3000", "8080:3000", "db:5432"]

[sandbox.bad]
forwardPorts = ["db:5432"]

[sandbox.worse]
forwardPorts = [true]
"#,
        )
        .unwrap();
        let app = config.resolve_sandbox("app").unwrap();
        let keys: Vec<String> = app.properties.forward_ports.as_ref().unwrap().iter().map(ForwardPort::key).collect();
        assert_eq!(keys, ["3000", "8080:3000", "db:5432"]);
        assert!(app.properties.ignored().is_empty());
        let err = config.resolve_sandbox("bad").unwrap_err().to_string();
        assert!(err.contains("isn't in its `services`"), "{err}");
        assert!(config.resolve_sandbox("worse").is_err());
    }

    #[test]
    fn profiles_excluded_from_config_hash() {
        let base = "[profiles.work]\n[sandbox.app]\nfolder = \"../app\"\n";
        let plain = Config::parse(base).unwrap();
        let with = Config::parse(&format!("{base}profiles = [\"work\"]\n")).unwrap();
        let hash = plain.resolve_sandbox("app").unwrap().config_hash;
        assert_eq!(hash, with.resolve_sandbox("app").unwrap().config_hash);
        assert_eq!(with.resolved_table("app").unwrap().1, hash);
    }

    #[test]
    fn updates_parse_in_toml_and_yaml_and_stay_out_of_config_hash() {
        use crate::updates::Interval;
        use std::time::Duration;
        let base = "[sandbox.app]\nfolder = \"../app\"\n";
        let toml = Config::parse(&format!("{base}[updates]\ngh = \"1d\"\nnode = \"never\"\n")).unwrap();
        let want = [
            ("gh".to_string(), Interval::Every(Duration::from_secs(86400))),
            ("node".to_string(), Interval::Never),
        ];
        assert_eq!(toml.updates, BTreeMap::from(want.clone()));
        let yaml = Config::parse_yaml("updates:\n  gh: 1d\n  node: never\n").unwrap();
        assert_eq!(yaml.updates, BTreeMap::from(want));
        let hash = Config::parse(base).unwrap().resolve_sandbox("app").unwrap().config_hash;
        assert_eq!(toml.resolve_sandbox("app").unwrap().config_hash, hash);

        for bad in ["[updates]\ngh = \"0d\"\n", "[updates]\ngh = 7\n", "[updates]\nGH = \"1d\"\n"] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let e = format!("{:#}", Config::parse_yaml("updates:\n  gh: 1m\n").unwrap_err());
        assert!(e.contains("isn't a duration"), "{e}");
    }

    #[test]
    fn access_parses_merges_and_is_excluded_from_config_hash() {
        let config = Config::parse(
            r#"
[template.base.access.sentry]
scopes = ["issues.read"]

[sandbox.web]
extends = "base"
folder = "../web"

[sandbox.web.access.sentry]
scopes = ["releases.write", "issues.read"]
ask = ["uploads"]
credential = "sentry-work"
orgs = ["acme", "acme"]

[sandbox.web.access.github]
repos = ["acme/design-system"]
branches = ["release/*"]
as = "user"

[sandbox.plain]
extends = "base"
folder = "../web"
"#,
        )
        .unwrap();
        let web = config.resolve_sandbox("web").unwrap();
        let access = web.properties.access.as_ref().unwrap();
        assert_eq!(
            access["sentry"],
            Access {
                scopes: vec!["issues.read".into(), "releases.write".into()],
                ask: vec!["uploads".into()],
                credential: Some("sentry-work".into()),
                orgs: vec!["acme".into()],
                ..Access::default()
            }
        );
        assert_eq!(access["github"].as_.as_deref(), Some("user"));
        assert_eq!(access["github"].repos, ["acme/design-system"]);
        assert!(web.properties.ignored().is_empty());
        let plain = config.resolve_sandbox("plain").unwrap();
        assert_eq!(plain.properties.access.as_ref().unwrap()["sentry"].scopes, ["issues.read"]);

        let mcp = Config::parse(
            "[sandbox.web]\nfolder = \"../web\"\n\n[sandbox.web.access.\"mcp:linear\"]\ncredential = \"mcp:linear-work\"\n",
        )
        .unwrap();
        let mcp = mcp.resolve_sandbox("web").unwrap();
        assert_eq!(mcp.properties.access.as_ref().unwrap()["mcp:linear"].credential.as_deref(), Some("mcp:linear-work"));

        let bare = Config::parse("[sandbox.web]\nfolder = \"../web\"\n").unwrap();
        assert_eq!(bare.resolve_sandbox("web").unwrap().config_hash, web.config_hash);
        assert_eq!(config.resolved_table("web").unwrap().1, web.config_hash);

        for (bad, wants) in [
            ("[sandbox.s.access.sentry]\nscope = [\"x\"]\n", "scope"),
            ("[sandbox.s.access.Sentry]\n", "the kind must be"),
            ("[sandbox.s.access.\"foo:bar\"]\n", "the kind must be"),
            ("[sandbox.s.access.sentry]\ncredential = \"a.b\"\n", "credential name"),
            (
                "[sandbox.s.access.sentry]\ncredential = \"sentry@work\"\n",
                "sandbox `s`: `access.sentry.credential = \"sentry@work\"`: name the credential, `sentry`: the instance's profile picks its secret (`sentry@work` on profile `work`)",
            ),
            ("[sandbox.s.access.github]\nas = \"bot\"\n", "`user` or `app`"),
        ] {
            let err = match Config::parse(bad) {
                Err(e) => format!("{e:#}"),
                Ok(c) => format!("{:#}", c.resolve_sandbox("s").unwrap_err()),
            };
            assert!(err.contains(wants), "{bad}: {err}");
        }
    }

    #[test]
    fn access_enabled_takes_only_a_native_kind_and_is_config_drift() {
        let hash = |body: &str| sandbox_hash_of(body);
        let bare = hash("");
        let on = hash("[sandbox.app.access.native-test]\nenabled = true\n");
        let off = hash("[sandbox.app.access.native-test]\nenabled = false\n");
        assert!(bare != on && on != off && bare != off, "each value of `enabled` is drift");
        assert_eq!(hash("[sandbox.app.access.native-test]\nenabled = true\ncredential = \"n\"\n"), on, "the rest of `access` isn't");
        assert_eq!(hash("[sandbox.app.access.native-test]\ncredential = \"n\"\n"), bare);

        let config = Config::parse(
            "[template.base.access.native-test]\nenabled = true\n\n[sandbox.app]\nextends = \"base\"\nfolder = \"../app\"\n\n\
             [sandbox.app.access.native-test]\nenabled = false\n",
        )
        .unwrap();
        let app = config.resolve_sandbox("app").unwrap();
        assert_eq!(app.properties.access.as_ref().unwrap()["native-test"].enabled, Some(false), "the sandbox's wins");
        assert_eq!(app.config_hash, off);

        let err = format!("{:#}", Config::parse("[sandbox.s.access.sentry]\nenabled = true\n").unwrap().resolve_sandbox("s").unwrap_err());
        assert_eq!(
            err,
            "sandbox `s`: `access.sentry.enabled`: only devsandbox's native claims take it (`mcp:linear`, `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`, `mcp:stripe`, `mcp:atlassian`, `native-test`)"
        );
        let linear = Config::parse("[sandbox.s.access.\"mcp:linear\"]\nenabled = false\n").unwrap().resolve_sandbox("s").unwrap();
        assert_eq!(linear.properties.access.as_ref().unwrap()["mcp:linear"].enabled, Some(false));
        let err = format!("{:#}", Config::parse("[sandbox.s.access.\"mcp:slack\"]\nenabled = false\n").unwrap().resolve_sandbox("s").unwrap_err());
        assert!(err.contains("`access.\"mcp:slack\".enabled`"), "{err}");
    }

    #[test]
    fn ssh_keys_parse_concatenate_and_are_excluded_from_config_hash() {
        let mut blob = Vec::new();
        for part in [&b"ssh-ed25519"[..], &[7u8; 32][..]] {
            blob.extend_from_slice(&(part.len() as u32).to_be_bytes());
            blob.extend_from_slice(part);
        }
        let line = format!("ssh-ed25519 {} me@laptop", String::from_utf8(crate::broker::redact::base64(&blob)).unwrap());
        let fp = fingerprint_b64(&blob);
        let config = Config::parse(&format!(
            r#"
[template.base]
ssh-keys = [{{ key = "SHA256:{fp}", destinations = ["gitlab.example.com", "[git.corp]:2222"] }}]

[sandbox.web]
extends = "base"
folder = "../web"
ssh-keys = [{{ key = "{line}", signing-only = true }}]
"#
        ))
        .unwrap();
        let web = config.resolve_sandbox("web").unwrap();
        let keys = web.properties.ssh_keys.as_ref().unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].key, KeyRef::Fingerprint(fp.clone()));
        assert_eq!(keys[0].destinations.as_deref(), Some(&["gitlab.example.com".to_string(), "[git.corp]:2222".into()][..]));
        assert!(!keys[0].signing_only);
        assert_eq!(keys[1].key, KeyRef::Blob(blob.clone()));
        assert!(keys[1].signing_only && keys[1].destinations.is_none());
        assert!(keys.iter().all(|k| k.key.matches(&blob)));
        assert!(!keys[0].key.matches(b"other"));

        let bare = Config::parse("[sandbox.web]\nfolder = \"../web\"\n").unwrap();
        assert_eq!(bare.resolve_sandbox("web").unwrap().config_hash, web.config_hash);

        for (bad, wants) in [
            (format!("key = \"SHA256:{fp}\", signing-only = true, destinations = [\"x\"]"), "takes no `destinations`"),
            (format!("key = \"SHA256:{fp}\", destinations = []"), "is empty"),
            (format!("key = \"SHA256:{fp}\", destinations = [\"-oProxyCommand=x\"]"), "as `known_hosts` names it"),
            ("key = \"SHA256:short\"".into(), "isn't a SHA256 fingerprint"),
            ("key = \"me@laptop\"".into(), "neither"),
            (line.replace("ssh-ed25519 ", "ssh-rsa "), "isn't a `ssh-rsa` key"),
            (format!("key = \"SHA256:{fp}\", comment = \"x\""), "comment"),
        ] {
            let bad = if bad.starts_with("key") { bad } else { format!("key = \"{bad}\"") };
            let toml = format!("[sandbox.s]\nfolder = \".\"\nssh-keys = [{{ {bad} }}]\n");
            let err = match Config::parse(&toml) {
                Err(e) => format!("{e:#}"),
                Ok(c) => format!("{:#}", c.resolve_sandbox("s").unwrap_err()),
            };
            assert!(err.contains(wants), "{bad}: {err}");
        }
    }

    #[test]
    fn profiles_dedupe_and_must_be_declared() {
        let config = Config::parse(
            r#"
[profiles.work]
[profiles.personal]

[template.t]
profiles = ["work"]

[sandbox.app]
extends = "t"
profiles = ["work", "personal"]

[sandbox.bad]
profiles = ["work", "x"]
"#,
        )
        .unwrap();
        let app = config.resolve_sandbox("app").unwrap();
        assert_eq!(app.properties.profiles.as_deref().unwrap(), ["work", "personal"]);
        assert!(app.properties.ignored().is_empty());
        let err = config.resolve_sandbox("bad").unwrap_err().to_string();
        assert_eq!(err, "sandbox `bad`: profile `x` in `profiles` isn't declared (no [profiles.x])");

        let none = Config::parse("[sandbox.a]\nprofiles = [\"work\"]\n").unwrap();
        let err = none.resolve_sandbox("a").unwrap_err().to_string();
        assert!(err.contains("no [profiles.work]"), "{err}");
    }

    #[test]
    fn profile_tables_and_names_are_checked_at_parse() {
        let err = format!("{:#}", Config::parse("[profiles.work]\nbrowser = \"x\"\n").unwrap_err());
        assert!(err.contains("browser"), "{err}");
        for bad in ["Work", "-x", "_x", ".x", "a b", "a/b", "é"] {
            let toml = format!("[profiles.\"{bad}\"]\n");
            let err = format!("{:#}", Config::parse(&toml).unwrap_err());
            assert!(err.contains("profile name"), "{bad}: {err}");
            let yaml = format!("profiles: {{\"{bad}\": {{}}}}\n");
            assert!(Config::parse_yaml(&yaml).is_err(), "{bad}");
        }
        for good in ["work", "0", "a_b.c-d"] {
            Config::parse(&format!("[profiles.\"{good}\"]\n")).unwrap();
        }
        let yaml = Config::parse_yaml("profiles:\n  work: {}\n  personal: {}\n").unwrap();
        assert_eq!(yaml.profiles.keys().collect::<Vec<_>>(), ["personal", "work"]);
    }

    #[test]
    fn allowed_profiles_listed_or_every_declared() {
        let config = Config::parse(
            r#"
[profiles.work]
[profiles.personal]

[sandbox.listed]
profiles = ["work"]

[sandbox.all]
"#,
        )
        .unwrap();
        let allowed = |name| config.allowed_profiles(&config.resolve_sandbox(name).unwrap());
        assert_eq!(allowed("listed"), ["work"]);
        assert_eq!(allowed("all"), ["personal", "work"]);

        let bare = Config::parse("[sandbox.s]\n").unwrap();
        assert!(bare.allowed_profiles(&bare.resolve_sandbox("s").unwrap()).is_empty());
    }

    #[test]
    fn build_hash_none_and_missing_are_empty() {
        let dir = std::env::temp_dir();
        assert_eq!(build_hash(&dir, None), "");
        let no_dockerfile = Build::default();
        assert_eq!(build_hash(&dir, Some(&no_dockerfile)), "");
        let missing = Build {
            dockerfile: Some("does-not-exist-xyz.Dockerfile".into()),
            ..Build::default()
        };
        assert_eq!(build_hash(&dir, Some(&missing)), "");
    }

    #[test]
    fn build_hash_tracks_dockerfile_contents_even_though_the_path_is_unchanged() {
        let dir = std::env::temp_dir().join(format!("devsandbox-bh-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Dockerfile");
        let build = Build {
            dockerfile: Some("Dockerfile".into()),
            ..Build::default()
        };

        std::fs::write(&path, "FROM alpine\n").unwrap();
        let first = build_hash(&dir, Some(&build));
        assert!(!first.is_empty());
        assert_eq!(first, build_hash(&dir, Some(&build)));
        std::fs::write(&path, "FROM alpine\nRUN echo hi\n").unwrap();
        assert_ne!(first, build_hash(&dir, Some(&build)));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sandbox_build_inputs_track_local_features_and_cached_oci_digests_per_part() {
        let dir = std::env::temp_dir().join(format!("devsandbox-sbh-{}", std::process::id()));
        let feature = dir.join("features/toolkit");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(feature.join("devcontainer-feature.json"), r#"{"id": "toolkit"}"#).unwrap();
        std::fs::write(feature.join("install.sh"), "#!/bin/sh\n").unwrap();
        let cache = dir.join("cache");
        let inputs = |body: &str| {
            let sandbox = Config::parse(body).unwrap().resolve_sandbox("app").unwrap();
            sandbox_build_inputs_in(&dir, &sandbox.properties, Some(&cache))
        };
        let hash = |body: &str| inputs(body).hash;
        let local = r#"
            [template.base.features."./features/toolkit"]
            ripgrep = true
            [sandbox.app]
            extends = "base"
            image = "alpine"
            folder = "app"
        "#;
        let first = hash(local);
        assert!(!first.is_empty());
        let first_parts = inputs(local).parts;
        assert_eq!(first_parts.keys().collect::<Vec<_>>(), ["./features/toolkit"]);
        assert_eq!(first, hash(&local.replace("folder = \"app\"", "folder = \"other\"\nremoteUser = \"x\"")));
        assert_eq!(first, hash(&local.replace("ripgrep = true", "ripgrep = false")));
        std::fs::write(feature.join("install.sh"), "#!/bin/sh\napk add ripgrep\n").unwrap();
        assert_ne!(first, hash(local));
        assert_ne!(first_parts, inputs(local).parts);
        let oci = r#"
            [sandbox.app]
            image = "alpine"
            [sandbox.app.features."ghcr.io/devcontainers/features/node:1"]
        "#;
        assert_eq!(inputs(oci), BuildInputs::default(), "an uncached OCI feature is no part yet");
        let entry = cache.join("ghcr.io/devcontainers/features/node/1");
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(entry.join(".devsandbox-digest"), "sha256:a").unwrap();
        let pulled = inputs(oci);
        std::fs::write(entry.join(".devsandbox-digest"), "sha256:b").unwrap();
        let moved = inputs(oci);

        std::fs::remove_dir_all(&dir).ok();
        assert!(!pulled.hash.is_empty());
        assert_ne!(pulled.hash, moved.hash);
        let node = "ghcr.io/devcontainers/features/node:1";
        assert_eq!(pulled.parts.keys().collect::<Vec<_>>(), [node]);
        assert_ne!(pulled.parts[node], moved.parts[node]);
    }

    #[test]
    fn service_build_inputs_have_a_dockerfile_part_only_with_a_dockerfile() {
        assert_eq!(build_inputs(&std::env::temp_dir(), None), BuildInputs::default());
        let dir = std::env::temp_dir().join(format!("devsandbox-bi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Dockerfile"), "FROM alpine\n").unwrap();
        let build = Build { dockerfile: Some("Dockerfile".into()), ..Build::default() };
        let inputs = build_inputs(&dir, Some(&build));
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(inputs.parts, BTreeMap::from([("dockerfile".to_string(), inputs.hash.clone())]));
    }

    #[test]
    fn build_parts_label_round_trips_names_with_the_listings_comma_separator() {
        let parts = BTreeMap::from([
            ("dockerfile".to_string(), "a1".to_string()),
            ("ghcr.io/x/gh:1".to_string(), "b2".to_string()),
            ("./odd,dir;100%=x".to_string(), "c3".to_string()),
        ]);
        let label = encode_build_parts(&parts);
        assert!(!label.contains(','), "{label}");
        assert_eq!(decode_build_parts(&label), parts);
        assert!(decode_build_parts("").is_empty());
    }

    #[test]
    fn resolved_table_merges_and_drops_extends_with_nested_build_args_a_kept_and_b_overridden() {
        let config = Config::parse(EXAMPLE).unwrap();
        let (table, hash) = config.resolved_table("repository-2").unwrap();
        assert!(!table.contains_key("extends"));
        assert_eq!(table["folder"].as_str(), Some("../repository-2"));
        let caches_from_template = table["caches"].as_array().unwrap();
        assert_eq!(caches_from_template.len(), 1);
        let args = table["build"].as_table().unwrap()["args"].as_table().unwrap();
        assert_eq!(args["A"].as_str(), Some("1"));
        assert_eq!(args["B"].as_str(), Some("3"));
        assert_eq!(hash, config.resolve_sandbox("repository-2").unwrap().config_hash);
    }

    #[test]
    fn resolved_table_unknown_sandbox_errors() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert!(config.resolved_table("nope").is_err());
    }

    #[test]
    fn extends_chain_is_merge_order() {
        let config = Config::parse(
            "[template.a]\n[template.b]\nextends = \"a\"\n[template.c]\nextends = [\"b\", \"a\"]\n\
             [template.x]\nextends = \"y\"\n[template.y]\nextends = \"x\"\n",
        )
        .unwrap();
        let chain = |name: &str| config.extends_chain(&config.templates[name]);
        assert_eq!(chain("a").unwrap(), Vec::<String>::new());
        assert_eq!(chain("c").unwrap(), ["a", "b", "a"]);
        assert!(format!("{:#}", chain("x").unwrap_err()).contains("cyclic"));
    }

    #[test]
    fn sandbox_without_extends() {
        let config = Config::parse("[sandbox.solo]\nimage = \"alpine\"").unwrap();
        let sandbox = config.resolve_sandbox("solo").unwrap();
        assert_eq!(sandbox.source(), "image alpine");
    }

    #[test]
    fn unknown_template_errors() {
        let config = Config::parse("[sandbox.bad]\nextends = \"nope\"").unwrap();
        let err = config.resolve_sandbox("bad").unwrap_err().to_string();
        assert!(err.contains("unknown template `nope`"), "{err}");
    }

    #[test]
    fn non_string_extends_errors() {
        let config = Config::parse("[sandbox.bad]\nextends = 3").unwrap();
        assert!(config.resolve_sandbox("bad").is_err());
    }

    #[test]
    fn unknown_property_errors() {
        let config = Config::parse("[sandbox.bad]\nimag = \"alpine\"").unwrap();
        let err = config.resolve_sandbox("bad").unwrap_err().to_string();
        assert!(err.contains("imag"), "{err}");
    }

    #[test]
    fn unknown_property_from_template_errors() {
        let config = Config::parse(
            "[template.t]\nfowardPorts = [3000]\n[sandbox.bad]\nextends = \"t\"",
        )
        .unwrap();
        let err = config.resolve_sandbox("bad").unwrap_err().to_string();
        assert!(err.contains("fowardPorts"), "{err}");
    }

    #[test]
    fn unimplemented_properties_are_flagged_ignored() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
appPort = [3000]
runArgs = ["--gpus", "all"]
hostRequirements = { gpu = { cores = 2, memory = "8gb" }, cpus = 4, storage = "32gb" }
customizations.vscode.settings = { "editor.formatOnSave" = true }
customizations.jetbrains.plugins = ["x"]
"#,
        )
        .unwrap();
        let sandbox = config.resolve_sandbox("s").unwrap();
        assert_eq!(
            sandbox.properties.ignored(),
            vec![
                "appPort",
                "runArgs",
                "hostRequirements.gpu.cores",
                "hostRequirements.gpu.memory",
                "hostRequirements.cpus",
                "hostRequirements.storage",
                "customizations.vscode.settings",
                "customizations.jetbrains",
            ]
        );
    }

    fn host_requirements(body: &str) -> Result<HostRequirements> {
        let props = identity_props(&format!("[sandbox.app.hostRequirements]\n{body}"))?;
        Ok(props.host_requirements.unwrap_or_default())
    }

    #[test]
    fn host_requirements_gpu_forms() {
        let gpu = |body: &str| host_requirements(body).unwrap();
        assert_eq!(gpu("gpu = true").gpu, Some(GpuRequirement::Required));
        assert_eq!(gpu("gpu = true").gpu_need(), Some(GpuNeed::Required));
        assert_eq!(gpu("gpu = false").gpu, Some(GpuRequirement::No));
        assert_eq!(gpu("gpu = false").gpu_need(), None);
        for body in ["gpu = false", "gpu = true", "gpu = \"optional\"", "gpu = {}"] {
            assert!(gpu(body).set_keys().is_empty(), "{body}: `gpu` is acted on");
        }
        assert_eq!(gpu("gpu = \"optional\"").gpu_need(), Some(GpuNeed::Optional));
        let min = gpu("gpu = { cores = 2, memory = \"8gb\" }");
        assert_eq!(
            min.gpu,
            Some(GpuRequirement::Min { cores: Some(2), memory: Some("8gb".into()) })
        );
        assert_eq!(min.gpu_need(), Some(GpuNeed::Required));
        assert_eq!(gpu("gpu = {}").gpu_need(), Some(GpuNeed::Required));
        assert_eq!(gpu("cpus = 4").gpu_need(), None);
        assert_eq!(identity_props("").unwrap().host_requirements, None);
    }

    #[test]
    fn host_requirements_rejects_bad_values() {
        let err = |body: &str| format!("{:#}", host_requirements(body).unwrap_err());
        let bad = err("gpu = \"always\"");
        assert!(bad.contains("always") && bad.contains("optional"), "{bad}");
        assert!(err("gpus = true").contains("gpus"));
        assert!(err("gpu = { core = 2 }").contains("core"));
        assert!(err("gpu = 1").contains("optional"));
    }

    #[test]
    fn host_requirements_gpu_merges_through_extends() {
        let config = Config::parse(
            r#"
[template.t]
hostRequirements = { gpu = true, cpus = 2 }
[sandbox.s]
extends = "t"
image = "alpine"
hostRequirements.gpu = "optional"
"#,
        )
        .unwrap();
        let host = config.resolve_sandbox("s").unwrap().properties.host_requirements.unwrap();
        assert_eq!(host.gpu_need(), Some(GpuNeed::Optional));
        assert!(host.cpus.is_some(), "template's other keys stay");
    }

    #[test]
    fn host_requirements_gpu_is_drift() {
        let hash = sandbox_hash_of;
        assert_ne!(hash(""), hash("hostRequirements.gpu = true"));
        assert_ne!(hash("hostRequirements.gpu = true"), hash("hostRequirements.gpu = \"optional\""));
    }

    fn sandbox_hash_of(body: &str) -> String {
        let config = Config::parse(&format!("[sandbox.app]\nfolder = \"../app\"\n{body}")).unwrap();
        config.resolve_sandbox("app").unwrap().config_hash
    }

    #[test]
    fn implemented_properties_are_not_ignored() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
containerEnv = { FOO = "bar" }
postCreateCommand = "npm install"
customizations.vscode.extensions = ["rust-lang.rust-analyzer"]
privileged = true
placement = "home"
hostRequirements.gpu = true
"#,
        )
        .unwrap();
        let sandbox = config.resolve_sandbox("s").unwrap();
        assert!(sandbox.properties.ignored().is_empty());
        assert_eq!(sandbox.properties.privileged, Some(true));
        assert_eq!(
            sandbox.properties.vscode_extensions(),
            Some(&["rust-lang.rust-analyzer".to_string()][..])
        );
    }

    #[test]
    fn feature_option_forms_parse() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"

[sandbox.s.features]
"ghcr.io/devcontainers/features/node:1" = { version = "lts" }
"ghcr.io/devcontainers/features/go:1" = "1.22"
"ghcr.io/devcontainers/features/git:1" = true
"#,
        )
        .unwrap();
        let features = config.resolve_sandbox("s").unwrap().properties.features.unwrap();
        match &features["ghcr.io/devcontainers/features/node:1"] {
            FeatureOptions::Options(opts) => {
                assert_eq!(opts["version"].as_str(), Some("lts"));
            }
            other => panic!("expected options table, got {other:?}"),
        }
        match &features["ghcr.io/devcontainers/features/go:1"] {
            FeatureOptions::Version(v) => assert_eq!(v, "1.22"),
            other => panic!("expected version string, got {other:?}"),
        }
        match &features["ghcr.io/devcontainers/features/git:1"] {
            FeatureOptions::Enabled(b) => assert!(b),
            other => panic!("expected bool, got {other:?}"),
        }
    }

    #[test]
    fn features_are_not_ignored() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
features = { "ghcr.io/x/y:1" = true }
"#,
        )
        .unwrap();
        let sandbox = config.resolve_sandbox("s").unwrap();
        assert!(sandbox.properties.ignored().is_empty());
        assert!(!SandboxProperties::default().ignored().contains(&"features".to_string()));
    }

    #[test]
    fn features_deep_merge_across_template_adding_and_overriding_by_sandbox() {
        let config = Config::parse(
            r#"
[template.feat-base]
[template.feat-base.features]
"ghcr.io/devcontainers/features/common-utils:2" = true
"ghcr.io/devcontainers/features/node:1" = { version = "18" }

[sandbox.s]
extends = "feat-base"
image = "alpine"
[sandbox.s.features]
"ghcr.io/devcontainers/features/go:1" = "1.22"
"ghcr.io/devcontainers/features/node:1" = { version = "lts" }
"#,
        )
        .unwrap();
        let features = config.resolve_sandbox("s").unwrap().properties.features.unwrap();
        assert!(matches!(
            features["ghcr.io/devcontainers/features/common-utils:2"],
            FeatureOptions::Enabled(true)
        ));
        assert!(matches!(
            &features["ghcr.io/devcontainers/features/go:1"],
            FeatureOptions::Version(v) if v == "1.22"
        ));
        match &features["ghcr.io/devcontainers/features/node:1"] {
            FeatureOptions::Options(opts) => assert_eq!(opts["version"].as_str(), Some("lts")),
            other => panic!("expected options table, got {other:?}"),
        }
    }

    #[test]
    fn lifecycle_command_forms() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
postCreateCommand = "npm install"
postStartCommand = ["node", "server.js"]
onCreateCommand = { b = "make", a = ["cargo", "build"] }
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(
            props.post_create_command.unwrap().commands(),
            vec![vec!["sh", "-c", "npm install"]]
        );
        assert_eq!(
            props.post_start_command.unwrap().commands(),
            vec![vec!["node", "server.js"]]
        );
        assert_eq!(
            props.on_create_command.unwrap().commands(),
            vec![vec!["cargo", "build"], vec!["sh", "-c", "make"]]
        );
    }

    fn ctx() -> MountContext<'static> {
        MountContext {
            config_dir: "/cfg",
            workspace_folder: "/home/u/repo",
            workspace_folder_basename: "repo",
            shared_volumes: "/cfg/shared-volumes",
            instance: "repo-2",
            container_env: None,
        }
    }

    fn image_env() -> Vec<(String, String)> {
        vec![("PATH".into(), "/usr/bin:/bin".into()), ("LANG".into(), "C".into()), ("LANG".into(), "C.UTF-8".into())]
    }

    #[test]
    fn container_env_order_and_home_fallback_the_images_home_beats_it_and_a_later_image_entry_wins() {
        let sandbox = BTreeMap::from([("LANG".into(), "en_US.UTF-8".into())]);
        let env = ContainerEnv { sandbox, image: image_env(), home: "/home/node".into() };
        assert_eq!(env.get("LANG").as_deref(), Some("en_US.UTF-8"));
        assert_eq!(env.get("PATH").as_deref(), Some("/usr/bin:/bin"));
        assert_eq!(env.get("HOME").as_deref(), Some("/home/node"));
        assert_eq!(env.get("UNSET"), None);
        let mut image = image_env();
        image.push(("HOME".into(), "/srv".into()));
        let env = ContainerEnv { image, ..env };
        assert_eq!(env.get("HOME").as_deref(), Some("/srv"));
        assert_eq!(ContainerEnv { sandbox: BTreeMap::new(), ..env }.get("LANG").as_deref(), Some("C.UTF-8"));
    }

    #[test]
    fn container_env_in_mounts_only_with_a_context_else_verbatim_for_ls_and_the_snapshot() {
        let m = Mount::Shorthand("type=volume,source=claude-${instance},target=${containerEnv:HOME}/.claude".into());
        assert_eq!(m.resolve(&ctx()).unwrap().target, "${containerEnv:HOME}/.claude");
        let env = ContainerEnv { home: "/home/vscode".into(), ..Default::default() };
        let with = MountContext { container_env: Some(&env), ..ctx() };
        assert_eq!(m.resolve(&with).unwrap().target, "/home/vscode/.claude");
    }

    #[test]
    fn container_env_values_resolve_against_the_image_only() {
        let raw = BTreeMap::from([
            ("CLAUDE_CONFIG_DIR".into(), "${containerEnv:HOME}/.claude".into()),
            ("TOOLS_PATH".into(), "${containerEnv:PATH}:/opt/bin".into()),
            ("WHERE".into(), "${instance}@${configDir}".into()),
        ]);
        let env = ContainerEnv::resolve(Some(&raw), image_env(), "/home/node".into(), &ctx());
        assert_eq!(env.sandbox["CLAUDE_CONFIG_DIR"], "/home/node/.claude");
        assert_eq!(env.sandbox["TOOLS_PATH"], "/usr/bin:/bin:/opt/bin");
        assert_eq!(env.sandbox["WHERE"], "repo-2@/cfg");
        assert_eq!(env.get("TOOLS_PATH").as_deref(), Some("/usr/bin:/bin:/opt/bin"));
        let none = ContainerEnv::resolve(None, Vec::new(), "/root".into(), &ctx());
        assert!(none.sandbox.is_empty());
    }

    #[test]
    fn container_env_values_read_the_image_not_each_other() {
        let path = BTreeMap::from([
            ("PATH".into(), "${containerEnv:PATH}:/opt/bin".into()),
            ("HOME".into(), "${containerEnv:HOME}".into()),
        ]);
        let env = ContainerEnv::resolve(Some(&path), image_env(), "/root".into(), &ctx());
        assert_eq!(env.sandbox["PATH"], "/usr/bin:/bin:/opt/bin");
        assert_eq!(env.sandbox["HOME"], "/root");
        let other = BTreeMap::from([("A".into(), "x".into()), ("B".into(), "pre-${containerEnv:A}".into())]);
        let env = ContainerEnv::resolve(Some(&other), Vec::new(), "/root".into(), &ctx());
        assert_eq!(env.sandbox["B"], "pre-");
    }

    #[test]
    fn substitutes_shared_volumes_and_instance() {
        let m = Mount::Shorthand(
            "source=${sharedVolumes}/agent/${instance},target=/root/.agent,type=bind".into(),
        );
        let resolved = m.resolve(&ctx()).unwrap();
        assert_eq!(resolved.source.as_deref(), Some("/cfg/shared-volumes/agent/repo-2"));
        assert_eq!(resolved.target, "/root/.agent");
        assert!(!resolved.per_instance, "binds are never per-instance volumes");
        assert!(resolved.instance_source);
        let shared = Mount::Shorthand("source=${sharedVolumes}/agent,target=/a,type=bind".into());
        assert!(!shared.resolve(&ctx()).unwrap().instance_source);
    }

    #[test]
    fn a_bind_source_is_a_file_by_its_template_not_the_substituted_name() {
        let dotted = MountContext { instance: "web.2", shared_volumes: "/cfg/shared.volumes", ..ctx() };
        let is_file = |source: &str| {
            let m = Mount::Shorthand(format!("source={source},target=/t"));
            m.resolve(&dotted).unwrap().source_is_file
        };
        assert!(!is_file("${sharedVolumes}/claude/${instance}"), "web.2 stays a dir");
        assert!(!is_file("${sharedVolumes}/${devcontainerId}"));
        assert!(!is_file("${sharedVolumes}"));
        assert!(is_file("${sharedVolumes}/${devcontainerId}.json"));
        assert!(is_file("${sharedVolumes}/creds.json"));
        assert!(is_file("/abs/a.b/state.toml"));
        assert!(!is_file("/abs/a.b/state"));
        assert!(!is_file("${sharedVolumes}/.zshrc"), "leading dots don't count");
        assert!(is_file("${sharedVolumes}/.env.local"));
        assert!(!is_file("${sharedVolumes}/claude/"));
        assert!(!is_file("${sharedVolumes}/creds.json/"), "a trailing slash names a dir");
        assert!(!is_file("${sharedVolumes}/${devcontainerId}.d/"));
        assert!(!is_file("${sharedVolumes}/${localEnv:NAME:x.json}"), "a default is part of its variable");
    }

    #[test]
    fn a_source_kind_overrides_the_guess_both_ways_and_never_reaches_the_runtime() {
        let shorthand = |spec: &str| Mount::Shorthand(spec.into()).resolve(&ctx());
        let dir = shorthand("source=/s/foo.d,target=/t,source-kind=dir").unwrap();
        assert!(!dir.source_is_file);
        assert_eq!(dir.to_arg(), "type=bind,source=/s/foo.d,target=/t");
        let file = shorthand("type=bind,source-kind=file,source=/s/token,target=/t,ro").unwrap();
        assert!(file.source_is_file);
        assert_eq!(file.to_arg(), "type=bind,source=/s/token,target=/t,readonly");
        let object = |kind: &str, source: &str| {
            Mount::Object(MountObject {
                kind: None,
                source: Some(source.into()),
                target: "/t".into(),
                readonly: None,
                source_kind: Some(kind.into()),
            })
            .resolve(&ctx())
        };
        assert!(!object("dir", "/s/foo.d").unwrap().source_is_file);
        assert!(object("file", "/s/token").unwrap().source_is_file);
        assert_eq!(object("file", "/s/token").unwrap().to_arg(), "type=bind,source=/s/token,target=/t");

        let err = |r: Result<ResolvedMount>| r.unwrap_err().to_string();
        let volume = err(shorthand("type=volume,source=v,target=/t,source-kind=dir"));
        assert!(volume.contains("bind mounts only, not `volume`"), "{volume}");
        let tmpfs = Mount::Object(MountObject {
            kind: Some("tmpfs".into()),
            source: None,
            target: "/t".into(),
            readonly: None,
            source_kind: Some("file".into()),
        });
        assert!(err(tmpfs.resolve(&ctx())).contains("bind mounts only"));
        let bad = err(shorthand("source=/s/x,target=/t,source-kind=socket"));
        assert!(bad.contains("unknown mount source kind `socket`"), "{bad}");
        assert!(err(object("File", "/s/x")).contains("unknown mount source kind `File`"));
        assert!(err(shorthand("source=/s/x,target=/t,source-kind")).contains("needs a value"));
    }

    #[test]
    fn a_source_kind_parses_from_toml_in_both_forms() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
mounts = [
  { source = "/s/foo.d", target = "/a", sourceKind = "dir" },
  "source=/s/token,target=/b,source-kind=file",
]
"#,
        )
        .unwrap();
        let mounts = config.resolve_sandbox("s").unwrap().properties.mounts.unwrap();
        let resolved: Vec<_> = mounts.iter().map(|m| m.resolve(&ctx()).unwrap().source_is_file).collect();
        assert_eq!(resolved, [false, true]);
    }

    #[test]
    fn devcontainer_id_is_the_instance_and_marks_volume_per_instance_but_a_shared_named_volume_is_not_its_to_delete() {
        let m = Mount::Object(MountObject {
            kind: Some("volume".into()),
            source: Some("dind-var-lib-docker-${devcontainerId}".into()),
            target: "/var/lib/docker".into(),
            readonly: None,
            source_kind: None,
        });
        let resolved = m.resolve(&ctx()).unwrap();
        assert_eq!(resolved.source.as_deref(), Some("dind-var-lib-docker-repo-2"));
        assert!(resolved.per_instance);
        let m = Mount::Shorthand("type=volume,source=cache-${instance},target=/c".into());
        assert!(m.resolve(&ctx()).unwrap().per_instance);
        let m = Mount::Shorthand("type=volume,source=pnpm-store,target=/p".into());
        assert!(!m.resolve(&ctx()).unwrap().per_instance);
    }

    #[test]
    fn mount_shorthand_resolves_and_substitutes() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
mounts = ["source=${configDir}/shared-volumes/cargo,target=/root/.cargo,type=bind"]
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert!(props.ignored().is_empty());
        let resolved = props.mounts.as_ref().unwrap()[0].resolve(&ctx()).unwrap();
        assert_eq!(resolved.source.as_deref(), Some("/cfg/shared-volumes/cargo"));
        assert_eq!(resolved.target, "/root/.cargo");
        assert_eq!(resolved.kind, "bind");
        assert_eq!(
            resolved.to_arg(),
            "type=bind,source=/cfg/shared-volumes/cargo,target=/root/.cargo"
        );
    }

    #[test]
    fn mount_object_form_with_readonly() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
mounts = [{ source = "${localWorkspaceFolder}/x", target = "/x", readonly = true }]
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        let resolved = props.mounts.as_ref().unwrap()[0].resolve(&ctx()).unwrap();
        assert_eq!(resolved.source.as_deref(), Some("/home/u/repo/x"));
        assert!(resolved.readonly);
        assert_eq!(resolved.to_arg(), "type=bind,source=/home/u/repo/x,target=/x,readonly");
    }

    #[test]
    fn mount_localenv_expands_from_host() {
        let expected = format!("type=bind,source={}/c,target=/c", std::env::var("PATH").unwrap());
        let config = Config::parse(
            "[sandbox.s]\nimage = \"alpine\"\nmounts = [\"source=${localEnv:PATH}/c,target=/c\"]",
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        let resolved = props.mounts.as_ref().unwrap()[0].resolve(&ctx()).unwrap();
        assert_eq!(resolved.to_arg(), expected);
    }

    #[test]
    fn local_env_default_applies_only_when_unset_and_set_to_empty_is_set() {
        let env = |name: &str| match name {
            "SET" => Some("v".to_string()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let allow_all = |_: &str| true;
        let r = |expr: &str| resolve_var_with(expr, &ctx(), allow_all, env);
        assert_eq!(r("localEnv:SET").as_deref(), Some("v"));
        assert_eq!(r("localEnv:SET:d").as_deref(), Some("v"));
        assert_eq!(r("localEnv:EMPTY:d").as_deref(), Some(""));
        assert_eq!(r("localEnv:UNSET:d").as_deref(), Some("d"));
        assert_eq!(r("localEnv:UNSET").as_deref(), Some(""));
        assert_eq!(r("localEnv:UNSET:").as_deref(), Some(""));
        assert_eq!(r("localEnv:UNSET:http://h:8080/x").as_deref(), Some("http://h:8080/x"));
        assert_eq!(
            substitute("${localEnv:DEVSANDBOX_TEST_SURELY_UNSET:fall:back}/x", &ctx()),
            "fall:back/x"
        );
        assert_eq!(substitute("${localEnv:PATH:d}", &ctx()), std::env::var("PATH").unwrap());
    }

    #[test]
    fn local_env_gate_sees_the_name_and_refusal_stays_verbatim() {
        let env = |_: &str| Some("secret".to_string());
        let gate = |name: &str| {
            assert!(!name.contains(':'), "gate got `{name}`");
            name == "OK"
        };
        assert_eq!(resolve_var_with("localEnv:OK:d", &ctx(), gate, env).as_deref(), Some("secret"));
        assert_eq!(resolve_var_with("localEnv:GH:d", &ctx(), gate, env), None);
        assert_eq!(resolve_var_with("localEnv:GH", &ctx(), gate, env), None);
    }

    #[test]
    fn container_env_default_applies_only_when_unset() {
        let sandbox = BTreeMap::from([("EMPTY".into(), String::new())]);
        let env = ContainerEnv { sandbox, image: image_env(), home: "/home/node".into() };
        let with = MountContext { container_env: Some(&env), ..ctx() };
        assert_eq!(substitute("${containerEnv:LANG:d}", &with), "C.UTF-8");
        assert_eq!(substitute("${containerEnv:EMPTY:d}", &with), "");
        assert_eq!(substitute("${containerEnv:HOME:d}", &with), "/home/node");
        assert_eq!(substitute("${containerEnv:UNSET:a:b}", &with), "a:b");
        assert_eq!(substitute("${containerEnv:UNSET}", &with), "");
        assert_eq!(substitute("${containerEnv:UNSET:d}", &ctx()), "${containerEnv:UNSET:d}");
    }

    #[test]
    fn mount_bind_without_source_errors() {
        let config =
            Config::parse("[sandbox.s]\nimage = \"alpine\"\nmounts = [\"target=/x,type=bind\"]")
                .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert!(props.mounts.as_ref().unwrap()[0].resolve(&ctx()).is_err());
    }

    #[test]
    fn mount_unknown_variable_left_verbatim() {
        assert_eq!(substitute("${nope}/x", &ctx()), "${nope}/x");
        assert_eq!(substitute("a/${configDir}/b", &ctx()), "a//cfg/b");
    }

    #[test]
    fn arrays_concatenate_on_merge() {
        let config = Config::parse(
            r#"
[template.base]
mounts = ["source=/a,target=/a,type=bind"]
customizations.vscode.extensions = ["a.one"]

[sandbox.s]
extends = "base"
image = "alpine"
mounts = ["source=/b,target=/b,type=bind"]
customizations.vscode.extensions = ["b.two"]
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.mounts.as_ref().unwrap().len(), 2);
        assert_eq!(
            props.vscode_extensions(),
            Some(&["a.one".to_string(), "b.two".to_string()][..])
        );
    }

    #[test]
    fn persist_shell_history_parses_and_merges() {
        let config = Config::parse(
            r#"
[template.base]
persist-shell-history = true

[sandbox.s]
extends = "base"
image = "alpine"
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.persist_shell_history, Some(true));
        assert!(props.ignored().is_empty());
    }

    #[test]
    fn worktree_branch_parses_and_is_not_ignored() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
worktree-branch = "feat/${instance}"
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.worktree_branch.as_deref(), Some("feat/${instance}"));
        assert!(props.ignored().is_empty());
    }

    #[test]
    fn worktree_branch_merges_through_template() {
        let config = Config::parse(
            r#"
[template.base]
worktree-branch = "team/${instance}"

[sandbox.s]
extends = "base"
image = "alpine"
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.worktree_branch.as_deref(), Some("team/${instance}"));
    }

    #[test]
    fn worktree_base_parses_and_is_not_ignored() {
        let config = Config::parse(
            r#"
[sandbox.s]
image = "alpine"
worktree-base = "origin/develop"
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.worktree_base.as_deref(), Some("origin/develop"));
        assert!(props.ignored().is_empty());
    }

    #[test]
    fn worktree_include_and_link_concatenate_through_template() {
        let config = Config::parse(
            r#"
[template.base]
worktree-include = [".vscode/tasks.json"]
worktree-link = [".env"]

[sandbox.s]
extends = "base"
image = "alpine"
worktree-include = ["!.vscode/tasks.json"]
worktree-link = [".env.local"]
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(
            props.worktree_include.as_deref(),
            Some(&[".vscode/tasks.json".to_string(), "!.vscode/tasks.json".to_string()][..])
        );
        assert_eq!(
            props.worktree_link.as_deref(),
            Some(&[".env".to_string(), ".env.local".to_string()][..])
        );
        assert!(props.ignored().is_empty());
    }

    #[test]
    fn shell_rc_concatenates_through_template() {
        let config = Config::parse(
            r#"
[template.base]
shell-rc = ["${configDir}/shell/aliases.sh"]

[sandbox.s]
extends = "base"
image = "alpine"
shell-rc = ["./env.sh"]
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(
            props.shell_rc.as_deref(),
            Some(&["${configDir}/shell/aliases.sh".to_string(), "./env.sh".to_string()][..])
        );
        assert!(props.ignored().is_empty());
    }

    #[test]
    fn extends_list_merges_left_to_right() {
        let config = Config::parse(
            r#"
[template.node]
image = "node"
containerEnv = { A = "1" }
customizations.vscode.extensions = ["node.ext"]

[template.rust]
containerEnv = { B = "2" }
customizations.vscode.extensions = ["rust.ext"]

[sandbox.s]
extends = ["node", "rust"]
folder = "."
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.image.as_deref(), Some("node"));
        let env = props.container_env.as_ref().unwrap();
        assert_eq!(env["A"], "1");
        assert_eq!(env["B"], "2");
        assert_eq!(
            props.vscode_extensions(),
            Some(&["node.ext".to_string(), "rust.ext".to_string()][..])
        );
    }

    #[test]
    fn extends_resolves_recursively() {
        let config = Config::parse(
            r#"
[template.base]
image = "alpine"
containerEnv = { BASE = "1" }

[template.mid]
extends = "base"
containerEnv = { MID = "2" }

[sandbox.s]
extends = "mid"
folder = "."
"#,
        )
        .unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        assert_eq!(props.image.as_deref(), Some("alpine"));
        let env = props.container_env.as_ref().unwrap();
        assert_eq!(env["BASE"], "1");
        assert_eq!(env["MID"], "2");
    }

    #[test]
    fn extends_cycle_errors() {
        let config = Config::parse(
            r#"
[template.a]
extends = "b"
[template.b]
extends = "a"
[sandbox.s]
extends = "a"
"#,
        )
        .unwrap();
        let err = config.resolve_sandbox("s").unwrap_err().to_string();
        assert!(err.contains("cyclic"), "{err}");
    }

    #[test]
    fn caches_expand_to_known_specs() {
        let (source, target, env) = known_cache("cargo").unwrap();
        assert_eq!(source, "cargo");
        assert_eq!(target, "/var/cache/devsandbox/cargo");
        assert_eq!(env, &["CARGO_HOME"]);
        assert!(known_cache("nope").is_none());
    }

    #[test]
    fn caches_bind_their_public_registry_hosts() {
        assert_eq!(cache_hosts("npm"), ["registry.npmjs.org"]);
        assert_eq!(cache_hosts("pnpm"), ["registry.npmjs.org"]);
        assert_eq!(cache_hosts("yarn"), ["registry.npmjs.org", "registry.yarnpkg.com"]);
        assert_eq!(cache_hosts("cargo"), ["index.crates.io", "static.crates.io"]);
        for name in ["go", "pip", "nope"] {
            assert!(cache_hosts(name).is_empty(), "{name}");
        }
        let props = |caches: &str| {
            let config = Config::parse(&format!("[sandbox.s]\nimage = \"x\"\ncaches = {caches}\n")).unwrap();
            config.resolve_sandbox("s").unwrap().properties
        };
        assert_eq!(
            props(r#"["yarn", { name = "npm", scope = "global" }, "go", "cargo"]"#).cache_hosts(),
            ["index.crates.io", "registry.npmjs.org", "registry.yarnpkg.com", "static.crates.io"]
        );
        assert!(props(r#"["pip"]"#).cache_hosts().is_empty());
    }

    #[test]
    fn cache_entries_are_names_or_tables_and_the_last_per_name_wins() {
        let config = Config::parse(
            r#"
[template.base]
image = "alpine"
caches = ["pnpm", { name = "cargo", scope = "global" }, "go"]
[sandbox.s]
extends = "base"
caches = ["cargo", { name = "pnpm", scope = "global" }, { name = "npm" }]
"#,
        )
        .unwrap();
        let sandbox = config.resolve_sandbox("s").unwrap();
        assert_eq!(
            sandbox.properties.caches(),
            [
                ("go", CacheScope::Instance),
                ("cargo", CacheScope::Instance),
                ("pnpm", CacheScope::Global),
                ("npm", CacheScope::Instance),
            ]
        );
        for bad in [r#"caches = [{ name = "cargo", scope = "sandbox" }]"#, r#"caches = [{ name = "cargo", scop = "global" }]"#] {
            let config = Config::parse(&format!("[sandbox.s]\nimage = \"alpine\"\n{bad}")).unwrap();
            assert!(config.resolve_sandbox("s").is_err(), "{bad}");
        }
    }

    #[test]
    fn cache_targets_avoid_home_dirs_so_a_non_root_user_can_reach_every_target() {
        for name in SUPPORTED_CACHES {
            let (_, target, _) = known_cache(name).unwrap();
            assert!(target.starts_with("/var/cache/devsandbox/"), "{name}: {target}");
        }
    }

    #[test]
    fn service_scope_defaults_to_isolated() {
        let config = Config::parse("[services.db]\nimage = \"postgres:16\"").unwrap();
        let svc = config.resolve_service("db").unwrap();
        assert_eq!(svc.spec.scope, ServiceScope::Isolated);
    }

    #[test]
    fn service_scope_global_parses() {
        let config =
            Config::parse("[services.db]\nimage = \"postgres:16\"\nscope = \"global\"").unwrap();
        let svc = config.resolve_service("db").unwrap();
        assert_eq!(svc.spec.scope, ServiceScope::Global);
    }

    #[test]
    fn service_requires_image_xor_build() {
        let neither = Config::parse("[services.db]\nenv = { X = \"1\" }").unwrap();
        assert!(neither.resolve_service("db").unwrap_err().to_string().contains("image"));
        let both = Config::parse(
            "[services.db]\nimage = \"postgres:16\"\nbuild = { dockerfile = \"Dockerfile\" }",
        )
        .unwrap();
        assert!(both.resolve_service("db").unwrap_err().to_string().contains("only one"));
    }

    #[test]
    fn service_host_requirements_parse_and_hash() {
        let svc = |toml: &str| {
            Config::parse(&format!("[services.db]\nimage = \"postgres:16\"\n{toml}"))
                .unwrap()
                .resolve_service("db")
                .unwrap()
        };
        let plain = svc("");
        assert_eq!(plain.spec.host_requirements, None);
        let gpu = svc("hostRequirements.gpu = \"optional\"");
        assert_eq!(
            gpu.spec.host_requirements.as_ref().and_then(HostRequirements::gpu_need),
            Some(GpuNeed::Optional)
        );
        assert_ne!(plain.config_hash, gpu.config_hash);
        let yaml = Config::parse_yaml(
            "services:\n  db:\n    image: postgres:16\n    hostRequirements:\n      gpu: optional\n",
        )
        .unwrap()
        .resolve_service("db")
        .unwrap();
        assert_eq!(yaml.spec.host_requirements, gpu.spec.host_requirements);
        assert_eq!(yaml.config_hash, gpu.config_hash);
        let bad = Config::parse("[services.db]\nimage = \"x\"\nhostRequirements.gpu = \"yes\"")
            .unwrap()
            .resolve_service("db")
            .unwrap_err()
            .to_string();
        assert!(bad.contains("optional"), "{bad}");
    }
}
