//! Feature image build: the derived image with devcontainer features installed,
//! the generated Dockerfile and entrypoint chain, and what features ask of the
//! container (mounts, `--privileged`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::commands::services;
use crate::config::{
    parse_shorthand, FeatureOptions, MountContext, ResolvedSandbox, SandboxProperties,
};
use crate::features::{self, FeatureMetadata};
use crate::runtime::{backend, NAME_PREFIX};

use super::mounts::{
    creatable_feature_source, feature_mount_decision, guard_create, provision_bind_source, MountDecision, Provisioned,
};

pub(super) struct FeatureContainerOpts {
    pub(super) mounts: Vec<String>,
    pub(super) volumes: Vec<String>,
    pub(super) bind_dirs: Vec<std::path::PathBuf>,
    pub(super) instance_binds: Vec<String>,
    pub(super) preexisting: Vec<(String, std::path::PathBuf)>,
    pub(super) privileged_by: Vec<String>,
    pub(super) claims: Vec<(String, crate::credentials::claim::Claim)>,
    pub(super) endpoints: Vec<crate::endpoints::Endpoint>,
    pub(super) ordered: Vec<features::ResolvedFeature>,
}

pub(super) fn privileged_decision(sandbox: bool, features: &[String], supported: bool) -> (bool, Vec<String>) {
    let requested = sandbox || !features.is_empty();
    if supported || !requested {
        return (requested, Vec::new());
    }
    let skip = "this runtime cannot run privileged containers; skipping `privileged`";
    let mut warnings: Vec<String> =
        features.iter().map(|r| format!("feature `{r}`: {skip}")).collect();
    if sandbox {
        warnings.insert(0, skip.to_string());
    }
    (false, warnings)
}

pub(super) fn feature_container_opts(
    props: &SandboxProperties,
    ctx: &MountContext,
    existing: &[String],
    workspace: &str,
    policy: Option<&crate::worker_policy::Policy>,
) -> Result<FeatureContainerOpts> {
    let mut opts = FeatureContainerOpts {
        mounts: Vec::new(),
        volumes: Vec::new(),
        bind_dirs: Vec::new(),
        instance_binds: Vec::new(),
        preexisting: Vec::new(),
        privileged_by: Vec::new(),
        claims: Vec::new(),
        endpoints: Vec::new(),
        ordered: Vec::new(),
    };
    let mut taken: BTreeSet<String> = existing
        .iter()
        .filter_map(|arg| parse_shorthand(arg).ok().map(|(_, _, target, _)| target))
        .collect();
    taken.insert(workspace.to_string());
    let mut endpoints: Vec<(String, Vec<crate::endpoints::Endpoint>)> = Vec::new();
    let mut resolved = Vec::new();
    let enabled = enabled_features(props, |reference, source| {
        features::resolve(source, Path::new(ctx.config_dir)).with_context(|| format!("fetching feature `{reference}`"))
    });
    for (reference, feature) in enabled {
        let feature = feature?;
        if feature.metadata.privileged == Some(true) {
            opts.privileged_by.push(reference.clone());
        }
        opts.claims.extend(feature.metadata.credentials.iter().map(|c| (reference.clone(), c.clone())));
        endpoints.push((reference.clone(), feature.metadata.endpoints.clone()));
        for mount in &feature.metadata.mounts {
            let mut resolved = mount.resolve(ctx)?;
            if feature.metadata.updates.iter().any(|u| u.mount == resolved.target) {
                resolved.readonly = true;
                resolved.source_is_file = false;
            }
            let mut preexisting = None;
            if let Some(source) = resolved.source.as_deref() {
                if creatable_feature_source(&resolved.kind, source, ctx.shared_volumes) {
                    guard_create(policy, Path::new(source))?;
                    match provision_bind_source(source, resolved.instance_source, resolved.source_is_file)? {
                        Provisioned::Recorded(dir) => opts.bind_dirs.push(dir),
                        Provisioned::Preexisting(canonical) => preexisting = Some((source.to_string(), canonical)),
                        Provisioned::Untracked => {}
                    }
                }
            }
            let probe = |source: &str| std::fs::metadata(source).ok().map(|m| !m.is_dir());
            match feature_mount_decision(
                &resolved,
                &taken,
                backend().supports_file_binds(),
                probe,
            ) {
                MountDecision::Apply => {
                    taken.insert(resolved.target.clone());
                    opts.mounts.push(resolved.to_arg());
                    if resolved.kind == "bind" && resolved.instance_source {
                        opts.instance_binds.push(resolved.target.clone());
                    }
                    opts.preexisting.extend(preexisting);
                    if resolved.per_instance {
                        opts.volumes.extend(resolved.source.clone());
                    }
                }
                MountDecision::Overridden => {}
                MountDecision::Skip(reason) => {
                    super::notes::noted!("warning: feature `{reference}`: {reason}");
                }
            }
        }
        resolved.push(feature);
    }
    opts.endpoints = crate::endpoints::collect(endpoints.iter().map(|(r, e)| (r.as_str(), e.as_slice())))?;
    opts.ordered = features::install_order(resolved)?;
    Ok(opts)
}

pub(crate) fn enabled_features(
    props: &SandboxProperties,
    mut resolve: impl FnMut(&str, &features::FeatureSource) -> Result<features::ResolvedFeature>,
) -> Vec<(String, Result<features::ResolvedFeature>)> {
    let mut out = Vec::new();
    for (reference, options) in props.features.iter().flatten() {
        let feature = match feature_option_values(options) {
            Ok(None) => continue,
            Ok(Some(_)) => features::FeatureSource::parse(reference).and_then(|source| resolve(reference, &source)),
            Err(e) => Err(e.context(format!("feature `{reference}`: invalid options"))),
        };
        out.push((reference.clone(), feature));
    }
    out
}

pub(super) fn sandbox_image(project: &str, sandbox: &str) -> String {
    format!("{NAME_PREFIX}img-{project}-{sandbox}")
}

pub(crate) fn features_image(project: &str, sandbox: &str) -> String {
    format!("{NAME_PREFIX}feat-{project}-{sandbox}")
}

pub(super) fn image_for(dir: &Path, project: &str, sandbox: &ResolvedSandbox) -> Result<String> {
    let base = base_image_for(dir, project, sandbox)?;
    let props = &sandbox.properties;
    match &props.features {
        Some(features) if !features.is_empty() => {
            build_features_image(dir, project, sandbox, &base, features)
        }
        _ => Ok(base),
    }
}

fn base_image_for(dir: &Path, project: &str, sandbox: &ResolvedSandbox) -> Result<String> {
    let props = &sandbox.properties;
    if let Some(image) = &props.image {
        return Ok(image.clone());
    }
    let build = props
        .build
        .as_ref()
        .with_context(|| format!("sandbox `{}` has neither `image` nor `build`", sandbox.name))?;
    let dockerfile = build
        .dockerfile
        .as_deref()
        .with_context(|| format!("sandbox `{}`: `build.dockerfile` is required", sandbox.name))?;
    let tag = sandbox_image(project, &sandbox.name);
    let args = services::build_args(
        backend(),
        dir,
        &tag,
        dockerfile,
        build,
        &format!("sandbox `{}`", sandbox.name),
    );
    crate::key_guard::check_argv(&args)?;
    crate::worker_policy::enforce_argv(dir, &args)?;
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    backend().run_checked(&arg_refs)?;
    Ok(tag)
}

struct FeatureBuild {
    dir_name: String,
    metadata: FeatureMetadata,
}

fn build_features_image(
    dir: &Path,
    project: &str,
    sandbox: &ResolvedSandbox,
    base: &str,
    features: &BTreeMap<String, FeatureOptions>,
) -> Result<String> {
    let props = &sandbox.properties;

    let mut resolved = Vec::new();
    let mut options_by_key: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (reference, opts) in features {
        let Some(values) = feature_option_values(opts)
            .with_context(|| format!("feature `{reference}`: invalid options"))?
        else {
            continue;
        };
        let source = features::FeatureSource::parse(reference)?;
        let feature = features::resolve(&source, dir)
            .with_context(|| format!("fetching feature `{reference}`"))?;
        options_by_key.insert(feature.key(), values);
        resolved.push(feature);
    }
    if resolved.is_empty() {
        return Ok(base.to_string());
    }

    let ordered = features::install_order(resolved)?;

    let container_user = props.container_user.as_deref().unwrap_or("root");
    let remote_user = props.remote_user.as_deref().unwrap_or(container_user);

    let context = features::build_context_dir(project, &sandbox.name)?;
    std::fs::write(
        context.join("devcontainer-features.builtin.env"),
        builtin_env(container_user, remote_user),
    )
    .with_context(|| format!("cannot write builtin env in {}", context.display()))?;

    let mut builds = Vec::with_capacity(ordered.len());
    for (idx, feature) in ordered.iter().enumerate() {
        let key = feature.key();
        let id = feature.metadata.id.clone().unwrap_or_else(|| feature.id());
        let dir_name = format!("{idx}-{id}");
        let dest = context.join(&dir_name);
        copy_dir(&feature.dir, &dest)
            .with_context(|| format!("copying feature `{key}` into build context"))?;

        let values = options_by_key.remove(&key).unwrap_or_default();
        let env_file = feature_env_file(&feature.metadata, &values);
        std::fs::write(dest.join("devcontainer-features.env"), &env_file)
            .with_context(|| format!("cannot write env file for `{key}`"))?;
        let wrapper = install_wrapper(&feature.metadata, &feature.without_tag(), &env_file);
        std::fs::write(dest.join("devcontainer-features-install.sh"), wrapper)
            .with_context(|| format!("cannot write install wrapper for `{key}`"))?;

        builds.push(FeatureBuild {
            dir_name,
            metadata: feature.metadata.clone(),
        });
    }

    let dockerfile =
        generate_dockerfile(base, &builds, props.container_user.as_deref(), remote_user);
    let dockerfile_path = context.join("Dockerfile.devsandbox-features");
    std::fs::write(&dockerfile_path, dockerfile)
        .with_context(|| format!("cannot write {}", dockerfile_path.display()))?;

    let baked: Vec<crate::updates::Baked> = ordered
        .iter()
        .flat_map(|f| crate::updates::baked(&f.key(), &f.metadata.updates, &f.metadata.mounts))
        .collect();
    let updates_label = format!("{}={}", crate::updates::LABEL, crate::updates::to_label(&baked));

    let tag = features_image(project, &sandbox.name);
    features_build(&tag, &dockerfile_path, &context, &updates_label)?;

    let entrypoints: Vec<(String, String)> = ordered
        .iter()
        .filter_map(|f| {
            let entrypoint = f.metadata.entrypoint.as_deref()?.trim();
            (!entrypoint.is_empty()).then(|| (f.without_tag(), entrypoint.to_string()))
        })
        .collect();
    if !entrypoints.is_empty() {
        let image_entrypoint = backend()
            .image_entrypoint(&tag)
            .with_context(|| format!("cannot read the ENTRYPOINT of `{tag}`"))?;
        std::fs::write(context.join(ENTRYPOINT_WRAPPER_FILE), entrypoint_wrapper(&entrypoints))
            .with_context(|| format!("cannot write entrypoint wrapper in {}", context.display()))?;
        let dockerfile_path = context.join("Dockerfile.devsandbox-entrypoint");
        std::fs::write(&dockerfile_path, entrypoint_dockerfile(&tag, &image_entrypoint))
            .with_context(|| format!("cannot write {}", dockerfile_path.display()))?;
        features_build(&tag, &dockerfile_path, &context, &updates_label)?;
    }
    Ok(tag)
}

fn features_build(tag: &str, dockerfile: &Path, context: &Path, label: &str) -> Result<()> {
    let args: Vec<String> =
        ["build", "-t", tag, "--label", label, "-f", &dockerfile.to_string_lossy(), &context.to_string_lossy()]
            .map(str::to_string)
            .into();
    crate::key_guard::check_argv(&args)?;
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    backend().run_checked(&refs)
}

const ENTRYPOINT_WRAPPER_FILE: &str = "devsandbox-entrypoint.sh";

const ENTRYPOINT_WRAPPER_PATH: &str = "/usr/local/share/devsandbox-entrypoint.sh";

fn entrypoint_wrapper(entrypoints: &[(String, String)]) -> String {
    let mut out = String::from(
        "#!/bin/sh\n\
# Generated by devsandbox: feature entrypoints (install order), then the\n\
# image's own ENTRYPOINT + the container command.\n",
    );
    for (id, entrypoint) in entrypoints {
        out.push_str(&format!(
            "{entrypoint} || echo \"devsandbox: entrypoint of feature '{id}' exited with status $?; continuing\" >&2\n"
        ));
    }
    out.push_str("exec \"$@\"\n");
    out
}

fn entrypoint_dockerfile(image: &str, image_entrypoint: &[String]) -> String {
    let mut entrypoint = vec!["/bin/sh".to_string(), ENTRYPOINT_WRAPPER_PATH.to_string()];
    entrypoint.extend(image_entrypoint.iter().cloned());
    format!(
        "FROM {image}\n\
COPY {ENTRYPOINT_WRAPPER_FILE} {ENTRYPOINT_WRAPPER_PATH}\n\
ENTRYPOINT {}\n",
        serde_json::to_string(&entrypoint).expect("strings serialize"),
    )
}

pub(crate) fn feature_option_values(opts: &FeatureOptions) -> Result<Option<BTreeMap<String, String>>> {
    match opts {
        FeatureOptions::Enabled(false) => Ok(None),
        FeatureOptions::Enabled(true) => Ok(Some(BTreeMap::new())),
        FeatureOptions::Version(v) => {
            Ok(Some(BTreeMap::from([("version".to_string(), v.clone())])))
        }
        FeatureOptions::Options(table) => {
            let mut out = BTreeMap::new();
            for (key, value) in table {
                out.insert(key.clone(), toml_option_value(key, value)?);
            }
            Ok(Some(out))
        }
    }
}

fn toml_option_value(key: &str, value: &toml::Value) -> Result<String> {
    match value {
        toml::Value::String(s) => Ok(s.clone()),
        toml::Value::Boolean(b) => Ok(b.to_string()),
        toml::Value::Integer(i) => Ok(i.to_string()),
        toml::Value::Float(f) => Ok(f.to_string()),
        toml::Value::Datetime(d) => Ok(d.to_string()),
        toml::Value::Array(_) | toml::Value::Table(_) => {
            bail!("option `{key}` must be a string, bool, or number, not an array or table")
        }
    }
}

fn builtin_env(container_user: &str, remote_user: &str) -> String {
    format!("_CONTAINER_USER={container_user}\n_REMOTE_USER={remote_user}\n")
}

fn safe_id(name: &str) -> String {
    let mapped: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' })
        .collect();
    let trimmed = mapped.trim_start_matches(|c: char| c.is_ascii_digit() || c == '_');
    let out = if trimmed.len() == mapped.len() {
        mapped
    } else {
        format!("_{trimmed}")
    };
    out.to_uppercase()
}

fn escape_dq(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn feature_env_file(metadata: &FeatureMetadata, values: &BTreeMap<String, String>) -> String {
    let mut merged: BTreeMap<String, String> = BTreeMap::new();
    for (name, option) in &metadata.options {
        if let Some(default) = &option.default {
            merged.insert(name.clone(), json_scalar(default));
        }
    }
    for (name, value) in values {
        merged.insert(name.clone(), value.clone());
    }
    merged
        .iter()
        .map(|(name, value)| format!("{}=\"{}\"", safe_id(name), escape_dq(value)))
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_scalar(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn escape_sq(value: &str) -> String {
    value.replace('\'', "'\\''")
}

fn install_wrapper(metadata: &FeatureMetadata, id: &str, env_file: &str) -> String {
    let name = metadata.name.as_deref().unwrap_or("Unknown");
    let version = metadata.version.as_deref().unwrap_or("");
    let documentation = metadata.documentation_url.as_deref().unwrap_or("");
    let options_indented = env_file
        .lines()
        .map(|l| format!("    {l}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "#!/bin/sh\n\
set -e\n\
\n\
echo ===========================================================================\n\
echo 'Feature       : {name}'\n\
echo 'Id            : {id}'\n\
echo 'Version       : {version}'\n\
echo 'Documentation : {documentation}'\n\
echo 'Options       :'\n\
echo '{options}'\n\
echo ===========================================================================\n\
\n\
set -a\n\
. ../devcontainer-features.builtin.env\n\
. ./devcontainer-features.env\n\
set +a\n\
\n\
chmod +x ./install.sh\n\
./install.sh\n",
        name = escape_sq(name),
        id = escape_sq(id),
        version = escape_sq(version),
        documentation = escape_sq(documentation),
        options = escape_sq(&options_indented),
    )
}

fn generate_dockerfile(
    base: &str,
    features: &[FeatureBuild],
    container_user: Option<&str>,
    remote_user: &str,
) -> String {
    let effective_container_user = container_user.unwrap_or("root");
    let mut out = String::new();
    out.push_str(&format!("FROM {base}\n"));
    out.push_str("USER root\n");
    out.push_str("RUN mkdir -p /tmp/dev-container-features\n");
    out.push_str("COPY devcontainer-features.builtin.env /tmp/dev-container-features/\n");
    out.push_str(&format!(
        "RUN echo \"_CONTAINER_USER_HOME=$(getent passwd {cu} | cut -d: -f6)\" \
>> /tmp/dev-container-features/devcontainer-features.builtin.env && \
echo \"_REMOTE_USER_HOME=$(getent passwd {ru} | cut -d: -f6)\" \
>> /tmp/dev-container-features/devcontainer-features.builtin.env\n",
        cu = effective_container_user,
        ru = remote_user,
    ));
    for feature in features {
        for (key, value) in &feature.metadata.container_env {
            out.push_str(&format!("ENV {key}=\"{}\"\n", escape_dq(value)));
        }
        let dir = &feature.dir_name;
        out.push_str(&format!("COPY {dir} /tmp/dev-container-features/{dir}\n"));
        out.push_str(&format!(
            "RUN chmod -R 0755 /tmp/dev-container-features/{dir} && \
cd /tmp/dev-container-features/{dir} && \
chmod +x ./devcontainer-features-install.sh && \
./devcontainer-features-install.sh\n",
        ));
    }
    if let Some(user) = container_user {
        out.push_str(&format!("USER {user}\n"));
    }
    out
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("cannot create {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("cannot read {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)
                .with_context(|| format!("cannot copy {} to {}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::features::FeatureOption;

    #[test]
    fn image_tags_are_scoped_by_project() {
        assert_eq!(sandbox_image("ab12cd34", "web"), "devsandbox-img-ab12cd34-web");
        assert_eq!(features_image("ab12cd34", "web"), "devsandbox-feat-ab12cd34-web");
        assert_ne!(sandbox_image("ab12cd34", "web-feat"), features_image("ab12cd34", "web"));
        assert_ne!(sandbox_image("ab12cd34", "db"), services::service_image_tag("ab12cd34", "db"));
        assert_ne!(sandbox_image("ab12cd34", "web"), sandbox_image("00ff00ff", "web"));
        assert_ne!(features_image("ab12cd34", "web"), features_image("00ff00ff", "web"));
        assert_ne!(
            features::build_context_name("ab12cd34", "web"),
            features::build_context_name("00ff00ff", "web")
        );
        assert_eq!(features::build_context_name("ab12cd34", "web"), "build-ab12cd34-web");
    }

    #[test]
    fn privileged_decision_ors_sandbox_and_features() {
        let dind = ["ghcr.io/devcontainers/features/docker-in-docker:2".to_string()];
        assert_eq!(privileged_decision(false, &[], true), (false, vec![]));
        assert_eq!(privileged_decision(true, &[], true), (true, vec![]));
        assert_eq!(privileged_decision(false, &dind, true), (true, vec![]));
        assert_eq!(privileged_decision(true, &dind, true), (true, vec![]));
    }

    #[test]
    fn privileged_decision_unsupported_warns_per_request() {
        let dind = ["ghcr.io/devcontainers/features/docker-in-docker:2".to_string()];
        assert_eq!(privileged_decision(false, &[], false), (false, vec![]));
        let (on, warnings) = privileged_decision(true, &dind, false);
        assert!(!on);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings[0].starts_with("this runtime cannot"), "{warnings:?}");
        assert!(warnings[1].contains("docker-in-docker"), "{warnings:?}");
    }

    fn md() -> FeatureMetadata {
        FeatureMetadata::default()
    }

    fn opt_default(v: serde_json::Value) -> FeatureOption {
        FeatureOption { default: Some(v) }
    }

    #[test]
    fn safe_id_maps_like_get_safe_id() {
        assert_eq!(safe_id("install-jq"), "INSTALL_JQ");
        assert_eq!(safe_id("version"), "VERSION");
        assert_eq!(safe_id("2fa"), "_FA");
        assert_eq!(safe_id("123abc"), "_ABC");
        assert_eq!(safe_id("_1_x"), "_X");
        assert_eq!(safe_id("NODE_gyp"), "NODE_GYP");
    }

    #[test]
    fn escape_dq_escapes_quote_and_backslash_not_dollar() {
        assert_eq!(escape_dq(r#"a"b"#), r#"a\"b"#);
        assert_eq!(escape_dq(r"a\b"), r"a\\b");
        assert_eq!(escape_dq("/usr/local/go/bin:${PATH}"), "/usr/local/go/bin:${PATH}");
    }

    #[test]
    fn feature_option_values_scalar_forms() {
        assert_eq!(
            feature_option_values(&FeatureOptions::Version("1.22".into())).unwrap(),
            Some(BTreeMap::from([("version".to_string(), "1.22".to_string())]))
        );
        assert_eq!(
            feature_option_values(&FeatureOptions::Enabled(true)).unwrap(),
            Some(BTreeMap::new())
        );
        assert_eq!(feature_option_values(&FeatureOptions::Enabled(false)).unwrap(), None);

        let table = BTreeMap::from([
            ("version".to_string(), toml::Value::String("lts".into())),
            ("installTools".to_string(), toml::Value::Boolean(true)),
            ("uid".to_string(), toml::Value::Integer(1000)),
        ]);
        let values = feature_option_values(&FeatureOptions::Options(table)).unwrap().unwrap();
        assert_eq!(values["version"], "lts");
        assert_eq!(values["installTools"], "true");
        assert_eq!(values["uid"], "1000");
    }

    #[test]
    fn feature_option_values_rejects_arrays_and_tables() {
        let table = BTreeMap::from([(
            "list".to_string(),
            toml::Value::Array(vec![toml::Value::String("a".into())]),
        )]);
        let err = feature_option_values(&FeatureOptions::Options(table)).unwrap_err().to_string();
        assert!(err.contains("array or table"), "{err}");
    }

    #[test]
    fn feature_env_file_merges_defaults_then_user_override() {
        let mut m = md();
        m.options.insert("version".into(), opt_default(serde_json::json!("latest")));
        m.options.insert("installTools".into(), opt_default(serde_json::json!(true)));
        m.options.insert("uid".into(), opt_default(serde_json::json!(1000)));
        let values = BTreeMap::from([("version".to_string(), "1.22".to_string())]);
        let env = feature_env_file(&m, &values);
        assert_eq!(
            env,
            "INSTALLTOOLS=\"true\"\nUID=\"1000\"\nVERSION=\"1.22\""
        );
    }

    #[test]
    fn feature_env_file_escapes_values() {
        let values = BTreeMap::from([("flag".to_string(), r#"a"b\c"#.to_string())]);
        let env = feature_env_file(&md(), &values);
        assert_eq!(env, r#"FLAG="a\"b\\c""#);
    }

    #[test]
    fn install_wrapper_has_banner_sourcing_and_exec() {
        let mut m = md();
        m.name = Some("O'Brien's Feature".into());
        m.version = Some("1.0.0".into());
        let env_file = "VERSION=\"1.22\"";
        let w = install_wrapper(&m, "ghcr.io/x/y", env_file);
        assert!(w.starts_with("#!/bin/sh\nset -e\n"), "{w}");
        assert!(w.contains("echo 'Feature       : O'\\''Brien'\\''s Feature'"), "{w}");
        assert!(w.contains("echo 'Id            : ghcr.io/x/y'"), "{w}");
        assert!(w.contains("echo '    VERSION=\"1.22\"'"), "{w}");
        assert!(w.contains("set -a\n. ../devcontainer-features.builtin.env\n. ./devcontainer-features.env\nset +a"), "{w}");
        assert!(w.trim_end().ends_with("chmod +x ./install.sh\n./install.sh"), "{w}");
    }

    #[test]
    fn entrypoint_dockerfile_chains_image_entrypoint() {
        let df = entrypoint_dockerfile("devsandbox-feat-s", &["/usr/bin/tini".into(), "--".into()]);
        assert_eq!(
            df,
            "FROM devsandbox-feat-s\n\
COPY devsandbox-entrypoint.sh /usr/local/share/devsandbox-entrypoint.sh\n\
ENTRYPOINT [\"/bin/sh\",\"/usr/local/share/devsandbox-entrypoint.sh\",\"/usr/bin/tini\",\"--\"]\n"
        );
        assert!(entrypoint_dockerfile("i", &[])
            .contains("ENTRYPOINT [\"/bin/sh\",\"/usr/local/share/devsandbox-entrypoint.sh\"]\n"));
    }

    #[test]
    fn entrypoint_wrapper_runs_in_order_and_execs_args() {
        let dir = std::env::temp_dir().join(format!(
            "devsandbox-ep-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("log");
        let script = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            path.display().to_string()
        };
        let first = script("a.sh", &format!("echo \"a:$#\" >> {}\nexec \"$@\"", log.display()));
        let broken = script("b.sh", "exit 3");
        let wrapper = entrypoint_wrapper(&[
            ("ghcr.io/x/a".into(), format!("sh {first}")),
            ("ghcr.io/x/b".into(), format!("sh {broken}")),
        ]);
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", &wrapper, "sh", "sh", "-c"])
            .arg(format!("echo \"cmd:$0\" >> {}", log.display()))
            .arg("sleep")
            .output()
            .unwrap();
        let logged = std::fs::read_to_string(&log).unwrap_or_default();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(out.status.success(), "{stderr}");
        assert_eq!(logged, "a:0\ncmd:sleep\n");
        assert!(stderr.contains("entrypoint of feature 'ghcr.io/x/b' exited with status 3; continuing"), "{stderr}");
    }

    #[test]
    fn builtin_env_lines() {
        assert_eq!(builtin_env("root", "vscode"), "_CONTAINER_USER=root\n_REMOTE_USER=vscode\n");
    }

    fn fb(dir_name: &str, container_env: &[(&str, &str)]) -> FeatureBuild {
        let mut m = md();
        m.container_env = container_env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        FeatureBuild { dir_name: dir_name.into(), metadata: m }
    }

    #[test]
    fn dockerfile_base_env_escaping_and_copy_run() {
        let features = vec![fb(
            "0-go",
            &[
                ("PATH", "/usr/local/go/bin:${PATH}"),
                ("QUOTED", r#"a"b\c"#),
            ],
        )];
        let df = generate_dockerfile("alpine:3.20", &features, None, "root");
        assert!(df.starts_with("FROM alpine:3.20\nUSER root\n"), "{df}");
        assert!(df.contains("RUN mkdir -p /tmp/dev-container-features\n"), "{df}");
        assert!(
            df.contains("COPY devcontainer-features.builtin.env /tmp/dev-container-features/\n"),
            "{df}"
        );
        assert!(
            df.contains("_CONTAINER_USER_HOME=$(getent passwd root | cut -d: -f6)")
                && df.contains("_REMOTE_USER_HOME=$(getent passwd root | cut -d: -f6)"),
            "{df}"
        );
        assert!(df.contains("ENV PATH=\"/usr/local/go/bin:${PATH}\"\n"), "{df}");
        assert!(df.contains("ENV QUOTED=\"a\\\"b\\\\c\"\n"), "{df}");
        assert!(df.contains("COPY 0-go /tmp/dev-container-features/0-go\n"), "{df}");
        assert!(
            df.contains(
                "RUN chmod -R 0755 /tmp/dev-container-features/0-go && \
cd /tmp/dev-container-features/0-go && \
chmod +x ./devcontainer-features-install.sh && \
./devcontainer-features-install.sh\n"
            ),
            "{df}"
        );
        assert!(!df.contains("\nUSER root\nUSER"), "{df}");
        assert_eq!(df.matches("USER ").count(), 1, "only the initial USER root: {df}");
    }

    #[test]
    fn dockerfile_restores_container_user_when_set() {
        let features = vec![fb("0-common-utils", &[])];
        let df = generate_dockerfile("debian:bookworm", &features, Some("vscode"), "vscode");
        assert!(df.trim_end().ends_with("USER vscode"), "{df}");
        assert!(df.contains("_CONTAINER_USER_HOME=$(getent passwd vscode | cut -d: -f6)"), "{df}");
        assert!(df.contains("_REMOTE_USER_HOME=$(getent passwd vscode | cut -d: -f6)"), "{df}");
    }

    #[test_utils::docker_test]
    fn derived_image_builds_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ctx = std::env::temp_dir().join(format!("devsandbox-feat-build-{stamp}"));
        std::fs::create_dir_all(&ctx).unwrap();
        let tag = format!("devsandbox-feat-test-{stamp}");

        let cleanup = |ctx: &Path, tag: &str| {
            let _ = std::fs::remove_dir_all(ctx);
            let _ = crate::test_support::runtime_cmd().args(["rmi", "-f", tag]).output();
        };

        let mut m = md();
        m.id = Some("marker".into());
        m.name = Some("Marker".into());
        m.version = Some("1.0.0".into());
        m.options.insert("myopt".into(), opt_default(serde_json::json!("fallback")));
        m.container_env = BTreeMap::from([("MARKER_ENV".to_string(), "from-env".to_string())]);

        let feat_dir = ctx.join("0-marker");
        std::fs::create_dir_all(&feat_dir).unwrap();
        std::fs::write(
            feat_dir.join("install.sh"),
            "#!/bin/sh\nset -e\nmkdir -p /opt\n\
             echo \"myopt=$MYOPT remote=$_REMOTE_USER env=$MARKER_ENV\" > /opt/marker\n",
        )
        .unwrap();

        let values = BTreeMap::from([("myopt".to_string(), "chosen".to_string())]);
        let env_file = feature_env_file(&m, &values);
        std::fs::write(feat_dir.join("devcontainer-features.env"), &env_file).unwrap();
        std::fs::write(
            feat_dir.join("devcontainer-features-install.sh"),
            install_wrapper(&m, "local/marker", &env_file),
        )
        .unwrap();
        std::fs::write(
            ctx.join("devcontainer-features.builtin.env"),
            builtin_env("root", "root"),
        )
        .unwrap();

        let builds = vec![FeatureBuild { dir_name: "0-marker".into(), metadata: m }];
        let dockerfile = generate_dockerfile("alpine:3.20", &builds, None, "root");
        let dockerfile_path = ctx.join("Dockerfile.devsandbox-features");
        std::fs::write(&dockerfile_path, dockerfile).unwrap();

        let build = crate::test_support::runtime_cmd()
            .args([
                "build",
                "-t",
                &tag,
                "-f",
                &dockerfile_path.to_string_lossy(),
                &ctx.to_string_lossy(),
            ])
            .output()
            .unwrap();
        if !build.status.success() {
            let stderr = String::from_utf8_lossy(&build.stderr).into_owned();
            cleanup(&ctx, &tag);
            panic!("docker build failed: {stderr}");
        }

        let run = crate::test_support::runtime_cmd()
            .args(["run", "--rm", &tag, "cat", "/opt/marker"])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
        let ok = run.status.success();
        cleanup(&ctx, &tag);
        assert!(ok, "docker run failed: {}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(stdout.trim(), "myopt=chosen remote=root env=from-env", "marker: {stdout}");
        Ok(())
    }

    #[test]
    fn update_mount_is_read_only_though_the_feature_does_not_say_so() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-update-ro-{stamp}"));
        let feat = dir.join("cfg/features/upd");
        std::fs::create_dir_all(&feat).unwrap();
        std::fs::write(
            feat.join("devcontainer-feature.json"),
            r#"{"id": "upd",
            "mounts": [
                {"type": "bind", "source": "${sharedVolumes}/upd-bin", "target": "/opt/upd"},
                {"type": "bind", "source": "${sharedVolumes}/upd-rw", "target": "/opt/rw"}
            ],
            "customizations": {"devsandbox": {"updates": [
                {"name": "upd", "mount": "/opt/upd", "command": ["/bin/up"]}
            ]}}}"#,
        )
        .unwrap();
        let config_dir = dir.join("cfg");
        let shared = dir.join("shared");
        let ctx = MountContext {
            config_dir: config_dir.to_str().unwrap(),
            workspace_folder: "/host/app",
            workspace_folder_basename: "app",
            shared_volumes: shared.to_str().unwrap(),
            instance: "app",
            container_env: None,
        };
        let props = SandboxProperties {
            features: Some(BTreeMap::from([(
                "./features/upd".to_string(),
                FeatureOptions::Options(BTreeMap::new()),
            )])),
            ..Default::default()
        };
        let opts = feature_container_opts(&props, &ctx, &[], "/workspaces/app", None);
        let _ = std::fs::remove_dir_all(&dir);
        let shared = shared.to_str().unwrap();
        assert_eq!(
            opts.unwrap().mounts,
            [
                format!("type=bind,source={shared}/upd-bin,target=/opt/upd,readonly"),
                format!("type=bind,source={shared}/upd-rw,target=/opt/rw"),
            ]
        );
    }

    #[test]
    fn a_feature_mount_listed_in_readonly_mounts_is_read_only() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-feature-ro-{stamp}"));
        let feat = dir.join("cfg/features/ro");
        std::fs::create_dir_all(&feat).unwrap();
        std::fs::write(
            feat.join("devcontainer-feature.json"),
            r#"{"id": "ro",
            "mounts": [
                {"type": "bind", "source": "${sharedVolumes}/ro-skills", "target": "/opt/skills"},
                "type=bind,source=${sharedVolumes}/ro-rw,target=/opt/rw"
            ],
            "customizations": {"devsandbox": {"readonlyMounts": ["/opt/skills"]}}}"#,
        )
        .unwrap();
        let config_dir = dir.join("cfg");
        let shared = dir.join("shared");
        let ctx = MountContext {
            config_dir: config_dir.to_str().unwrap(),
            workspace_folder: "/host/app",
            workspace_folder_basename: "app",
            shared_volumes: shared.to_str().unwrap(),
            instance: "app",
            container_env: None,
        };
        let props = SandboxProperties {
            features: Some(BTreeMap::from([(
                "./features/ro".to_string(),
                FeatureOptions::Options(BTreeMap::new()),
            )])),
            ..Default::default()
        };
        let opts = feature_container_opts(&props, &ctx, &[], "/workspaces/app", None);
        let _ = std::fs::remove_dir_all(&dir);
        let shared = shared.to_str().unwrap();
        assert_eq!(
            opts.unwrap().mounts,
            [
                format!("type=bind,source={shared}/ro-skills,target=/opt/skills,readonly"),
                format!("type=bind,source={shared}/ro-rw,target=/opt/rw"),
            ]
        );
    }

    #[test]
    fn the_codex_feature_wires_chatgpt_with_a_per_instance_codex_home() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-feature-codex-{stamp}"));
        let config_dir = dir.join("cfg");
        std::fs::create_dir_all(&config_dir).unwrap();
        let shared = dir.join("shared");
        let ctx = MountContext {
            config_dir: config_dir.to_str().unwrap(),
            workspace_folder: "/host/app",
            workspace_folder_basename: "app",
            shared_volumes: shared.to_str().unwrap(),
            instance: "app-2",
            container_env: None,
        };
        let container_env = crate::config::ContainerEnv::resolve(None, Vec::new(), "/home/dev".into(), &ctx);
        let ctx = MountContext { container_env: Some(&container_env), ..ctx };
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/features/codex");
        let props = SandboxProperties {
            features: Some(BTreeMap::from([(fixture.to_string(), FeatureOptions::Options(BTreeMap::new()))])),
            ..Default::default()
        };
        let opts = feature_container_opts(&props, &ctx, &[], "/workspaces/app", None);
        let created = shared.join("codex/app-2").is_dir();
        let _ = std::fs::remove_dir_all(&dir);
        let opts = opts.unwrap();
        assert!(created);
        let source = format!("{}/codex/app-2", shared.to_str().unwrap());
        assert_eq!(opts.mounts, [format!("type=bind,source={source},target=/home/dev/.codex")]);
        assert_eq!(opts.instance_binds, ["/home/dev/.codex"], "a per-instance bind: phantom files may go under it");
        assert_eq!(opts.bind_dirs.len(), 1, "made by `run` for this instance, deleted by `rm`");

        let [(feature, claim)] = &opts.claims[..] else { panic!("{:?}", opts.claims) };
        assert_eq!(feature, fixture);
        assert_eq!(claim.pinned, crate::credentials::builtin::by_kind("chatgpt").unwrap().pinned);
        assert_eq!(claim.wiring.ca, Some(crate::credentials::claim::Ca { env: "CODEX_CA_CERTIFICATE".into() }));
        let files: Vec<&str> = claim.wiring.phantom.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!((claim.wiring.phantom.env.len(), files), (0, vec![".codex/auth.json"]), "its auth.json, under that bind");
    }

    #[test]
    fn feature_mount_sources_are_created_by_source_kind_and_an_update_mount_as_a_dir() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("devsandbox-feature-kind-{stamp}"));
        let feat = dir.join("cfg/features/kinds");
        std::fs::create_dir_all(&feat).unwrap();
        std::fs::write(
            feat.join("devcontainer-feature.json"),
            r#"{"id": "kinds",
            "mounts": [
                {"source": "${sharedVolumes}/upd.v2", "target": "/opt/upd"},
                {"source": "${sharedVolumes}/conf.d", "target": "/opt/conf", "sourceKind": "dir"},
                "source=${sharedVolumes}/token,target=/opt/token,source-kind=file"
            ],
            "customizations": {"devsandbox": {"updates": [
                {"name": "upd", "mount": "/opt/upd", "command": ["/bin/up"]}
            ]}}}"#,
        )
        .unwrap();
        let config_dir = dir.join("cfg");
        let shared = dir.join("shared");
        let ctx = MountContext {
            config_dir: config_dir.to_str().unwrap(),
            workspace_folder: "/host/app",
            workspace_folder_basename: "app",
            shared_volumes: shared.to_str().unwrap(),
            instance: "app",
            container_env: None,
        };
        let props = SandboxProperties {
            features: Some(BTreeMap::from([(
                "./features/kinds".to_string(),
                FeatureOptions::Options(BTreeMap::new()),
            )])),
            ..Default::default()
        };
        let opts = feature_container_opts(&props, &ctx, &[], "/workspaces/app", None);
        let kinds = [shared.join("upd.v2").is_dir(), shared.join("conf.d").is_dir(), shared.join("token").is_file()];
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(kinds, [true, true, true]);
        let shared = shared.to_str().unwrap();
        let mut want = vec![
            format!("type=bind,source={shared}/upd.v2,target=/opt/upd,readonly"),
            format!("type=bind,source={shared}/conf.d,target=/opt/conf"),
        ];
        if backend().supports_file_binds() {
            want.push(format!("type=bind,source={shared}/token,target=/opt/token"));
        }
        assert_eq!(opts.unwrap().mounts, want);
    }

    #[test_utils::docker_test]
    fn derived_image_builds_with_local_feature() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let config_dir = std::env::temp_dir().join(format!("devsandbox-local-feat-build-{stamp}"));
        let feat = config_dir.join("features/marker");
        std::fs::create_dir_all(feat.join("lib")).unwrap();
        std::fs::write(
            feat.join("devcontainer-feature.json"),
            r#"{"id": "marker", "name": "Marker", "options": {
                "myopt": {"type": "string", "default": "fallback"},
                "other": {"type": "string", "default": "dflt"}
            },
            "mounts": [{"type": "bind", "source": "${sharedVolumes}/marker", "target": "/opt/m"}],
            "customizations": {"devsandbox": {"updates": [
                {"name": "marker", "mount": "/opt/m", "command": ["/bin/up"], "every": "1d"}
            ]}}}"#,
        )
        .unwrap();
        std::fs::write(feat.join("lib/value.txt"), "nested").unwrap();
        std::fs::write(
            feat.join("install.sh"),
            "#!/bin/sh\nset -e\nmkdir -p /opt\n\
             echo \"myopt=$MYOPT other=$OTHER lib=$(cat lib/value.txt)\" > /opt/marker\n",
        )
        .unwrap();

        let name = format!("localfeat-test-{stamp}");
        let sandbox = ResolvedSandbox {
            name: name.clone(),
            properties: SandboxProperties {
                image: Some("alpine:3.20".into()),
                ..Default::default()
            },
            config_hash: "h".into(),
        };
        let features = BTreeMap::from([(
            "./features/marker".to_string(),
            FeatureOptions::Options(BTreeMap::from([(
                "myopt".to_string(),
                toml::Value::String("chosen".into()),
            )])),
        )]);

        let project = services::project_id(&config_dir).unwrap();
        let result = build_features_image(&config_dir, &project, &sandbox, "alpine:3.20", &features)
            .map_err(|e| format!("{e:#}"))
            .and_then(|tag| {
                let run = crate::test_support::runtime_cmd()
                    .args(["run", "--rm", &tag, "cat", "/opt/marker"])
                    .output()
                    .unwrap();
                let labels = backend().image_labels(&tag);
                let _ = crate::test_support::runtime_cmd().args(["rmi", "-f", &tag]).output();
                let label = labels.map_err(|e| format!("{e:#}"))?.unwrap_or_default();
                let baked = crate::updates::from_label(&label[crate::updates::LABEL]).map_err(|e| format!("{e:#}"))?;
                if baked.len() != 1 || baked[0].source != "${sharedVolumes}/marker" || baked[0].feature != "./features/marker" {
                    return Err(format!("label: {baked:?}"));
                }
                if !run.status.success() {
                    return Err(String::from_utf8_lossy(&run.stderr).into_owned());
                }
                Ok(String::from_utf8_lossy(&run.stdout).trim().to_string())
            });
        let _ = std::fs::remove_dir_all(&config_dir);
        if let Ok(context) = features::build_context_dir(&project, &name) {
            let _ = std::fs::remove_dir_all(context);
        }
        let marker = result.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(marker, "myopt=chosen other=dflt lib=nested");
        Ok(())
    }

    #[test_utils::docker_test]
    fn entrypoint_chain_builds_with_docker() -> Result<(), &'static str> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let ctx = std::env::temp_dir().join(format!("devsandbox-ep-build-{stamp}"));
        std::fs::create_dir_all(&ctx).unwrap();
        let tag = format!("devsandbox-ep-test-{stamp}");
        let build = |dockerfile: &str| {
            let path = ctx.join("Dockerfile");
            std::fs::write(&path, dockerfile).unwrap();
            crate::test_support::runtime_cmd()
                .args(["build", "-q", "-t", &tag, "-f", &path.to_string_lossy(), &ctx.to_string_lossy()])
                .output()
                .unwrap()
        };
        let cleanup = || {
            let _ = std::fs::remove_dir_all(&ctx);
            let _ = crate::test_support::runtime_cmd().args(["rmi", "-f", &tag]).output();
        };

        let base = build(
            "FROM alpine:3.20\n\
RUN printf '#!/bin/sh\\necho feature >> /tmp/log\\nexec \"$@\"\\n' > /usr/local/share/f-init.sh && chmod +x /usr/local/share/f-init.sh\n\
ENTRYPOINT [\"/bin/sh\", \"-c\", \"echo image >> /tmp/log; exec \\\"$@\\\"\", \"image-ep\"]\n",
        );
        if !base.status.success() {
            let stderr = String::from_utf8_lossy(&base.stderr).into_owned();
            cleanup();
            panic!("base build failed: {stderr}");
        }

        let result = (|| -> Result<String, String> {
            let image_entrypoint = crate::runtime::backend()
                .image_entrypoint(&tag)
                .map_err(|e| format!("{e:#}"))?;
            std::fs::write(
                ctx.join(ENTRYPOINT_WRAPPER_FILE),
                entrypoint_wrapper(&[("local/f".into(), "/usr/local/share/f-init.sh".into())]),
            )
            .unwrap();
            let chained = build(&entrypoint_dockerfile(&tag, &image_entrypoint));
            if !chained.status.success() {
                return Err(String::from_utf8_lossy(&chained.stderr).into_owned());
            }
            let run = crate::test_support::runtime_cmd()
                .args(["run", "--rm", &tag, "sh", "-c", "echo cmd >> /tmp/log; cat /tmp/log"])
                .output()
                .unwrap();
            if !run.status.success() {
                return Err(String::from_utf8_lossy(&run.stderr).into_owned());
            }
            Ok(String::from_utf8_lossy(&run.stdout).trim().to_string())
        })();
        cleanup();
        let log = result.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(log, "feature\nimage\ncmd", "log: {log}");
        Ok(())
    }
}
