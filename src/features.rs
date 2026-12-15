//! devcontainer `features` fetch + metadata.
//!
//! A feature is an OCI artifact (e.g. `ghcr.io/devcontainers/features/node:1`):
//! a tar layer holding `devcontainer-feature.json` + `install.sh`. This module
//! parses a feature ref, pulls the artifact from its registry by shelling out to
//! `curl` (like the project's shell-out-to-docker/git approach; no new
//! crates), caches the extraction per user, reads the metadata, and computes an
//! install order from `installsAfter`. Building the derived image lives in the
//! `run` command (`commands/run/image.rs`); this module stops at a [`ResolvedFeature`].
//!
//! A ref starting with `./`, `../` or `/` is instead a local folder with the
//! same layout ([`FeatureSource::Local`]), resolved against the config dir and
//! read in place: no download, no cache.
//!
//! The cache holds `<cache>/<registry>/<path>/<tag>/`, with the feature
//! layer's digest in it ([`DIGEST_FILE`]). A fetch asks the registry for the
//! tag's layer digest and re-pulls when it differs, at most once per
//! [`CHECK_TTL`] per tag across processes (a `.<tag>.checked` stamp beside the
//! entry), so a burst of runs costs one check; an unreachable registry falls
//! back to the cached entry with a warning. The cached digests are what
//! [`oci_features_fingerprint`] feeds the build hash, so a moved tag is drift
//! for every instance built from the old one, without network. An extraction
//! goes to a sibling temp dir renamed into place, so a killed fetch never
//! leaves a half-populated cache, and a concurrent fetch that lost the race
//! keeps the winner's. Small requests are capped by time; blobs use a
//! stall guard (under 1 B/s for 30s) so large layers can finish. A sandbox's
//! build-context dir is recreated on every call so a rebuild starts clean.
//!
//! Install order is a topological sort with an alphabetical (by full ref)
//! tie-break among ready features, for determinism. An `installsAfter` entry
//! is written without a tag and matched against a feature's ref sans tag
//! first, then its bare id (the official CLI matches loosely); an entry not in
//! the requested set is a soft dependency and ignored. Metadata is tolerant of
//! unknown fields and only an option's `default` is acted on. A feature's
//! `mounts` apply at `run`, where a sandbox mount with the same target wins;
//! one `privileged` feature makes the whole container privileged, as in the
//! official CLI. A feature's lifecycle commands run before the sandbox's own of
//! the same hook, in install order (`commands/run/lifecycle.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;

use crate::config::{parse_shorthand, LifecycleCommand, Mount};
use crate::credentials::claim::{self, Claim};
use crate::endpoints::{self, Endpoint};
use crate::updates::{self, Update};

const FEATURE_LAYER_MEDIA_TYPE: &str = "application/vnd.devcontainers.layer.v1+tar";
const MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const CONNECT_TIMEOUT_SECS: &str = "10";
const REQUEST_MAX_TIME_SECS: &str = "60";
const DIGEST_FILE: &str = ".devsandbox-digest";
const CHECK_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureRef {
    pub registry: String,
    pub path: String,
    pub id: String,
    pub tag: String,
}

impl FeatureRef {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if input.is_empty() {
            bail!("empty feature reference");
        }
        if input.starts_with("http://") || input.starts_with("https://") {
            bail!(
                "feature `{input}`: tarball/URL features are not supported; use an OCI ref like `ghcr.io/devcontainers/features/node:1`"
            );
        }
        if is_local(input) || input.starts_with('.') {
            bail!("feature `{input}`: not an OCI reference (local folders start with `./`, `../` or `/`)");
        }
        let (name, tag) = match input.rfind(':') {
            Some(colon) if colon > input.rfind('/').unwrap_or(0) => {
                (&input[..colon], input[colon + 1..].to_string())
            }
            _ => (input, "latest".to_string()),
        };
        if tag.is_empty() {
            bail!("feature `{input}`: empty tag");
        }

        let mut segments = name.splitn(2, '/');
        let registry = segments
            .next()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("feature `{input}`: missing registry host"))?;
        let path = segments.next().unwrap_or("");

        let looks_like_host =
            registry.contains('.') || registry.contains(':') || registry == "localhost";
        if path.is_empty() || !looks_like_host {
            bail!(
                "feature `{input}`: not an OCI reference (expected `<registry>/<path>[:<tag>]`, e.g. `ghcr.io/devcontainers/features/node:1`)"
            );
        }

        let id = path
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .with_context(|| format!("feature `{input}`: empty id"))?
            .to_string();

        Ok(FeatureRef {
            registry: registry.to_string(),
            path: path.to_string(),
            id,
            tag,
        })
    }

    pub fn without_tag(&self) -> String {
        format!("{}/{}", self.registry, self.path)
    }

    pub fn full(&self) -> String {
        format!("{}/{}:{}", self.registry, self.path, self.tag)
    }
}

fn is_local(input: &str) -> bool {
    input.starts_with("./") || input.starts_with("../") || input.starts_with('/')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeatureSource {
    Oci(FeatureRef),
    Local(PathBuf),
}

impl FeatureSource {
    pub fn parse(input: &str) -> Result<Self> {
        let input = input.trim();
        if is_local(input) {
            return Ok(FeatureSource::Local(PathBuf::from(input)));
        }
        FeatureRef::parse(input).map(FeatureSource::Oci)
    }

    pub fn local_dir(&self, config_dir: &Path) -> Option<PathBuf> {
        match self {
            FeatureSource::Local(path) => Some(
                path.components()
                    .filter(|c| *c != std::path::Component::CurDir)
                    .fold(config_dir.to_path_buf(), |dir, c| dir.join(c)),
            ),
            FeatureSource::Oci(_) => None,
        }
    }

    pub fn key(&self) -> String {
        match self {
            FeatureSource::Oci(r) => r.full(),
            FeatureSource::Local(path) => path.display().to_string(),
        }
    }

    pub fn without_tag(&self) -> String {
        match self {
            FeatureSource::Oci(r) => r.without_tag(),
            FeatureSource::Local(path) => path.display().to_string(),
        }
    }
}

pub fn feature_issues(
    config_dir: &Path,
    features: Option<&BTreeMap<String, crate::config::FeatureOptions>>,
) -> Vec<String> {
    let mut issues = Vec::new();
    for (reference, options) in features.into_iter().flatten() {
        if matches!(options, crate::config::FeatureOptions::Enabled(false)) {
            continue;
        }
        let result = FeatureSource::parse(reference).and_then(|source| match &source {
            FeatureSource::Local(_) => resolve(&source, config_dir).map(drop),
            FeatureSource::Oci(_) => Ok(()),
        });
        if let Err(e) = result {
            issues.push(format!("{e:#}"));
        }
    }
    issues
}

pub fn local_features_fingerprint(
    config_dir: &Path,
    features: Option<&BTreeMap<String, crate::config::FeatureOptions>>,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut any = false;
    for (reference, options) in features.into_iter().flatten() {
        if matches!(options, crate::config::FeatureOptions::Enabled(false)) {
            continue;
        }
        let Ok(source) = FeatureSource::parse(reference) else { continue };
        let Some(dir) = source.local_dir(config_dir) else { continue };
        any = true;
        push_local_feature(&mut out, &source.key(), &dir);
    }
    any.then_some(out)
}

fn push_local_feature(out: &mut Vec<u8>, key: &str, dir: &Path) {
    out.extend_from_slice(key.as_bytes());
    out.push(0);
    let mut files = Vec::new();
    if collect_files(dir, Path::new(""), &mut files).is_err() {
        out.extend_from_slice(b"<unreadable>\0");
        return;
    }
    files.sort();
    for rel in files {
        out.extend_from_slice(rel.to_string_lossy().as_bytes());
        out.push(0);
        match std::fs::read(dir.join(&rel)) {
            Ok(bytes) => {
                out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
                out.extend_from_slice(&bytes);
            }
            Err(_) => out.extend_from_slice(b"<unreadable>"),
        }
        out.push(0);
    }
}

pub fn feature_fingerprints(
    config_dir: &Path,
    cache_root: Option<&Path>,
    features: Option<&BTreeMap<String, crate::config::FeatureOptions>>,
) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for (reference, options) in features.into_iter().flatten() {
        if matches!(options, crate::config::FeatureOptions::Enabled(false)) {
            continue;
        }
        let Ok(source) = FeatureSource::parse(reference) else { continue };
        let mut bytes = Vec::new();
        if let Some(dir) = source.local_dir(config_dir) {
            push_local_feature(&mut bytes, &source.key(), &dir);
        } else if let FeatureSource::Oci(r) = &source
            && let Some(digest) = cache_root.and_then(|cache| cached_digest(&cache_dir(r, cache)))
        {
            bytes.extend_from_slice(digest.as_bytes());
        } else {
            continue;
        }
        out.insert(reference.clone(), bytes);
    }
    out
}

pub fn oci_features_fingerprint(
    cache_root: &Path,
    features: Option<&BTreeMap<String, crate::config::FeatureOptions>>,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    for (reference, options) in features.into_iter().flatten() {
        if matches!(options, crate::config::FeatureOptions::Enabled(false)) {
            continue;
        }
        let Ok(FeatureSource::Oci(r)) = FeatureSource::parse(reference) else { continue };
        let Some(digest) = cached_digest(&cache_dir(&r, cache_root)) else { continue };
        out.extend_from_slice(r.full().as_bytes());
        out.push(0);
        out.extend_from_slice(digest.as_bytes());
        out.push(0);
    }
    (!out.is_empty()).then_some(out)
}

pub fn refresh_oci(features: Option<&BTreeMap<String, crate::config::FeatureOptions>>) {
    for (reference, options) in features.into_iter().flatten() {
        if matches!(options, crate::config::FeatureOptions::Enabled(false)) {
            continue;
        }
        if let Ok(FeatureSource::Oci(r)) = FeatureSource::parse(reference)
            && let Err(e) = fetch(&r)
        {
            crate::commands::run::notes::warn(format_args!("{e:#}"));
        }
    }
}

fn collect_files(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let child = rel.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            collect_files(root, &child, out)?;
        } else {
            out.push(child);
        }
    }
    Ok(())
}

pub fn cache_root() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine user cache dir ($XDG_CACHE_HOME or $HOME)")?;
    Ok(base.join("devsandbox/features"))
}

pub fn build_context_dir(project: &str, sandbox: &str) -> Result<PathBuf> {
    let dir = cache_root()?.join(build_context_name(project, sandbox));
    if dir.exists() {
        std::fs::remove_dir_all(&dir)
            .with_context(|| format!("cannot clear {}", dir.display()))?;
    }
    std::fs::create_dir_all(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
    Ok(dir)
}

pub fn build_context_name(project: &str, sandbox: &str) -> String {
    format!("build-{project}-{sandbox}")
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureMetadata {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub options: BTreeMap<String, FeatureOption>,
    #[serde(default)]
    pub container_env: BTreeMap<String, String>,
    #[serde(default)]
    pub installs_after: Vec<String>,
    #[serde(default)]
    pub entrypoint: Option<String>,
    #[serde(default)]
    pub mounts: Vec<Mount>,
    #[serde(default)]
    pub privileged: Option<bool>,
    #[serde(default)]
    pub on_create_command: Option<LifecycleCommand>,
    #[serde(default)]
    pub update_content_command: Option<LifecycleCommand>,
    #[serde(default)]
    pub post_create_command: Option<LifecycleCommand>,
    #[serde(default)]
    pub post_start_command: Option<LifecycleCommand>,
    #[serde(default)]
    pub post_attach_command: Option<LifecycleCommand>,
    #[serde(default, rename = "documentationURL")]
    pub documentation_url: Option<String>,
    #[serde(default)]
    customizations: Option<serde_json::Value>,
    #[serde(skip)]
    pub credentials: Vec<Claim>,
    #[serde(skip)]
    pub updates: Vec<Update>,
    #[serde(skip)]
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureOption {
    #[serde(default)]
    pub default: Option<serde_json::Value>,
}

impl FeatureMetadata {
    fn parse(json: &str) -> Result<Self> {
        let mut md: Self = serde_json::from_str(json).context("invalid devcontainer-feature.json")?;
        let feature = md.id.clone().unwrap_or_else(|| "(no id)".to_string());
        let customizations = md.customizations.take();
        md.credentials = claim::from_customizations(&feature, customizations.as_ref())?;
        md.updates = updates::from_customizations(&feature, customizations.as_ref(), &md.mounts)?;
        md.endpoints = endpoints::from_customizations(&feature, customizations.as_ref())?;
        readonly_mounts(&feature, customizations.as_ref(), &mut md.mounts)?;
        Ok(md)
    }

    fn read(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&contents).with_context(|| format!("in {}", path.display()))
    }
}

fn readonly_mounts(feature: &str, customizations: Option<&serde_json::Value>, mounts: &mut [Mount]) -> Result<()> {
    let field = "`customizations.devsandbox.readonlyMounts`";
    let listed = match customizations.and_then(|c| c.pointer("/devsandbox/readonlyMounts")) {
        None | Some(serde_json::Value::Null) => return Ok(()),
        Some(listed) => listed,
    };
    let targets: Option<Vec<&str>> = listed.as_array().and_then(|l| l.iter().map(serde_json::Value::as_str).collect());
    let Some(targets) = targets else {
        bail!("feature `{feature}`: {field} must be a list of mount targets");
    };
    for (i, target) in targets.iter().enumerate() {
        if targets[..i].contains(target) {
            bail!("feature `{feature}`: {field}: `{}` is listed twice", target.escape_debug());
        }
        let mut found = false;
        for mount in mounts.iter_mut() {
            let own = match mount {
                Mount::Shorthand(s) => parse_shorthand(s).is_ok_and(|(_, _, t, _)| t == *target),
                Mount::Object(o) => o.target == *target,
            };
            if !own {
                continue;
            }
            found = true;
            match mount {
                Mount::Shorthand(s) => s.push_str(",readonly"),
                Mount::Object(o) => o.readonly = Some(true),
            }
        }
        if !found {
            bail!("feature `{feature}`: {field}: `{}` isn't the target of one of the feature's `mounts`", target.escape_debug());
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ResolvedFeature {
    pub source: FeatureSource,
    pub dir: PathBuf,
    pub metadata: FeatureMetadata,
}

impl ResolvedFeature {
    pub fn key(&self) -> String {
        self.source.key()
    }

    pub fn without_tag(&self) -> String {
        self.source.without_tag()
    }

    pub fn id(&self) -> String {
        match &self.source {
            FeatureSource::Oci(r) => r.id.clone(),
            FeatureSource::Local(path) => self.metadata.id.clone().unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "feature".to_string())
            }),
        }
    }
}

pub fn resolve(source: &FeatureSource, config_dir: &Path) -> Result<ResolvedFeature> {
    resolve_with(source, config_dir, fetch)
}

pub fn resolve_cached(source: &FeatureSource, config_dir: &Path) -> Result<ResolvedFeature> {
    resolve_with(source, config_dir, |reference| cached_in(reference, &cache_root()?))
}

fn resolve_with(
    source: &FeatureSource,
    config_dir: &Path,
    oci: impl FnOnce(&FeatureRef) -> Result<ResolvedFeature>,
) -> Result<ResolvedFeature> {
    match source {
        FeatureSource::Oci(reference) => oci(reference),
        FeatureSource::Local(path) => {
            let dir = source.local_dir(config_dir).expect("local source");
            let shown = path.display();
            if !dir.is_dir() {
                bail!("feature `{shown}`: folder {} not found", dir.display());
            }
            let metadata_path = dir.join("devcontainer-feature.json");
            if !metadata_path.is_file() {
                bail!("feature `{shown}`: no devcontainer-feature.json in {}", dir.display());
            }
            let metadata = FeatureMetadata::read(&metadata_path)
                .with_context(|| format!("feature `{shown}`"))?;
            Ok(ResolvedFeature { source: source.clone(), dir, metadata })
        }
    }
}

pub fn fetch(reference: &FeatureRef) -> Result<ResolvedFeature> {
    fetch_into(reference, &cache_root()?)
}

fn cache_dir(reference: &FeatureRef, cache_root: &Path) -> PathBuf {
    cache_root.join(&reference.registry).join(&reference.path).join(&reference.tag)
}

pub fn fetch_into(reference: &FeatureRef, cache_root: &Path) -> Result<ResolvedFeature> {
    refresh(reference, cache_root, SystemTime::now(), check_registry, download_layer)?;
    cached_in(reference, cache_root)
}

struct Remote {
    digest: String,
    token: Option<String>,
}

fn refresh(
    reference: &FeatureRef,
    cache_root: &Path,
    now: SystemTime,
    check: impl FnOnce(&FeatureRef) -> Result<Remote>,
    download: impl FnOnce(&FeatureRef, &Remote, &Path) -> Result<()>,
) -> Result<()> {
    let dir = cache_dir(reference, cache_root);
    let cached = dir.join("devcontainer-feature.json").exists();
    let stamp = checked_stamp(reference, cache_root);
    if cached && checked_within(&stamp, now) {
        return Ok(());
    }
    let remote = match check(reference) {
        Ok(remote) => remote,
        Err(e) if cached => {
            crate::commands::run::notes::warn(format_args!(
                "feature `{}`: cannot check for a newer version, using the cached one: {e:#}",
                reference.full()
            ));
            return Ok(());
        }
        Err(e) => return Err(e).with_context(|| format!("fetching feature `{}`", reference.full())),
    };
    if !cached || cached_digest(&dir).as_deref() != Some(remote.digest.as_str()) {
        download_and_extract(reference, &remote, &dir, download)
            .with_context(|| format!("fetching feature `{}`", reference.full()))?;
    }
    let secs = now.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let _ = std::fs::write(&stamp, secs.to_string());
    Ok(())
}

fn checked_stamp(reference: &FeatureRef, cache_root: &Path) -> PathBuf {
    cache_root.join(&reference.registry).join(&reference.path).join(format!(".{}.checked", reference.tag))
}

fn checked_within(stamp: &Path, now: SystemTime) -> bool {
    let Some(at) = std::fs::read_to_string(stamp).ok().and_then(|s| s.trim().parse::<u64>().ok()) else {
        return false;
    };
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(at);
    now.duration_since(at).is_ok_and(|age| age < CHECK_TTL)
}

fn cached_digest(dir: &Path) -> Option<String> {
    let digest = std::fs::read_to_string(dir.join(DIGEST_FILE)).ok()?;
    Some(digest.trim().to_string()).filter(|d| !d.is_empty())
}

fn check_registry(reference: &FeatureRef) -> Result<Remote> {
    let token = fetch_token(reference)?;
    let manifest = fetch_manifest(reference, token.as_deref())?;
    let digest = feature_layer_digest(&manifest)
        .with_context(|| format!("feature `{}`: no feature layer in manifest", reference.full()))?;
    Ok(Remote { digest, token })
}

fn download_layer(reference: &FeatureRef, remote: &Remote, into: &Path) -> Result<()> {
    let tar = into.with_extension("tar");
    let result = download_blob(reference, &remote.digest, remote.token.as_deref(), &tar).and_then(|()| {
        run_checked(Command::new("tar").arg("-xf").arg(&tar).arg("-C").arg(into), "tar")?;
        Ok(())
    });
    let _ = std::fs::remove_file(&tar);
    result
}

fn cached_in(reference: &FeatureRef, cache_root: &Path) -> Result<ResolvedFeature> {
    let dir = cache_dir(reference, cache_root);
    let metadata_path = dir.join("devcontainer-feature.json");
    if !metadata_path.exists() {
        bail!("feature `{}`: not in the feature cache ({})", reference.full(), dir.display());
    }
    let metadata = FeatureMetadata::read(&metadata_path)?;
    Ok(ResolvedFeature {
        source: FeatureSource::Oci(reference.clone()),
        dir,
        metadata,
    })
}

fn download_and_extract(
    reference: &FeatureRef,
    remote: &Remote,
    dir: &Path,
    download: impl FnOnce(&FeatureRef, &Remote, &Path) -> Result<()>,
) -> Result<()> {
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow!("invalid cache dir {}", dir.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("cannot create {}", parent.display()))?;

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_dir = parent.join(format!(".{}-{}.tmp", reference.tag, stamp));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)
        .with_context(|| format!("cannot create {}", tmp_dir.display()))?;

    let result = download(reference, remote, &tmp_dir).and_then(|()| {
        std::fs::write(tmp_dir.join(DIGEST_FILE), &remote.digest)
            .with_context(|| format!("cannot write {}", tmp_dir.join(DIGEST_FILE).display()))
    });
    if let Err(e) = result {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }
    publish_extracted(&tmp_dir, dir)
}

fn publish_extracted(tmp_dir: &Path, dir: &Path) -> Result<()> {
    let old = tmp_dir.with_extension("old");
    match std::fs::rename(dir, &old) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let _ = std::fs::remove_dir_all(tmp_dir);
            return Err(e).with_context(|| format!("cannot replace cache dir {}", dir.display()));
        }
    }
    let published = std::fs::rename(tmp_dir, dir);
    let _ = std::fs::remove_dir_all(&old);
    if let Err(e) = published {
        let _ = std::fs::remove_dir_all(tmp_dir);
        if !dir.exists() {
            return Err(e).with_context(|| format!("cannot publish cache dir {}", dir.display()));
        }
    }
    Ok(())
}

fn fetch_token(reference: &FeatureRef) -> Result<Option<String>> {
    let manifest_url = format!(
        "https://{}/v2/{}/manifests/{}",
        reference.registry, reference.path, reference.tag
    );
    let headers = curl_headers(&[
        "-H",
        &format!("Accept: {MANIFEST_MEDIA_TYPE}"),
        &manifest_url,
    ])?;
    let (status, header_lines) = split_status(&headers);
    if status != 401 {
        return Ok(None);
    }
    let challenge = header_lines
        .iter()
        .find_map(|l| l.strip_prefix_ci("www-authenticate:"))
        .map(str::trim)
        .with_context(|| {
            format!("feature `{}`: 401 without a WWW-Authenticate challenge", reference.full())
        })?;
    let challenge = parse_bearer_challenge(challenge, &reference.path)?;
    let token_url = format!(
        "{}?service={}&scope={}",
        challenge.realm,
        urlencode(&challenge.service),
        urlencode(&challenge.scope),
    );
    let body = curl_body(&[&token_url])?;
    let json: serde_json::Value =
        serde_json::from_str(&body).context("token endpoint returned invalid JSON")?;
    let token = json
        .get("token")
        .or_else(|| json.get("access_token"))
        .and_then(|v| v.as_str())
        .with_context(|| format!("feature `{}`: token endpoint had no token", reference.full()))?;
    Ok(Some(token.to_string()))
}

fn fetch_manifest(reference: &FeatureRef, token: Option<&str>) -> Result<serde_json::Value> {
    let url = format!(
        "https://{}/v2/{}/manifests/{}",
        reference.registry, reference.path, reference.tag
    );
    let mut args: Vec<String> = vec!["-H".into(), format!("Accept: {MANIFEST_MEDIA_TYPE}")];
    if let Some(token) = token {
        args.push("-H".into());
        args.push(format!("Authorization: Bearer {token}"));
    }
    args.push(url);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let body = curl_body(&refs)?;
    serde_json::from_str(&body).context("registry returned an invalid manifest")
}

fn download_blob(
    reference: &FeatureRef,
    digest: &str,
    token: Option<&str>,
    out: &Path,
) -> Result<()> {
    let url = format!(
        "https://{}/v2/{}/blobs/{}",
        reference.registry, reference.path, digest
    );
    let mut cmd = Command::new("curl");
    cmd.arg("-fsSL");
    cmd.arg("--connect-timeout").arg(CONNECT_TIMEOUT_SECS);
    cmd.arg("--speed-limit").arg("1").arg("--speed-time").arg("30");
    if let Some(token) = token {
        cmd.arg("-H").arg(format!("Authorization: Bearer {token}"));
    }
    cmd.arg("-o").arg(out).arg(&url);
    run_checked(&mut cmd, "curl")?;
    Ok(())
}

fn feature_layer_digest(manifest: &serde_json::Value) -> Option<String> {
    manifest
        .get("layers")?
        .as_array()?
        .iter()
        .find(|layer| {
            layer.get("mediaType").and_then(|v| v.as_str()) == Some(FEATURE_LAYER_MEDIA_TYPE)
        })
        .and_then(|layer| layer.get("digest"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

#[derive(Debug, PartialEq, Eq)]
struct BearerChallenge {
    realm: String,
    service: String,
    scope: String,
}

fn parse_bearer_challenge(value: &str, path: &str) -> Result<BearerChallenge> {
    let params = value
        .strip_prefix("Bearer ")
        .or_else(|| value.strip_prefix("bearer "))
        .with_context(|| format!("unsupported auth challenge: {value}"))?;

    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for part in split_challenge_params(params) {
        if let Some((k, v)) = part.split_once('=') {
            let v = v.trim().trim_matches('"');
            map.insert(k.trim().to_ascii_lowercase(), v.to_string());
        }
    }

    let realm = map
        .get("realm")
        .cloned()
        .with_context(|| format!("auth challenge missing realm: {value}"))?;
    let service = map.get("service").cloned().unwrap_or_default();
    let scope = map
        .get("scope")
        .cloned()
        .unwrap_or_else(|| format!("repository:{path}:pull"));
    Ok(BearerChallenge {
        realm,
        service,
        scope,
    })
}

fn split_challenge_params(params: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    for c in params.chars() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                cur.push(c);
            }
            ',' if !in_quotes => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn curl_headers(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-sS").arg("-D").arg("-").arg("-o").arg("/dev/null");
    cmd.arg("--connect-timeout").arg(CONNECT_TIMEOUT_SECS);
    cmd.arg("--max-time").arg(REQUEST_MAX_TIME_SECS);
    cmd.args(args);
    capture_stdout(&mut cmd, "curl")
}

fn curl_body(args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("curl");
    cmd.arg("-fsSL");
    cmd.arg("--connect-timeout").arg(CONNECT_TIMEOUT_SECS);
    cmd.arg("--max-time").arg(REQUEST_MAX_TIME_SECS);
    cmd.args(args);
    capture_stdout(&mut cmd, "curl")
}

fn capture_stdout(cmd: &mut Command, name: &str) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run {name} (is it installed?)"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!(
            "{name} exited with status {}: {}",
            out.status.code().unwrap_or(1),
            stderr.lines().next().unwrap_or("non-zero exit").trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn run_checked(cmd: &mut Command, name: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {name} (is it installed?)"))?;
    if !status.success() {
        bail!("{name} exited with status {}", status.code().unwrap_or(1));
    }
    Ok(())
}

fn split_status(headers: &str) -> (u16, Vec<&str>) {
    let mut status = 0u16;
    let mut lines = Vec::new();
    for line in headers.lines() {
        let line = line.trim_end();
        if let Some(rest) = line.strip_prefix("HTTP/")
            && let Some(code) = rest.split_whitespace().nth(1).and_then(|c| c.parse().ok())
        {
            status = code;
            lines.clear();
            continue;
        }
        if !line.is_empty() {
            lines.push(line);
        }
    }
    (status, lines)
}

trait StripPrefixCi {
    fn strip_prefix_ci(&self, prefix: &str) -> Option<&str>;
}

impl StripPrefixCi for &str {
    fn strip_prefix_ci(&self, prefix: &str) -> Option<&str> {
        let head = self.as_bytes().get(..prefix.len())?;
        if head.eq_ignore_ascii_case(prefix.as_bytes()) {
            Some(&self[prefix.len()..])
        } else {
            None
        }
    }
}

pub fn install_order(features: Vec<ResolvedFeature>) -> Result<Vec<ResolvedFeature>> {
    let keys: Vec<String> = features.iter().map(ResolvedFeature::key).collect();
    let mut by_sans_tag: BTreeMap<String, String> = BTreeMap::new();
    let mut by_id: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for f in &features {
        by_sans_tag.insert(f.without_tag(), f.key());
        by_id.entry(f.id()).or_default().push(f.key());
    }

    let mut deps: BTreeMap<String, BTreeSet<String>> = keys
        .iter()
        .map(|k| (k.clone(), BTreeSet::new()))
        .collect();
    for f in &features {
        let key = f.key();
        for entry in &f.metadata.installs_after {
            let entry = entry.trim();
            if let Some(dep) = by_sans_tag.get(entry) {
                if *dep != key {
                    deps.get_mut(&key).unwrap().insert(dep.clone());
                }
            } else if let Some(dep_keys) = by_id.get(entry) {
                for dep in dep_keys {
                    if *dep != key {
                        deps.get_mut(&key).unwrap().insert(dep.clone());
                    }
                }
            }
        }
    }

    let mut features_by_key: BTreeMap<String, ResolvedFeature> =
        features.into_iter().map(|f| (f.key(), f)).collect();

    let mut ordered = Vec::with_capacity(keys.len());
    let mut placed: BTreeSet<String> = BTreeSet::new();
    while placed.len() < keys.len() {
        let ready: Vec<String> = deps
            .iter()
            .filter(|(k, _)| !placed.contains(*k))
            .filter(|(_, d)| d.iter().all(|dep| placed.contains(dep)))
            .map(|(k, _)| k.clone())
            .collect();
        if ready.is_empty() {
            let cycle: Vec<String> = keys.iter().filter(|k| !placed.contains(*k)).cloned().collect();
            bail!("cyclic feature `installsAfter`: {}", cycle.join(", "));
        }
        for key in ready {
            ordered.push(features_by_key.remove(&key).unwrap());
            placed.insert(key);
        }
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feature(reference: &str, installs_after: &[&str]) -> ResolvedFeature {
        let source = FeatureSource::parse(reference).unwrap();
        let mut metadata = FeatureMetadata::default();
        if let FeatureSource::Oci(r) = &source {
            metadata.id = Some(r.id.clone());
        }
        metadata.installs_after = installs_after.iter().map(|s| s.to_string()).collect();
        ResolvedFeature {
            source,
            dir: PathBuf::new(),
            metadata,
        }
    }

    #[test]
    fn parse_full_ref_with_tag() {
        let r = FeatureRef::parse("ghcr.io/devcontainers/features/node:1").unwrap();
        assert_eq!(r.registry, "ghcr.io");
        assert_eq!(r.path, "devcontainers/features/node");
        assert_eq!(r.id, "node");
        assert_eq!(r.tag, "1");
        assert_eq!(r.without_tag(), "ghcr.io/devcontainers/features/node");
        assert_eq!(r.full(), "ghcr.io/devcontainers/features/node:1");
    }

    #[test]
    fn parse_defaults_tag_to_latest() {
        let r = FeatureRef::parse("ghcr.io/devcontainers/features/go").unwrap();
        assert_eq!(r.tag, "latest");
        assert_eq!(r.id, "go");
    }

    #[test]
    fn parse_registry_with_port() {
        let r = FeatureRef::parse("localhost:5000/team/feat:2").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.path, "team/feat");
        assert_eq!(r.id, "feat");
        assert_eq!(r.tag, "2");
    }

    #[test]
    fn parse_registry_port_colon_is_not_a_tag_so_tag_defaults_to_latest() {
        let r = FeatureRef::parse("localhost:5000/team/feat").unwrap();
        assert_eq!(r.registry, "localhost:5000");
        assert_eq!(r.path, "team/feat");
        assert_eq!(r.tag, "latest");
    }

    #[test]
    fn oci_parse_rejects_local_paths() {
        for input in ["./x", "../x", "/abs/x"] {
            let err = FeatureRef::parse(input).unwrap_err().to_string();
            assert!(err.contains("not an OCI reference"), "{input}: {err}");
        }
    }

    #[test]
    fn source_parse_local_forms() {
        for input in ["./x", "../x/y", "/abs/x"] {
            assert_eq!(
                FeatureSource::parse(input).unwrap(),
                FeatureSource::Local(PathBuf::from(input)),
                "{input}"
            );
        }
        let local = FeatureSource::parse("./features/toolkit").unwrap();
        assert_eq!(local.key(), "./features/toolkit");
        assert_eq!(local.without_tag(), "./features/toolkit");
    }

    #[test]
    fn source_parse_oci_unchanged_and_urls_and_dotfile_names_error() {
        let source = FeatureSource::parse("ghcr.io/devcontainers/features/node:1").unwrap();
        assert_eq!(
            source,
            FeatureSource::Oci(FeatureRef::parse("ghcr.io/devcontainers/features/node:1").unwrap())
        );
        assert_eq!(source.key(), "ghcr.io/devcontainers/features/node:1");
        assert_eq!(source.local_dir(Path::new("/cfg")), None);
        let err = FeatureSource::parse("https://example.com/f.tgz").unwrap_err().to_string();
        assert!(err.contains("tarball"), "{err}");
        assert!(FeatureSource::parse(".x").is_err());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devsandbox-local-feat-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_feature(dir: &Path, json: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("devcontainer-feature.json"), json).unwrap();
        std::fs::write(dir.join("install.sh"), "#!/bin/sh\necho hi\n").unwrap();
    }

    #[test]
    fn local_resolves_against_config_dir_not_cwd_and_orders_by_its_installs_after() {
        let root = temp_dir("resolve");
        let config_dir = root.join("cfg");
        write_feature(&config_dir.join("features/toolkit"), r#"{"id": "toolkit", "installsAfter": ["common-utils"]}"#);
        write_feature(&root.join("shared/extra"), r#"{"name": "Extra"}"#);

        let toolkit = FeatureSource::parse("./features/toolkit").unwrap();
        assert!(!Path::new("./features/toolkit").exists());
        let resolved = resolve(&toolkit, &config_dir).unwrap();
        assert_eq!(resolved.dir, config_dir.join("./features/toolkit"));
        assert_eq!(resolved.metadata.id.as_deref(), Some("toolkit"));
        assert_eq!(resolved.id(), "toolkit");
        assert_eq!(resolved.key(), "./features/toolkit");

        let extra = resolve(&FeatureSource::parse("../shared/extra").unwrap(), &config_dir).unwrap();
        assert_eq!(extra.id(), "extra");

        let abs = format!("{}", root.join("shared/extra").display());
        let abs = resolve(&FeatureSource::parse(&abs).unwrap(), Path::new("/elsewhere")).unwrap();
        assert_eq!(abs.metadata.name.as_deref(), Some("Extra"));

        let ordered = install_order(vec![
            resolved,
            feature("ghcr.io/devcontainers/features/common-utils:2", &[]),
        ])
        .unwrap();
        let ids: Vec<_> = ordered.iter().map(ResolvedFeature::id).collect();
        assert_eq!(ids, ["common-utils", "toolkit"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn feature_issues_flag_missing_folder_and_metadata_but_not_disabled_features() {
        use crate::config::FeatureOptions;
        let root = temp_dir("issues");
        std::fs::create_dir_all(root.join("features/empty")).unwrap();
        write_feature(&root.join("features/ok"), r#"{"id": "ok"}"#);
        let features = BTreeMap::from([
            ("./features/ok".to_string(), FeatureOptions::Enabled(true)),
            ("./features/nope".to_string(), FeatureOptions::Enabled(true)),
            ("./features/empty".to_string(), FeatureOptions::Enabled(true)),
            ("./features/off".to_string(), FeatureOptions::Enabled(false)),
            ("ghcr.io/devcontainers/features/node:1".to_string(), FeatureOptions::Enabled(true)),
        ]);
        let issues = feature_issues(&root, Some(&features));
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].contains("`./features/empty`: no devcontainer-feature.json"), "{issues:?}");
        assert!(issues[1].contains("`./features/nope`: folder") && issues[1].contains("not found"), "{issues:?}");
        assert!(feature_issues(&root, None).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_fingerprint_tracks_folder_contents_only_and_is_none_without_local_features_so_oci_only_keep_their_hash() {
        use crate::config::FeatureOptions;
        let root = temp_dir("hash");
        write_feature(&root.join("features/toolkit"), r#"{"id": "toolkit"}"#);
        let mut features = BTreeMap::from([(
            "./features/toolkit".to_string(),
            FeatureOptions::Enabled(true),
        )]);
        let first = local_features_fingerprint(&root, Some(&features)).unwrap();
        assert_eq!(Some(&first), local_features_fingerprint(&root, Some(&features)).as_ref());

        features.insert("./features/toolkit".into(), FeatureOptions::Version("2".into()));
        features.insert("ghcr.io/devcontainers/features/node:1".into(), FeatureOptions::Enabled(true));
        assert_eq!(Some(&first), local_features_fingerprint(&root, Some(&features)).as_ref());
        std::fs::write(root.join("devsandboxes.toml"), "x").unwrap();
        assert_eq!(Some(&first), local_features_fingerprint(&root, Some(&features)).as_ref());

        std::fs::write(root.join("features/toolkit/install.sh"), "#!/bin/sh\necho changed\n").unwrap();
        let edited = local_features_fingerprint(&root, Some(&features)).unwrap();
        assert_ne!(first, edited);
        std::fs::create_dir_all(root.join("features/toolkit/lib")).unwrap();
        std::fs::write(root.join("features/toolkit/lib/x.sh"), "").unwrap();
        assert_ne!(edited, local_features_fingerprint(&root, Some(&features)).unwrap());

        let oci = BTreeMap::from([(
            "ghcr.io/devcontainers/features/node:1".to_string(),
            FeatureOptions::Enabled(true),
        )]);
        assert_eq!(local_features_fingerprint(&root, Some(&oci)), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_rejects_single_segment() {
        for input in ["node", "just-a-name"] {
            assert!(FeatureRef::parse(input).is_err(), "{input} should be rejected");
        }
    }

    #[test]
    fn parse_rejects_url_forms() {
        for input in [
            "https://example.com/feature.tgz",
            "http://example.com/feature.tar",
        ] {
            let err = FeatureRef::parse(input).unwrap_err().to_string();
            assert!(err.contains("tarball") || err.contains("URL"), "{input}: {err}");
        }
    }

    #[test]
    fn parse_rejects_a_first_segment_without_dot_or_colon_that_is_not_localhost() {
        let err = FeatureRef::parse("myorg/feature:1").unwrap_err().to_string();
        assert!(err.contains("not an OCI reference"), "{err}");
    }

    #[test]
    fn install_order_soft_dep() {
        let feats = vec![
            feature("ghcr.io/devcontainers/features/node:1", &[
                "ghcr.io/devcontainers/features/common-utils",
            ]),
            feature("ghcr.io/devcontainers/features/common-utils:2", &[]),
        ];
        let ordered = install_order(feats).unwrap();
        let ids: Vec<_> = ordered.iter().map(ResolvedFeature::id).collect();
        assert_eq!(ids, ["common-utils", "node"]);
    }

    #[test]
    fn install_order_matches_installs_after_by_bare_id() {
        let feats = vec![
            feature("ghcr.io/devcontainers/features/node:1", &["common-utils"]),
            feature("ghcr.io/devcontainers/features/common-utils:2", &[]),
        ];
        let ordered = install_order(feats).unwrap();
        let ids: Vec<_> = ordered.iter().map(ResolvedFeature::id).collect();
        assert_eq!(ids, ["common-utils", "node"]);
    }

    #[test]
    fn install_order_alphabetical_tie_break() {
        let feats = vec![
            feature("ghcr.io/devcontainers/features/node:1", &[]),
            feature("ghcr.io/devcontainers/features/zsh:1", &[]),
            feature("ghcr.io/devcontainers/features/git:1", &[]),
        ];
        let ordered = install_order(feats).unwrap();
        let ids: Vec<_> = ordered.iter().map(ResolvedFeature::id).collect();
        assert_eq!(ids, ["git", "node", "zsh"]);
    }

    #[test]
    fn install_order_absent_dep_is_ignored() {
        let feats = vec![feature(
            "ghcr.io/devcontainers/features/node:1",
            &["ghcr.io/devcontainers/features/common-utils"],
        )];
        let ordered = install_order(feats).unwrap();
        assert_eq!(ordered.len(), 1);
        assert_eq!(ordered[0].id(), "node");
    }

    #[test]
    fn install_order_cycle_errors() {
        let feats = vec![
            feature("ghcr.io/x/a:1", &["ghcr.io/x/b"]),
            feature("ghcr.io/x/b:1", &["ghcr.io/x/a"]),
        ];
        let err = install_order(feats).unwrap_err().to_string();
        assert!(err.contains("cyclic"), "{err}");
        assert!(err.contains("ghcr.io/x/a:1") && err.contains("ghcr.io/x/b:1"), "{err}");
    }

    #[test]
    fn metadata_deserializes_a_go_feature_with_unknown_fields_and_camel_case_renames() {
        let json = r#"{
            "id": "go",
            "version": "1.3.2",
            "name": "Go",
            "documentationURL": "https://github.com/devcontainers/features/tree/main/src/go",
            "options": {
                "version": {
                    "type": "string",
                    "proposals": ["latest", "none", "1.22"],
                    "default": "latest",
                    "description": "Select or enter a Go version to install"
                }
            },
            "containerEnv": {
                "GOROOT": "/usr/local/go",
                "PATH": "/usr/local/go/bin:${PATH}"
            },
            "installsAfter": [
                "ghcr.io/devcontainers/features/common-utils"
            ],
            "entrypoint": "/usr/local/share/go-init.sh",
            "someFutureUnknownField": {"nested": true}
        }"#;
        let md = FeatureMetadata::parse(json).unwrap();
        assert_eq!(md.id.as_deref(), Some("go"));
        assert_eq!(md.version.as_deref(), Some("1.3.2"));
        assert_eq!(md.name.as_deref(), Some("Go"));
        assert_eq!(
            md.documentation_url.as_deref(),
            Some("https://github.com/devcontainers/features/tree/main/src/go")
        );
        assert_eq!(
            md.options["version"].default.as_ref().and_then(|v| v.as_str()),
            Some("latest")
        );
        assert_eq!(md.container_env["GOROOT"], "/usr/local/go");
        assert_eq!(md.container_env["PATH"], "/usr/local/go/bin:${PATH}");
        assert_eq!(
            md.installs_after,
            vec!["ghcr.io/devcontainers/features/common-utils".to_string()]
        );
        assert_eq!(md.entrypoint.as_deref(), Some("/usr/local/share/go-init.sh"));
    }

    #[test]
    fn metadata_parses_the_object_form_of_mounts() {
        let json = r#"{
            "id": "docker-outside-of-docker",
            "mounts": [
                {"source": "/var/run/docker.sock", "target": "/var/run/docker-host.sock", "type": "bind"}
            ]
        }"#;
        let md = FeatureMetadata::parse(json).unwrap();
        assert_eq!(md.mounts.len(), 1);
        let ctx = crate::config::MountContext {
            config_dir: "/cfg",
            workspace_folder: "/w",
            workspace_folder_basename: "w",
            shared_volumes: "/cfg/shared-volumes",
            instance: "i",
            container_env: None,
        };
        let resolved = md.mounts[0].resolve(&ctx).unwrap();
        assert_eq!(resolved.kind, "bind");
        assert_eq!(resolved.source.as_deref(), Some("/var/run/docker.sock"));
        assert_eq!(resolved.target, "/var/run/docker-host.sock");
    }

    #[test]
    fn metadata_reads_credential_claims() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/sentry");
        let md = FeatureMetadata::read(&dir.join("devcontainer-feature.json")).unwrap();
        assert_eq!(md.credentials.len(), 1);
        assert_eq!(md.credentials[0].kind, "sentry");
        assert!(md.customizations.is_none());

        let md = FeatureMetadata::parse(r#"{"id": "node", "customizations": {"vscode": {}}}"#).unwrap();
        assert!(md.credentials.is_empty());

        let bad = r#"{"id": "x", "customizations": {"devsandbox": {"credentials": {"sentry": {"mode": "base-url"}}}}}"#;
        let e = format!("{:#}", FeatureMetadata::parse(bad).unwrap_err());
        assert!(e.contains("feature `x`: credential `sentry`: `upstreams` is required"), "{e}");
    }

    #[test]
    fn metadata_reads_updates() {
        let json = r#"{
            "id": "gh",
            "mounts": [{"type": "bind", "source": "${sharedVolumes}/gh-bin", "target": "/var/lib/gh/bin"}],
            "customizations": {"devsandbox": {"updates": [
                {"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/usr/local/lib/gh/gh-update"]}
            ]}}
        }"#;
        let md = FeatureMetadata::parse(json).unwrap();
        assert_eq!(md.updates.len(), 1);
        assert_eq!(md.updates[0].name, "gh");
        assert!(md.credentials.is_empty());

        let bad = r#"{"id": "gh", "customizations": {"devsandbox": {"updates": [
            {"name": "gh", "mount": "/var/lib/gh/bin", "command": ["/x"]}
        ]}}}"#;
        let e = format!("{:#}", FeatureMetadata::parse(bad).unwrap_err());
        assert!(e.contains("feature `gh`: update `gh`: `mount`"), "{e}");
    }

    #[test]
    fn metadata_reads_endpoints() {
        let json = r#"{"id": "zidane", "customizations": {"devsandbox": {"endpoints": {
            "zidane": {"socket": "/run/zidane/agent.sock"},
            "codex": {"socket": "/run/codex.sock", "caller": "none"}
        }}}}"#;
        let md = FeatureMetadata::parse(json).unwrap();
        assert_eq!(md.endpoints.len(), 2);
        assert_eq!((md.endpoints[0].name.as_str(), md.endpoints[0].caller), ("codex", endpoints::CallerLine::None));
        assert_eq!(
            (md.endpoints[1].name.as_str(), &md.endpoints[1].via),
            ("zidane", &endpoints::Via::Socket("/run/zidane/agent.sock".into()))
        );
        assert_eq!(md.endpoints[1].caller, endpoints::CallerLine::Line);
        assert!(FeatureMetadata::parse(r#"{"id": "node"}"#).unwrap().endpoints.is_empty());

        let bad = r#"{"id": "zidane", "customizations": {"devsandbox": {"endpoints": {"z": {"socket": "z.sock"}}}}}"#;
        let e = format!("{:#}", FeatureMetadata::parse(bad).unwrap_err());
        assert!(e.contains("feature `zidane`: endpoint `z`: `socket`"), "{e}");
        let bad = r#"{"id": "zidane", "customizations": {"devsandbox": {"endpoints": {"z": {"socket": "/z.sock", "caller": 1}}}}}"#;
        let e = format!("{:#}", FeatureMetadata::parse(bad).unwrap_err());
        assert!(e.contains("feature `zidane`: endpoint `z`: invalid type"), "{e}");
    }

    #[test]
    fn metadata_marks_the_listed_mounts_readonly() {
        let json = r#"{"id": "zidane",
            "mounts": [
                {"source": "${sharedVolumes}/zidane-skills", "target": "/var/lib/zidane/skills"},
                "source=${sharedVolumes}/zidane-extensions,target=/var/lib/zidane/extensions,readonly=false",
                {"source": "${sharedVolumes}/settings.json", "target": "/etc/zidane/settings.json", "readonly": true},
                {"source": "${sharedVolumes}/zidane-${instance}", "target": "/var/lib/zidane/state"},
                {"source": "${sharedVolumes}/zidane-bin", "target": "/var/lib/zidane/${instance}/bin"}
            ],
            "customizations": {"devsandbox": {"readonlyMounts": [
                "/var/lib/zidane/skills", "/var/lib/zidane/extensions", "/var/lib/zidane/${instance}/bin"
            ]}}}"#;
        let md = FeatureMetadata::parse(json).unwrap();
        let ctx = crate::config::MountContext {
            config_dir: "/cfg",
            workspace_folder: "/w",
            workspace_folder_basename: "w",
            shared_volumes: "/sv",
            instance: "i",
            container_env: None,
        };
        let args: Vec<String> = md.mounts.iter().map(|m| m.resolve(&ctx).unwrap().to_arg()).collect();
        assert_eq!(
            args,
            [
                "type=bind,source=/sv/zidane-skills,target=/var/lib/zidane/skills,readonly",
                "type=bind,source=/sv/zidane-extensions,target=/var/lib/zidane/extensions,readonly",
                "type=bind,source=/sv/settings.json,target=/etc/zidane/settings.json,readonly",
                "type=bind,source=/sv/zidane-i,target=/var/lib/zidane/state",
                "type=bind,source=/sv/zidane-bin,target=/var/lib/zidane/i/bin,readonly",
            ]
        );

        let unlisted = r#"{"id": "z", "mounts": [{"source": "/a", "target": "/a"}], "customizations": {"devsandbox": {"readonlyMounts": null}}}"#;
        for json in [unlisted, r#"{"id": "z", "mounts": [{"source": "/a", "target": "/a"}]}"#] {
            let md = FeatureMetadata::parse(json).unwrap();
            assert!(!md.mounts[0].resolve(&ctx).unwrap().readonly, "{json}");
        }
    }

    #[test]
    fn metadata_refuses_a_bad_readonly_mounts_list() {
        let parse = |list: &str| {
            let json = format!(
                r#"{{"id": "zidane", "mounts": [{{"source": "/a", "target": "/a"}}, "source=/b,target=/b"],
                "customizations": {{"devsandbox": {{"readonlyMounts": {list}}}}}}}"#
            );
            FeatureMetadata::parse(&json).map(|_| ()).map_err(|e| format!("{e:#}"))
        };
        parse(r#"["/a", "/b"]"#).unwrap();
        let cases = [
            (r#"["/nope"]"#, "`/nope` isn't the target of one of the feature's `mounts`"),
            (r#"["/a", "/b", "/a"]"#, "`/a` is listed twice"),
            (r#""/a""#, "must be a list of mount targets"),
            (r#"{"/a": true}"#, "must be a list of mount targets"),
            (r#"["/a", 1]"#, "must be a list of mount targets"),
        ];
        for (list, want) in cases {
            let e = parse(list).unwrap_err();
            assert!(e.starts_with("feature `zidane`: `customizations.devsandbox.readonlyMounts`"), "{list}: {e}");
            assert!(e.contains(want), "{list}: {e}");
        }
    }

    #[test]
    fn metadata_parses_privileged() {
        let md = FeatureMetadata::parse(r#"{"id": "docker-in-docker", "privileged": true}"#).unwrap();
        assert_eq!(md.privileged, Some(true));
        let md = FeatureMetadata::parse(r#"{"id": "node"}"#).unwrap();
        assert_eq!(md.privileged, None);
    }

    #[test]
    fn resolve_cached_reads_a_cached_feature_and_refuses_a_missing_one_without_fetching() {
        let root = std::env::temp_dir().join(format!("devsandbox-cached-{}", std::process::id()));
        let reference = FeatureRef::parse("ghcr.io/x/features/agent:1").unwrap();
        let e = format!("{:#}", cached_in(&reference, &root).unwrap_err());
        assert!(e.starts_with("feature `ghcr.io/x/features/agent:1`: not in the feature cache"), "{e}");
        let dir = cache_dir(&reference, &root);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("devcontainer-feature.json"), r#"{"id": "agent", "postStartCommand": "up"}"#).unwrap();
        let feature = cached_in(&reference, &root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((feature.id(), feature.dir), ("agent".to_string(), dir));
        assert!(feature.metadata.post_start_command.is_some());
    }

    #[test]
    fn metadata_parses_lifecycle_commands_in_all_three_shapes() {
        let json = r#"{
            "id": "agent",
            "onCreateCommand": "echo create",
            "updateContentCommand": ["make", "deps"],
            "postCreateCommand": {"b": "echo b", "a": ["echo", "a"]},
            "postStartCommand": "agent-init",
            "postAttachCommand": ["true"]
        }"#;
        let md = FeatureMetadata::parse(json).unwrap();
        let argvs = |c: &Option<LifecycleCommand>| c.as_ref().unwrap().commands();
        let sh = |s: &str| vec!["sh".to_string(), "-c".into(), s.into()];
        assert_eq!(argvs(&md.on_create_command), vec![sh("echo create")]);
        assert_eq!(argvs(&md.update_content_command), vec![vec!["make".to_string(), "deps".into()]]);
        assert_eq!(argvs(&md.post_create_command), vec![vec!["echo".to_string(), "a".into()], sh("echo b")]);
        assert_eq!(argvs(&md.post_start_command), vec![sh("agent-init")]);
        assert_eq!(argvs(&md.post_attach_command), vec![vec!["true".to_string()]]);

        let md = FeatureMetadata::parse(r#"{"id": "node"}"#).unwrap();
        assert!(md.on_create_command.is_none() && md.post_start_command.is_none());
    }

    #[test]
    fn bearer_challenge_parses_realm_service_scope() {
        let ch = parse_bearer_challenge(
            r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:devcontainers/features/node:pull""#,
            "devcontainers/features/node",
        )
        .unwrap();
        assert_eq!(ch.realm, "https://ghcr.io/token");
        assert_eq!(ch.service, "ghcr.io");
        assert_eq!(ch.scope, "repository:devcontainers/features/node:pull");
    }

    #[test]
    fn bearer_challenge_defaults_scope() {
        let ch = parse_bearer_challenge(
            r#"Bearer realm="https://auth.example.com/token",service="registry.example.com""#,
            "team/feat",
        )
        .unwrap();
        assert_eq!(ch.realm, "https://auth.example.com/token");
        assert_eq!(ch.service, "registry.example.com");
        assert_eq!(ch.scope, "repository:team/feat:pull");
    }

    #[test]
    fn challenge_params_split_outside_quotes_so_a_comma_in_a_scope_stays_intact() {
        let ch = parse_bearer_challenge(
            r#"Bearer realm="https://r/token",scope="repository:x:pull,push",service="s""#,
            "x",
        )
        .unwrap();
        assert_eq!(ch.scope, "repository:x:pull,push");
        assert_eq!(ch.service, "s");
    }

    #[test]
    fn header_prefix_match_never_splits_a_utf8_char() {
        assert_eq!("www-authenticate: x".strip_prefix_ci("WWW-Authenticate:"), Some(" x"));
        assert_eq!("wwwé-authenticate: x".strip_prefix_ci("www-authenticate:"), None);
        assert_eq!("é".strip_prefix_ci("abc"), None);
    }

    #[test]
    fn build_context_names_differ_per_project_so_same_named_sandboxes_dont_clear_each_other() {
        assert_eq!(build_context_name("p1", "dev"), "build-p1-dev");
        assert_ne!(build_context_name("p1", "dev"), build_context_name("p2", "dev"));
    }

    #[test]
    fn local_dir_drops_dot_components_so_messages_read_dir_features_x() {
        let local = FeatureSource::parse("./features/x").unwrap();
        assert_eq!(local.local_dir(Path::new("/cfg")).unwrap().to_str(), Some("/cfg/features/x"));
    }

    #[test]
    fn publishing_replaces_an_existing_entry_and_leaves_no_temp_dirs() {
        let root = temp_dir("publish");
        let (tmp, dir) = (root.join(".1-0.tmp"), root.join("1"));
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("f"), "old").unwrap();
        publish_extracted(&tmp, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f")).unwrap(), "old");

        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("f"), "new").unwrap();
        publish_extracted(&tmp, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("f")).unwrap(), "new");
        let left: Vec<_> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name()).collect();
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(left, ["1"]);
    }

    fn remote(digest: &str) -> impl FnOnce(&FeatureRef) -> Result<Remote> + '_ {
        move |_| Ok(Remote { digest: digest.to_string(), token: None })
    }

    fn unreachable_registry(_: &FeatureRef) -> Result<Remote> {
        bail!("registry unreachable")
    }

    fn extract(id: &str) -> impl FnOnce(&FeatureRef, &Remote, &Path) -> Result<()> + '_ {
        move |_, _, into| Ok(std::fs::write(into.join("devcontainer-feature.json"), format!(r#"{{"id": "{id}"}}"#))?)
    }

    fn no_download(_: &FeatureRef, _: &Remote, _: &Path) -> Result<()> {
        panic!("downloaded although the cache was current")
    }

    fn cached_id(reference: &FeatureRef, root: &Path) -> String {
        cached_in(reference, root).unwrap().metadata.id.unwrap()
    }

    #[test]
    fn refresh_repulls_a_moved_tag_and_keeps_an_entry_whose_digest_matches() {
        let root = temp_dir("refresh");
        let r = FeatureRef::parse("ghcr.io/x/features/gh:1").unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let later = |s| t0 + Duration::from_secs(s);
        refresh(&r, &root, t0, remote("sha256:a"), extract("a")).unwrap();
        assert_eq!((cached_id(&r, &root), cached_digest(&cache_dir(&r, &root))), ("a".into(), Some("sha256:a".into())));

        refresh(&r, &root, later(400), remote("sha256:a"), no_download).unwrap();
        refresh(&r, &root, later(800), remote("sha256:b"), extract("b")).unwrap();
        let digest = cached_digest(&cache_dir(&r, &root));
        let id = cached_id(&r, &root);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!((id, digest), ("b".into(), Some("sha256:b".into())));
    }

    #[test]
    fn refresh_skips_the_registry_within_five_minutes_of_the_last_check() {
        let root = temp_dir("refresh-ttl");
        let r = FeatureRef::parse("ghcr.io/x/features/gh:1").unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        refresh(&r, &root, t0, remote("sha256:a"), extract("a")).unwrap();
        let checked = std::cell::Cell::new(false);
        let check = |_: &FeatureRef| {
            checked.set(true);
            Ok(Remote { digest: "sha256:b".into(), token: None })
        };
        refresh(&r, &root, t0 + Duration::from_secs(299), check, extract("b")).unwrap();
        assert!(!checked.get());
        refresh(&r, &root, t0 + Duration::from_secs(300), check, extract("b")).unwrap();
        let id = cached_id(&r, &root);
        let _ = std::fs::remove_dir_all(&root);
        assert!(checked.get());
        assert_eq!(id, "b");
    }

    #[test]
    fn refresh_falls_back_to_the_cached_entry_when_the_registry_is_unreachable() {
        let root = temp_dir("refresh-offline");
        let r = FeatureRef::parse("ghcr.io/x/features/gh:1").unwrap();
        let e = format!("{:#}", refresh(&r, &root, SystemTime::now(), unreachable_registry, no_download).unwrap_err());
        assert_eq!(e, "fetching feature `ghcr.io/x/features/gh:1`: registry unreachable");

        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        refresh(&r, &root, t0, remote("sha256:a"), extract("a")).unwrap();
        let (result, notes) = crate::commands::run::notes::capture(|| {
            refresh(&r, &root, t0 + Duration::from_secs(400), unreachable_registry, no_download)
        });
        let id = cached_id(&r, &root);
        let _ = std::fs::remove_dir_all(&root);
        result.unwrap();
        assert_eq!(id, "a");
        assert_eq!(
            notes,
            ["warning: feature `ghcr.io/x/features/gh:1`: cannot check for a newer version, using the cached one: registry unreachable"]
        );
    }

    #[test]
    fn oci_fingerprint_follows_cached_digests_of_enabled_features_only() {
        let root = temp_dir("oci-fingerprint");
        let features = |body: &str| -> BTreeMap<String, crate::config::FeatureOptions> {
            toml::from_str(body).unwrap()
        };
        let enabled = features("\"ghcr.io/x/features/gh:1\" = {}\n\"./local\" = {}");
        assert_eq!(oci_features_fingerprint(&root, Some(&enabled)), None);

        let r = FeatureRef::parse("ghcr.io/x/features/gh:1").unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        refresh(&r, &root, t0, remote("sha256:a"), extract("a")).unwrap();
        let first = oci_features_fingerprint(&root, Some(&enabled));
        refresh(&r, &root, t0 + Duration::from_secs(400), remote("sha256:b"), extract("b")).unwrap();
        let second = oci_features_fingerprint(&root, Some(&enabled));
        let disabled = oci_features_fingerprint(&root, Some(&features("\"ghcr.io/x/features/gh:1\" = false")));
        let _ = std::fs::remove_dir_all(&root);
        assert!(first.is_some() && second.is_some());
        assert_ne!(first, second);
        assert_eq!(disabled, None);
    }

    #[test]
    fn bearer_challenge_rejects_non_bearer() {
        assert!(parse_bearer_challenge(r#"Basic realm="x""#, "team/feat").is_err());
    }

    #[test]
    fn split_status_takes_last_block_and_clears_the_earlier_blocks_headers() {
        let headers = "HTTP/1.1 401 Unauthorized\r\nwww-authenticate: Bearer realm=\"x\"\r\n\r\nHTTP/2 200\r\ncontent-type: application/json\r\n";
        let (status, lines) = split_status(headers);
        assert_eq!(status, 200);
        assert!(lines.iter().any(|l| l.starts_with("content-type")));
        assert!(!lines.iter().any(|l| l.to_ascii_lowercase().starts_with("www-authenticate")));
    }

    #[test]
    fn fetches_common_utils_from_ghcr_when_the_registry_is_reachable() {
        let probe = Command::new("curl")
            .args(["-fs", "-o", "/dev/null", "--max-time", "10", "https://ghcr.io/v2/"])
            .status();
        let reachable = match probe {
            Ok(s) => s.success() || s.code() == Some(22),
            Err(_) => false,
        };
        if !reachable {
            eprintln!("skipping fetches_common_utils_from_ghcr_when_the_registry_is_reachable: ghcr.io unreachable");
            return;
        }

        let tmp = std::env::temp_dir().join(format!(
            "devsandbox-feat-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let reference = FeatureRef::parse("ghcr.io/devcontainers/features/common-utils:2").unwrap();
        let resolved = fetch_into(&reference, &tmp);

        let cleanup = |p: &Path| {
            let _ = std::fs::remove_dir_all(p);
        };

        let resolved = match resolved {
            Ok(r) => r,
            Err(e) => {
                cleanup(&tmp);
                panic!("fetch failed: {e:#}");
            }
        };
        assert!(
            resolved.dir.join("devcontainer-feature.json").exists(),
            "devcontainer-feature.json missing in {}",
            resolved.dir.display()
        );
        assert_eq!(resolved.metadata.id.as_deref(), Some("common-utils"));
        assert!(resolved.dir.join("install.sh").exists(), "install.sh missing");

        cleanup(&tmp);
    }
}
