//! Everything `run` mounts into a container: config `mounts`, extra folders,
//! the workspace file, caches, shell history/rc, and feature-declared mounts.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config::{
    parse_shorthand, substitute, CacheScope, Checkout, ContainerEnv, FolderWorktree, LifecycleCommand, MountContext, ResolvedMount,
    ResolvedSandbox, SandboxProperties, SimpleCommand,
};
use crate::runtime::Backend;
use crate::worker_policy::Policy;

use super::binds::Fence;

pub(super) fn resolve_mounts(
    dir: &Path,
    folder: &Path,
    basename: &str,
    instance_id: &str,
    sandbox: &ResolvedSandbox,
    container_env: Option<&ContainerEnv>,
    fence: &Fence,
) -> Result<ResolvedMounts> {
    let Some(mounts) = &sandbox.properties.mounts else {
        return Ok(ResolvedMounts::default());
    };
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let shared_volumes = config_dir.join("shared-volumes");
    let ctx = MountContext {
        config_dir: &config_dir.to_string_lossy(),
        workspace_folder: &folder.to_string_lossy(),
        workspace_folder_basename: basename,
        shared_volumes: &shared_volumes.to_string_lossy(),
        instance: instance_id,
        container_env,
    };
    let resolved = mounts
        .iter()
        .map(|mount| mount.resolve(&ctx))
        .collect::<Result<Vec<_>>>()
        .with_context(|| format!("sandbox `{}`: invalid mount", sandbox.name))?;
    let resolved = last_wins_by_target(resolved);
    for m in &resolved {
        crate::key_guard::check_mount(&m.to_arg())?;
        fence.check_mount(&m.to_arg())?;
    }
    crate::worker_policy::enforce(dir, |p| resolved.iter().try_for_each(|m| p.check_mount(&m.to_arg())))?;
    let mut out = ResolvedMounts::default();
    for resolved in resolved {
        if resolved.kind == "bind" {
            if resolved.instance_source {
                out.instance_binds.push(resolved.target.clone());
            }
            if let Some(source) = &resolved.source {
                match provision_bind_source(source, resolved.instance_source, resolved.source_is_file)? {
                    Provisioned::Recorded(dir) => out.bind_dirs.push(dir),
                    Provisioned::Preexisting(canonical) => out.preexisting.push((source.clone(), canonical)),
                    Provisioned::Untracked => {}
                }
            }
        }
        if resolved.per_instance {
            out.volumes.extend(resolved.source.clone());
        }
        out.args.push(resolved.to_arg());
    }
    Ok(out)
}

pub(crate) fn shared_volumes(dir: &Path, info: &crate::state::Instance, props: &SandboxProperties) -> Vec<String> {
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let shared_volumes = config_dir.join("shared-volumes");
    let folder = info.checkout.as_deref().unwrap_or(&info.base_folder);
    let ctx = MountContext {
        config_dir: &config_dir.to_string_lossy(),
        workspace_folder: &folder.to_string_lossy(),
        workspace_folder_basename: &folder.file_name().unwrap_or_default().to_string_lossy(),
        shared_volumes: &shared_volumes.to_string_lossy(),
        instance: &info.instance_id,
        container_env: None,
    };
    let features = super::enabled_features(props, |_, source| crate::features::resolve_cached(source, dir));
    let features = features.iter().filter_map(|(_, f)| f.as_ref().ok()).flat_map(|f| &f.metadata.mounts);
    let resolved = props.mounts.iter().flatten().chain(features).filter_map(|m| m.resolve(&ctx).ok());
    let shared = resolved.filter(|m| m.kind == "volume" && !m.per_instance).filter_map(|m| m.source);
    shared.collect::<BTreeSet<_>>().into_iter().collect()
}

#[derive(Default)]
pub(super) struct ResolvedMounts {
    pub(super) args: Vec<String>,
    pub(super) volumes: Vec<String>,
    pub(super) bind_dirs: Vec<PathBuf>,
    pub(super) instance_binds: Vec<String>,
    pub(super) preexisting: Vec<(String, PathBuf)>,
}

fn last_wins_by_target(mounts: Vec<ResolvedMount>) -> Vec<ResolvedMount> {
    let mut seen = BTreeSet::new();
    let mut kept: Vec<ResolvedMount> = mounts
        .into_iter()
        .rev()
        .filter(|m| seen.insert(m.target.clone()))
        .collect();
    kept.reverse();
    kept
}

pub(super) fn sort_parents_first(mounts: &mut [String]) {
    let key = |arg: &String| {
        let target = parse_shorthand(arg).map(|(_, _, t, _)| t).unwrap_or_default();
        let depth = target.split('/').filter(|c| !c.is_empty()).count();
        (depth, target)
    };
    mounts.sort_by_cached_key(key);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedFolder {
    pub target: String,
    pub host: PathBuf,
    pub mode: FolderWorktree,
    pub checkout: Option<PathBuf>,
}

pub(super) fn resolve_folders(
    dir: &Path,
    ctx: &MountContext,
    workspace: &str,
    props: &SandboxProperties,
) -> Result<Vec<ResolvedFolder>> {
    let Some(folders) = &props.folders else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(folders.len());
    for (target, entry) in folders {
        let target = substitute(target, ctx);
        if !target.starts_with('/') {
            bail!("`folders` key `{target}` must be an absolute container path");
        }
        if target == workspace {
            bail!(
                "`folders` key `{target}` duplicates `workspaceFolder`; \
                 the primary folder is added automatically"
            );
        }
        let source = substitute(entry.path(), ctx);
        let host = dir
            .join(&source)
            .canonicalize()
            .with_context(|| super::missing_folder(dir, "`folders` entry", &source))?;
        let checkout = (entry.checkout(props.checkout) == Checkout::Clone).then(|| host.clone());
        out.push(ResolvedFolder { target, host, mode: entry.worktree_mode(), checkout });
    }
    Ok(out)
}

fn workspace_file_json(
    instance: &str,
    workspace: &str,
    extra_folders: &[ResolvedFolder],
    recommendations: &[String],
) -> String {
    let primary = primary_folder_name(instance, workspace, extra_folders);
    let folders: Vec<serde_json::Value> =
        std::iter::once(serde_json::json!({ "name": primary, "path": workspace }))
            .chain(
                extra_folders
                    .iter()
                    .map(|folder| serde_json::json!({ "path": folder.target })),
            )
            .collect();
    let mut root = serde_json::json!({
        "folders": folders,
        "settings": {
            "terminal.integrated.cwd": format!("${{workspaceFolder:{primary}}}"),
        },
    });
    if !recommendations.is_empty() {
        root["extensions"] = serde_json::json!({ "recommendations": recommendations });
    }
    serde_json::to_string_pretty(&root).expect("workspace json serializes")
}

fn primary_folder_name<'a>(
    instance: &'a str,
    workspace: &'a str,
    extra_folders: &[ResolvedFolder],
) -> &'a str {
    fn basename(path: &str) -> Option<&str> {
        path.rsplit('/').find(|s| !s.is_empty())
    }
    match basename(workspace) {
        Some(name) if !extra_folders.iter().any(|f| basename(&f.target) == Some(name)) => name,
        _ => instance,
    }
}

pub(super) fn write_workspace_file(
    rt: &dyn Backend,
    container: &str,
    instance: &str,
    workspace: &str,
    extra_folders: &[ResolvedFolder],
    extensions: &[String],
) -> Option<String> {
    let path = format!("/workspaces/{instance}.code-workspace");
    let recommendations: &[String] = if rt.name() == "container" {
        extensions
    } else {
        &[]
    };
    let json = workspace_file_json(instance, workspace, extra_folders, recommendations);
    let script = crate::runtime::fixed_path(r#"mkdir -p "${2%/*}" && printf '%s\n' "$1" > "$2""#);
    let sh = crate::runtime::SH;
    match rt.run_checked(&["exec", container, sh, "-c", &script, "sh", &json, &path]) {
        Ok(()) => Some(path),
        Err(e) => {
            super::notes::noted!("warning: cannot write {path} in `{container}`: {e:#}");
            None
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ResolvedCaches {
    pub mounts: Vec<String>,
    pub env: Vec<(String, String)>,
    pub bind_dir: Option<PathBuf>,
    pub instance_targets: Vec<String>,
    pub global: Vec<(String, PathBuf)>,
}

pub(super) fn resolve_caches(
    config_dir: &Path,
    instance_id: &str,
    props: &SandboxProperties,
    policy: Option<&Policy>,
) -> Result<ResolvedCaches> {
    let mut out = ResolvedCaches::default();
    let shared_volumes = config_dir.join("shared-volumes");
    let instance_dir = shared_volumes.join("caches").join(instance_id);
    for (name, scope) in props.caches() {
        let (source_sub, target, vars) = crate::config::known_cache(name).with_context(|| {
            format!(
                "unknown cache `{name}`; supported: {}",
                crate::config::SUPPORTED_CACHES.join(", ")
            )
        })?;
        let source = match scope {
            CacheScope::Instance => instance_dir.join(source_sub),
            CacheScope::Global => shared_volumes.join(source_sub),
        };
        guard_create(policy, &source)?;
        std::fs::create_dir_all(&source)
            .with_context(|| format!("cannot create {}", source.display()))?;
        out.mounts.push(format!("type=bind,source={},target={target}", source.display()));
        for var in vars {
            out.env.push((var.to_string(), target.to_string()));
        }
        match scope {
            CacheScope::Instance => {
                out.bind_dir = Some(instance_dir.clone());
                out.instance_targets.push(target.to_string());
            }
            CacheScope::Global => out.global.push((name.to_string(), source)),
        }
    }
    Ok(out)
}

pub(super) fn global_cache_warning(instance: &str, name: &str, source: &Path, has_claims: bool) -> String {
    let mut line = format!(
        "cache `{name}` (`{}`) is global: it is shared with every sandbox of this config root that lists it \
         with `scope = \"global\"`, any of which can plant code that runs here",
        source.display()
    );
    if has_claims {
        line.push_str(&format!("; instance `{instance}` has credential claims, so that code runs with them"));
    }
    line
}

pub(super) const HISTORY_TARGET: &str = "/commandhistory";

pub(super) fn provision_shell_history(
    dir: &Path,
    instance_id: &str,
    policy: Option<&Policy>,
) -> Result<(PathBuf, String, (String, String))> {
    let config_dir = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
    let history_dir = config_dir.join("shared-volumes").join("history").join(instance_id);
    guard_create(policy, &history_dir)?;
    std::fs::create_dir_all(&history_dir)
        .with_context(|| format!("cannot create {}", history_dir.display()))?;
    let path = history_dir.join(".zsh_history");
    guard_create(policy, &path)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("cannot create {}", path.display()))?;
    let mount = format!("type=bind,source={},target={HISTORY_TARGET}", history_dir.display());
    let env = ("HISTFILE".to_string(), format!("{HISTORY_TARGET}/.zsh_history"));
    Ok((path, mount, env))
}

const SHELL_RC_TARGET: &str = "/devsandbox/rc";

pub(super) fn resolve_shell_rc(
    dir: &Path,
    ctx: &MountContext,
    props: &SandboxProperties,
) -> Result<Vec<(String, String)>> {
    let Some(entries) = &props.shell_rc else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let source = substitute(entry, ctx);
        let host = dir
            .join(&source)
            .canonicalize()
            .with_context(|| format!("`shell-rc` entry `{source}` does not exist"))?;
        if !host.is_file() {
            bail!("`shell-rc` entry `{source}` is not a file");
        }
        let parent = host.parent().context("shell-rc entry has no parent dir")?;
        let name = host
            .file_name()
            .context("shell-rc entry has no file name")?
            .to_string_lossy();
        let target = format!("{SHELL_RC_TARGET}/{i}");
        out.push((
            format!("type=bind,source={},target={target},readonly", parent.display()),
            format!("{target}/{name}"),
        ));
    }
    Ok(out)
}

pub(super) fn shell_rc_wiring(paths: &[&str], persist_history: bool) -> LifecycleCommand {
    let mut script = String::from("set -eu\nfor rc in \"$HOME/.zshrc\" \"$HOME/.bashrc\"; do\n");
    if persist_history {
        let histfile = format!("{HISTORY_TARGET}/.zsh_history");
        script.push_str(&format!(
            "  grep -qsF 'HISTFILE={histfile}' \"$rc\" || printf '\\nexport HISTFILE={histfile}\\n' >> \"$rc\"\n"
        ));
    }
    for path in paths {
        script.push_str(&format!(
            "  grep -qsF '{path}' \"$rc\" || printf '\\n[ -r {path} ] && . {path}\\n' >> \"$rc\"\n"
        ));
    }
    script.push_str("done\n");
    LifecycleCommand::Simple(SimpleCommand::Shell(script))
}

fn unresolved_variable(value: &str) -> Option<&str> {
    let start = value.find("${")?;
    let end = value[start..].find('}').map_or(value.len(), |e| start + e + 1);
    Some(&value[start..end])
}

pub(super) fn merge_volumes<T: Clone + PartialEq>(previous: &[T], current: Vec<T>) -> Vec<T> {
    let mut out = previous.to_vec();
    for item in current {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

#[derive(Debug, PartialEq)]
pub(super) enum MountDecision {
    Apply,
    Overridden,
    Skip(String),
}

pub(super) fn feature_mount_decision(
    mount: &ResolvedMount,
    taken: &BTreeSet<String>,
    file_binds: bool,
    source_probe: impl Fn(&str) -> Option<bool>,
) -> MountDecision {
    if taken.contains(&mount.target) {
        return MountDecision::Overridden;
    }
    for value in mount.source.iter().chain([&mount.target]) {
        if let Some(var) = unresolved_variable(value) {
            return MountDecision::Skip(format!(
                "mount to `{}` uses unsupported variable `{var}`; skipping",
                mount.target
            ));
        }
    }
    if mount.kind != "bind" {
        return MountDecision::Apply;
    }
    let Some(source) = &mount.source else {
        return MountDecision::Skip(format!("bind mount to `{}` has no source", mount.target));
    };
    match source_probe(source) {
        None => MountDecision::Skip(format!(
            "mount source `{source}` does not exist on the host; skipping"
        )),
        Some(true) if !file_binds => MountDecision::Skip(format!(
            "cannot bind file `{source}` on this runtime; skipping"
        )),
        _ => MountDecision::Apply,
    }
}

pub(crate) fn guard_create(policy: Option<&Policy>, path: &Path) -> Result<()> {
    if let Some(policy) = policy {
        policy.check_path(path, "host path to create")?;
    }
    Ok(())
}

pub(crate) fn creatable_feature_source(kind: &str, source: &str, shared_volumes: &str) -> bool {
    let source = Path::new(source);
    kind == "bind"
        && !source.components().any(|c| c == std::path::Component::ParentDir)
        && source.starts_with(shared_volumes)
        && source != Path::new(shared_volumes)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Provisioned {
    Recorded(PathBuf),
    Preexisting(PathBuf),
    Untracked,
}

pub(crate) fn provision_bind_source(source: &str, instance_source: bool, is_file: bool) -> Result<Provisioned> {
    let created = ensure_bind_source(Path::new(source), is_file)?;
    Ok(match bind_fate(source, instance_source, created) {
        BindFate::Record => Path::new(source).canonicalize().map_or(Provisioned::Untracked, Provisioned::Recorded),
        BindFate::Preexisting => {
            Provisioned::Preexisting(Path::new(source).canonicalize().unwrap_or_else(|_| PathBuf::from(source)))
        }
        BindFate::Untracked => Provisioned::Untracked,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum BindFate {
    Record,
    Preexisting,
    Untracked,
}

pub(super) fn bind_fate(source: &str, instance_source: bool, created: bool) -> BindFate {
    if !instance_source || Path::new(source).components().any(|c| c == std::path::Component::ParentDir) {
        BindFate::Untracked
    } else if created {
        BindFate::Record
    } else {
        BindFate::Preexisting
    }
}

pub(super) fn instance_bind_warnings(
    plan: &crate::runtime::identity::Plan,
    user: &str,
    instance: &str,
    targets: &[String],
    preexisting: &[(String, PathBuf)],
    recorded: &[PathBuf],
) -> Vec<String> {
    let unowned = preexisting.iter().filter(|(_, canonical)| !recorded.contains(canonical)).map(|(source, _)| {
        format!(
            "`{source}` already exists and isn't this instance's: phantom files aren't written there and `rm` \
             keeps it (remove it, then `devsandbox rebuild {instance}` makes a fresh one)"
        )
    });
    super::identity::instance_bind_warning(plan, user, targets).into_iter().chain(unowned).collect()
}

pub(super) fn ensure_bind_source(path: &Path, is_file: bool) -> Result<bool> {
    if path.exists() {
        return Ok(false);
    }
    if is_file {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("cannot create {}", path.display()))?;
    } else {
        std::fs::create_dir_all(path).with_context(|| format!("cannot create {}", path.display()))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CacheEntry, CacheTable, FolderEntry, FolderTable};
    use crate::runtime::identity::{Accounts, Identity, Ids, Mode, Plan, Probe};

    fn ctx() -> MountContext<'static> {
        MountContext {
            config_dir: "/cfg",
            workspace_folder: "/host/app",
            workspace_folder_basename: "app",
            shared_volumes: "/cfg/shared-volumes",
            instance: "app",
            container_env: None,
        }
    }

    fn props_with_folders(entries: &[(&str, &str)]) -> SandboxProperties {
        SandboxProperties {
            folders: Some(
                entries
                    .iter()
                    .map(|(k, v)| (k.to_string(), FolderEntry::Path(v.to_string())))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    #[test]
    fn folders_resolve_relative_to_config_dir() {
        let dir = std::env::temp_dir();
        let props = props_with_folders(&[("/workspaces/.shared", ".")]);
        let resolved = resolve_folders(&dir, &ctx(), "/workspaces/app", &props).unwrap();
        assert_eq!(
            resolved,
            vec![ResolvedFolder {
                target: "/workspaces/.shared".into(),
                host: dir.canonicalize().unwrap(),
                mode: FolderWorktree::Auto,
                checkout: None,
            }]
        );
    }

    #[test]
    fn folders_table_form_substitutes_path_and_keeps_mode() {
        let dir = std::env::temp_dir();
        let props = SandboxProperties {
            folders: Some(
                [(
                    "/workspaces/${instance}-lib".to_string(),
                    FolderEntry::Table(FolderTable {
                        path: "${configDir}/.".into(),
                        worktree: Some(FolderWorktree::Never),
                        git_guard: None,
                        checkout: None,
                    }),
                )]
                .into(),
            ),
            ..Default::default()
        };
        let ctx = MountContext { config_dir: dir.to_str().unwrap(), ..ctx() };
        let resolved = resolve_folders(&dir, &ctx, "/workspaces/app", &props).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].target, "/workspaces/app-lib");
        assert_eq!(resolved[0].host, dir.canonicalize().unwrap());
        assert_eq!(resolved[0].mode, FolderWorktree::Never);
    }

    #[test]
    fn caches_mount_outside_home_and_point_env_at_target() {
        let dir = std::env::temp_dir().join(format!("devsandbox-caches-{}", std::process::id()));
        let global = |name: &str| {
            CacheEntry::Table(CacheTable { name: name.into(), scope: CacheScope::Global })
        };
        let props = SandboxProperties {
            caches: Some(vec![CacheEntry::Name("pnpm".into()), global("cargo")]),
            remote_user: Some("node".into()),
            ..Default::default()
        };
        let caches = resolve_caches(&dir, "id1", &props, None).unwrap();
        let instance_dir = dir.join("shared-volumes/caches/id1");
        let (pnpm, cargo) = (instance_dir.join("pnpm-store"), dir.join("shared-volumes/cargo"));
        assert!(pnpm.is_dir() && cargo.is_dir());
        assert_eq!(
            caches.mounts,
            vec![
                format!("type=bind,source={},target=/var/cache/devsandbox/pnpm-store", pnpm.display()),
                format!("type=bind,source={},target=/var/cache/devsandbox/cargo", cargo.display()),
            ]
        );
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            caches.env,
            vec![
                pair("npm_config_store_dir", "/var/cache/devsandbox/pnpm-store"),
                pair("pnpm_config_store_dir", "/var/cache/devsandbox/pnpm-store"),
                pair("CARGO_HOME", "/var/cache/devsandbox/cargo"),
            ]
        );
        assert_eq!(caches.bind_dir, Some(instance_dir));
        assert_eq!(caches.instance_targets, ["/var/cache/devsandbox/pnpm-store"], "only the per-instance cache");
        assert_eq!(caches.global, [("cargo".to_string(), cargo.clone())]);
        let props = SandboxProperties { caches: Some(vec![global("cargo")]), ..Default::default() };
        assert_eq!(resolve_caches(&dir, "id2", &props, None).unwrap().bind_dir, None);
        assert!(!dir.join("shared-volumes/caches/id2").exists());
        let props = SandboxProperties { caches: Some(vec![CacheEntry::Name("nope".into())]), ..Default::default() };
        assert!(resolve_caches(&dir, "id3", &props, None).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn global_cache_warning_says_claims_only_with_them() {
        let source = Path::new("/cfg/shared-volumes/cargo");
        let line = global_cache_warning("web", "cargo", source, false);
        assert!(line.starts_with("cache `cargo` (`/cfg/shared-volumes/cargo`) is global"), "{line}");
        assert!(line.contains("can plant code that runs here") && !line.contains("claims"), "{line}");
        let line = global_cache_warning("web", "cargo", source, true);
        assert!(line.ends_with("instance `web` has credential claims, so that code runs with them"), "{line}");
    }

    #[test]
    fn creates_under_a_policy_stay_in_the_fleet_root() {
        use std::os::unix::fs::symlink;
        let base = std::env::temp_dir().join(format!("devsandbox-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (root, outside) = (base.join("fleet"), base.join("outside"));
        let cfg = root.join("cfg");
        std::fs::create_dir_all(cfg.join("shared-volumes")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let (root, outside, cfg) = (root.canonicalize().unwrap(), outside.canonicalize().unwrap(), cfg.canonicalize().unwrap());
        let policy = Policy { root: root.clone(), data: root.clone(), allow: Default::default(), sockets: Vec::new() };
        let sv = cfg.join("shared-volumes");
        guard_create(Some(&policy), &sv.join("gh")).unwrap();
        provision_shell_history(&cfg, "ok1", Some(&policy)).unwrap();
        assert!(sv.join("history/ok1/.zsh_history").is_file());
        symlink(outside.join("planted"), sv.join("history/ok2")).unwrap();
        assert!(provision_shell_history(&cfg, "ok2", Some(&policy)).is_err());
        assert!(!outside.join("planted").exists());
        std::fs::remove_dir_all(sv.join("history")).unwrap();
        symlink(&outside, sv.join("history")).unwrap();
        let err = provision_shell_history(&cfg, "abc", Some(&policy)).unwrap_err();
        assert!(err.to_string().contains("outside the fleet root"), "{err:#}");
        assert!(!outside.join("abc").exists());
        symlink(&outside, sv.join("cargo")).unwrap();
        let global = CacheEntry::Table(CacheTable { name: "cargo".into(), scope: CacheScope::Global });
        let props = SandboxProperties { caches: Some(vec![global]), ..Default::default() };
        assert!(resolve_caches(&cfg, "ok1", &props, Some(&policy)).is_err());
        std::fs::create_dir_all(sv.join("caches")).unwrap();
        symlink(&outside, sv.join("caches/ok1")).unwrap();
        let props = SandboxProperties { caches: Some(vec![CacheEntry::Name("cargo".into())]), ..Default::default() };
        assert!(resolve_caches(&cfg, "ok1", &props, Some(&policy)).is_err());
        assert!(!outside.join("cargo").exists());
        resolve_caches(&cfg, "ok2", &props, Some(&policy)).unwrap();
        symlink(&outside, sv.join("feat")).unwrap();
        assert!(guard_create(Some(&policy), &sv.join("feat/state.json")).is_err());
        guard_create(None, &sv.join("feat/state.json")).unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn shell_rc_mounts_parent_dir_readonly_and_addresses_file() {
        let dir = std::env::temp_dir().join(format!("devsandbox-rc-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("shell")).unwrap();
        std::fs::write(dir.join("shell/aliases.sh"), "alias ll='ls -l'\n").unwrap();
        let props = SandboxProperties {
            shell_rc: Some(vec!["./shell/aliases.sh".into()]),
            ..Default::default()
        };
        let resolved = resolve_shell_rc(&dir, &ctx(), &props).unwrap();
        let parent = dir.join("shell").canonicalize().unwrap();
        assert_eq!(
            resolved,
            vec![(
                format!("type=bind,source={},target=/devsandbox/rc/0,readonly", parent.display()),
                "/devsandbox/rc/0/aliases.sh".to_string(),
            )]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shell_rc_missing_file_is_an_error() {
        let props = SandboxProperties {
            shell_rc: Some(vec!["./nope.sh".into()]),
            ..Default::default()
        };
        let err = resolve_shell_rc(&std::env::temp_dir(), &ctx(), &props).unwrap_err();
        assert!(err.to_string().contains("`shell-rc` entry `./nope.sh` does not exist"));
    }

    #[test]
    fn shell_rc_directory_is_rejected() {
        let props = SandboxProperties {
            shell_rc: Some(vec![".".into()]),
            ..Default::default()
        };
        let err = resolve_shell_rc(&std::env::temp_dir(), &ctx(), &props).unwrap_err();
        assert!(err.to_string().contains("is not a file"));
    }

    #[test]
    fn shell_rc_wiring_is_guarded_and_idempotent_per_path() {
        let cmd = shell_rc_wiring(&["/devsandbox/rc/0/a.sh", "/devsandbox/rc/1/b.sh"], false);
        let argv = &cmd.commands()[0];
        assert_eq!(&argv[..2], &["sh".to_string(), "-c".to_string()]);
        let script = &argv[2];
        assert!(script.contains(r#"for rc in "$HOME/.zshrc" "$HOME/.bashrc""#));
        assert!(script.contains(
            r#"grep -qsF '/devsandbox/rc/0/a.sh' "$rc" || printf '\n[ -r /devsandbox/rc/0/a.sh ] && . /devsandbox/rc/0/a.sh\n' >> "$rc""#
        ));
        assert!(script.contains("grep -qsF '/devsandbox/rc/1/b.sh'"));
        assert!(!script.contains("HISTFILE"));
    }

    fn feature_mount(kind: &str, source: Option<&str>, target: &str) -> ResolvedMount {
        ResolvedMount {
            kind: kind.into(),
            source: source.map(Into::into),
            target: target.into(),
            readonly: false,
            per_instance: false,
            instance_source: false,
            source_is_file: false,
        }
    }

    #[test]
    fn feature_mount_decision_skips_unresolved_variables() {
        let m = feature_mount("volume", Some("dind-${someFutureVar}"), "/var/lib/docker");
        match feature_mount_decision(&m, &BTreeSet::new(), true, |_| None) {
            MountDecision::Skip(reason) => {
                assert!(reason.contains("unsupported variable `${someFutureVar}`"), "{reason}")
            }
            other => panic!("expected Skip, got {other:?}"),
        }
        let m = feature_mount("volume", Some("v"), "/x/${nope");
        assert!(matches!(
            feature_mount_decision(&m, &BTreeSet::new(), true, |_| None),
            MountDecision::Skip(_)
        ));
        let taken = BTreeSet::from(["/var/lib/docker".to_string()]);
        let m = feature_mount("volume", Some("dind-${someFutureVar}"), "/var/lib/docker");
        assert_eq!(
            feature_mount_decision(&m, &taken, true, |_| None),
            MountDecision::Overridden
        );
    }

    #[test]
    fn merge_volumes_keeps_previous_and_dedupes() {
        let previous = vec!["dind-web".to_string(), "old-web".to_string()];
        assert_eq!(
            merge_volumes(&previous, vec!["dind-web".into(), "new-web".into()]),
            ["dind-web", "old-web", "new-web"]
        );
        assert!(merge_volumes::<String>(&[], vec![]).is_empty());
    }

    #[test]
    fn last_wins_by_target_keeps_downstream_mount() {
        let mounts = vec![
            feature_mount("bind", Some("/tpl/gh"), "/root/.config/gh"),
            feature_mount("bind", Some("/tpl/bin"), "/usr/local/bin/tool"),
            feature_mount("bind", Some("/sandbox/gh"), "/root/.config/gh"),
        ];
        let kept = last_wins_by_target(mounts);
        assert_eq!(
            kept,
            vec![
                feature_mount("bind", Some("/tpl/bin"), "/usr/local/bin/tool"),
                feature_mount("bind", Some("/sandbox/gh"), "/root/.config/gh"),
            ]
        );
    }

    #[test]
    fn sort_parents_first_orders_by_depth_then_path() {
        let mut mounts = vec![
            "type=bind,source=/h/creds.json,target=/root/.zidane/credentials.json".to_string(),
            "type=bind,source=/s/zidane,target=/root/.zidane".to_string(),
            "type=bind,source=/s/b,target=/b".to_string(),
            "type=bind,source=/s/a,target=/a/x".to_string(),
        ];
        sort_parents_first(&mut mounts);
        let targets: Vec<_> = mounts
            .iter()
            .map(|m| parse_shorthand(m).unwrap().2)
            .collect();
        assert_eq!(
            targets,
            ["/b", "/a/x", "/root/.zidane", "/root/.zidane/credentials.json"]
        );
    }

    #[test]
    fn a_hooks_bind_comes_after_the_folder_bind_it_sits_inside() {
        let mut mounts = vec![
            "type=bind,source=/data/git-hooks/id/lib-1/hooks,target=/workspaces/lib/.git/hooks".to_string(),
            "type=bind,source=/data/git-hooks/id,target=/run/devsandbox/git-hooks,readonly".to_string(),
            "type=bind,source=/data/git-hooks/id/lib-1/hooks,target=/run/devsandbox/git-hooks/lib-1/hooks".to_string(),
            "type=bind,source=/home/u/lib,target=/workspaces/lib".to_string(),
        ];
        sort_parents_first(&mut mounts);
        let targets: Vec<_> = mounts.iter().map(|m| parse_shorthand(m).unwrap().2).collect();
        assert_eq!(
            targets,
            ["/workspaces/lib", "/run/devsandbox/git-hooks", "/workspaces/lib/.git/hooks", "/run/devsandbox/git-hooks/lib-1/hooks"]
        );
    }

    #[test]
    fn last_wins_by_target_keeps_nested_targets() {
        let mounts = vec![
            feature_mount("bind", Some("/s/zidane"), "/root/.zidane"),
            feature_mount("bind", Some("/h/creds.json"), "/root/.zidane/credentials.json"),
        ];
        assert_eq!(last_wins_by_target(mounts.clone()), mounts);
    }

    #[test]
    fn feature_mount_decision_config_target_wins_silently() {
        let taken = BTreeSet::from(["/var/run/docker-host.sock".to_string()]);
        let m = feature_mount("bind", Some("/var/run/docker.sock"), "/var/run/docker-host.sock");
        assert_eq!(
            feature_mount_decision(&m, &taken, true, |_| Some(true)),
            MountDecision::Overridden
        );
    }

    #[test]
    fn feature_mount_decision_missing_source_warns() {
        let m = feature_mount("bind", Some("/var/run/docker.sock"), "/var/run/docker-host.sock");
        match feature_mount_decision(&m, &BTreeSet::new(), true, |_| None) {
            MountDecision::Skip(reason) => assert!(reason.contains("does not exist"), "{reason}"),
            other => panic!("expected Skip, got {other:?}"),
        }
    }

    #[test]
    fn feature_mount_decision_file_bind_unsupported_warns() {
        let m = feature_mount("bind", Some("/var/run/docker.sock"), "/var/run/docker-host.sock");
        match feature_mount_decision(&m, &BTreeSet::new(), false, |_| Some(true)) {
            MountDecision::Skip(reason) => assert!(reason.contains("cannot bind file"), "{reason}"),
            other => panic!("expected Skip, got {other:?}"),
        }
    }

    #[test]
    fn creatable_feature_source_only_inside_shared_volumes() {
        let sv = "/cfg/shared-volumes";
        assert!(creatable_feature_source("bind", "/cfg/shared-volumes/zidane/web", sv));
        assert!(creatable_feature_source("bind", "/cfg/shared-volumes/zidane-state", sv));
        assert!(!creatable_feature_source("bind", sv, sv));
        assert!(!creatable_feature_source("bind", "/cfg/shared-volumes-x/a", sv));
        assert!(!creatable_feature_source("bind", "/cfg/shared-volumes/../etc", sv));
        assert!(!creatable_feature_source("bind", "/var/run/docker.sock", sv));
        assert!(!creatable_feature_source("volume", "/cfg/shared-volumes/a", sv));
    }

    #[test]
    fn bind_fate_records_only_created_per_instance_sources() {
        assert_eq!(bind_fate("/cfg/shared-volumes/z/web", true, true), BindFate::Record);
        assert_eq!(bind_fate("/cfg/shared-volumes/z/web", true, false), BindFate::Preexisting, "existed before");
        assert_eq!(bind_fate("/cfg/shared-volumes/z", false, true), BindFate::Untracked, "shared by every instance");
        assert_eq!(bind_fate("/cfg/shared-volumes/z", false, false), BindFate::Untracked);
        assert_eq!(bind_fate("/cfg/web/../dockerfiles", true, true), BindFate::Untracked);
        assert_eq!(bind_fate("/cfg/web/../dockerfiles", true, false), BindFate::Untracked, "`rm` never could delete it");
    }

    fn image_plan(mode: Mode) -> Plan {
        let accounts = Accounts { remote_user: Some("vscode"), ..Default::default() };
        crate::runtime::identity::plan(Probe { mode, selinux: false }, Identity::Image, accounts, Ids { uid: 501, gid: 20 })
    }

    #[test]
    fn instance_bind_warnings_name_each_unrecorded_source_every_run() {
        let plan = image_plan(Mode::Rootful);
        let source = |s: &str| (s.to_string(), PathBuf::from(s));
        let preexisting = [source("/cfg/shared-volumes/agent/web"), source("/cfg/shared-volumes/mine/web")];
        let recorded = [PathBuf::from("/cfg/shared-volumes/mine/web")];
        let warnings = instance_bind_warnings(&plan, "vscode", "web", &["/a".into()], &preexisting, &recorded);
        assert_eq!(
            warnings,
            ["`/cfg/shared-volumes/agent/web` already exists and isn't this instance's: phantom files aren't written \
              there and `rm` keeps it (remove it, then `devsandbox rebuild web` makes a fresh one)"]
        );
        let warnings = instance_bind_warnings(&image_plan(Mode::RootlessDocker), "vscode", "web", &["/a".into()], &preexisting, &recorded);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("`/a`: a per-instance bind dir"), "{}", warnings[0]);
    }

    #[test]
    fn resolve_mounts_records_created_per_instance_bind_sources() {
        let base = std::env::temp_dir().join(format!("devsandbox-binddirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cfg = base.join("cfg");
        std::fs::create_dir_all(cfg.join("pre-web")).unwrap();
        let cfg = cfg.canonicalize().unwrap();
        let mounts = [
            "source=${sharedVolumes}/agent/${instance},target=/a",
            "source=${sharedVolumes}/${devcontainerId}.json,target=/b.json",
            "source=${sharedVolumes}/shared,target=/c",
            "source=${configDir}/pre-${instance},target=/d",
            "type=volume,source=vol-${instance},target=/e",
        ];
        let sandbox = ResolvedSandbox {
            name: "s".into(),
            properties: SandboxProperties {
                mounts: Some(mounts.iter().map(|m| crate::config::Mount::Shorthand(m.to_string())).collect()),
                ..Default::default()
            },
            config_hash: "h".into(),
        };
        let first = resolve_mounts(&cfg, &cfg, "app", "web", &sandbox, None, &Fence::default()).unwrap();
        let sv = cfg.join("shared-volumes");
        assert_eq!(first.bind_dirs, vec![sv.join("agent/web"), sv.join("web.json")]);
        assert!(sv.join("agent/web").is_dir() && sv.join("web.json").is_file() && sv.join("shared").is_dir());
        assert_eq!(first.volumes, ["vol-web"]);
        assert_eq!(first.instance_binds, ["/a", "/b.json", "/d"]);
        let pre = cfg.join("pre-web");
        assert_eq!(first.preexisting, [(pre.display().to_string(), pre.clone())]);

        let rebuild = resolve_mounts(&cfg, &cfg, "app", "web", &sandbox, None, &Fence::default()).unwrap();
        assert!(rebuild.bind_dirs.is_empty(), "nothing created this time");
        let recorded = merge_volumes(&first.bind_dirs, rebuild.bind_dirs);
        assert_eq!(recorded, first.bind_dirs);
        let plan = image_plan(Mode::Rootful);
        let warnings = instance_bind_warnings(&plan, "vscode", "web", &[], &rebuild.preexisting, &recorded);
        assert!(warnings.len() == 1 && warnings[0].starts_with(&format!("`{}` already exists", pre.display())), "{warnings:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_mounts_creates_what_the_template_or_source_kind_names() {
        let base = std::env::temp_dir().join(format!("devsandbox-bindkind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let cfg = base.canonicalize().unwrap();
        let mounts = [
            "source=${sharedVolumes}/claude/${instance},target=/a",
            "source=${sharedVolumes}/${devcontainerId}.json,target=/b.json",
            "source=${sharedVolumes}/foo.d,target=/c,source-kind=dir",
            "source=${sharedVolumes}/token,target=/d,source-kind=file",
        ];
        let sandbox = ResolvedSandbox {
            name: "s".into(),
            properties: SandboxProperties {
                mounts: Some(mounts.iter().map(|m| crate::config::Mount::Shorthand(m.to_string())).collect()),
                ..Default::default()
            },
            config_hash: "h".into(),
        };
        let resolved = resolve_mounts(&cfg, &cfg, "app", "web.2", &sandbox, None, &Fence::default()).unwrap();
        let sv = cfg.join("shared-volumes");
        assert!(sv.join("claude/web.2").is_dir());
        assert!(sv.join("web.2.json").is_file());
        assert!(sv.join("foo.d").is_dir());
        assert!(sv.join("token").is_file());
        assert!(resolved.args.iter().all(|arg| !arg.contains("source-kind")), "{:?}", resolved.args);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ensure_bind_source_leaves_an_existing_source_as_it_is() {
        let base = std::env::temp_dir().join(format!("devsandbox-bindexist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dir.d")).unwrap();
        std::fs::write(base.join("file"), "x").unwrap();
        assert!(!ensure_bind_source(&base.join("dir.d"), true).unwrap());
        assert!(!ensure_bind_source(&base.join("file"), false).unwrap());
        assert!(base.join("dir.d").is_dir());
        assert_eq!(std::fs::read_to_string(base.join("file")).unwrap(), "x");
        assert!(ensure_bind_source(&base.join("new/nested"), true).unwrap());
        assert!(base.join("new/nested").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn feature_mount_decision_applies_dirs_and_volumes() {
        let dir = feature_mount("bind", Some("/opt/data"), "/data");
        assert_eq!(
            feature_mount_decision(&dir, &BTreeSet::new(), false, |_| Some(false)),
            MountDecision::Apply
        );
        let vol = feature_mount("volume", Some("dind-var-lib-docker"), "/var/lib/docker");
        assert_eq!(
            feature_mount_decision(&vol, &BTreeSet::new(), false, |_| None),
            MountDecision::Apply
        );
    }

    #[test]
    fn shell_rc_wiring_pins_histfile_when_history_persisted() {
        let cmd = shell_rc_wiring(&[], true);
        let script = &cmd.commands()[0][2];
        assert!(script.contains(
            r#"grep -qsF 'HISTFILE=/commandhistory/.zsh_history' "$rc" || printf '\nexport HISTFILE=/commandhistory/.zsh_history\n' >> "$rc""#
        ), "{script}");
    }

    #[test]
    fn folders_reject_relative_container_path() {
        let props = props_with_folders(&[("workspaces/x", ".")]);
        let err = resolve_folders(Path::new("/tmp"), &ctx(), "/workspaces/app", &props)
            .unwrap_err()
            .to_string();
        assert!(err.contains("absolute container path"), "{err}");
    }

    #[test]
    fn folders_reject_workspace_folder_duplicate() {
        let props = props_with_folders(&[("/workspaces/app", ".")]);
        let err = resolve_folders(Path::new("/tmp"), &ctx(), "/workspaces/app", &props)
            .unwrap_err()
            .to_string();
        assert!(err.contains("duplicates `workspaceFolder`"), "{err}");
    }

    #[test]
    fn folders_reject_missing_host_folder() {
        let props = props_with_folders(&[("/workspaces/x", "does-not-exist-9f3a")]);
        let err = resolve_folders(Path::new("/tmp"), &ctx(), "/workspaces/app", &props)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");
    }

    #[test]
    fn workspace_json_lists_primary_first() {
        let extras = vec![ResolvedFolder {
            target: "/workspaces/.shared".into(),
            host: PathBuf::from("/x"),
            mode: FolderWorktree::Auto,
            checkout: None,
        }];
        let json = workspace_file_json("app-2", "/workspaces/app", &extras, &[]);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["folders"],
            serde_json::json!([
                { "name": "app", "path": "/workspaces/app" },
                { "path": "/workspaces/.shared" }
            ])
        );
        assert_eq!(
            parsed["settings"]["terminal.integrated.cwd"],
            "${workspaceFolder:app}"
        );
        assert!(parsed.get("extensions").is_none());
    }

    #[test]
    fn primary_folder_named_after_path_basename() {
        assert_eq!(primary_folder_name("app-2", "/workspaces/app", &[]), "app");
        assert_eq!(primary_folder_name("app-2", "/workspaces/app/", &[]), "app");
    }

    #[test]
    fn primary_folder_falls_back_to_instance() {
        assert_eq!(primary_folder_name("app-2", "/", &[]), "app-2");
        let clash = vec![ResolvedFolder {
            target: "/src/app".to_string(),
            host: PathBuf::from("/x"),
            mode: FolderWorktree::Auto,
            checkout: None,
        }];
        assert_eq!(primary_folder_name("app-2", "/workspaces/app", &clash), "app-2");
    }

    #[test]
    fn workspace_json_includes_extension_recommendations() {
        let recs = vec!["dbaeumer.vscode-eslint".to_string()];
        let json = workspace_file_json("app", "/workspaces/app", &[], &recs);
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            parsed["extensions"]["recommendations"],
            serde_json::json!(["dbaeumer.vscode-eslint"])
        );
    }
}
