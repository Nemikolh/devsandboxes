//! `run`: create and start an instance, and `materialize`, which `rebuild`
//! shares (docs/architecture/instances/lifecycle.md).
//!
//! The record goes in first, so whatever is made from there on can be rolled
//! back or found by `rm`; every host- or runtime-addressed name keys off the
//! persistent `instance_id`, so a rename moves nothing. The worker policy and
//! the member key's guard see the final argv, which is everything the runtime
//! gets. Printing is the caller's: plain `run` prints the name, `run --json`
//! a [`RunRecord`], autostart and the dashboard their own lines.

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config::{
    sandbox_build_inputs, short_hash, substitute, Config, ContainerEnv, MountContext, ResolvedSandbox, CONFIG_FILE,
};
use crate::runtime::{default_runtime, Backend, NAME_PREFIX};
use crate::state::{Container, Instance, Phase, State};

use super::{container_drift, pick, services};

pub(crate) mod cancel;
mod binds;
pub(crate) mod cgroup;
pub(crate) mod claims;
pub(crate) mod clone;
#[cfg(unix)]
mod codex_home;
mod editor;
mod facts;
mod folders;
pub(crate) mod git;
#[cfg(unix)]
mod go_build;
mod gpu;
pub(crate) mod host;
#[cfg(unix)]
pub(crate) mod host_logins;
#[cfg(unix)]
pub(crate) mod host_session;
mod identity;
mod image;
mod isolation;
mod lifecycle;
mod mounts;
mod native;
pub(crate) mod notes;
mod origin;
#[cfg(unix)]
pub(crate) mod os_sandbox;
pub(crate) mod pin;
pub(crate) mod ports;
pub(crate) mod profile;
mod progress;
pub(crate) mod remotes;
mod ssh_agent;
pub(crate) mod tool_env;
mod worktree;

#[cfg(unix)]
pub(crate) use claims::refresh_trust;
pub(crate) use claims::{git_check, signs_git};
pub use claims::{NeedsApproval, Unapproved};
pub(crate) use claims::{parse_unapproved, refusal};
pub(crate) use clone::refresh as refresh_clone;
pub(crate) use editor::write_vscode_name_config;
pub(crate) use git::{check_repo, host_git, host_git_bare, host_git_new, read_origin};
pub(crate) use origin::{fetch_trusted_origin, Fetched, Refs};
pub(crate) use gpu::{check_gpus, gpu_decision};
pub(crate) use isolation::{check_rebuild, check_start, isolation_on};
pub(crate) use lifecycle::{exec_lifecycle, hook_steps, Hook};
pub(crate) use ssh_agent::{
    ssh_agent_dir, ssh_agent_link_path, ssh_agent_refresh, SSH_AGENT_TARGET,
};
use image::{feature_container_opts, image_for, privileged_decision};
use lifecycle::run_host_commands;
use mounts::{
    global_cache_warning, instance_bind_warnings, merge_volumes, provision_shell_history, resolve_caches,
    resolve_folders, resolve_mounts, resolve_shell_rc, shell_rc_wiring, sort_parents_first, write_workspace_file,
    ResolvedMounts,
};
pub(crate) use progress::{OnFailure, Tracker};
pub(crate) use tool_env::BrowserSandbox;
use ssh_agent::ssh_agent_forward;
use worktree::{
    copy_worktree_includes, create_worktree, git_companion_mount, link_shared_files, lock_worktree, worker_skip_warning,
};
pub(crate) use worktree::{instance_at, lock_instance_worktrees, parse_worktree_list, unlock_worktree};
pub(crate) use binds::check_argv as check_bind_argv;
pub(crate) use facts::{accounts, image_facts};
pub(crate) use identity::{create_args, plan_for};
pub(crate) use image::{feature_option_values, enabled_features, features_image};
pub(crate) use mounts::{creatable_feature_source, guard_create, provision_bind_source, shared_volumes};

pub const DEFAULT_WORKTREE_BRANCH: &str = "sandbox/${instance}";

#[derive(Debug, Clone, Default)]
pub struct RunExtras {
    pub reprobe: bool,
    pub env: Vec<(String, String)>,
    pub dispatcher: Option<String>,
    pub profile: Option<String>,
    pub placement: Option<String>,
    pub unapproved: Unapproved,
    pub no_host: bool,
}

pub fn run(
    dir: &Path,
    sandbox_name: Option<String>,
    instance_name: Option<String>,
    branch_override: Option<String>,
    base_override: Option<String>,
    extras: RunExtras,
) -> Result<Option<String>> {
    #[cfg(unix)]
    crate::serve::fleet::mesh::check_root(dir)?;
    let _notes = notes::Capture::start();
    if extras.dispatcher.is_some()
        && branch_override.as_deref().is_some_and(|b| !crate::devsbd::control::valid_branch(b))
    {
        bail!("bad --branch for a dispatcher child: use {}", crate::devsbd::control::BRANCH_RULES);
    }
    if extras.dispatcher.is_some() {
        if let Some((k, _)) = extras.env.iter().find(|(k, _)| crate::devsbd::control::denied_env(k)) {
            bail!("--env `{k}` may not be set by a dispatcher");
        }
    }
    if let Some(id) = &extras.placement {
        check_placement(dir, id)?;
    }
    let config = match Config::load(dir) {
        Ok(config) if !config.sandboxes.is_empty() => config,
        _ => return offer_example_config(dir).map(|()| None),
    };

    let sandbox_name = match sandbox_name {
        Some(name) => name,
        None => {
            let names: Vec<&str> = config.sandboxes.keys().map(String::as_str).collect();
            if !std::io::stdin().is_terminal() {
                return Err(crate::missing_argument("run", &["<SANDBOX>"], Some(format!("available: {}", names.join(", ")))));
            }
            names[pick("Select a sandbox", &names)?].to_string()
        }
    };
    let sandbox = config.resolve_sandbox(&sandbox_name)?;
    let props = &sandbox.properties;
    crate::worker_policy::enforce(dir, |p| p.check_config(dir, &config, &sandbox))?;
    let services_on = host::services_on(&sandbox, default_runtime());
    if sandbox.on_host() {
        host::check_asked_here(&sandbox_name, &extras)?;
        ports::refuse_env(props.port_env.as_ref().unwrap_or(&BTreeMap::new()), &extras.env)?;
        if let Some(on) = services_on {
            pin::check_services(&sandbox_name, props.services.as_deref().unwrap_or_default(), on, pin::ask)?;
        }
    } else if let Some(runtime) = props.runtime {
        pin::check(&sandbox_name, runtime, pin::ask)?;
    } else if !crate::runtime::installed::installed() {
        bail!(
            "this host has no container runtime ({}): it drives other machines \
             (`devsandbox run <machine>/{sandbox_name}`) but runs no sandbox itself",
            crate::runtime::installed::missing_note(crate::runtime::default_runtime())
        );
    }

    let ignored = props.ignored();
    if !ignored.is_empty() {
        notes::warn(format_args!("ignoring unsupported properties: {}", ignored.join(", ")));
    }

    let folder = sandbox
        .folder()
        .with_context(|| format!("sandbox `{sandbox_name}` has no `folder`"))?;
    let folder = dir
        .join(folder)
        .canonicalize()
        .with_context(|| missing_folder(dir, "sandbox folder", folder))?;
    crate::worker_policy::enforce(dir, |p| p.check_path(&folder, "`folder`"))?;
    let basename = folder
        .file_name()
        .context("sandbox folder has no basename")?
        .to_string_lossy()
        .into_owned();
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let checkout = (props.checkout.unwrap_or_default() == crate::config::Checkout::Clone).then(|| folder.clone());
    let folder = match &checkout {
        Some(checkout) => clone::path(&config_dir, checkout),
        None => folder,
    };
    let config_dir_str = config_dir.to_string_lossy().into_owned();
    let folder_str = checkout.as_deref().unwrap_or(&folder).to_string_lossy().into_owned();
    let shared_volumes = config_dir.join("shared-volumes").to_string_lossy().into_owned();

    let mut state = State::load()?;
    let project = services::project_id(dir)?;
    let placed = extras.placement.is_some();
    let profile = if placed {
        profile::as_sent(&config, &sandbox_name, &sandbox, extras.profile.as_deref())?
    } else {
        let chosen = profile::choose(&config, &sandbox_name, &sandbox, &state, &project, extras.profile.as_deref())?;
        if let Some(note) = chosen.note {
            notes::line(note);
        }
        chosen.profile
    };
    let remember = extras.profile.is_some() && extras.dispatcher.is_none() && !placed;
    let extras = RunExtras { profile: profile.clone(), ..extras };
    let instance = match instance_name {
        Some(name) => {
            super::check_instance_name(&name).map_err(anyhow::Error::msg)?;
            name
        }
        None => {
            let name = default_instance_name(&state, &sandbox_name);
            super::check_instance_name(&name).map_err(|why| {
                anyhow::anyhow!("{why}: it comes from sandbox `{}`; `--name` picks another", sandbox_name.escape_debug())
            })?;
            name
        }
    };

    if state.instances.contains_key(&instance) {
        bail!(
            "instance `{instance}` already exists; `devsandbox start {instance}` restarts it, \
             `devsandbox rm {instance}` frees the name"
        );
    }
    let instance_id = unique_instance_id(&state, &instance);
    let container_name = format!("{NAME_PREFIX}{instance_id}");
    let rt = (!sandbox.on_host()).then(|| crate::runtime::of(pin::runtime_for(None, props.runtime, default_runtime())));
    if let Some(rt) = rt {
        isolation_on(rt, props.isolation)?;
    }
    if let Some(rt) = rt
        && rt.is_running(&container_name)?.is_some()
    {
        let labeled = rt.label(&container_name, DISPATCHER_LABEL)?;
        let leftovers: Vec<PathBuf> = [
            config_dir.join(".worktrees").join(&instance_id),
            config_dir.join(".worktrees").join(format!("{instance_id}.folders")),
        ]
        .into_iter()
        .filter(|p| p.exists())
        .collect();
        orphan_check(&container_name, extras.dispatcher.as_deref(), labeled.as_deref(), &leftovers)?;
        notes::warn(format_args!(
            "removing orphaned container `{container_name}`: a child of this dispatcher \
             no longer in state, with no worktree left"
        ));
        let project = services::project_id(&config_dir)?;
        super::rm::remove_container(rt, &container_name, &project, &instance_id);
    }

    let var_ctx = MountContext {
        config_dir: &config_dir_str,
        workspace_folder: &folder_str,
        workspace_folder_basename: &basename,
        shared_volumes: &shared_volumes,
        instance: &instance_id,
        container_env: None,
    };

    let use_worktree = base_in_use(&state, &folder) || extras.dispatcher.is_some();
    let planned_worktree = config_dir.join(".worktrees").join(&instance_id);

    let instance_folder = if use_worktree { planned_worktree.clone() } else { folder.clone() };
    let os_sandbox = match sandbox.on_host() {
        true => host::settle_sandbox(&sandbox_name, props, &var_ctx, &instance_folder, &folder)?,
        false => Default::default(),
    };

    let provisional = Instance {
        sandbox: sandbox_name.clone(),
        instance_id: instance_id.clone(),
        project: project.clone(),
        container: rt.map_or(Container::OnHost, |_| Container::Named(container_name)),
        runtime: rt.map(|rt| rt.runtime()),
        services_on,
        folder: instance_folder,
        base_folder: folder.clone(),
        checkout: checkout.clone(),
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
        dispatcher: extras.dispatcher.clone(),
        profile: profile.clone(),
        placement: extras.placement.clone(),
        config_dir: Some(config_dir.clone()),
        extra_env: effective_extra_env(&extras.env, None),
        forwarded_ports: Default::default(),
        ports: Default::default(),
        done: None,
        incarnation: None,
        intercept: None,
        claims: Vec::new(),
        endpoints: Vec::new(),
        os_sandbox,
        github_repos: Vec::new(),
        resend: None,
        placer_access: None,
        build_notes: Vec::new(),
        git_env: Default::default(),
        progress: None,
        created_unix: Instance::now(),
    };
    let fetcher = {
        let workspace = substitute(&props.workspace_folder.clone().unwrap_or_else(|| format!("/workspaces/{basename}")), &var_ctx);
        let extra = resolve_folders(dir, &var_ctx, &workspace, props)?;
        let off = |target: Option<&str>| crate::git_guard::off(props, &var_ctx, target);
        let fenced = std::iter::once(folder.as_path()).chain(extra.iter().map(|f| f.host.as_path()));
        let base = |f: &mounts::ResolvedFolder| f.checkout.as_ref().map_or_else(|| f.host.clone(), |c| clone::path(&config_dir, c));
        crate::git_guard::Fetcher {
            instance: instance.clone(),
            github: crate::git_guard::Github::of(&remotes::fence_of(&state, fenced), props.access.as_ref(), profile.as_deref()),
            binds: std::iter::once((folder.clone(), off(None))).chain(extra.iter().map(|f| (base(f), off(Some(&f.target))))).collect(),
        }
    };
    let mut tracker = Tracker::new(&instance_id, Phase::Preparing);
    let provisional = Instance { progress: Some(tracker.progress()), ..provisional };
    let wanted = ports::Wanted::of(&config, props)?;
    let _cancel = cancel::catch();
    let given = State::update(|fresh| {
        claim_name(fresh, &instance, &instance_id)?;
        let ports = wanted.given(fresh, ports::free_here).with_context(|| format!("sandbox `{sandbox_name}`"))?;
        fresh.instances.insert(instance.clone(), Instance { ports: ports.clone(), ..provisional });
        if let Some(p) = profile.filter(|_| remember) {
            profile::remember(fresh, &project, &sandbox_name, &p);
        }
        Ok(ports)
    })?;
    let log = crate::build_log::open(&instance_id);
    for (name, port) in &given {
        eprintln!("{}", ports::line(name, *port, wanted.preferred(name)));
    }

    let mut branch_start = None;
    let result = (|| {
        let fence = binds::Fence::for_run(dir, &state, &instance_id);
        let bound = checkout.as_deref().unwrap_or(&folder);
        fence.check_path(&bound.to_string_lossy(), "`folder`")?;
        if checkout.is_some() {
            fence.check_path(&folder.to_string_lossy(), "the clone of `folder`")?;
        }
        crate::git_guard::record(&[crate::git_guard::Bind { base: bound, worktree: None, off: false }]);
        if let Some(checkout) = &checkout {
            clone::ensure_at(&folder, checkout)?;
            clone::refresh(&folder, checkout);
        }
        let (source, worktree, branch, branch_created) =
            prepare_worktree(&folder, use_worktree, &planned_worktree, branch_override, base_override, &extras, props, &var_ctx, &state, &fetcher)?;
        let source = if sandbox.on_host() { source.canonicalize().unwrap_or(source) } else { source };
        if branch_created && worktree.is_some() {
            branch_start = worktree.as_deref().and_then(|wt| progress::commit_of(wt, "HEAD"));
        }
        tracker.record(|i| {
            i.folder = source.clone();
            i.worktree = worktree.clone();
            i.branch = branch.clone();
            i.branch_created = branch_created;
        })?;
        if sandbox.on_host() {
            let made = host::Made {
                dir,
                config: &config,
                instance: &instance,
                folder: &folder,
                source: &source,
                worktree: worktree.as_deref(),
                checkout: checkout.as_deref(),
            };
            return host::materialize(&made, props, &var_ctx, &mut tracker);
        }
        materialize(
            dir,
            &config,
            &sandbox_name,
            &sandbox,
            &instance,
            &instance_id,
            &source,
            &folder,
            checkout.clone(),
            worktree,
            branch,
            branch_created,
            &extras,
            &mut state,
            &mut tracker,
        )
    })();
    let result = result.map_err(|e| {
        let outcome = tracker.on_failure(true, &e);
        match outcome {
            OnFailure::RollBack => progress::rollback(&instance_id, branch_start.as_deref()),
            OnFailure::KeepFailed => tracker.fail(&e),
        }
        if cancel::requested() {
            return anyhow::anyhow!("`{instance}` {}: rolled back", cancel::CANCELLED);
        }
        match outcome {
            OnFailure::RollBack => e,
            OnFailure::KeepFailed if sandbox.on_host() => anyhow::anyhow!("{e:#}; {}", host::kept_hint(&instance)),
            OnFailure::KeepFailed => anyhow::anyhow!("{e:#}; {}", kept_hint(&instance)),
        }
    });
    log.outcome(result).map(|()| Some(instance))
}

fn save_record(fresh: &mut State, instance: &str, mut record: Instance) -> Instance {
    if let Some(on_disk) = fresh.instances.get(instance).filter(|i| i.instance_id == record.instance_id) {
        crate::credentials::instance::keep_minted(&mut record.claims, &on_disk.claims);
        if record.placement.is_some() && on_disk.placement == record.placement && on_disk.placer_access.is_some() {
            record.placer_access = on_disk.placer_access.clone();
            crate::credentials::instance::keep_placer_state(&mut record.claims, &on_disk.claims);
        }
    }
    fresh.instances.insert(instance.to_string(), record.clone());
    record
}

#[cfg(unix)]
fn check_placement(dir: &Path, id: &str) -> Result<()> {
    let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))?;
    crate::serve::fleet::placements::check_placed_run(&data, dir, id)
}

#[cfg(not(unix))]
fn check_placement(_: &Path, _: &str) -> Result<()> {
    bail!("--placement: a placed run needs the host daemon, which is unix-only")
}

pub(super) fn missing_folder(dir: &Path, what: &str, config: &str) -> String {
    #[cfg(unix)]
    if let Some(text) = crate::serve::fleet::code::folders::missing_here(dir, what, config) {
        return text;
    }
    format!("{what} `{config}` does not exist")
}

fn claim_name(state: &State, instance: &str, instance_id: &str) -> Result<()> {
    if state.instances.contains_key(instance) {
        bail!(
            "instance `{instance}` already exists; `devsandbox start {instance}` restarts it, \
             `devsandbox rm {instance}` frees the name"
        );
    }
    if state.instances.values().any(|i| i.instance_id == instance_id) {
        bail!("instance id `{instance_id}` was just taken by another `run`; retry");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, reason = "the worktree decision reads the folder, the overrides, the extras, the config, the state and who fetches")]
fn prepare_worktree(
    folder: &Path,
    use_worktree: bool,
    planned: &Path,
    branch_override: Option<String>,
    base_override: Option<String>,
    extras: &RunExtras,
    props: &crate::config::SandboxProperties,
    var_ctx: &MountContext,
    state: &State,
    fetcher: &crate::git_guard::Fetcher,
) -> Result<(PathBuf, Option<PathBuf>, Option<String>, bool)> {
    Ok(if use_worktree {
        let explicit_branch = branch_override.is_some();
        let branch = worktree_branch(
            branch_override,
            extras.dispatcher.is_some(),
            props.worktree_branch.as_deref(),
            var_ctx,
        );
        let wt = planned.to_path_buf();
        let base_ref = base_override.or_else(|| props.worktree_base.clone());
        let created =
            create_worktree(folder, &wt, &branch, base_ref.as_deref(), explicit_branch, state, fetcher)?;
        (wt.clone(), Some(wt), Some(branch), created)
    } else {
        (folder.to_path_buf(), None, None, true)
    })
}

fn orphan_check(
    container: &str,
    dispatcher: Option<&str>,
    labeled: Option<&str>,
    leftovers: &[PathBuf],
) -> Result<()> {
    let Some(dispatcher) = dispatcher.filter(|d| labeled == Some(*d)) else {
        bail!(
            "container `{container}` already exists but is not in state; \
             remove it or pick another --name"
        );
    };
    if let Some(path) = leftovers.first() {
        bail!(
            "container `{container}` (a child of dispatcher `{dispatcher}`) already exists but is \
             not in state, and its worktree `{}` is still on disk; check it for work, then remove \
             both on the host (`git worktree remove`, then the container)",
            path.display()
        );
    }
    Ok(())
}

/// `run --json` payload: where the new instance lives, so a programmatic
/// caller can exec into it or open its folder without a follow-up `ps`.
/// Field names and meanings match [`crate::snapshot::InstanceRow`] where they
/// overlap, except `worktree`, which is the path here (not a flag): a caller
/// that just created the instance needs to know where it is. Runtime-derived
/// fields (status, cpu, drift) are left to `ps --json`.
#[derive(Debug, serde::Serialize)]
pub struct RunRecord {
    /// Instance name (state key); what every `<name>` argument accepts.
    pub name: String,
    /// Persistent id (`Instance::instance_id`).
    pub instance_id: String,
    pub sandbox: String,
    /// `null` for `isolation = "none"`: it runs on the host, without one.
    pub container: Option<String>,
    /// Workspace folder inside the container (`folder` when there is none).
    pub workspace: String,
    /// Host folder mounted as the workspace (the worktree for a worktree instance).
    pub folder: String,
    /// Host base repo folder the instance derives from.
    pub base_folder: String,
    /// Host worktree path, `None` when the instance runs on `base_folder`.
    pub worktree: Option<String>,
    /// Worktree branch, `None` without a worktree.
    pub branch: Option<String>,
    /// As [`crate::snapshot::InstanceRow::ports`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub ports: BTreeMap<String, u16>,
}

impl RunRecord {
    pub fn new(name: &str, info: &Instance) -> Self {
        let path = |p: &Path| p.display().to_string();
        RunRecord {
            name: name.to_string(),
            instance_id: info.instance_id.clone(),
            sandbox: info.sandbox.clone(),
            container: info.container.name().map(str::to_string),
            workspace: info.workspace.clone(),
            folder: path(&info.folder),
            base_folder: path(&info.base_folder),
            worktree: info.worktree.as_deref().map(path),
            branch: info.branch.clone(),
            ports: info.ports.clone(),
        }
    }
}

pub fn run_record_json(key: &str) -> Result<String> {
    let state = State::load()?;
    let info = state
        .instances
        .get(key)
        .with_context(|| format!("instance `{key}` missing from state after run"))?;
    serde_json::to_string_pretty(&super::Envelope::new(RunRecord::new(key, info)))
        .context("serialize run record")
}

fn worktree_branch(
    branch_override: Option<String>,
    dispatched: bool,
    pattern: Option<&str>,
    ctx: &MountContext,
) -> String {
    match branch_override {
        Some(branch) if dispatched => branch,
        Some(pattern) => substitute(&pattern, ctx),
        None => substitute(pattern.unwrap_or(DEFAULT_WORKTREE_BRANCH), ctx),
    }
}

fn effective_extra_env(
    given: &[(String, String)],
    prior: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    if given.is_empty() {
        prior.cloned().unwrap_or_default()
    } else {
        given.iter().cloned().collect()
    }
}

#[allow(clippy::too_many_arguments, reason = "materializing records every resolved part of the instance in state and the tracker")]
pub(crate) fn materialize(
    dir: &Path,
    config: &Config,
    sandbox_name: &str,
    sandbox: &ResolvedSandbox,
    instance: &str,
    instance_id: &str,
    source: &Path,
    folder: &Path,
    checkout: Option<PathBuf>,
    worktree: Option<PathBuf>,
    branch: Option<String>,
    branch_created: bool,
    extras: &RunExtras,
    state: &mut State,
    tracker: &mut Tracker,
) -> Result<()> {
    let props = &sandbox.properties;
    crate::worker_policy::enforce(dir, |p| {
        p.check_config(dir, config, sandbox)?;
        p.check_path(folder, "`folder`")
    })?;
    let acks = services::project_id(dir).ok().and_then(|p| state.identity_acks.get(&p));
    if let Some(line) = crate::config_identity::warning(&crate::config_identity::identity_findings(config), sandbox_name, acks) {
        notes::warn(line);
    }
    let prior = state.instances.get(instance);
    let rt = crate::runtime::of(pin::runtime_for(prior, props.runtime, default_runtime()));
    let dispatcher = extras
        .dispatcher
        .clone()
        .or_else(|| prior.and_then(|i| i.dispatcher.clone()));
    let profile = extras.profile.clone().or_else(|| prior.and_then(|i| i.profile.clone()));
    let placement = extras.placement.clone().or_else(|| prior.and_then(|i| i.placement.clone()));
    let prior_config_dir = prior.and_then(|i| i.config_dir.clone());
    let forwarded_ports = prior.map(|i| i.forwarded_ports.clone()).unwrap_or_default();
    let done = prior.and_then(|i| i.done);
    let prior_folders = prior.map(|i| i.folders.clone()).unwrap_or_default();
    let run_env = effective_extra_env(&extras.env, prior.map(|i| &i.extra_env));
    let container_name = format!("{NAME_PREFIX}{instance_id}");
    let basename = folder
        .file_name()
        .context("sandbox folder has no basename")?
        .to_string_lossy()
        .into_owned();
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let config_dir_str = config_dir.to_string_lossy().into_owned();
    let folder_str = checkout.as_deref().unwrap_or(folder).to_string_lossy().into_owned();
    let shared_volumes = config_dir.join("shared-volumes").to_string_lossy().into_owned();
    let var_ctx = MountContext {
        config_dir: &config_dir_str,
        workspace_folder: &folder_str,
        workspace_folder_basename: &basename,
        shared_volumes: &shared_volumes,
        instance: instance_id,
        container_env: None,
    };
    let workspace = substitute(
        &props
            .workspace_folder
            .clone()
            .unwrap_or_else(|| format!("/workspaces/{basename}")),
        &var_ctx,
    );
    let mut extra_folders = resolve_folders(dir, &var_ctx, &workspace, props)?;
    crate::worker_policy::enforce(dir, |p| {
        extra_folders.iter().try_for_each(|f| p.check_path(&f.host, &format!("`folders` entry `{}`", f.target)))
    })?;
    let fence = binds::Fence::for_run(dir, state, instance_id);
    if let Some(checkout) = &checkout {
        fence.check_path(&checkout.to_string_lossy(), "`folder`")?;
    }
    fence.check_folders(folder, &extra_folders)?;
    for f in extra_folders.iter().filter(|f| f.checkout.is_some()) {
        let clone = clone::path(&config_dir, &f.host);
        fence.check_path(&clone.to_string_lossy(), &format!("the clone of `folders` entry `{}`", f.target))?;
    }
    if let Some(checkout) = &checkout {
        clone::ensure_at(folder, checkout)?;
    }
    let first: Vec<_> = std::iter::once(crate::git_guard::Bind { base: folder, worktree: worktree.as_deref(), off: false })
        .chain(extra_folders.iter().map(|f| crate::git_guard::Bind { base: &f.host, worktree: None, off: false }))
        .collect();
    crate::git_guard::record(&first);
    if let Some(checkout) = &checkout {
        notes::note(clone::note(instance, checkout, folder));
    }
    for f in extra_folders.iter_mut() {
        if let Some(checkout) = &f.checkout {
            f.host = clone::ensure(&config_dir, checkout)?;
            clone::refresh(&f.host, checkout);
            notes::note(clone::note(instance, checkout, &f.host));
        }
    }
    let cloned: Vec<PathBuf> = checkout.iter().chain(extra_folders.iter().filter_map(|f| f.checkout.as_ref())).cloned().collect();
    let fence = fence.cloning(cloned.iter().map(PathBuf::as_path));
    fence.check_folders(folder, &extra_folders)?;

    let policy = crate::worker_policy::Policy::for_dir(dir)?;

    let isolation_args = isolation_on(rt, props.isolation)?;
    let (gpu_args, warnings) = gpu_decision(
        props.host_requirements.as_ref().and_then(|h| h.gpu_need()),
        || rt.gpu_support(None),
        policy.as_ref().is_none_or(|p| p.allow.gpus),
        None,
    )?;
    for warning in warnings {
        notes::warn(warning);
    }

    #[cfg(unix)]
    claims::profile_secrets_upgrade_note(config);
    let rebuilt = state.instances.get(instance).map(|_| instance);
    claims::approve_before_build(dir, props, profile.as_deref(), rebuilt, extras.unapproved)?;

    if let Some(cmd) = &props.initialize_command {
        run_host_commands(dir, cmd, |_, mut command| Ok(command.status()?)).context("initializeCommand failed")?;
    }

    let mut links = props.worktree_link.clone().unwrap_or_default();
    let include_patterns = props.worktree_include.clone().unwrap_or_default();
    let mut copy_includes = worktree.is_some();
    if policy.is_some() {
        let includes = copy_includes && (!include_patterns.is_empty() || folder.join(".worktreeinclude").is_file());
        if let Some(warning) = worker_skip_warning(!links.is_empty(), includes) {
            notes::warn(warning);
        }
        links.clear();
        copy_includes = false;
    }
    let link_store = if links.is_empty() {
        None
    } else {
        let store = link_store(&config_dir, folder, &basename);
        let mut trees = vec![folder];
        if worktree.is_some() {
            trees.push(source);
        }
        link_shared_files(&store, &trees, &links)?;
        Some(store)
    };
    if copy_includes {
        copy_worktree_includes(folder, source, &include_patterns);
    }

    let folder_mounts = folders::mount_folders(
        config,
        dir,
        &config_dir,
        state,
        instance,
        instance_id,
        dispatcher.is_some(),
        &prior_folders,
        &extra_folders,
    )?;
    let recorded_folders = folders::merge_folder_mounts(&prior_folders, folder_mounts.clone());
    tracker.record(|i| i.folders = recorded_folders.clone())?;
    let fenced_folders: Vec<&Path> =
        std::iter::once(folder).chain(extra_folders.iter().map(|f| f.host.as_path())).collect();
    let github_repos = remotes::record(&fenced_folders)?;
    let off = |target: Option<&str>| crate::git_guard::off(props, &var_ctx, target);
    let guarded: Vec<_> = std::iter::once(crate::git_guard::Bind { base: folder, worktree: worktree.as_deref(), off: off(None) })
        .chain(folder_mounts.iter().map(|fm| crate::git_guard::Bind {
            base: &fm.base,
            worktree: fm.worktree.as_deref(),
            off: off(Some(&fm.target)),
        }))
        .collect();
    for bind in guarded.iter().filter(|b| b.off) {
        notes::warn(crate::git_guard::off_warning(bind.base));
    }
    let hook_sites: Vec<_> =
        std::iter::once(crate::git_guard::hooks::Site { base: folder, worktree: worktree.as_deref(), target: &workspace })
            .chain(folder_mounts.iter().map(|fm| crate::git_guard::hooks::Site {
                base: &fm.base,
                worktree: fm.worktree.as_deref(),
                target: &fm.target,
            }))
            .collect();
    let sees_git = crate::git_guard::hooks::sees_git(&hook_sites);
    if let Some(wt) = &worktree {
        lock_worktree(folder, wt);
    }
    for fm in &folder_mounts {
        if let Some(wt) = &fm.worktree {
            lock_worktree(&fm.base, wt);
        }
    }

    let project = services::project_id(dir)?;
    let service_names = props.services.clone().unwrap_or_default();
    let (networks, endpoints) =
        services::ensure_services(rt, config, dir, &project, instance_id, &service_names)?;

    let mut extra_mounts = match &worktree {
        Some(_) => vec![git_companion_mount(folder)],
        None => Vec::new(),
    };
    if let Some(store) = &link_store {
        extra_mounts.push(format!("{}:{}", store.display(), store.display()));
    }
    for fm in folder_mounts.iter().filter(|fm| fm.worktree.is_some()) {
        let companion = git_companion_mount(&fm.base);
        if !extra_mounts.contains(&companion) {
            extra_mounts.push(companion);
        }
    }
    let relay_first = cfg!(unix) && crate::devsbd::embedded();
    let mut ssh_auth_sock = if relay_first {
        None
    } else {
        match ssh_agent_forward(rt, instance_id)? {
            Some((mount, target)) => {
                extra_mounts.push(mount);
                Some(target)
            }
            None => None,
        }
    };
    tracker.enter(Phase::Building)?;
    let image = image_for(rt, dir, &project, sandbox)?;
    let facts = facts::image_facts(rt, &image, &isolation_args);
    let container_env =
        ContainerEnv::resolve(props.container_env.as_ref(), facts.env.clone(), facts::home(props, &facts), &var_ctx);
    let var_ctx = MountContext { container_env: Some(&container_env), ..var_ctx };
    let ResolvedMounts {
        args: mut mounts,
        volumes: mut instance_volumes,
        bind_dirs: mut created_dirs,
        instance_binds: mut instance_bind_targets,
        preexisting: mut preexisting_binds,
    } = resolve_mounts(dir, checkout.as_deref().unwrap_or(folder), &basename, instance_id, sandbox, Some(&container_env), &fence)?;
    for fm in &folder_mounts {
        mounts.push(format!(
            "type=bind,source={},target={}",
            fm.worktree.as_deref().unwrap_or(&fm.base).display(),
            fm.target
        ));
    }
    let caches = resolve_caches(&config_dir, instance_id, props, policy.as_ref())?;
    mounts.extend(caches.mounts);
    created_dirs.extend(caches.bind_dir);
    instance_bind_targets.extend(caches.instance_targets);
    let mut extra_env = caches.env;
    let shell_history = if props.persist_shell_history == Some(true) {
        let (path, mount, env) = provision_shell_history(dir, instance_id, policy.as_ref())?;
        mounts.push(mount);
        extra_env.push(env);
        instance_bind_targets.push(mounts::HISTORY_TARGET.to_string());
        Some(path)
    } else {
        None
    };
    extra_env.extend(run_env.iter().map(|(k, v)| (k.clone(), v.clone())));
    let shell_rc = resolve_shell_rc(dir, &var_ctx, props)?;
    mounts.extend(shell_rc.iter().map(|(mount, _)| mount.clone()));
    let feature = feature_container_opts(rt, props, &var_ctx, &mounts, &workspace, policy.as_ref())?;
    mounts.extend(feature.mounts);
    instance_volumes.extend(feature.volumes);
    created_dirs.extend(feature.bind_dirs);
    instance_bind_targets.extend(feature.instance_binds);
    preexisting_binds.extend(feature.preexisting);
    let hooks_dir = match (sees_git, &policy) {
        (true, None) => crate::git_guard::hooks::make_instance_dir(instance_id)
            .map_err(|e| notes::warn(format_args!("git guard: no hooks dir of the sandbox's own: {e:#}")))
            .ok(),
        _ => None,
    };
    created_dirs.extend(hooks_dir.clone());
    let previous = state.instances.get(instance);
    let volumes = merge_volumes(previous.map(|i| i.volumes.as_slice()).unwrap_or_default(), instance_volumes);
    let bind_dirs = merge_volumes(previous.map(|i| i.bind_dirs.as_slice()).unwrap_or_default(), created_dirs);
    tracker.record(|i| {
        i.volumes = volumes.clone();
        i.bind_dirs = bind_dirs.clone();
    })?;
    let recorded = crate::bind_dirs::Record::path().and_then(|path| {
        crate::bind_dirs::add_at(&path, prior_config_dir.as_deref().unwrap_or(&config_dir), instance, instance_id, &bind_dirs)
    });
    if let Err(e) = recorded {
        notes::warn(format_args!("{e:#}"));
    }
    let own_dirs: Vec<PathBuf> = bind_dirs.iter().filter(|d| Some(*d) != hooks_dir.as_ref()).cloned().collect();
    let own_volumes = volumes.clone();
    let sandbox_hooks = hooks_dir.and_then(|dir| crate::git_guard::hooks::Sandbox::existing(dir, &hook_sites, false));
    sort_parents_first(&mut mounts);
    isolation::refuse_privileged(&isolation_args, &feature.privileged_by)?;
    let (privileged, warnings) = privileged_decision(
        props.privileged == Some(true),
        &feature.privileged_by,
        rt.supports_privileged(),
    );
    for warning in warnings {
        notes::warn(warning);
    }
    let run_volumes: Vec<String> =
        std::iter::once(format!("{}:{workspace}", source.display())).chain(extra_mounts.iter().cloned()).collect();
    let all_binds = binds::binds_of(&run_volumes, &mounts);
    let cache_hosts = props.cache_hosts();
    let native_input = native::gather(
        rt.name(),
        dir,
        &native::Sandbox {
            placement: placement.as_deref(),
            found: &feature.claims,
            cache_hosts: &cache_hosts,
            image_env: &facts.env,
            container_env: &container_env.sandbox,
            run_env: &run_env,
            remote_env: props.remote_env.as_ref(),
        },
    );
    let found = claims::with_native(feature.claims, props, &native_input);
    let has_claims = claims::has_claims(props, profile.as_deref(), &found);
    for (name, source) in &caches.global {
        notes::warn(global_cache_warning(instance, name, source, has_claims));
    }
    let warned: Vec<String> = caches.global.iter().map(|(_, source)| source.display().to_string()).collect();
    for warning in binds::warnings(dir, state, instance, instance_id, &all_binds, &warned, privileged, has_claims) {
        notes::warn(warning);
    }
    let (restart, warnings) = crate::commands::autostart::restart_decision(
        props.autostart,
        rt.supports_restart_policy(),
        rt.name(),
    );
    for warning in warnings {
        notes::warn(warning);
    }
    let (plan, seccomp) = identity::plan_for(
        rt,
        &image,
        facts::accounts(props, &facts),
        props,
        extras.reprobe,
        privileged,
        &isolation_args,
    );
    let root_plan = tool_env::root_plan(plan.exec_user.as_deref());
    let owner = plan.exec_user.as_deref().or(plan.create_user.as_deref()).or(facts.user.as_deref()).unwrap_or("root");
    for warning in instance_bind_warnings(&plan, owner, instance, &instance_bind_targets, &preexisting_binds, &own_dirs) {
        notes::warn(warning);
    }
    let layers = facts.env.iter().map(|(k, v)| (k, v)).chain(&container_env.sandbox).chain(&run_env);
    let proxying = claims::Proxying {
        rt,
        image: &image,
        isolation_args: &isolation_args,
        proxy_env: crate::credentials::instance::original_proxy_env(layers),
        aliases: endpoints.iter().map(|e| e.alias.clone()).collect(),
        run_env_keys: run_env.keys().cloned().collect(),
        owners: remotes::git_owners(&fenced_folders, &github_repos),
    };
    #[cfg_attr(not(unix), allow(unused_mut, reason = "only the unix trust install mutates the intercept"))]
    let mut wired = claims::wire(
        dir,
        props,
        profile.as_deref(),
        instance,
        state.instances.get(instance),
        found,
        &facts::home(props, &facts),
        owner,
        &claims::mount_targets(&workspace, &extra_mounts, &mounts, &own_volumes, &own_dirs),
        proxying,
        extras.unapproved,
        placement.as_deref(),
    )?;
    extra_env.extend(wired.env.iter().cloned());
    let git_layers = || facts.env.iter().map(|(k, v)| (k, v)).chain(&container_env.sandbox).chain(&run_env);
    if !wired.git.is_empty() {
        extra_env.extend(crate::credentials::git::config_env(git_layers(), &wired.git));
    }
    let remote_env: BTreeMap<String, String> =
        props.remote_env.iter().flatten().map(|(k, v)| (k.clone(), substitute(v, &var_ctx))).collect();
    let git_env = crate::credentials::git::exec_config_env(
        git_layers().chain(&remote_env).chain(&run_env),
        remote_env.keys().chain(run_env.keys()),
        &wired.git,
    )
    .into_iter()
    .collect();
    if let Some(why) =
        ssh_auth_sock.as_ref().and(ssh_agent::mount_refusal(&crate::credentials::instance::git_hosts(&wired.claims)))
    {
        notes::warn(why);
        extra_mounts.retain(|m| !m.ends_with(&format!(":{SSH_AGENT_TARGET}")));
        ssh_auth_sock = None;
    }
    let github = crate::git_guard::Github::of(&github_repos, props.access.as_ref(), profile.as_deref());
    crate::git_guard::guard(instance, instance_id, &guarded, &github, sandbox_hooks.as_ref());
    if let Some(sandbox) = &sandbox_hooks {
        let (hooks_mounts, warnings) = crate::git_guard::hooks::mounts(rt, sandbox);
        warnings.into_iter().for_each(notes::warn);
        mounts.extend(hooks_mounts);
        sort_parents_first(&mut mounts);
    }
    tracker.enter(Phase::Creating)?;
    run_container(
        rt,
        dir,
        sandbox,
        image,
        &container_name,
        source,
        folder,
        &workspace,
        &extra_mounts,
        &mounts,
        &container_env.sandbox,
        &extra_env,
        &networks,
        privileged,
        &isolation_args,
        &gpu_args,
        restart,
        dispatcher.as_deref(),
        &plan,
        seccomp.as_deref(),
    )?;
    let after_lifecycle = crate::git_guard::After::new(instance, instance_id, &guarded, &github, sandbox_hooks.as_ref());
    let container = container_name.clone();
    isolation::connect_networks(rt, &isolation_args, &container, &networks)?;
    rt.wire_service_dns(&container, &endpoints)?;
    let broker = crate::credentials::instance::broker_spec(&wired.claims, wired.intercept.as_ref());
    let (devsbd_arch, devsbd_error) = match crate::devsbd::prepare(rt, &container, None, broker.as_ref()) {
        Ok(arch) => (Some(arch), None),
        Err(reason) => {
            if relay_first {
                notes::note(format_args!("ssh-agent forwarding off in `{container}`: {reason}"));
            } else {
                notes::note(&reason);
            }
            (None, Some(reason))
        }
    };
    #[cfg(unix)]
    if let (Some(intercept), Some(cert)) = (wired.intercept.as_mut(), &wired.ca) {
        claims::install_trust(rt, &container, intercept, &cert.pem);
    }
    #[cfg(unix)]
    claims::install_git_config(rt, &container, &wired.git);
    if let Some(why) = sandbox_hooks.as_ref().and_then(|_| crate::git_guard::hooks::install(rt, &container)) {
        notes::warn(why);
    }
    let mut home = None;
    let volume_targets = identity::volume_targets(&mounts);
    let socket_gid = identity::socket_gid(plan.mode, &mounts);
    if let Some(argv) = identity::apply_argv(&container, &plan, socket_gid, &volume_targets) {
        if devsbd_arch.is_some() {
            let account_home = identity::apply(rt, &argv)?;
            if plan.root_home {
                home = Some(account_home);
            }
        } else {
            notes::warn(format_args!(
                "the devsbd helper isn't installed in `{container}`, so `{}` couldn't be fitted to the identity plan",
                plan.account.as_deref().unwrap_or_default()
            ));
        }
    }
    if devsbd_arch.is_some() {
        crate::devsbd::start_daemon(rt, &container);
        claims::warn_foreign_files(rt, &container, &wired.claims);
    }
    let browser_sandbox = devsbd_arch
        .is_some()
        .then(|| tool_env::check(rt, &tool_env::check_argv(&container, plan.exec_user.as_deref())))
        .flatten();
    let user_keys = props
        .container_env
        .iter()
        .chain(props.remote_env.iter())
        .flat_map(|env| env.keys().map(String::as_str))
        .collect();
    let tool_env = tool_env::tool_env(
        root_plan,
        devsbd_arch.is_some(),
        browser_sandbox.as_ref(),
        tool_env::image_path(&facts.env),
        &user_keys,
    );
    notes::line(tool_env::summary(root_plan, browser_sandbox.as_ref()));
    if devsbd_arch.is_some() {
        let brokered = crate::credentials::instance::brokered(&wired.claims);
        let kinds = tool_env::opened_logins(&brokered);
        let browser = tool_env::sandbox_browser(&remote_env, &container_env.sandbox);
        if let Some(why) = tool_env::unbrokered_login(&kinds, browser) {
            notes::warn(why);
        }
        cgroup::warn_if_outside(rt, &container);
    }
    let workspace_file = write_workspace_file(
        rt,
        &container,
        instance,
        &workspace,
        &extra_folders,
        props.vscode_extensions().unwrap_or(&[]),
    );

    let persist_history = shell_history.is_some();
    let record = Instance {
        sandbox: sandbox_name.to_string(),
        instance_id: instance_id.to_string(),
        project,
        container: container.as_str().into(),
        runtime: Some(rt.runtime()),
        services_on: None,
        folder: source.to_path_buf(),
        base_folder: folder.to_path_buf(),
        checkout,
        worktree,
        branch,
        branch_created,
        folders: recorded_folders,
        shell_history,
        workspace: workspace.clone(),
        workspace_file,
        remote_env,
        remote_user: plan.exec_user.clone(),
        home,
        browser_sandbox,
        tool_env,
        ssh_auth_sock,
        devsbd_arch,
        devsbd_error,
        volumes,
        bind_dirs,
        dispatcher,
        profile,
        placement,
        config_dir: Some(prior_config_dir.unwrap_or(config_dir)),
        extra_env: run_env,
        os_sandbox: Default::default(),
        forwarded_ports,
        ports: Default::default(),
        incarnation: Some(wired.incarnation),
        claims: wired.claims,
        resend: wired.resend,
        placer_access: None,
        endpoints: feature.endpoints,
        intercept: wired.intercept,
        github_repos,
        build_notes: notes::collected(),
        git_env,
        done,
        progress: Some(tracker.progress()),
        created_unix: Instance::now(),
    };
    let record = State::update(|fresh| Ok(save_record(fresh, instance, record)))?;
    state.instances.insert(instance.to_string(), record);
    #[cfg(unix)]
    if let Some(cert) = wired.ca.as_ref().filter(|c| c.grew) {
        claims::reinstall_running(instance, &cert.pem);
    }

    let exec_user = plan.exec_user.as_deref();
    let extensions = props.vscode_extensions().unwrap_or(&[]);
    let broker_ports: Vec<u16> =
        state.instances.get(instance).map(|i| crate::credentials::instance::ports(&i.claims, i.intercept.as_ref()).collect()).unwrap_or_default();
    if !extensions.is_empty() || exec_user.is_some() || !broker_ports.is_empty() {
        write_vscode_name_config(&container, Some(extensions), exec_user, &broker_ports)?;
    }

    let inst = state.instances.get(instance).expect("instance just inserted");
    let exec_env = inst.exec_env();
    let host_agent = crate::commands::exec::has_host_agent();
    let ssh_auth_sock = crate::commands::exec::ssh_auth_sock_env(inst, host_agent);
    let steps = lifecycle::lifecycle_steps(&feature.ordered, props);
    let post_start: Vec<_> = hook_steps(Hook::PostStart, &feature.ordered, props).into_iter().map(|s| s.cmd).collect();
    let boot = boot_spec_for(
        rt,
        props.autostart,
        devsbd_arch.is_some(),
        &post_start,
        &workspace,
        Some(&exec_env),
        exec_user,
        ssh_auth_sock,
    );
    crate::devsbd::sync_boot(rt, &container, boot.as_ref(), false);
    let no_signing_key = !claims::signs_git(props);
    let git_warnings = claims::git_check(inst, no_signing_key);
    for w in &git_warnings {
        notes::warn(w);
    }
    let lifecycle = !shell_rc.is_empty() || persist_history || !steps.is_empty();
    #[cfg(unix)]
    let _relay = (lifecycle && crate::devsbd::relay_mode(inst) && host_agent)
        .then(|| crate::commands::exec::AgentRelay::ready(instance, &container));
    #[cfg(not(unix))]
    let _ = lifecycle;

    if !shell_rc.is_empty() || persist_history {
        tracker.enter(Phase::Lifecycle("shell-rc".into()))?;
        let paths: Vec<&str> = shell_rc.iter().map(|(_, path)| path.as_str()).collect();
        exec_lifecycle(
            rt,
            &container,
            &workspace,
            Some(&exec_env),
            exec_user,
            ssh_auth_sock,
            &shell_rc_wiring(&paths, persist_history),
        )
        .context("shell-rc wiring failed")?;
    }

    for step in &steps {
        tracker.enter(Phase::Lifecycle(step.label.clone()))?;
        exec_lifecycle(rt, &container, &workspace, Some(&exec_env), exec_user, ssh_auth_sock, step.cmd)
            .with_context(|| format!("{} failed", step.label))?;
    }
    if lifecycle {
        for w in claims::git_check(inst, no_signing_key).iter().filter(|w| !git_warnings.contains(w)) {
            notes::warn(w);
        }
    }
    drop(after_lifecycle);

    tracker.finish()?;
    if let Some(i) = state.instances.get_mut(instance) {
        i.progress = None;
    }
    Ok(())
}

pub(crate) fn kept_hint(instance: &str) -> String {
    format!(
        "instance `{instance}` kept as failed: `devsandbox rebuild {instance}` retries, \
         `devsandbox rm {instance}` removes it"
    )
}

#[allow(clippy::too_many_arguments, reason = "the boot spec is built from each field the sandbox config may set")]
pub(crate) fn boot_spec_for(
    rt: &dyn Backend,
    autostart: Option<crate::config::Autostart>,
    helper: bool,
    post_start: &[&crate::config::LifecycleCommand],
    workspace: &str,
    env: Option<&std::collections::BTreeMap<String, String>>,
    remote_user: Option<&str>,
    ssh_auth_sock: Option<&str>,
) -> Option<crate::devsbd::bootfile::BootSpec> {
    let runtime = crate::commands::autostart::runtime_restarts(
        autostart,
        rt.supports_restart_policy(),
    );
    if post_start.is_empty() || !runtime || !helper {
        return None;
    }
    Some(crate::devsbd::boot_spec(post_start, workspace, env, remote_user, ssh_auth_sock))
}

fn link_store(config_dir: &Path, folder: &Path, basename: &str) -> PathBuf {
    let hash = short_hash(&folder.to_string_lossy());
    config_dir.join("shared-files").join(format!("{basename}-{}", &hash[..8]))
}

fn base_in_use(state: &State, folder: &Path) -> bool {
    folders::folder_directly_mounted(state, folder, None)
}

fn default_instance_name(state: &State, sandbox: &str) -> String {
    if !state.instances.contains_key(sandbox) {
        return sandbox.to_string();
    }
    first_free_ordinal(state, sandbox)
}

fn first_free_ordinal(state: &State, sandbox: &str) -> String {
    (2..)
        .map(|n| format!("{sandbox}-{n}"))
        .find(|name| !state.instances.contains_key(name))
        .expect("infinite range yields a free name")
}

fn unique_instance_id(state: &State, name: &str) -> String {
    let taken = |id: &str| state.instances.values().any(|i| i.instance_id == id);
    if !taken(name) {
        return name.to_string();
    }
    (1..)
        .map(|i| format!("{name}-{i}"))
        .find(|id| !taken(id))
        .expect("infinite range yields a free id")
}

pub(crate) fn warn_on_drift(rt: &dyn Backend, dir: &Path, container: &str, sandbox: &ResolvedSandbox) -> Result<()> {
    let build = sandbox_build_inputs(dir, &sandbox.properties);
    if let Some(drift) = container_drift(rt, container, &sandbox.config_hash, &build)? {
        let instance = container.strip_prefix(NAME_PREFIX).unwrap_or(container);
        notes::warn(format_args!(
            "`{container}` drifted since it was created: {drift}; \
             run `devsandbox rebuild {instance}` to apply changes{}",
            pin::drift_note(sandbox.properties.runtime, rt.runtime())
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments, reason = "one runtime `run` built from every resolved sandbox part")]
fn run_container(
    rt: &dyn Backend,
    dir: &Path,
    sandbox: &ResolvedSandbox,
    image: String,
    container: &str,
    source: &Path,
    base_folder: &Path,
    workspace: &str,
    extra_mounts: &[String],
    mounts: &[String],
    container_env: &BTreeMap<String, String>,
    extra_env: &[(String, String)],
    networks: &[String],
    privileged: bool,
    isolation_args: &[String],
    gpu_args: &[String],
    restart: Option<&str>,
    dispatcher: Option<&str>,
    plan: &crate::runtime::identity::Plan,
    seccomp: Option<&Path>,
) -> Result<()> {
    let props = &sandbox.properties;
    let mount = format!("{}:{workspace}", source.display());
    let sandbox_label = format!("devsandbox.sandbox={}", sandbox.name);
    let instance = container.strip_prefix(NAME_PREFIX).unwrap_or(container);
    let instance_label = format!("devsandbox.instance={instance}");
    let hash_label = format!("devsandbox.config_hash={}", sandbox.config_hash);
    let [build_hash_label, build_parts_label] = sandbox_build_inputs(dir, &sandbox.properties).labels();
    let base_label = format!("devsandbox.base_folder={}", base_folder.display());
    let boot_hook_label = format!("{BOOT_HOOK_LABEL}=1");
    let mut args: Vec<String> = [
        "run", "-d", "--name", container,
        "--label", &sandbox_label, "--label", &instance_label,
        "--label", &hash_label, "--label", &build_hash_label, "--label", &build_parts_label,
        "--label", &base_label,
        "--label", &boot_hook_label,
        "-w", workspace,
    ]
    .map(str::to_string)
    .into();
    if props.init == Some(true) {
        args.push("--init".into());
    }
    if privileged {
        args.push("--privileged".into());
    }
    args.extend(isolation_args.iter().chain(gpu_args).cloned());
    if let Some(policy) = restart {
        args.push("--restart".into());
        args.push(policy.into());
    }
    if let Some(id) = dispatcher {
        args.push("--label".into());
        args.push(format!("{DISPATCHER_LABEL}={id}"));
    }
    let volumes: Vec<String> = std::iter::once(mount).chain(extra_mounts.iter().cloned()).collect();
    let (identity_args, warning) = identity::create_args(plan, rt.name() == "podman", seccomp, &volumes, mounts);
    if let Some(warning) = warning {
        notes::warn(warning);
    }
    args.extend(identity_args);
    args.extend(isolation::network_args(rt, isolation_args, networks));
    for (key, value) in container_env {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    for (key, value) in extra_env {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    let set = container_env.iter().chain(extra_env.iter().map(|(k, v)| (k, v)));
    for (key, value) in gc_keeps_worktrees_env(set) {
        args.push("-e".into());
        args.push(format!("{key}={value}"));
    }
    args.push(image);
    args.extend(container_command());

    crate::key_guard::check_argv(&args)?;
    binds::check_argv(dir, &args, instance)?;
    crate::worker_policy::enforce_argv(dir, &args)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    rt.run_checked(&arg_refs)?;
    Ok(())
}

fn gc_keeps_worktrees_env<'a>(
    env: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Vec<(String, String)> {
    let count = env
        .into_iter()
        .filter(|(k, _)| *k == "GIT_CONFIG_COUNT")
        .last()
        .map(|(_, v)| v.trim().parse::<usize>());
    let n = match count {
        None => 0,
        Some(Ok(n)) => n,
        Some(Err(_)) => return Vec::new(),
    };
    vec![
        (format!("GIT_CONFIG_KEY_{n}"), "gc.worktreePruneExpire".into()),
        (format!("GIT_CONFIG_VALUE_{n}"), "never".into()),
        ("GIT_CONFIG_COUNT".into(), (n + 1).to_string()),
    ]
}

pub(crate) const BOOT_HOOK_LABEL: &str = "devsandbox.boot_hook";

pub(crate) const IDENTITY_LABEL: &str = "devsandbox.identity";

pub(crate) const DISPATCHER_LABEL: &str = "devsandbox.dispatcher";

fn container_command() -> Vec<String> {
    let bin = crate::devsbd::BIN;
    vec!["sh".into(), "-c".into(), format!("[ -x {bin} ] && {bin} boot & exec sleep infinity")]
}

pub(crate) fn offer_example_config(dir: &Path) -> Result<()> {
    let existing = crate::config::find(dir)?;
    let path = existing.clone().unwrap_or_else(|| dir.join(CONFIG_FILE));
    eprintln!("No sandboxes defined in {}.", path.display());
    if !std::io::stdin().is_terminal() {
        bail!("nothing to run");
    }
    eprint!("Generate an example config? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    if !matches!(answer.trim(), "y" | "Y") {
        bail!("nothing to run");
    }
    if existing.is_some() {
        bail!("{} already exists, not overwriting", path.display());
    }
    std::fs::write(&path, EXAMPLE_CONFIG)
        .with_context(|| format!("cannot write {}", path.display()))?;
    eprintln!("Wrote {}. Edit it, then re-run `devsandbox run`.", path.display());
    Ok(())
}

const EXAMPLE_CONFIG: &str = r#"# devsandbox example config

[template.base]
caches = ["pnpm"]

[sandbox.example]
extends = "base"
folder = "../example"
image = "mcr.microsoft.com/devcontainers/base:ubuntu"
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::backend;

    pub(super) fn instance(name: &str) -> Instance {
        Instance {
            sandbox: "repo".into(),
            instance_id: name.into(),
            project: "proj1234".into(),
            container: format!("{NAME_PREFIX}{name}").into(),
            runtime: None,
            services_on: None,
            folder: "/tmp/repo".into(),
            base_folder: "/tmp/repo".into(),
            checkout: None,
            worktree: None,
            branch: None,
            branch_created: true,
            folders: Vec::new(),
            shell_history: None,
            workspace: "/workspaces/repo".into(),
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

    #[cfg(unix)]
    #[test]
    fn a_state_its_placer_sent_mid_rebuild_survives_the_rebuilds_record() {
        use crate::credentials::instance::{ClaimState, InstanceClaim};
        let claim = |state| InstanceClaim {
            kind: "chatgpt".into(),
            features: vec!["./codex".into()],
            builtin: true,
            native: false,
            version: "v".into(),
            claim: "{}".into(),
            phantom: "dsbx_chatgpt_x".into(),
            minted: Default::default(),
            agent_clients: Vec::new(),
            listeners: Vec::new(),
            files: Vec::new(),
            git_hosts: Vec::new(),
            state: Some(state),
        };
        let placed = |state| Instance { placement: Some("P-0123456789AB".into()), claims: vec![claim(state)], ..instance("web-2") };
        let table = std::collections::BTreeMap::from([("chatgpt".to_string(), crate::config::Access { credential: Some("c".into()), ..Default::default() })]);
        let mut fresh = State::default();
        fresh.instances.insert("web-2".into(), placed(ClaimState::None));
        let sent = crate::serve::fleet::cred_state::StateRequest {
            claims: [("chatgpt".to_string(), ClaimState::Granted)].into(),
            access: table.clone(),
            minted: Default::default(),
        };
        crate::serve::fleet::cred_state::apply(fresh.instances.get_mut("web-2").unwrap(), &sent);
        let saved = save_record(&mut fresh, "web-2", placed(ClaimState::None));
        assert_eq!(saved.placer_access, Some(table.clone()), "the push that landed during the rebuild");
        assert_eq!(saved.claims[0].state, Some(ClaimState::Granted));
        assert_eq!(fresh.instances["web-2"].placer_access, Some(table.clone()));

        let mut unpushed = State::default();
        unpushed.instances.insert("web-2".into(), placed(ClaimState::Granted));
        let saved = save_record(&mut unpushed, "web-2", placed(ClaimState::None));
        assert_eq!((saved.placer_access, saved.claims[0].state), (None, Some(ClaimState::None)), "no push: the rebuild's own answer");

        let mut elsewhere = State::default();
        elsewhere.instances.insert("web-2".into(), Instance { placement: Some("P-ZZZZZZZZZZZZ".into()), placer_access: Some(table), ..placed(ClaimState::Granted) });
        let saved = save_record(&mut elsewhere, "web-2", placed(ClaimState::None));
        assert_eq!((saved.placer_access, saved.claims[0].state), (None, Some(ClaimState::None)), "another placement's");
    }

    #[test]
    fn orphan_check_reclaims_only_a_bare_child_of_this_dispatcher() {
        let c = "devsandbox-web-pr-1";
        let err = |d, l, left: &[PathBuf]| orphan_check(c, d, l, left).unwrap_err().to_string();
        orphan_check(c, Some("disp"), Some("disp"), &[]).unwrap();
        assert!(err(None, Some("disp"), &[]).contains("not in state; remove it or pick another --name"));
        assert!(err(Some("disp"), None, &[]).contains("pick another --name"));
        assert!(err(Some("disp"), Some("other"), &[]).contains("pick another --name"));
        let wt = PathBuf::from("/cfg/.worktrees/web-pr-1");
        let msg = err(Some("disp"), Some("disp"), &[wt]);
        assert!(msg.contains("worktree `/cfg/.worktrees/web-pr-1` is still on disk"), "{msg}");
    }

    #[test]
    fn run_record_serializes_in_the_envelope() {
        let doc = |key: &str, info: &Instance| {
            let json = serde_json::to_string(&crate::commands::Envelope::new(RunRecord::new(key, info)));
            serde_json::from_str::<serde_json::Value>(&json.unwrap()).unwrap()
        };
        let base = doc("repo", &instance("repo"));
        assert_eq!(
            base,
            serde_json::json!({"schema": 1, "data": {
                "name": "repo",
                "instance_id": "repo",
                "sandbox": "repo",
                "container": "devsandbox-repo",
                "workspace": "/workspaces/repo",
                "folder": "/tmp/repo",
                "base_folder": "/tmp/repo",
                "worktree": null,
                "branch": null,
            }})
        );

        let mut wt = instance("repo-2");
        wt.folder = "/cfg/.worktrees/repo-2".into();
        wt.worktree = Some("/cfg/.worktrees/repo-2".into());
        wt.branch = Some("sandbox/repo-2".into());
        let data = &doc("renamed", &wt)["data"];
        assert_eq!(data["name"], "renamed");
        assert_eq!(data["instance_id"], "repo-2");
        assert_eq!(data["folder"], "/cfg/.worktrees/repo-2");
        assert_eq!(data["worktree"], "/cfg/.worktrees/repo-2");
        assert_eq!(data["branch"], "sandbox/repo-2");

        wt.ports = BTreeMap::from([("PORT".to_string(), 3001)]);
        let data = &doc("repo-2", &wt)["data"];
        assert_eq!(data["ports"], serde_json::json!({"PORT": 3001}));
        #[cfg(unix)]
        crate::serve::dts::assert_matches("RunRecord", data);
    }

    #[test]
    fn extra_env_falls_back_to_the_prior_entry_only_when_none_given() {
        let prior = BTreeMap::from([("PR_NUMBER".to_string(), "7".to_string())]);
        assert_eq!(effective_extra_env(&[], Some(&prior)), prior);
        assert!(effective_extra_env(&[], None).is_empty());
        let given = vec![
            ("A".to_string(), "1".to_string()),
            ("A".to_string(), "2".to_string()),
        ];
        assert_eq!(
            effective_extra_env(&given, Some(&prior)),
            BTreeMap::from([("A".to_string(), "2".to_string())])
        );
    }

    #[test]
    fn worktree_branch_substitutes_only_trusted_patterns() {
        let ctx = MountContext {
            config_dir: "/cfg",
            workspace_folder: "/src/repo",
            workspace_folder_basename: "repo",
            shared_volumes: "/cfg/shared-volumes",
            instance: "web-1",
            container_env: None,
        };
        let own = |s: &str| Some(s.to_string());
        assert_eq!(worktree_branch(None, true, Some("agent/${instance}"), &ctx), "agent/web-1");
        assert_eq!(worktree_branch(None, false, None, &ctx), "sandbox/web-1");
        assert_eq!(worktree_branch(own("u/${instance}"), false, Some("x"), &ctx), "u/web-1");
        assert_eq!(worktree_branch(own("d/${instance}"), true, Some("x"), &ctx), "d/${instance}");
        assert_eq!(
            worktree_branch(own("x-${localEnv:HOME}"), true, None, &ctx),
            "x-${localEnv:HOME}"
        );
    }

    #[test]
    fn run_rejects_a_bad_dispatcher_branch_before_any_work() {
        let extras = RunExtras { dispatcher: Some("d".into()), ..Default::default() };
        for bad in ["x-${localEnv:HOME}", "-x", "a..b"] {
            let dir = Path::new("/nonexistent/devsandbox-test");
            let err = run(dir, Some("web".into()), None, Some(bad.into()), None, extras.clone())
                .unwrap_err()
                .to_string();
            assert!(err.starts_with("bad --branch for a dispatcher child"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn run_rejects_a_denied_dispatcher_env_before_any_work() {
        let dir = Path::new("/nonexistent/devsandbox-test");
        for name in ["PATH", "LD_PRELOAD", "Path", "GIT_SSH_COMMAND"] {
            let extras = RunExtras {
                env: vec![("OK".into(), "1".into()), (name.into(), "/tmp/p".into())],
                dispatcher: Some("d".into()),
                ..Default::default()
            };
            let err = run(dir, Some("web".into()), None, None, None, extras).unwrap_err().to_string();
            assert_eq!(err, format!("--env `{name}` may not be set by a dispatcher"));
        }
    }

    #[test]
    fn ordinal_naming_skips_taken_names() {
        let mut state = State::default();
        state.instances.insert("repo".into(), instance("repo"));
        state.instances.insert("repo-2".into(), instance("repo-2"));
        assert_eq!(first_free_ordinal(&state, "repo"), "repo-3");
        assert_eq!(first_free_ordinal(&state, "repo"), "repo-3");
    }

    #[test]
    fn default_name_is_sandbox_when_absent() {
        let state = State::default();
        assert_eq!(default_instance_name(&state, "repo"), "repo");
    }

    #[test]
    fn link_store_is_per_repo() {
        let cfg = Path::new("/cfg");
        let a = link_store(cfg, Path::new("/src/a/app"), "app");
        assert!(a.starts_with("/cfg/shared-files"), "{}", a.display());
        assert!(a.file_name().unwrap().to_string_lossy().starts_with("app-"));
        assert_eq!(a, link_store(cfg, Path::new("/src/a/app"), "app"));
        assert_ne!(a, link_store(cfg, Path::new("/src/b/app"), "app"));
    }

    #[test]
    fn base_in_use_ignores_worktree_instances() {
        let base = Path::new("/tmp/repo");
        let mut state = State::default();
        let mut wt = instance("repo-2");
        wt.folder = "/cfg/.worktrees/repo-2".into();
        wt.worktree = Some("/cfg/.worktrees/repo-2".into());
        state.instances.insert("repo-2".into(), wt);
        assert!(!base_in_use(&state, base));

        let mut other = instance("other");
        other.folder = "/tmp/other".into();
        other.base_folder = "/tmp/other".into();
        other.folders.push(crate::state::FolderMount {
            target: "/workspaces/repo".into(),
            base: base.into(),
            checkout: None,
            worktree: Some("/cfg/.worktrees/other.folders/repo-12345678".into()),
        });
        state.instances.insert("other".into(), other);
        assert!(!base_in_use(&state, base));

        state.instances.get_mut("other").unwrap().folders[0].worktree = None;
        assert!(base_in_use(&state, base));
        state.instances.remove("other");

        state.instances.insert("repo".into(), instance("repo"));
        assert!(base_in_use(&state, base));
    }

    #[test]
    fn default_name_ordinal_when_taken_even_if_stopped() {
        let mut state = State::default();
        state.instances.insert("repo".into(), instance("repo"));
        assert_eq!(default_instance_name(&state, "repo"), "repo-2");
    }

    #[test]
    fn instance_id_is_name_when_free() {
        let state = State::default();
        assert_eq!(unique_instance_id(&state, "repo"), "repo");
    }

    #[test]
    fn instance_id_suffixes_when_rename_kept_the_id() {
        let mut state = State::default();
        state.instances.insert("other".into(), instance("repo"));
        assert_eq!(unique_instance_id(&state, "repo"), "repo-1");

        state.instances.insert("other-2".into(), instance("repo-1"));
        assert_eq!(unique_instance_id(&state, "repo"), "repo-2");
    }

    #[test]
    fn container_command_hooks_then_keeps_alive() {
        assert_eq!(
            container_command(),
            vec![
                "sh",
                "-c",
                "[ -x /run/devsandbox/bin/devsbd ] && /run/devsandbox/bin/devsbd boot & exec sleep infinity",
            ]
        );
    }

    #[test_utils::docker_test(helper)]
    fn boot_hook_reruns_post_start_and_replaces_a_daemon_on_a_stale_broker_file_with_docker() -> Result<(), &'static str> {
        use crate::devsbd::brokerfile::{BrokerSpec, PhantomFile};
        use std::time::{Duration, Instant};
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!("devsandbox-boot-test-{stamp}");
        let mut args = vec!["run".to_string(), "-d".into(), "--name".into(), name.clone(), "alpine:3.20".into()];
        args.extend(container_command());
        let up = crate::test_support::runtime_cmd().args(&args).output().unwrap();
        assert!(up.status.success(), "{}", String::from_utf8_lossy(&up.stderr));
        let in_container = |script: &str| {
            let out = crate::test_support::runtime_cmd().args(["exec", &name, "sh", "-c", script]).output().unwrap();
            out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        };
        let poll = |script: &str| {
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                if let Some(out) = in_container(script) {
                    return Some(out);
                }
                if Instant::now() > deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        let spec = |phantom: &str| BrokerSpec {
            files: vec![PhantomFile {
                owner: "root".into(),
                path: format!("/root/{phantom}"),
                phantom: phantom.into(),
                content: format!("token={phantom}\n"),
            }],
            ..Default::default()
        };
        let daemon_pid = || in_container("cut -d' ' -f1 /run/devsandbox/devsbd.pid").unwrap_or_default();

        let cleanup = || {
            let _ = crate::test_support::runtime_cmd().args(["rm", "-f", &name]).output();
        };
        crate::test_support::with_cleanup(cleanup, || {
            crate::devsbd::install(backend(), &name, None).unwrap();
            let boot = crate::devsbd::bootfile::BootSpec {
                user: Some("nobody".into()),
                cwd: Some("/tmp".into()),
                env: vec![("MARK".into(), "ok".into())],
                cmds: vec![vec!["sh".into(), "-c".into(), "id -u > marker-$MARK; echo ran".into()]],
            };
            crate::devsbd::sync_boot(backend(), &name, Some(&boot), false);
            assert_eq!(in_container("cat /tmp/marker-ok"), None);

            let restart = crate::test_support::runtime_cmd().args(["restart", "-t", "0", &name]).output().unwrap();
            assert!(restart.status.success(), "{}", String::from_utf8_lossy(&restart.stderr));
            assert_eq!(poll("cat /tmp/marker-ok").as_deref(), Some("65534"), "postStartCommand not rerun");
            assert!(
                poll("kill -0 \"$(cut -d' ' -f1 /run/devsandbox/devsbd.pid)\"").is_some(),
                "daemon not running after restart"
            );
            let log = in_container("cat /run/devsandbox/boot.log").unwrap_or_default();
            assert!(log.contains("devsbd boot ===") && log.contains("\nran"), "{log}");

            crate::devsbd::sync_boot(backend(), &name, None, false);
            assert_eq!(in_container("test -e /run/devsandbox/boot && echo present"), None);

            crate::devsbd::sync_broker(backend(), &name, Some(&spec("dsbx_old"))).unwrap();
            let restart = crate::test_support::runtime_cmd().args(["restart", "-t", "0", &name]).output().unwrap();
            assert!(restart.status.success(), "{}", String::from_utf8_lossy(&restart.stderr));
            assert!(poll("test -f /root/dsbx_old").is_some(), "the hook's daemon set up the broker file it found");
            let hooks = daemon_pid();

            crate::devsbd::sync_broker(backend(), &name, Some(&spec("dsbx_new"))).unwrap();
            crate::devsbd::start_daemon(backend(), &name);
            assert_eq!(poll("cat /root/dsbx_new").as_deref(), Some("token=dsbx_new"), "the stale daemon was not replaced");
            let replaced = daemon_pid();
            assert_ne!(replaced, hooks);

            crate::devsbd::sync_broker(backend(), &name, Some(&spec("dsbx_new"))).unwrap();
            crate::devsbd::start_daemon(backend(), &name);
            std::thread::sleep(Duration::from_secs(1));
            assert_eq!(daemon_pid(), replaced, "an unchanged broker file keeps the running daemon");
        });
        Ok(())
    }

    const ISOLATED_TEST: &str = "DEVSANDBOX_ISOLATED_TEST";
    const ISOLATED_ROOT: &str = "DEVSANDBOX_ISOLATED_ROOT";

    fn isolated(child: &str) -> Result<(), String> {
        isolated_with(child, &[])
    }

    #[cfg(unix)]
    fn isolated_with_service_networks(child: &str) -> Result<(), String> {
        match std::env::var("XDG_RUNTIME_DIR") {
            Ok(users_own) if backend().name() == "podman" => isolated_with(child, &[("XDG_RUNTIME_DIR", &users_own)]),
            _ => isolated(child),
        }
    }

    fn isolated_with(child: &str, env: &[(&str, &str)]) -> Result<(), String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("devsandbox-phase-{child}-{stamp}"));
        std::fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        crate::test_support::share_runtime_dirs(&root.join("data"), &root.join("runtime"));
        let module = module_path!().split_once("::").map_or(module_path!(), |(_, rest)| rest);
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("{module}::{child}"), "--nocapture", "--test-threads=1"])
            .env(ISOLATED_TEST, child)
            .env(ISOLATED_ROOT, &root)
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env_remove("SSH_AUTH_SOCK")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let _ = std::fs::remove_dir_all(&root);
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        assert!(out.status.success(), "child `{child}` failed:\n{text}");
        assert!(text.contains("1 passed"), "child `{child}` did not run:\n{text}");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn run_under_a_fleet_root_is_refused_before_the_runtime() {
        isolated_with("fleet_policy_child", &[("PATH", "/nonexistent"), ("DOCKER_HOST", "unix:///nonexistent")])
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn fleet_policy_child() {
        let Some(root) = isolated_root("fleet_policy_child") else { return };
        let data = root.join("data/devsandbox");
        let cfg = data.join("fleet/me@control_plane/cfg");
        std::fs::create_dir_all(cfg.join("repo")).unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            "[sandbox.t]\nfolder = \"repo\"\nimage = \"alpine:3.20\"\nprivileged = true\n",
        )
        .unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&cfg, &link).unwrap();
        let want = "refused by this machine's worker policy: privileged \
                    (allow with privileged = true under [allow] in member.toml)";
        for dir in [&cfg, &link] {
            let err = run(dir, Some("t".into()), None, None, None, RunExtras::default()).unwrap_err();
            assert_eq!(format!("{err:#}"), want, "{}", dir.display());
        }
        assert!(State::load().unwrap().instances.is_empty(), "nothing recorded");

        let env_cfg = data.join("fleet/me@control_plane/env");
        std::fs::create_dir_all(env_cfg.join("repo")).unwrap();
        std::fs::write(
            env_cfg.join(CONFIG_FILE),
            "[sandbox.t]\nfolder = \"repo\"\nimage = \"alpine:3.20\"\ncontainerEnv = { T = \"${localEnv:HOME}\" }\n",
        )
        .unwrap();
        let err = run(&env_cfg, Some("t".into()), None, None, None, RunExtras::default()).unwrap_err();
        assert!(format!("{err:#}").contains("`${localEnv:HOME}`"), "{err:#}");
        assert!(format!("{err:#}").contains("local-env = [\"HOME\"]"), "{err:#}");
        let outside = root.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let expand = |dir: &Path| {
            let dir = dir.to_string_lossy().into_owned();
            let ctx = MountContext {
                config_dir: &dir,
                workspace_folder: "/w",
                workspace_folder_basename: "w",
                shared_volumes: "/sv",
                instance: "i",
                container_env: None,
            };
            substitute("${localEnv:HOME}|${localEnv:USER}", &ctx)
        };
        let home = std::env::var("HOME").unwrap_or_default();
        let user = std::env::var("USER").unwrap_or_default();
        assert_eq!(expand(&env_cfg), "${localEnv:HOME}|${localEnv:USER}");
        assert_eq!(expand(&outside), format!("{home}|{user}"));
        std::fs::write(data.join("member.toml"), "[allow]\nlocal-env = [\"HOME\"]\n").unwrap();
        assert_eq!(expand(&env_cfg), format!("{home}|${{localEnv:USER}}"));

        std::fs::write(data.join("member.toml"), "[allow]\nprivileged = true\n").unwrap();
        let err = run(&cfg, Some("t".into()), None, None, None, RunExtras::default()).unwrap_err();
        assert!(!format!("{err:#}").contains("worker policy"), "{err:#}");
        assert!(format!("{err:#}").starts_with("this host has no container runtime (`"), "{err:#}");
        assert!(State::load().unwrap().instances.is_empty(), "nothing recorded");
    }

    fn isolated_root(test: &str) -> Option<PathBuf> {
        (std::env::var(ISOLATED_TEST).ok()? == test).then(|| std::env::var_os(ISOLATED_ROOT).map(PathBuf::from))?
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn phase_fixture(root: &Path, extra: &str) -> (PathBuf, PathBuf) {
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!("[sandbox.t]\nfolder = \"../repo\"\nimage = \"alpine:3.20\"\n{extra}\n"),
        )
        .unwrap();
        (cfg, repo.canonicalize().unwrap())
    }

    #[test_utils::docker_test]
    fn run_failing_before_the_container_is_kept_until_rm_with_docker() -> Result<(), String> {
        isolated("rollback_child")
    }

    #[test]
    fn rollback_child() {
        let Some(root) = isolated_root("rollback_child") else { return };
        let (cfg, repo) = phase_fixture(&root, "initializeCommand = \"false\"");
        let mut holder = instance("holder");
        holder.folder = repo.clone();
        holder.base_folder = repo.clone();
        State::update(|s| {
            s.instances.insert("holder".into(), holder);
            Ok(())
        })
        .unwrap();

        let err = run(&cfg, Some("t".into()), Some("rb".into()), None, None, RunExtras::default()).unwrap_err();
        assert!(format!("{err:#}").contains("initializeCommand failed"), "{err:#}");
        assert!(format!("{err:#}").contains("`devsandbox rm rb` removes it"), "{err:#}");

        let state = State::load().unwrap();
        let info = state.instances.get("rb").expect("failed instance kept");
        let progress = info.progress.as_ref().expect("progress kept");
        assert_eq!(progress.phase, Phase::Failed { at: "preparing".into() });
        assert_eq!(info.worktree.as_deref(), Some(cfg.join(".worktrees/rb").as_path()));

        crate::commands::rm::rm("rb", Some(true), false, false).unwrap();
        let state = State::load().unwrap();
        assert_eq!(state.instances.keys().collect::<Vec<_>>(), ["holder"]);
        assert!(!cfg.join(".worktrees/rb").exists(), "worktree left behind");
        assert!(!git(&repo, &["worktree", "list", "--porcelain"]).contains(".worktrees/rb"));
        assert_eq!(git(&repo, &["branch", "--list", "sandbox/rb"]), "", "branch left behind");
    }

    #[test_utils::docker_test]
    fn run_failing_in_the_lifecycle_keeps_a_failed_record_with_docker() -> Result<(), String> {
        isolated("failed_child")
    }

    #[test]
    fn failed_child() {
        let Some(root) = isolated_root("failed_child") else { return };
        let (cfg, _repo) = phase_fixture(&root, "postCreateCommand = \"false\"");
        let name = format!("phase-{}", std::process::id());
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let cleanup = || crate::commands::rm::remove_container(backend(), &container, &project, &name);
        crate::test_support::with_cleanup(cleanup, || {
            let err = run(&cfg, Some("t".into()), Some(name.clone()), None, None, RunExtras::default())
                .unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("postCreateCommand failed"), "{msg}");
            assert!(msg.contains(&format!("`devsandbox rebuild {name}` retries")), "{msg}");

            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("failed instance kept");
            let progress = info.progress.as_ref().expect("progress kept");
            assert_eq!(progress.phase, Phase::Failed { at: "postCreateCommand".into() });
            assert!(progress.error.as_deref().is_some_and(|e| e.contains("postCreateCommand failed")));
            assert_eq!(progress.pid, std::process::id());
            assert_eq!(info.workspace, "/workspaces/repo");
            assert!(backend().is_running(&container).unwrap().is_some(), "container kept");
        });
    }

    #[test_utils::docker_test]
    fn feature_lifecycle_commands_run_before_the_sandboxs_and_a_failure_names_the_feature_with_docker() -> Result<(), String> {
        isolated("feature_lifecycle_child")
    }

    #[test]
    fn feature_lifecycle_child() {
        let Some(root) = isolated_root("feature_lifecycle_child") else { return };
        let (cfg, _repo) = phase_fixture(
            &root,
            "onCreateCommand = 'echo sandbox >> /tmp/order'\n[sandbox.t.features.\"./features/f\"]\n",
        );
        let feature = cfg.join("features/f");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(
            feature.join("devcontainer-feature.json"),
            r#"{"id": "f", "onCreateCommand": "echo feature >> /tmp/order", "postCreateCommand": "false"}"#,
        )
        .unwrap();
        std::fs::write(feature.join("install.sh"), "#!/bin/sh\n").unwrap();
        let name = format!("featlc-{}", std::process::id());
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let cleanup = || crate::commands::rm::remove_container(backend(), &container, &project, &name);
        crate::test_support::with_cleanup(cleanup, || {
            let err = run(&cfg, Some("t".into()), Some(name.clone()), None, None, RunExtras::default())
                .unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("postCreateCommand (f) failed"), "{msg}");
            let state = State::load().unwrap();
            let progress = state.instances.get(&name).and_then(|i| i.progress.clone()).expect("progress kept");
            assert_eq!(progress.phase, Phase::Failed { at: "postCreateCommand (f)".into() });
            let out = crate::test_support::runtime_cmd().args(["exec", &container, "cat", "/tmp/order"]).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), "feature\nsandbox\n");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn workspace_files_are_host_owned_and_tool_env_reaches_exec_with_docker() -> Result<(), String> {
        isolated("identity_tool_env_child")
    }

    #[cfg(unix)]
    #[test]
    fn identity_tool_env_child() {
        let Some(root) = isolated_root("identity_tool_env_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let name = format!("ident-{}", std::process::id());
        std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN adduser -D -u 1000 dev\n").unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 containerEnv = {{ CHROMIUM_FLAGS = \"--mine\" }}\nremoteEnv = {{ PIP_ROOT_USER_ACTION = \"warn\" }}\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let label = backend().label(&container, IDENTITY_LABEL).unwrap().expect("identity label");
            let plan = crate::runtime::identity::Plan::parse_label(&label).expect("parsable label");
            assert_eq!(info.remote_user, plan.exec_user, "{label}");
            let touch = ["sh".to_string(), "-c".into(), "touch owned-by-me".into()];
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &touch, false);
            backend().run_checked(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            use std::os::unix::fs::MetadataExt;
            let owner = std::fs::metadata(repo.join("owned-by-me")).unwrap().uid();
            assert_eq!(owner, unsafe { libc::getuid() }, "{label}");

            assert!(info.browser_sandbox.is_some(), "the helper ran the check");
            let env_cmd = ["env".to_string()];
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &env_cmd, false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let env: BTreeMap<&str, &str> = out.lines().filter_map(|l| l.split_once('=')).collect();
            assert_eq!(env.get("CHROMIUM_FLAGS"), Some(&"--mine"), "{out}");
            assert!(!info.tool_env.contains_key("CHROMIUM_FLAGS"), "{:?}", info.tool_env);
            let root = tool_env::root_plan(info.remote_user.as_deref());
            let knobs = info.browser_sandbox != Some(BrowserSandbox::On);
            assert_eq!(env.get("PUPPETEER_DANGEROUS_NO_SANDBOX") == Some(&"1"), knobs, "{out}");
            assert_eq!(env.get("ELECTRON_DISABLE_SANDBOX") == Some(&"1"), knobs, "{out}");
            assert_eq!(env.get("DEVSANDBOX_BROWSER_SANDBOX") == Some(&"1"), !knobs, "{out}");
            if root {
                assert_eq!(env.get("BUNDLE_SILENCE_ROOT_WARNING"), Some(&"1"), "{out}");
                assert_eq!(env.get("PIP_ROOT_USER_ACTION"), Some(&"warn"), "{out}");
            }
            if root && !knobs {
                let wrapper = crate::devsbd::BROWSER_WRAPPER;
                assert_eq!(env.get("CHROME_PATH"), Some(&wrapper), "{out}");
                assert_eq!(env.get("DEVSANDBOX_CHROME"), Some(&wrapper), "{out}");
                assert_eq!(
                    env.get("PATH"),
                    Some(&"/run/devsandbox/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"),
                    "{out}"
                );
                let which = ["sh".to_string(), "-c".into(), "command -v chromium".into()];
                let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &which, false);
                let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
                assert_eq!(out.trim(), "/run/devsandbox/bin/chromium");
            }
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(gvisor, helper)]
    fn a_gvisor_sandbox_writes_as_you_and_keeps_its_files_across_a_stop_with_docker() -> Result<(), String> {
        isolated_with_service_networks("gvisor_child")
    }

    #[cfg(unix)]
    #[test]
    fn gvisor_child() {
        let Some(root) = isolated_root("gvisor_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let name = format!("gvisor-{}", std::process::id());
        std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN adduser -D -u 1000 dev\n").unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 isolation = \"gvisor\"\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &image]);
        };
        let restart = || {
            crate::commands::stop::stop(Some(name.clone()), false, false).unwrap();
            assert_eq!(backend().is_running(&container).unwrap(), Some(false));
            crate::commands::start::start(&cfg, Some(name.clone()), false, false).unwrap();
        };
        let as_root = |script: &str| backend().output_quiet(&["exec", "-u", "root", &container, "sh", "-c", script]).unwrap();
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let version = as_root("cat /proc/version");
            assert!(version.to_lowercase().contains("gvisor"), "{version}");
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            assert!(info.devsbd_arch.is_some(), "{:?}", info.devsbd_error);
            let probes: Vec<&String> = state.identity_probes.keys().collect();
            let isolated = format!(" {}", crate::test_support::gvisor_args().join(" "));
            assert!(probes.iter().all(|k| k.ends_with(&isolated)) && !probes.is_empty(), "{probes:?}");

            let touch = ["sh".to_string(), "-c".into(), "touch owned-by-me".into()];
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &touch, false);
            backend().run_checked(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            use std::os::unix::fs::MetadataExt;
            let owner = std::fs::metadata(repo.join("owned-by-me")).unwrap().uid();
            assert_eq!(owner, unsafe { libc::getuid() });

            as_root("mkdir -p /opt && echo kept > /opt/kept");
            restart();
            assert_eq!(as_root("cat /opt/kept"), "kept");

            let config = std::fs::read_to_string(cfg.join(CONFIG_FILE)).unwrap();
            let late = "services = [\"late\"]\n[services.late]\nimage = \"alpine:3.20\"\ncommand = [\"sleep\", \"300\"]\n";
            std::fs::write(cfg.join(CONFIG_FILE), format!("{config}{late}")).unwrap();
            restart();
            assert!(!as_root("cat /etc/hosts").contains("late"), "a service on a network it was not created on");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(gvisor, helper)]
    fn a_gvisor_sandbox_reaches_services_and_the_outside_by_name_with_docker() -> Result<(), String> {
        use std::net::ToSocketAddrs;
        ("github.com", 443).to_socket_addrs().map_err(|e| format!("this host can't resolve github.com: {e}"))?;
        isolated_with_service_networks("gvisor_services_child")
    }

    #[cfg(unix)]
    #[test]
    fn gvisor_services_child() {
        let Some(root) = isolated_root("gvisor_services_child") else { return };
        let name = format!("gvsvc-{}", std::process::id());
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nimage = \"alpine:3.20\"\nisolation = \"gvisor\"\n\
                 services = [\"everyones\", \"own\"]\n\
                 [services.everyones]\nscope = \"global\"\nimage = \"alpine:3.20\"\n\
                 command = [\"nc\", \"-lk\", \"-p\", \"8080\", \"-e\", \"echo\", \"from-everyones\"]\n\
                 [services.own]\nimage = \"alpine:3.20\"\n\
                 command = [\"nc\", \"-lk\", \"-p\", \"8080\", \"-e\", \"echo\", \"from-own\"]\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let (global, global_net) = (services::service_container(&project, "everyones"), services::network_name(&project));
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            let _ = backend().output_quiet(&["rm", "-f", &global]);
            let _ = backend().output_quiet(&["network", "rm", &global_net]);
        };
        let answers = |script: &str, want: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            loop {
                let out = crate::test_support::runtime_cmd().args(["exec", &container, "sh", "-c", script]).output().unwrap();
                let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
                if stdout.contains(want) {
                    return;
                }
                if std::time::Instant::now() > deadline {
                    let files = backend().output_quiet(&["exec", &container, "cat", "/etc/hosts", "/etc/resolv.conf"]);
                    panic!("`{script}` never said {want:?}: {stdout}{stderr}\n{files:?}");
                }
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        };
        let names_work = || {
            answers("nc -w 5 everyones 8080 </dev/null", "from-everyones");
            answers("nc -w 5 own 8080 </dev/null", "from-own");
            answers("getent hosts github.com", "github.com");
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            answers("cat /proc/version | tr A-Z a-z", "gvisor");
            names_work();
            crate::commands::stop::stop(Some(name.clone()), false, false).unwrap();
            crate::commands::start::start(&cfg, Some(name.clone()), false, false).unwrap();
            names_work();
        });
    }

    #[test_utils::docker_test]
    fn container_env_home_reaches_mounts_and_env_with_docker() -> Result<(), String> {
        isolated("container_env_child")
    }

    #[test]
    fn container_env_child() {
        let Some(root) = isolated_root("container_env_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let name = format!("cenv-{}", std::process::id());
        std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN adduser -D -u 1234 -h /srv/dev dev\n").unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 mounts = [\"type=volume,source=cenv-${{instance}},target=${{containerEnv:HOME}}/.cfg\"]\n\
                 containerEnv = {{ CFG = \"${{containerEnv:HOME}}/.cfg\" }}\n\
                 remoteEnv = {{ WHERE = \"${{containerEnv:CFG}}\" }}\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let volume = format!("cenv-{name}");
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            let _ = backend().remove_volume(&volume);
            crate::test_support::rmi_between_builds(&["-f", &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            assert_eq!(info.remote_env.get("WHERE").map(String::as_str), Some("/srv/dev/.cfg"));
            let probe = ["sh".to_string(), "-c".into(), "echo \"$CFG|$WHERE\"; grep -c ' /srv/dev/.cfg ' /proc/mounts".into()];
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &probe, false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            assert_eq!(out.lines().collect::<Vec<_>>(), ["/srv/dev/.cfg|/srv/dev/.cfg", "1"], "{out}");
            let id = backend().image_id(&image).unwrap().expect("image id");
            let facts = &state.image_facts[&id];
            let passwd = facts.passwd.as_deref().expect("passwd cached");
            let dev = crate::runtime::identity::account(passwd, "dev").expect("dev in passwd");
            assert_eq!((dev.uid, dev.home.as_str()), (1234, "/srv/dev"));
        });
    }

    #[test]
    fn claim_name_rechecks_name_and_id() {
        let mut state = State::default();
        claim_name(&state, "repo", "repo").unwrap();
        state.instances.insert("repo".into(), instance("repo"));
        let err = claim_name(&state, "repo", "repo-1").unwrap_err().to_string();
        assert!(err.starts_with("instance `repo` already exists"), "{err}");
        let mut renamed = State::default();
        renamed.instances.insert("other".into(), instance("repo"));
        assert!(claim_name(&renamed, "repo", "repo").is_err());
        claim_name(&renamed, "repo", "repo-1").unwrap();
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn claims_wire_env_files_and_listeners_with_docker() -> Result<(), String> {
        isolated("claims_child")
    }

    #[cfg(unix)]
    #[test]
    fn claims_child() {
        let Some(root) = isolated_root("claims_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        let feature = cfg.join("features/sentry-cli");
        std::fs::create_dir_all(&feature).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/sentry-cli");
        std::fs::copy(fixture.join("install.sh"), feature.join("install.sh")).unwrap();
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.join("devcontainer-feature.json")).unwrap()).unwrap();
        metadata["mounts"] = serde_json::json!([
            { "type": "volume", "source": "sentry-own-${devcontainerId}", "target": "/home/dev/.config/sentry" },
        ]);
        let sentry = &mut metadata["customizations"]["devsandbox"]["credentials"]["sentry"];
        sentry["phantom"]["files"].as_array_mut().unwrap().push(serde_json::json!({ "path": ".config/sentry/token", "template": "{phantom}\n" }));
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();
        let name = format!("claims-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN adduser -D -u 1000 dev && mkdir -p /home/dev/.config/sentry && chown -R dev /home/dev/.config\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/sentry-cli\" = {{}} }}\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            let mut volumes =
                State::load().ok().and_then(|s| s.instances.get(&name).map(|i| i.volumes.clone())).unwrap_or_default();
            let mounted = backend().output_quiet(&["inspect", "-f", "{{range .Mounts}}{{.Name}} {{end}}", &container]);
            volumes.extend(mounted.unwrap_or_default().split_whitespace().map(str::to_string));
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
            for v in volumes.iter().filter(|v| v.starts_with("sentry-own-")) {
                let _ = backend().output_quiet(&["volume", "rm", "-f", v]);
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            assert!(info.incarnation.is_some());
            assert!(
                info.volumes.iter().any(|v| v.starts_with("sentry-own-")),
                "the per-instance volume is the instance's, so `rm` deletes it: {:?}",
                info.volumes
            );
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            assert!(claim.phantom.starts_with("sntrys_"), "{}", claim.phantom);
            assert!(claim.files.iter().any(|f| f.path == "/home/dev/.config/sentry/token"), "written under the per-instance volume: {:?}", claim.files);
            let port = claim.listeners.iter().find(|l| l.upstream == "sentry.io").expect("sentry.io listener").port;

            let roots = rustls::RootCertStore::empty();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream)).unwrap();
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, std::sync::Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let probe = format!(
                "echo \"$SENTRY_AUTH_TOKEN|$SENTRY_URL\"; \
                 for i in $(seq 50); do r=$(printf 'GET /api/0/../x HTTP/1.1\\r\\nHost: 127.0.0.1:{port}\\r\\nConnection: close\\r\\n\\r\\n' \
                 | nc 127.0.0.1 {port} 2>/dev/null); case \"$r\" in 'HTTP/1.1 400'*) break;; esac; sleep 0.1; done; \
                 echo \"$r\" | head -n1; echo \"$r\" | tail -n1; echo; \
                 cat \"$HOME/.sentryclirc\"; echo; \
                 printf 'own:'; cat \"$HOME/.config/sentry/token\"; stat -c '%U %a' \"$HOME/.config/sentry/token\""
            );
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), probe], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            assert_eq!(lines[0], format!("{}|http://127.0.0.1:{port}", claim.phantom), "{out}");
            assert!(lines[1].starts_with("HTTP/1.1 400"), "{out}");
            let refusal: serde_json::Value = serde_json::from_str(lines[2]).expect("a refusal body");
            assert!(refusal["detail"].as_str().unwrap().contains("dot-segment"), "{out}");
            assert_eq!(refusal["devsandbox"]["verdict"], "refused");
            assert!(out.contains(&format!("url = http://127.0.0.1:{port}\n")), "{out}");
            assert!(out.contains(&format!("token = {}", claim.phantom)), "{out}");
            let owner = &claim.files.iter().find(|f| f.path.ends_with("/.config/sentry/token")).unwrap().owner;
            assert!(out.contains(&format!("own:{}\n{owner} 600", claim.phantom)), "the phantom file on the per-instance volume, its owner's, 0600: {out}");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn a_codex_instance_starts_logged_in_from_the_homes_chatgpt_login_with_docker() -> Result<(), String> {
        isolated("codex_child")
    }

    #[cfg(unix)]
    #[test]
    fn codex_child() {
        use crate::credentials::store::{IdClaims, OAuthToken, Record, Secret, Store};
        let Some(root) = isolated_root("codex_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        let feature = cfg.join("features/codex");
        std::fs::create_dir_all(&feature).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/codex");
        std::fs::copy(fixture.join("install.sh"), feature.join("install.sh")).unwrap();
        let mut metadata: serde_json::Value =
            serde_json::from_slice(&std::fs::read(fixture.join("devcontainer-feature.json")).unwrap()).unwrap();
        metadata["mounts"] = serde_json::json!([
            { "type": "volume", "source": "codex-own-${devcontainerId}", "target": "/home/dev/.codex" },
        ]);
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();
        let name = format!("codex-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN adduser -D -u 1000 dev && mkdir -p /home/dev/.codex && chown -R dev /home/dev/.codex\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/codex\" = {{}} }}\n"
            ),
        )
        .unwrap();
        let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let path = crate::credentials::home::path(&data);
        crate::credentials::home::update(&path, |h| Ok(h.insert("chatgpt".into(), crate::credentials::home::Entry::new("chatgpt", None)))).unwrap();
        let login = crate::credentials::instance::tests::chatgpt_login("acct-1");
        let (header, claims) = login.id.clone().unwrap();
        let record = OAuthToken {
            access_token: Secret::new(login.access.clone()),
            refresh_token: Some(Secret::new("rt_REAL".into())),
            expires_at: login.expires_at,
            refresh_expires_at: None,
            token_url: "https://auth.openai.com/oauth/token".into(),
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".into(),
            client_secret: None,
            scope: None,
            resource: None,
            body: crate::credentials::claim::Body::Json,
            id_claims: Some(IdClaims { header, claims }),
        };
        Store::in_data(&data).put("chatgpt", &Record::OAuth(record)).unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            let mut volumes =
                State::load().ok().and_then(|s| s.instances.get(&name).map(|i| i.volumes.clone())).unwrap_or_default();
            let mounted = backend().output_quiet(&["inspect", "-f", "{{range .Mounts}}{{.Name}} {{end}}", &container]);
            volumes.extend(mounted.unwrap_or_default().split_whitespace().map(str::to_string));
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
            for v in volumes.iter().filter(|v| v.starts_with("codex-own-")) {
                let _ = backend().output_quiet(&["volume", "rm", "-f", v]);
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            assert_eq!(claim.kind, "chatgpt");
            let minted = |kind: &str| claim.minted.get(kind).cloned().unwrap_or_else(|| panic!("{kind} minted at run: {:?}", claim.minted));
            let (refresh, id) = (minted(crate::credentials::instance::REFRESH_TOKEN), minted(crate::credentials::instance::ID_TOKEN));
            let probe = "f=\"$HOME/.codex/auth.json\"; for i in $(seq 100); do [ -s \"$f\" ] && break; sleep 0.1; done; \
                         echo \"$(id -un) $(stat -c '%U %a' \"$f\")\"; cat \"$f\"";
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), probe.into()], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let (stat, text) = out.split_once('\n').unwrap_or_else(|| panic!("{out}"));
            let owner = &claim.files.iter().find(|f| f.path == "/home/dev/.codex/auth.json").expect("auth.json recorded").owner;
            assert_eq!(stat, format!("{owner} {owner} 600"), "the exec user's own, so Codex rewrites it after a refresh: {out}");
            assert!(!text.contains("rt_REAL") && !text.contains(&login.access), "nothing real: {text}");
            let auth = crate::credentials::instance::tests::codex_accepts(text).unwrap_or_else(|e| panic!("{e}: {text}"));
            assert_eq!(crate::credentials::jwt::parse(&auth.access).unwrap().signature, claim.phantom);
            assert_eq!(crate::credentials::jwt::parse(&auth.id).unwrap().signature, id);
            assert_eq!((auth.refresh, auth.account.as_deref()), (refresh, Some("acct-1")));
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn unapproved_claim_rolls_back_a_run_and_keeps_a_rebuild_with_docker() -> Result<(), String> {
        isolated("unapproved_child")
    }

    #[cfg(unix)]
    #[test]
    fn unapproved_child() {
        let Some(root) = isolated_root("unapproved_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let feature = cfg.join("features/sentry");
        std::fs::create_dir_all(&feature).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/sentry");
        for file in ["devcontainer-feature.json", "install.sh"] {
            std::fs::copy(fixture.join(file), feature.join(file)).unwrap();
        }
        let name = format!("unapproved-{}", std::process::id());
        let refused = format!("{name}-2");
        std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN adduser -D -u 1000 dev\n").unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/sentry\" = {{}} }}\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::commands::rm::remove_container(backend(), &format!("{NAME_PREFIX}{refused}"), &project, &refused);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let data = State::path().unwrap().parent().unwrap().to_path_buf();
            let home = crate::credentials::home::path(&data);
            crate::credentials::home::update(&home, |h| {
                h.insert("sentry-work".into(), crate::credentials::home::Entry::new("sentry", None));
                Ok(())
            })
            .unwrap();
            std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN exit 1\n").unwrap();

            let err = run(&cfg, Some(name.clone()), Some(refused.clone()), None, None, RunExtras::default()).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.ends_with("run `devsandbox access approve sentry-work`, then try again"), "refused before the failing build: {msg}");
            assert!(!State::load().unwrap().instances.contains_key(&refused), "refused run rolled back");
            assert!(backend().is_running(&format!("{NAME_PREFIX}{refused}")).unwrap().is_none(), "no container");
            assert!(!cfg.join(".worktrees").join(&refused).exists(), "worktree left behind");

            let err = crate::commands::rebuild::rebuild(&cfg, Some(name.clone()), false, true, false).unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains(&format!("then `devsandbox rebuild {name}`")), "refused before the failing build: {msg}");
            assert!(!msg.contains("try again"), "{msg}");
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("rebuilt instance kept");
            assert!(matches!(info.progress.as_ref().map(|p| &p.phase), Some(Phase::Failed { .. })), "{:?}", info.progress);
        });
    }

    const SENTRY_VERSION: &str = "0.50.0";
    const SENTRY_SHA256: [(&str, &str); 2] = [
        ("x64", "acbc613130f9dbf6341d1f334594b81946253d8ff9281ae877985f243aa163aa"),
        ("arm64", "e8a2afda8cb644ae1b410029121fe89f06da039835769ee81a1d171bb5459999"),
    ];

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn sentry_through_the_broker_end_to_end_with_docker() -> Result<(), String> {
        isolated("sentry_e2e_child")
    }

    #[cfg(unix)]
    fn fake_sentry_api(head: &str, _body: &[u8]) -> Vec<u8> {
        let line = head.lines().next().unwrap_or_default();
        let mut parts = line.split(' ');
        let (method, target) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
        let path = target.split('?').next().unwrap_or_default();
        let with_links = |id: &str, slug: &str| {
            serde_json::json!({
                "id": id, "slug": slug, "name": slug.to_uppercase(),
                "links": { "organizationUrl": format!("https://{slug}.sentry.io"), "regionUrl": "https://us.sentry.io" },
            })
        };
        let org = serde_json::json!({ "id": "1", "slug": "o", "name": "O" });
        let (status, json) = match (method, path) {
            ("GET", "/api/0/organizations/o/" | "/api/0/organizations/1/") => (200, with_links("1", "o")),
            ("GET", "/api/0/organizations/beta-corp/" | "/api/0/organizations/9/") => (200, with_links("9", "beta-corp")),
            ("GET", "/api/0/organizations/") => (200, serde_json::json!([with_links("1", "o"), with_links("9", "beta-corp")])),
            ("GET", "/api/0/projects/o/p/") => {
                (200, serde_json::json!({ "id": "2", "slug": "p", "name": "P", "platform": "node", "organization": org }))
            }
            ("GET", "/api/0/organizations/o/issues/") => (200, serde_json::json!([])),
            _ => (404, serde_json::json!({ "detail": format!("mock: {line}") })),
        };
        let body = json.to_string();
        format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[cfg(unix)]
    #[test]
    fn sentry_e2e_child() {
        use std::sync::Arc;

        const TOKEN: &str = "sntryu_REAL0123456789abcdef";
        let Some(root) = isolated_root("sentry_e2e_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/sentry");
        let feature = cfg.join("features/sentry");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::copy(fixture.join("install.sh"), feature.join("install.sh")).unwrap();
        let json = std::fs::read_to_string(fixture.join("devcontainer-feature.json")).unwrap();
        let mut metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
        let upstreams = &mut metadata["customizations"]["devsandbox"]["credentials"]["sentry"]["upstreams"];
        upstreams[0] = serde_json::json!({ "host": "sentry.io", "private": true });
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();

        let name = format!("sentry-e2e-{}", std::process::id());
        let sums: String = SENTRY_SHA256.iter().map(|(arch, sum)| format!("{arch}) sum={sum};; ")).collect();
        std::fs::write(
            cfg.join("Dockerfile"),
            format!(
                "FROM debian:bookworm-slim\n\
                 RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates libatomic1 \
                 && rm -rf /var/lib/apt/lists/* && useradd -m -u 1000 dev\n\
                 RUN set -e; arch=$(dpkg --print-architecture); [ $arch = amd64 ] && arch=x64; \
                 case $arch in {sums}*) exit 1;; esac; \
                 curl -fsSL -o /tmp/sentry.gz https://github.com/getsentry/toolkit/releases/download/cli@{SENTRY_VERSION}/sentry-linux-$arch.gz; \
                 echo \"$sum  /tmp/sentry.gz\" | sha256sum -c -; gunzip -c /tmp/sentry.gz > /usr/local/bin/sentry; \
                 chmod 0755 /usr/local/bin/sentry; rm /tmp/sentry.gz\n"
            ),
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/sentry\" = {{}} }}\n"
            ),
        )
        .unwrap();

        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let source = crate::features::FeatureSource::parse("./features/sentry").unwrap();
        let claims = crate::features::resolve(&source, &cfg).unwrap().metadata.credentials;
        let args = crate::commands::login::Args {
            credential: "sentry-work".into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: crate::commands::login::tests::no_config(),
            yes: true,
            method: None,
            client_id: None,
            owner: None,
            broad: false,
            orgs: vec!["o".into()],
        };
        let (main_port, main_seen) = crate::broker::serve::tests::upstream_server(fake_sentry_api);
        let (region_port, region_seen) = crate::broker::serve::tests::upstream_server(fake_sentry_api);
        let mut term = crate::commands::login::tests::Script::new(false, &[], Some(TOKEN));
        let mut flows = crate::commands::login::tests::offline();
        flows.http = Box::new(|| Ok(crate::credentials::oauth::tests::http()));
        flows.authority = Box::new(move |_| format!("127.0.0.1:{main_port}"));
        crate::commands::login::login_at(&data, &args, Some(claims), &mut term, &mut flows).unwrap();
        assert!(!term.shown.contains("cannot check org"), "{}", term.shown);
        let home = crate::credentials::home::load(&crate::credentials::home::path(&data)).unwrap();
        assert_eq!(home["sentry-work"].orgs, ["o"]);
        main_seen.lock().unwrap().clear();

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            let phantom = claim.phantom.clone();
            assert!(claim.listeners.is_empty(), "{claim:?}");

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_authority("sentry.io", &format!("localhost:{main_port}"))
                .with_private_host("us.sentry.io", &format!("localhost:{region_port}"));
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let script = "cd /tmp; for i in $(seq 50); do sentry api organizations/o/ >/dev/null 2>&1 && break; sleep 0.2; done; \
                 sentry issue list o/p 2>&1; echo issues=$?; \
                 sentry project delete o/p --yes 2>&1; echo delete=$?; \
                 sentry api organizations/1/ >/dev/null 2>&1; echo by-id=$?; \
                 sentry api organizations/beta-corp/ 2>&1; echo other-api=$?; \
                 sentry issue list beta-corp/p 2>&1; echo other-issues=$?; \
                 echo '<orgs>'; sentry org list --json 2>/dev/null; echo '</orgs>'";
            let argv =
                crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script.into()], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            assert!(lines.contains(&"issues=0"), "{out}");
            assert!(!lines.contains(&"delete=0"), "{out}");
            assert!(lines.contains(&"by-id=0"), "{out}");
            assert!(!lines.contains(&"other-api=0") && !lines.contains(&"other-issues=0"), "{out}");
            let orgs = out.split_once("<orgs>").and_then(|(_, rest)| rest.split_once("</orgs>")).expect("org list").0;
            let orgs: String = orgs.split_whitespace().collect();
            assert!(orgs.contains(r#""slug":"o""#) && !orgs.contains("beta-corp"), "{out}");

            let (main, region) = (main_seen.lock().unwrap().clone(), region_seen.lock().unwrap().clone());
            let asked = |seen: &[(String, Vec<u8>)], want: &str| seen.iter().any(|(head, _)| head.starts_with(want));
            assert!(asked(&main, "GET /api/0/organizations/o/ "), "{main:#?}");
            assert!(asked(&region, "GET /api/0/organizations/o/issues/"), "{region:#?}");
            assert!(!asked(&main, "DELETE ") && !asked(&region, "DELETE "), "the refused DELETE reached Sentry");
            assert!(asked(&main, "GET /api/0/organizations/?"), "{main:#?}");
            let by_id = |seen: &[(String, Vec<u8>)]| asked(seen, "GET /api/0/organizations/1/ ");
            assert!(by_id(&main) || by_id(&region), "{main:#?}\n{region:#?}");
            let other = |seen: &[(String, Vec<u8>)]| {
                seen.iter().any(|(head, _)| head.lines().next().is_some_and(|l| l.contains("beta-corp") || l.contains("/9/")))
            };
            assert!(!other(&main) && !other(&region), "the other org reached Sentry: {main:#?}\n{region:#?}");
            let seen: Vec<_> = main.into_iter().chain(region).collect();
            let contains = |hay: &[u8], needle: &str| hay.windows(needle.len()).any(|w| w == needle.as_bytes());
            for (head, body) in &seen {
                assert!(!head.contains(&phantom) && !contains(body, &phantom), "{head}");
                let auth: Vec<&str> = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim())
                    .collect();
                assert_eq!(auth, [format!("Bearer {TOKEN}")], "{head}");
            }

            let log_path = data.join("access.log");
            let mut log = String::new();
            for _ in 0..50 {
                log = std::fs::read_to_string(&log_path).unwrap_or_default();
                if log.contains("\"verdict\":\"refused\"") && log.contains("/issues/") {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let lines: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert!(
                lines.iter().any(|l| l["verdict"] == "allow"
                    && l["route"] == "/api/0/organizations/o/issues/"
                    && l["scope"] == "issues.read"
                    && l["credential"] == "sentry-work"),
                "{log}"
            );
            assert!(
                lines.iter().any(|l| l["verdict"] == "refused" && l["method"] == "DELETE" && l["scope"] == "never"),
                "{log}"
            );
            assert!(!log.contains(TOKEN) && !log.contains(&phantom), "{log}");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn intercept_brokered_end_to_end_with_docker() -> Result<(), String> {
        isolated("intercept_e2e_child")
    }

    #[cfg(unix)]
    #[test]
    fn intercept_e2e_child() {
        use std::sync::Arc;

        const TOKEN: &str = "REAL-mock-token-0123456789abcdef";
        const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
        let Some(root) = isolated_root("intercept_e2e_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        let feature = cfg.join("features/mock");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(feature.join("install.sh"), "#!/bin/sh\nset -e\n").unwrap();
        let metadata = serde_json::json!({
            "id": "mock",
            "version": "1.0.0",
            "name": "intercepted mock (test)",
            "customizations": { "devsandbox": { "credentials": { "mock": {
                "upstreams": [{ "host": "localhost", "private": true }],
                "mode": "intercept",
                "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
                "phantom": { "env": ["MOCK_TOKEN"] },
                "login": [{ "method": "paste" }],
                "scopes": { "x.read": { "routes": ["GET /x"] } },
                "ca": { "env": "MOCK_CA" },
            } } } },
        });
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();

        let name = format!("icpt-e2e-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN apk add --no-cache curl ca-certificates && adduser -D -u 1000 dev\nLABEL devsandbox.test=intercept-e2e\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/mock\" = {{}} }}\n"
            ),
        )
        .unwrap();

        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let source = crate::features::FeatureSource::parse("./features/mock").unwrap();
        let claims = crate::features::resolve(&source, &cfg).unwrap().metadata.credentials;
        let args = crate::commands::login::Args {
            credential: "mock-work".into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: crate::commands::login::tests::no_config(),
            yes: true,
            method: None,
            client_id: None,
            owner: None,
            broad: false,
            orgs: Vec::new(),
        };
        let mut term = crate::commands::login::tests::Script::new(false, &[], Some(TOKEN));
        let mut flows = crate::commands::login::tests::offline();
        crate::commands::login::login_at(&data, &args, Some(claims), &mut term, &mut flows).unwrap();

        let (mock_port, seen) = crate::broker::serve::tests::upstream_server(|_, _| {
            b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\nmock-ok\n".to_vec()
        });

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            assert!(claim.listeners.is_empty(), "{claim:?}");
            let intercept = info.intercept.clone().expect("an intercept side");
            assert_eq!((intercept.hosts.as_slice(), intercept.bundle.as_str()), (&["localhost".to_string()][..], BUNDLE));
            let ca = crate::credentials::ca::MemberCa::load_or_create(&data).unwrap();
            let pem = ca.cert_pem().expect("the CA covers localhost").to_string();
            assert_eq!(intercept.installed, Some(crate::credentials::trust::fingerprint(&pem)));

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_authority("localhost", &format!("localhost:{mock_port}"));
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let script = "env | sort | grep -E '^(HTTPS?_PROXY|https?_proxy|NO_PROXY|no_proxy|NODE_[A-Z_]+|DENO_CERT|REQUESTS_CA_BUNDLE|AWS_CA_BUNDLE|MOCK_CA|SSL_CERT_FILE)='; \
                 for i in $(seq 50); do out=$(curl -sS https://localhost/x -H \"Authorization: Bearer $MOCK_TOKEN\" 2>&1) && break; sleep 0.2; done; \
                 echo \"curl=$out\"; \
                 echo \"unbound=$(curl -s -o /dev/null -w '%{http_connect}' https://nohost.invalid/)\"";
            let curl = || {
                let argv =
                    crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script.into()], false);
                backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap()
            };
            let out = curl();
            let lines: Vec<&str> = out.lines().collect();
            let proxy = format!("http://127.0.0.1:{}", intercept.port);
            for want in [
                format!("HTTPS_PROXY={proxy}"),
                format!("https_proxy={proxy}"),
                "NO_PROXY=127.0.0.1,::1".into(),
                "no_proxy=127.0.0.1,::1".into(),
                "NODE_USE_ENV_PROXY=1".into(),
                format!("NODE_EXTRA_CA_CERTS={BUNDLE}"),
                format!("DENO_CERT={BUNDLE}"),
                format!("REQUESTS_CA_BUNDLE={BUNDLE}"),
                format!("AWS_CA_BUNDLE={BUNDLE}"),
                format!("MOCK_CA={BUNDLE}"),
                "curl=mock-ok".into(),
                "unbound=502".into(),
            ] {
                assert!(lines.contains(&want.as_str()), "{want} missing:\n{out}");
            }
            assert!(!out.contains("SSL_CERT_FILE") && !out.contains("HTTP_PROXY="), "{out}");

            let auth = |head: &str| -> Vec<String> {
                head.lines()
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim().to_string())
                    .collect()
            };
            for (head, _) in seen.lock().unwrap().iter() {
                assert_eq!(auth(head), [format!("Bearer {TOKEN}")], "{head}");
                assert!(!head.contains(&claim.phantom), "{head}");
            }
            assert_eq!(seen.lock().unwrap().len(), 1);

            let mut ca = crate::credentials::ca::MemberCa::load_or_create(&data).unwrap();
            assert!(ca.ensure_hosts(&["other.test".to_string()].into()).unwrap());
            let reissued = ca.cert_pem().unwrap().to_string();
            claims::reinstall_running("someone-else", &reissued);
            let state = State::load().unwrap();
            let installed = state.instances[&name].intercept.as_ref().unwrap().installed.clone();
            assert_eq!(installed, Some(crate::credentials::trust::fingerprint(&reissued)));
            let check = format!(
                "echo new=$(grep -cF -- '{}' {BUNDLE}) old=$(grep -cF -- '{}' {BUNDLE})",
                reissued.lines().nth(1).unwrap(),
                pem.lines().nth(1).unwrap()
            );
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), check], false);
            let counts = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            assert_eq!(counts, "new=1 old=0");
            assert!(curl().lines().any(|l| l == "curl=mock-ok"), "after the reissue");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn mcp_native_end_to_end_with_docker() -> Result<(), String> {
        isolated("mcp_e2e_child")
    }

    #[cfg(unix)]
    #[test]
    fn mcp_e2e_child() {
        use std::sync::Arc;

        const TOKEN: &str = "lin_api_REALmock0123456789abcdef";
        const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
        const HOST: &str = "mcp.linear.app";
        const ANSWER: &str = r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}"#;
        const METADATA: &str = r#"{"resource":"https://mcp.linear.app/mcp"}"#;
        let Some(root) = isolated_root("mcp_e2e_child") else { return };
        native::WIRE_NATIVES.with(|w| w.set(true));
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        let name = format!("mcp-e2e-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN apk add --no-cache curl ca-certificates && adduser -D -u 1000 dev\nLABEL devsandbox.test=mcp-e2e\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!("[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n"),
        )
        .unwrap();

        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let args = crate::commands::login::Args {
            credential: "mcp:linear".into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: crate::commands::login::tests::no_config(),
            yes: true,
            method: Some("paste".into()),
            client_id: None,
            owner: None,
            broad: false,
            orgs: Vec::new(),
        };
        let mut term = crate::commands::login::tests::Script::new(false, &[], Some(TOKEN));
        let mut flows = crate::commands::login::tests::offline();
        crate::commands::login::login_at(&data, &args, None, &mut term, &mut flows).unwrap();

        let (mock_port, seen) = crate::broker::serve::tests::upstream_server(|head, _| {
            let body = if head.starts_with("GET /.well-known/") { METADATA } else { ANSWER };
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_bytes()
        });

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let claim = info.claims.iter().find(|c| c.kind == "mcp:linear").expect("the native `mcp:linear` claim");
            assert!(claim.listeners.is_empty(), "{claim:?}");
            let intercept = info.intercept.clone().expect("an intercept side");
            assert!(intercept.hosts.iter().any(|h| h == HOST), "{:?}", intercept.hosts);
            assert_eq!(intercept.bundle, BUNDLE);
            let ca = crate::credentials::ca::MemberCa::load_or_create(&data).unwrap();
            let pem = ca.cert_pem().expect("the CA covers the native hosts").to_string();
            assert_eq!(intercept.installed, Some(crate::credentials::trust::fingerprint(&pem)));

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_private_host(HOST, &format!("localhost:{mock_port}"));
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let script = r#"env | sort | grep -E '^(HTTPS?_PROXY|https?_proxy|NO_PROXY|no_proxy|NODE_[A-Z_]+|DENO_CERT|REQUESTS_CA_BUNDLE|AWS_CA_BUNDLE|SSL_CERT_FILE)=';
                init='{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"e2e","version":"0"}}}';
                for i in $(seq 50); do bare=$(curl -sS -X POST https://mcp.linear.app/mcp -H 'content-type: application/json' -d "$init" -w ' %{http_code}' 2>&1) && break; sleep 0.2; done;
                echo "bare=$bare";
                echo "stale=$(curl -sS -X POST https://mcp.linear.app/mcp -H 'content-type: application/json' -H 'Authorization: Bearer sandbox-stale-token' -d "$init" -w ' %{http_code}' 2>&1)";
                echo "token=$(curl -sS -X POST https://mcp.linear.app/token -d 'grant_type=authorization_code&code=c' -w ' %{http_code}' 2>&1)";
                echo "metadata=$(curl -sS https://mcp.linear.app/.well-known/oauth-protected-resource/mcp -w ' %{http_code}' 2>&1)""#;
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script.into()], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            let proxy = format!("http://127.0.0.1:{}", intercept.port);
            for want in [
                format!("HTTPS_PROXY={proxy}"),
                format!("https_proxy={proxy}"),
                "NODE_USE_ENV_PROXY=1".into(),
                format!("NODE_EXTRA_CA_CERTS={BUNDLE}"),
                format!("DENO_CERT={BUNDLE}"),
                format!("REQUESTS_CA_BUNDLE={BUNDLE}"),
                format!("AWS_CA_BUNDLE={BUNDLE}"),
                format!("bare={ANSWER} 200"),
                format!("stale={ANSWER} 200"),
                format!("metadata={METADATA} 200"),
            ] {
                assert!(lines.contains(&want.as_str()), "{want} missing:\n{out}");
            }
            let token = lines.iter().find_map(|l| l.strip_prefix("token=")).expect("the /token line");
            let (body, status) = token.rsplit_once(' ').unwrap();
            assert_eq!(status, "400", "{out}");
            let body: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(body["error"], "unauthorized_client", "{body}");
            assert!(body["error_description"].as_str().unwrap().contains("a token exchange without a `code_verifier`"), "the broker's, never sent: {body}");

            let auth = |head: &str| -> Vec<String> {
                head.lines()
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim().to_string())
                    .collect()
            };
            let seen = seen.lock().unwrap();
            let heads: Vec<&str> = seen.iter().map(|(h, _)| h.as_str()).collect();
            let posts: Vec<&str> = heads.iter().copied().filter(|h| h.starts_with("POST /mcp ")).collect();
            assert_eq!(posts.len(), 2, "{heads:?}");
            for head in &posts {
                assert_eq!(auth(head), [format!("Bearer {TOKEN}")], "{head}");
            }
            let [metadata] = &heads.iter().copied().filter(|h| h.starts_with("GET /.well-known/")).collect::<Vec<_>>()[..] else {
                panic!("{heads:?}")
            };
            assert!(auth(metadata).is_empty(), "{metadata}");
            assert_eq!(heads.len(), 3, "`/token` never reaches the upstream: {heads:?}");
            for head in &heads {
                assert!(!head.contains("sandbox-stale-token") && !head.contains(&claim.phantom), "{head}");
            }

            let incarnation = info.incarnation.clone().expect("an incarnation");
            let file = crate::credentials::replaced::path(&data);
            let mut kinds = Vec::new();
            for _ in 0..50 {
                let replaced = crate::credentials::replaced::load(&file).unwrap();
                kinds = replaced.kinds_of(&info.instance_id, &incarnation).into_iter().map(String::from).collect();
                if !kinds.is_empty() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            assert_eq!(kinds, ["mcp:linear"]);
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(!text.contains("sandbox-stale-token") && !text.contains(TOKEN), "{text}");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn package_cache_end_to_end_with_docker() -> Result<(), String> {
        use std::net::ToSocketAddrs;
        let reachable = std::thread::spawn(|| {
            ("registry.npmjs.org", 443).to_socket_addrs().ok().and_then(|mut a| a.next()).is_some_and(|a| {
                std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_secs(5)).is_ok()
            })
        });
        let child = std::panic::catch_unwind(|| isolated("package_cache_e2e_child"));
        if !reachable.join().unwrap() {
            return Err("no network to registry.npmjs.org".into());
        }
        child.unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    }

    #[cfg(unix)]
    #[test]
    fn package_cache_e2e_child() {
        use std::sync::Arc;

        const URL: &str = "https://registry.npmjs.org/is-number/-/is-number-7.0.0.tgz";
        let Some(root) = isolated_root("package_cache_e2e_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let name = format!("pkgc-e2e-{}", std::process::id());
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!("[sandbox.{name}]\nfolder = \"../repo\"\nimage = \"node:22-slim\"\ncaches = [\"npm\"]\n"),
        )
        .unwrap();
        let store = root.join("packages");
        let upstream = crate::broker::upstream::Upstream::from_host().unwrap();
        let service = Arc::new(
            crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream)).unwrap().with_packages(&store, 1 << 30),
        );
        let log_path = State::path().unwrap().parent().unwrap().join(crate::broker::audit::FILE);
        let tarball_verdicts = || -> Vec<String> {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            log.lines()
                .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                .filter(|l| l["kind"] == "packages" && l["route"] == "/is-number/-/is-number-7.0.0.tgz")
                .map(|l| l["verdict"].as_str().unwrap().to_string())
                .collect()
        };

        let project = services::project_id(&cfg).unwrap();
        let instances = [format!("{name}-a"), format!("{name}-b")];
        let cleanup = || {
            for instance in &instances {
                crate::commands::rm::remove_container(backend(), &format!("{NAME_PREFIX}{instance}"), &project, instance);
            }
        };
        crate::test_support::with_cleanup(cleanup, || {
            for (n, instance) in instances.iter().enumerate() {
                run(&cfg, Some(name.clone()), Some(instance.clone()), None, None, RunExtras::default()).unwrap();
                let state = State::load().unwrap();
                let info = state.instances.get(instance).expect("instance recorded");
                assert!(info.claims.is_empty(), "{:?}", info.claims);
                let intercept = info.intercept.clone().expect("an intercept side");
                assert_eq!(intercept.caches, ["registry.npmjs.org"]);
                assert!(intercept.installed.is_some(), "the member CA installed");
                let bridge = crate::devsbd::bridge::spawn_brokered(instance, info, service.clone()).unwrap();
                assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

                let script = "cd \"$(mktemp -d)\" && npm pack --fetch-retries=0 --cache \"$(mktemp -d)\" is-number@7.0.0 2>&1";
                let argv =
                    crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script.into()], false);
                let mut out = String::new();
                let mut verdicts = tarball_verdicts();
                for _ in 0..10 {
                    out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_else(|e| format!("{e:#}"));
                    for _ in 0..30 {
                        verdicts = tarball_verdicts();
                        if verdicts.len() > n {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    if verdicts.len() > n {
                        break;
                    }
                }
                assert!(out.lines().any(|l| l.ends_with("is-number-7.0.0.tgz")), "{out}");
                assert_eq!(verdicts, ["stored", "hit"][..=n], "{out}");
                let store = crate::broker::packages::store::Store::open(&store, 1 << 30).unwrap();
                assert!(store.lookup(URL).is_some(), "{URL} kept");
                drop(bridge);
            }
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn placed_package_cache_on_the_worker_with_docker() -> Result<(), String> {
        isolated("placed_package_cache_child")
    }

    #[cfg(unix)]
    #[test]
    fn placed_package_cache_child() {
        use std::sync::Arc;

        const NPM: &str = "registry.npmjs.org";
        const TARBALL: &str = "/tiny/-/tiny-1.0.0.tgz";
        const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
        let Some(root) = isolated_root("placed_package_cache_child") else { return };
        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let cfg = data.join("fleet/me@control_plane/cfg");
        let repo = cfg.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let feature = cfg.join("features/mock");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::write(feature.join("install.sh"), "#!/bin/sh\nset -e\n").unwrap();
        let metadata = serde_json::json!({
            "id": "mock",
            "version": "1.0.0",
            "name": "intercepted mock (test)",
            "customizations": { "devsandbox": { "credentials": { "mock": {
                "upstreams": [{ "host": "localhost", "private": true }],
                "mode": "intercept",
                "inject": [{ "header": "Authorization", "format": "Bearer {token}" }],
                "phantom": { "env": ["MOCK_TOKEN"] },
                "login": [{ "method": "paste" }],
                "scopes": { "x.read": { "routes": ["GET /x"] } },
            } } } },
        });
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();
        let name = format!("placed-pkgc-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN apk add --no-cache curl ca-certificates && adduser -D -u 1000 dev\nLABEL devsandbox.test=placed-pkgc\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 caches = [\"npm\"]\nfeatures = {{ \"./features/mock\" = {{}} }}\n"
            ),
        )
        .unwrap();
        assert!(crate::worker_policy::Policy::for_dir(&cfg).unwrap().is_some(), "under the worker policy");

        let (port, seen) = crate::broker::serve::tests::upstream_server(|head, _| {
            let body = "tarball-bytes";
            match head.starts_with(&format!("GET {TARBALL} ")) {
                true => format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()),
                false => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
            }
            .into_bytes()
        });
        let store = root.join("packages");
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            assert!(info.claims.is_empty(), "a placed instance's claim is skipped: {:?}", info.claims);
            let intercept = info.intercept.clone().expect("an intercept side");
            assert_eq!((intercept.caches.as_slice(), intercept.bundle.as_str()), (&[NPM.to_string()][..], BUNDLE));
            let ca = crate::credentials::ca::MemberCa::load_or_create(&data).unwrap();
            let pem = ca.cert_pem().expect("this host's CA covers the registry").to_string();
            assert_eq!(intercept.installed, Some(crate::credentials::trust::fingerprint(&pem)));

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_private_host(NPM, &format!("localhost:{port}"))
                .with_packages(&store, 1 << 20);
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let script = format!(
                "for i in $(seq 50); do out=$(curl -fsS https://{NPM}{TARBALL} 2>&1) && break; sleep 0.2; done; echo \"curl=$out\""
            );
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            assert!(out.lines().any(|l| l == "curl=tarball-bytes"), "{out}");
            assert_eq!(seen.lock().unwrap().len(), 1);
            let url = format!("https://{NPM}{TARBALL}");
            let indexed = store.join("index").join(crate::broker::packages::store::url_key(&url));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !indexed.exists() {
                assert!(std::time::Instant::now() < deadline, "kept in this host's store");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            let store = crate::broker::packages::store::Store::open(&store, 1 << 20).unwrap();
            assert!(store.lookup(&url).is_some(), "kept in this host's store");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn git_wired_for_a_git_host_claim_with_docker() -> Result<(), String> {
        isolated("git_wired_child")
    }

    #[cfg(unix)]
    #[test]
    fn git_wired_child() {
        const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";
        let Some(root) = isolated_root("git_wired_child") else { return };
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["remote", "add", "origin", "git@github.com:Org/App.git"]);
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/github");
        let feature = cfg.join("features/github");
        std::fs::create_dir_all(&feature).unwrap();
        for f in ["devcontainer-feature.json", "install.sh"] {
            std::fs::copy(fixture.join(f), feature.join(f)).unwrap();
        }
        let name = format!("git-wired-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN apk add --no-cache git ca-certificates && adduser -D -u 1000 dev\n",
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/github\" = {{}} }}\n\
                 remoteEnv = {{ GIT_CONFIG_COUNT = \"1\", GIT_CONFIG_KEY_0 = \"core.editor\", \
                 GIT_CONFIG_VALUE_0 = \"nano\", GIT_SSL_NO_VERIFY = \"1\" }}\n"
            ),
        )
        .unwrap();

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            let intercept = info.intercept.clone().expect("an intercept side");
            let git_port = intercept.git.clone().expect("git's own port");
            assert_eq!(git_port.hosts, ["github.com"]);
            assert_ne!(git_port.port, intercept.port);
            assert!(!intercept.hosts.contains(&"github.com".to_string()), "{:?}", intercept.hosts);
            assert_eq!(info.github_repos, ["org/app"]);
            assert_eq!(info.git_env.get("GIT_CONFIG_KEY_0").map(String::as_str), Some("core.editor"));

            let ws = &info.workspace;
            let script = format!(
                "cat /run/devsandbox/broker; \
                 echo editor=$(git config --get core.editor); \
                 git config --get-urlmatch http https://github.com/o/r; \
                 echo insteadof=$(git config --get-all url.https://github.com/.insteadof | tr '\\n' ' '); \
                 echo owner=$(git config --get url.https://github.com/Org/.insteadof); \
                 echo push=$(git config --get url.https://github.com/Org/.pushinsteadof); \
                 echo url=$(git -c safe.directory='*' -C {ws} remote get-url origin); \
                 echo cargo=$CARGO_NET_GIT_FETCH_WITH_CLI; \
                 printf 'protocol=https\\nhost=github.com\\n\\n' | GIT_TERMINAL_PROMPT=0 git credential fill; \
                 echo other=$(printf 'protocol=https\\nhost=gitlab.com\\n\\n' | GIT_TERMINAL_PROMPT=0 git credential fill 2>&1 | grep -c password=); \
                 echo cleared=$(env -i /usr/bin/git config --get-urlmatch http https://github.com/o/r | tr '\\n' ' '); \
                 echo cleared_fill=$(printf 'protocol=https\\nhost=github.com\\n\\n' | env -i GIT_TERMINAL_PROMPT=0 /usr/bin/git credential fill | grep password=)"
            );
            let argv =
                crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            let proxy = format!("http://127.0.0.1:{}", git_port.port);
            let phantom = &claim.phantom;
            for want in [
                format!("proxy-listen {} github.com", git_port.port),
                format!("credential github.com {phantom}"),
                "editor=nano".into(),
                format!("http.proxy {proxy}"),
                format!("http.sslcainfo {BUNDLE}"),
                "insteadof=git@github.com: ssh://git@github.com/ git@github.com: ssh://git@github.com/".into(),
                "owner=https://github.com/Org/".into(),
                "push=https://github.com/Org/".into(),
                "url=https://github.com/Org/App.git".into(),
                "cargo=true".into(),
                "username=x-access-token".into(),
                format!("password={phantom}"),
                "other=0".into(),
                format!("cleared=http.proxy {proxy} http.sslcainfo {BUNDLE}"),
                format!("cleared_fill=password={phantom}"),
            ] {
                assert!(lines.contains(&want.as_str()), "{want} missing:\n{out}");
            }

            let warnings = claims::git_check(info, true);
            assert!(
                warnings.iter().any(|w| w.starts_with("`GIT_SSL_NO_VERIFY` is set")),
                "{warnings:#?}"
            );
            assert!(!warnings.iter().any(|w| w.contains("remote `origin`") || w.contains("has no")), "{warnings:#?}");
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test]
    fn the_sandboxs_hooks_stay_in_it_and_a_moved_hooks_path_runs_there_with_docker() -> Result<(), String> {
        isolated("hooks_child")
    }

    #[cfg(unix)]
    #[test]
    fn hooks_child() {
        let Some(root) = isolated_root("hooks_child") else { return };
        let (repo, other, cfg) = (root.join("repo"), root.join("other"), root.join("cfg"));
        for dir in [&repo, &other, &cfg] {
            std::fs::create_dir_all(dir).unwrap();
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&other, &["init", "-q", "-b", "main"]);
        std::fs::remove_dir_all(other.join(".git/hooks")).unwrap();
        let shared = root.join("shared-hooks");
        std::fs::create_dir_all(&shared).unwrap();
        std::os::unix::fs::symlink(&shared, other.join(".git/hooks")).unwrap();
        let name = format!("hooks-{}", std::process::id());
        std::fs::write(cfg.join("Dockerfile"), "FROM alpine:3.20\nRUN apk add --no-cache git\n").unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\n\
                 folders = {{ \"/workspaces/other\" = \"../other\" }}\n"
            ),
        )
        .unwrap();
        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let hooks = crate::git_guard::hooks::instance_dir(&info.instance_id).unwrap().canonicalize().unwrap();
            assert!(info.bind_dirs.contains(&hooks), "{:?}", info.bind_dirs);
            let (git, other_git) = (repo.join(".git").canonicalize().unwrap(), other.join(".git").canonicalize().unwrap());
            let n = crate::git_guard::hooks::name(&git);
            let sh = |script: &str| {
                let out = crate::test_support::runtime_cmd().args(["exec", "-u", "root", &container, "sh", "-c", script]).output().unwrap();
                format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
            };
            let git_in = "git -c safe.directory='*' -C /workspaces/repo";

            sh("printf '#!/bin/sh\\n' > /workspaces/repo/.git/hooks/pre-commit; echo x > /workspaces/other/.git/hooks/h");
            assert!(!git.join("hooks/pre-commit").exists(), "the host .git/hooks is untouched");
            assert!(hooks.join(&n).join("hooks/pre-commit").is_file(), "it lands in the instance's dir");
            assert!(!shared.join("h").exists(), "a recorded hooks symlink is bound where it points in the container");
            assert!(hooks.join(crate::git_guard::hooks::name(&other_git)).join("hooks/h").is_file());

            let out = sh(&format!("{git_in} config core.hooksPath x && echo set"));
            assert!(out.contains("set"), "{out}");
            assert!(std::fs::read_to_string(git.join("config")).unwrap().to_lowercase().contains("hookspath"));
            crate::git_guard::guard_instance(&name, info);
            assert!(!std::fs::read_to_string(git.join("config")).unwrap().to_lowercase().contains("hookspath"), "moved out");
            let out = sh(&format!("{git_in} config --show-origin core.hooksPath"));
            assert_eq!(out.trim(), format!("file:/run/devsandbox/git-hooks/{n}.config\tx"));

            let out = sh("mv /workspaces/repo/.git/hooks /workspaces/repo/.git/hooks2 2>&1; echo rename=$?");
            assert!(!out.contains("rename=0"), "{out}");
            assert!(git.join("hooks").is_dir() && !git.join("hooks2").exists());
        });
    }

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn git_through_the_broker_end_to_end_with_docker() -> Result<(), String> {
        isolated("git_e2e_child")
    }

    #[cfg(unix)]
    pub(super) fn http_backend(root: &Path, token: &str, head: &str, body: &[u8]) -> Vec<u8> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut lines = head.lines();
        let mut request = lines.next().unwrap_or_default().split(' ');
        let (method, target) = (request.next().unwrap_or_default(), request.next().unwrap_or_default());
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let headers: Vec<(&str, &str)> = lines.filter_map(|l| l.split_once(':')).map(|(n, v)| (n, v.trim())).collect();
        let header = |name: &str| headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| *v);
        let basic = crate::broker::redact::basic_auth(b"x-access-token", token.as_bytes());
        let authorized = header("authorization") == Some(&format!("Basic {}", String::from_utf8(basic).unwrap()));
        if path.starts_with("/allowed-org/") && !authorized {
            return b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"mock\"\r\nContent-Length: 0\r\n\
                     Connection: close\r\n\r\n"
                .to_vec();
        }
        let mut cgi = Command::new("git");
        cgi.arg("http-backend")
            .env("GIT_PROJECT_ROOT", root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("PATH_INFO", path)
            .env("REQUEST_METHOD", method)
            .env("QUERY_STRING", query)
            .env("CONTENT_LENGTH", body.len().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (from, to) in [("content-type", "CONTENT_TYPE"), ("content-encoding", "HTTP_CONTENT_ENCODING"), ("git-protocol", "GIT_PROTOCOL")] {
            if let Some(v) = header(from) {
                cgi.env(to, v);
            }
        }
        if authorized {
            cgi.env("REMOTE_USER", "x-access-token");
        }
        let mut child = cgi.spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let body = body.to_vec();
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(&body);
        });
        let out = child.wait_with_output().unwrap();
        writer.join().unwrap();

        let (cgi_head, rest) = match out.stdout.windows(4).position(|w| w == b"\r\n\r\n") {
            Some(i) => (&out.stdout[..i], &out.stdout[i + 4..]),
            None => {
                let i = out.stdout.windows(2).position(|w| w == b"\n\n").expect("a CGI head");
                (&out.stdout[..i], &out.stdout[i + 2..])
            }
        };
        let (mut status, mut fields) = ("200 OK".to_string(), String::new());
        for line in String::from_utf8_lossy(cgi_head).lines() {
            match line.split_once(':') {
                Some((n, v)) if n.eq_ignore_ascii_case("status") => status = v.trim().to_string(),
                Some((n, _)) if n.eq_ignore_ascii_case("content-length") => {}
                _ => fields.push_str(&format!("{line}\r\n")),
            }
        }
        let mut reply =
            format!("HTTP/1.1 {status}\r\n{fields}Content-Length: {}\r\nConnection: close\r\n\r\n", rest.len()).into_bytes();
        reply.extend_from_slice(rest);
        reply
    }

    #[cfg(unix)]
    #[test]
    fn git_e2e_child() {
        use std::sync::Arc;

        let Some(root) = isolated_root("git_e2e_child") else { return };
        let mut seed = [0u8; 16];
        getrandom::fill(&mut seed).unwrap();
        let token = format!("github_pat_REAL{:032x}", u128::from_le_bytes(seed));
        let (repo, cfg, upstream_root) = (root.join("repo"), root.join("cfg"), root.join("upstream"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["commit", "-q", "--allow-empty", "-m", "init"]);
        git(&repo, &["remote", "add", "origin", "https://github.com/allowed-org/app.git"]);
        let bare = |name: &str| {
            let dir = upstream_root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            git(&dir, &["init", "-q", "--bare", "-b", "main"]);
            git(&dir, &["config", "http.receivepack", "true"]);
            git(&repo, &["push", "-q", dir.to_str().unwrap(), "main"]);
            dir
        };
        let (app, lib) = (bare("allowed-org/app.git"), bare("other/lib.git"));

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/github");
        let feature = cfg.join("features/github");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::copy(fixture.join("install.sh"), feature.join("install.sh")).unwrap();
        let json = std::fs::read_to_string(fixture.join("devcontainer-feature.json")).unwrap();
        let mut metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
        let upstreams = &mut metadata["customizations"]["devsandbox"]["credentials"]["github"]["upstreams"];
        for u in upstreams.as_array_mut().unwrap() {
            if u == "github.com" {
                *u = serde_json::json!({ "host": "github.com", "private": true });
            }
        }
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();

        let name = format!("git-e2e-{}", std::process::id());
        std::fs::write(
            cfg.join("Dockerfile"),
            "FROM alpine:3.20\nRUN apk add --no-cache git ca-certificates && adduser -D -u 1000 dev\n",
        )
        .unwrap();
        let config = format!(
            "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
             features = {{ \"./features/github\" = {{}} }}\n"
        );
        std::fs::write(cfg.join(CONFIG_FILE), &config).unwrap();

        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let source = crate::features::FeatureSource::parse("./features/github").unwrap();
        let claims = crate::features::resolve(&source, &cfg).unwrap().metadata.credentials;
        let args = crate::commands::login::Args {
            credential: "github".into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: crate::commands::login::tests::no_config(),
            yes: true,
            method: None,
            client_id: None,
            owner: None,
            broad: false,
            orgs: Vec::new(),
        };
        let mut term = crate::commands::login::tests::Script::new(false, &[], Some(&token));
        let mut flows = crate::commands::login::tests::offline();
        crate::commands::login::login_at(&data, &args, Some(claims), &mut term, &mut flows).unwrap();

        let (mock_port, seen) = {
            let (root, token) = (upstream_root.clone(), token.clone());
            crate::broker::serve::tests::upstream_server(move |head, body| http_backend(&root, &token, head, body))
        };
        let (api_port, _) = crate::broker::serve::tests::upstream_server(|_, _| {
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
        });

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            let phantom = claim.phantom.clone();
            assert_eq!(info.github_repos, ["allowed-org/app"]);

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_authority("github.com", &format!("localhost:{mock_port}"))
                .with_authority("api.github.com", &format!("localhost:{api_port}"));
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");
            let sh = |script: &str| {
                let argv =
                    crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script.into()], false);
                backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap()
            };

            let out = sh("for i in $(seq 50); do git ls-remote https://github.com/other/lib.git >/dev/null 2>&1 && break; sleep 0.2; done; \
                 export GIT_TERMINAL_PROMPT=0; c='-c user.name=t -c user.email=t@t'; cd /tmp; \
                 git clone -q https://github.com/allowed-org/app.git app 2>&1; echo clone_app=$?; \
                 git -C app $c commit -q --allow-empty -m e2e && git -C app push -q origin HEAD:refs/heads/feature 2>&1; \
                 echo push_app=$?; \
                 GIT_CURL_VERBOSE=1 git clone -q https://github.com/other/lib.git lib >verbose 2>&1; echo clone_lib=$?; \
                 echo fence=$(grep -ci 'recv header: devsandbox-fence: outside' verbose); \
                 git -C lib $c commit -q --allow-empty -m e2e && git -C lib push -q origin HEAD:refs/heads/x 2>&1; \
                 echo push_lib=$?");
            let lines: Vec<&str> = out.lines().collect();
            for want in ["clone_app=0", "push_app=0", "clone_lib=0"] {
                assert!(lines.contains(&want), "{want} missing:\n{out}");
            }
            assert!(!lines.contains(&"fence=0"), "no `devsandbox-fence: outside` seen:\n{out}");
            assert!(!lines.contains(&"push_lib=0"), "{out}");
            assert!(
                out.contains("`other/lib` is outside the instance's repo fence")
                    && out.contains("add `other/lib` to `access.github.repos`"),
                "{out}"
            );
            assert_eq!(git(&app, &["log", "-1", "--format=%s", "refs/heads/feature"]), "e2e");
            assert_eq!(git(&lib, &["for-each-ref", "--format=%(refname)"]), "refs/heads/main");

            let receive_packs = |repo: &str| {
                seen.lock().unwrap().iter().filter(|(head, _)| head.contains(repo) && head.contains("receive-pack")).count()
            };
            assert_eq!(receive_packs("/other/lib.git"), 0);
            let pushed = receive_packs("/allowed-org/app.git");
            assert!(pushed > 0);

            std::fs::write(cfg.join(CONFIG_FILE), format!("{config}access.github.scopes = [\"repo.read\"]\n")).unwrap();
            let out = sh("export GIT_TERMINAL_PROMPT=0; cd /tmp/app; git -c user.name=t -c user.email=t@t commit -q --allow-empty -m two \
                 && git push -q origin HEAD:refs/heads/feature 2>&1; echo push_read_only=$?");
            assert!(!out.lines().any(|l| l == "push_read_only=0"), "{out}");
            assert!(out.contains("scope `git.push` isn't in `access.github.scopes`"), "{out}");
            assert_eq!(receive_packs("/allowed-org/app.git"), pushed);

            let contains = |hay: &[u8], needle: &str| hay.windows(needle.len()).any(|w| w == needle.as_bytes());
            let basic = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", token.as_bytes())).unwrap();
            for (head, body) in seen.lock().unwrap().iter() {
                assert!(!head.contains(&phantom) && !contains(body, &phantom), "{head}");
                let auth: Vec<&str> = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim())
                    .collect();
                let path = head.split(' ').nth(1).unwrap_or_default();
                match path.starts_with("/allowed-org/") {
                    true => assert_eq!(auth, [format!("Basic {basic}")], "{head}"),
                    false => assert!(auth.is_empty(), "{head}"),
                }
            }

            let log_path = data.join("access.log");
            let mut log = String::new();
            for _ in 0..50 {
                log = std::fs::read_to_string(&log_path).unwrap_or_default();
                if log.lines().filter(|l| l.contains("\"verdict\":\"refused\"")).count() >= 2 {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            let lines: Vec<serde_json::Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            let verdict = |v: &str| lines.iter().filter(|l| l["verdict"] == v).count();
            assert!(verdict("allow") > 0 && verdict("outside") > 0 && verdict("refused") >= 2, "{log}");
            assert!(!log.contains(&token) && !log.contains(&basic) && !log.contains(&phantom), "{log}");
        });
    }

    const GH_VERSION: &str = "2.105.0";
    const GH_SHA256: [(&str, &str); 2] = [
        ("amd64", "79e7ab5db738c48777b696e374f8b428f0647debfb424f44d2f426370407fe2f"),
        ("arm64", "b1278c75107423d818f1937fd92cafc9e5e9b606631568f68d7fb816f5885a02"),
    ];

    #[cfg(unix)]
    #[test_utils::docker_test(helper)]
    fn gh_through_the_broker_end_to_end_with_docker() -> Result<(), String> {
        isolated("gh_e2e_child")
    }

    #[cfg(unix)]
    pub(super) fn fake_github_api(head: &str, body: &[u8]) -> Vec<u8> {
        let repo = |id: u64, node: &str, name: &str| {
            serde_json::json!({ "id": id, "node_id": node, "full_name": name, "private": false })
        };
        let (app, lib) = (repo(1, "R_app", "allowed-org/app"), repo(2, "R_lib", "other/lib"));
        let line = head.lines().next().unwrap_or_default();
        let target = line.split(' ').nth(1).unwrap_or_default();
        let gql = String::from_utf8_lossy(body);
        let json = match (line.split(' ').next().unwrap_or_default(), target) {
            ("GET", "/") => serde_json::json!({ "current_user_url": "https://api.github.com/user" }),
            ("GET", "/repos/allowed-org/app" | "/repositories/1") => app,
            ("GET", "/repos/other/lib" | "/repositories/2") => lib,
            ("POST", "/graphql") if gql.contains("viewer") => serde_json::json!({ "data": {
                "viewer": { "login": "octo", "dsbx__t": "User" }, "dsbx__t": "Query"
            } }),
            ("POST", "/graphql") if gql.contains("secret") => serde_json::json!({ "data": {
                "repository": { "name": "secret", "dsbx__t": "Repository", "dsbx__id": 3, "dsbx__vis": "PRIVATE" },
                "dsbx__t": "Query"
            } }),
            ("POST", "/graphql") if gql.contains("node(id:") => {
                let (id, node, name) = match gql.contains("R_lib") {
                    true => (2, "R_lib", "other/lib"),
                    false => (1, "R_app", "allowed-org/app"),
                };
                serde_json::json!({ "data": { "node": {
                    "__typename": "Repository", "databaseId": id, "id": node, "nameWithOwner": name
                } } })
            }
            ("POST", "/graphql") if gql.contains("createPullRequest") => serde_json::json!({ "data": {
                "createPullRequest": {
                    "pullRequest": {
                        "url": "https://github.com/allowed-org/app/pull/1",
                        "dsbx__t": "PullRequest",
                        "dsbx__PullRequest__repository": {
                            "dsbx__t": "Repository", "dsbx__id": 1, "dsbx__vis": "PRIVATE"
                        }
                    },
                    "dsbx__t": "CreatePullRequestPayload"
                },
                "dsbx__t": "Mutation"
            } }),
            _ => {
                let body = r#"{"message":"Not Found"}"#;
                return format!("HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                    .into_bytes();
            }
        };
        let body = json.to_string();
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-OAuth-Scopes: \r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    #[cfg(unix)]
    #[test]
    fn gh_e2e_child() {
        use std::sync::Arc;

        let Some(root) = isolated_root("gh_e2e_child") else { return };
        let routes: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/gh/routes.json")).unwrap();
        assert_eq!(routes["gh"], GH_VERSION, "the e2e runs the gh the route table was derived from");
        let mut seed = [0u8; 16];
        getrandom::fill(&mut seed).unwrap();
        let token = format!("github_pat_REAL{:032x}", u128::from_le_bytes(seed));
        let (repo, cfg) = (root.join("repo"), root.join("cfg"));
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["remote", "add", "origin", "https://github.com/allowed-org/app.git"]);

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/github");
        let feature = cfg.join("features/github");
        std::fs::create_dir_all(&feature).unwrap();
        std::fs::copy(fixture.join("install.sh"), feature.join("install.sh")).unwrap();
        let json = std::fs::read_to_string(fixture.join("devcontainer-feature.json")).unwrap();
        let mut metadata: serde_json::Value = serde_json::from_str(&json).unwrap();
        let upstreams = &mut metadata["customizations"]["devsandbox"]["credentials"]["github"]["upstreams"];
        for u in upstreams.as_array_mut().unwrap() {
            if u == "api.github.com" {
                *u = serde_json::json!({ "host": "api.github.com", "private": true });
            }
        }
        std::fs::write(feature.join("devcontainer-feature.json"), metadata.to_string()).unwrap();

        let name = format!("gh-e2e-{}", std::process::id());
        let sums: String = GH_SHA256.iter().map(|(arch, sum)| format!("{arch}) sum={sum};; ")).collect();
        std::fs::write(
            cfg.join("Dockerfile"),
            format!(
                "FROM debian:bookworm-slim\n\
                 RUN apt-get update && apt-get install -y --no-install-recommends curl ca-certificates \
                 && rm -rf /var/lib/apt/lists/* && useradd -m -u 1000 dev\n\
                 RUN set -e; arch=$(dpkg --print-architecture); case $arch in {sums}*) exit 1;; esac; \
                 curl -fsSL -o /tmp/gh.tgz https://github.com/cli/cli/releases/download/v{GH_VERSION}/gh_{GH_VERSION}_linux_$arch.tar.gz; \
                 echo \"$sum  /tmp/gh.tgz\" | sha256sum -c -; tar -xzof /tmp/gh.tgz -C /tmp; \
                 install -m 0755 /tmp/gh_{GH_VERSION}_linux_$arch/bin/gh /usr/local/bin/gh; rm -rf /tmp/gh*\n"
            ),
        )
        .unwrap();
        std::fs::write(
            cfg.join(CONFIG_FILE),
            format!(
                "[sandbox.{name}]\nfolder = \"../repo\"\nbuild.dockerfile = \"Dockerfile\"\nremoteUser = \"dev\"\n\
                 features = {{ \"./features/github\" = {{}} }}\n"
            ),
        )
        .unwrap();

        let data = State::path().unwrap().parent().unwrap().to_path_buf();
        let source = crate::features::FeatureSource::parse("./features/github").unwrap();
        let claims = crate::features::resolve(&source, &cfg).unwrap().metadata.credentials;
        let args = crate::commands::login::Args {
            credential: "github".into(),
            feature: None,
            kind: None,
            profiles: Vec::new(),
            shared_secret: false,
            dir: crate::commands::login::tests::no_config(),
            yes: true,
            method: None,
            client_id: None,
            owner: None,
            broad: false,
            orgs: Vec::new(),
        };
        let mut term = crate::commands::login::tests::Script::new(false, &[], Some(&token));
        let mut flows = crate::commands::login::tests::offline();
        crate::commands::login::login_at(&data, &args, Some(claims), &mut term, &mut flows).unwrap();

        let (mock_port, seen) = crate::broker::serve::tests::upstream_server(fake_github_api);

        let project = services::project_id(&cfg).unwrap();
        let container = format!("{NAME_PREFIX}{name}");
        let image = image::sandbox_image(&project, &name);
        let features_image = image::features_image(&project, &name);
        let cleanup = || {
            crate::commands::rm::remove_container(backend(), &container, &project, &name);
            crate::test_support::rmi_between_builds(&["-f", &features_image, &image]);
        };
        crate::test_support::with_cleanup(cleanup, || {
            run(&cfg, Some(name.clone()), Some(name.clone()), None, None, RunExtras::default()).unwrap();
            let state = State::load().unwrap();
            let info = state.instances.get(&name).expect("instance recorded");
            let [claim] = &info.claims[..] else { panic!("one claim: {:?}", info.claims) };
            let phantom = claim.phantom.clone();
            assert_eq!(info.github_repos, ["allowed-org/app"]);

            let mut roots = rustls::RootCertStore::empty();
            let fixture_ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            use rustls::pki_types::pem::PemObject;
            roots.add(rustls::pki_types::CertificateDer::from_pem_file(fixture_ca).unwrap()).unwrap();
            let upstream = crate::broker::upstream::Upstream::new(roots, None, Default::default()).unwrap();
            let service = crate::broker::serve::Service::new(State::path().unwrap(), Ok(upstream))
                .unwrap()
                .with_authority("api.github.com", &format!("localhost:{mock_port}"));
            let bridge = crate::devsbd::bridge::spawn_brokered(&name, info, Arc::new(service)).unwrap();
            assert_eq!(bridge.outcome(std::time::Duration::from_secs(10)), Some(Ok(())), "bridge handshake");

            let pr = |node: &str| {
                format!(
                    "gh api graphql -f query='mutation{{createPullRequest(input:{{repositoryId:\"{node}\",\
                     baseRefName:\"main\",headRefName:\"f\",title:\"t\"}}){{pullRequest{{url}}}}}}' 2>&1"
                )
            };
            let script = format!(
                "cd /tmp; for i in $(seq 50); do gh auth status >/dev/null 2>&1 && break; sleep 0.2; done; \
                 gh auth status 2>&1; echo status=$?; \
                 gh api repos/allowed-org/app 2>&1; r=$?; echo; echo allowed=$r; \
                 gh api -i repos/other/lib 2>&1; r=$?; echo; echo outside=$r; \
                 {}; r=$?; echo; echo pr_in=$r; \
                 {}; r=$?; echo; echo pr_out=$r; \
                 gh api -i graphql -f query='{{repository(owner:\"other\",name:\"secret\"){{name}}}}' 2>&1; r=$?; echo; \
                 echo secret=$r",
                pr("R_app"),
                pr("R_lib")
            );
            let argv = crate::commands::exec::exec_argv_with(info.container.name().unwrap(), info, false, false, &["sh".into(), "-c".into(), script], false);
            let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap();
            let lines: Vec<&str> = out.lines().collect();
            for want in ["status=0", "allowed=0", "outside=0", "pr_in=0", "secret=0"] {
                assert!(lines.contains(&want), "{want} missing:\n{out}");
            }
            assert!(!lines.contains(&"pr_out=0"), "{out}");
            assert!(out.contains("\"full_name\":\"allowed-org/app\""), "{out}");
            assert!(out.contains("\"full_name\":\"other/lib\""), "{out}");
            assert!(out.to_ascii_lowercase().contains("devsandbox-fence: outside"), "{out}");
            assert!(out.contains("https://github.com/allowed-org/app/pull/1"), "{out}");
            assert!(out.contains("names `other/lib`, outside the instance's repo fence"), "{out}");
            assert!(out.contains(r#"{"data":{"repository":null}}"#), "{out}");
            assert!(out.to_ascii_lowercase().contains("devsandbox-fence: pruned"), "{out}");
            assert!(!out.contains("\"secret\"") && !out.contains("dsbx__"), "{out}");

            let seen = seen.lock().unwrap().clone();
            let request = |want: &str| seen.iter().filter(|(head, _)| head.starts_with(want)).count();
            assert!(request("GET / HTTP/1.1") > 0 && request("GET /repos/other/lib ") == 1, "{seen:#?}");
            let creates = seen.iter().filter(|(_, b)| String::from_utf8_lossy(b).contains("createPullRequest")).count();
            assert_eq!(creates, 1, "the refused mutation never reached GitHub");
            let contains = |hay: &[u8], needle: &str| hay.windows(needle.len()).any(|w| w == needle.as_bytes());
            for (head, body) in &seen {
                assert!(!head.contains(&phantom) && !contains(body, &phantom), "{head}");
                let auth: Vec<&str> = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .filter(|(n, _)| n.eq_ignore_ascii_case("authorization"))
                    .map(|(_, v)| v.trim())
                    .collect();
                match head.starts_with("GET /repos/other/lib ") {
                    true => assert!(auth.is_empty(), "{head}"),
                    false => assert!(
                        auth == [format!("token {token}")] || auth == [format!("Bearer {token}")],
                        "{head}"
                    ),
                }
            }

            let log = std::fs::read_to_string(data.join("access.log")).unwrap_or_default();
            assert!(!log.contains(&token) && !log.contains(&phantom), "{log}");
        });
    }

    #[test]
    fn gc_keeps_worktrees_env_extends_a_given_count() {
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        };
        let guard = |given: &[(String, String)]| gc_keeps_worktrees_env(given.iter().map(|(k, v)| (k, v)));
        assert_eq!(
            guard(&env(&[("FOO", "1")])),
            env(&[
                ("GIT_CONFIG_KEY_0", "gc.worktreePruneExpire"),
                ("GIT_CONFIG_VALUE_0", "never"),
                ("GIT_CONFIG_COUNT", "1"),
            ])
        );
        let given = env(&[("GIT_CONFIG_COUNT", "1"), ("GIT_CONFIG_COUNT", "2")]);
        assert_eq!(guard(&given)[0].0, "GIT_CONFIG_KEY_2");
        assert_eq!(guard(&given)[2], ("GIT_CONFIG_COUNT".to_string(), "3".to_string()));
        assert!(guard(&env(&[("GIT_CONFIG_COUNT", "x")])).is_empty());
    }
}
