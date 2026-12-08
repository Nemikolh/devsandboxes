//! `run`'s side of credential claims
//! (docs/architecture/instances/images-and-features.md, *Credential claims*):
//! which of the features' claims apply here, the home's credential and
//! approval each resolves to, and the phantoms, listeners, env and phantom
//! files the instance gets (`credentials::instance`, pure); for intercept
//! claims and the package cache's hosts the shared proxy port, its env, and
//! the member CA's trust in the container (`credentials::trust`); for
//! git-host claims git's own port, its settings and the boot check
//! (`credentials::git`).
//!
//! `Unapproved` is what `run` does with a claim version its credential hasn't
//! approved, once recorded pending: `Refuse` (off a TTY, `--json`, the
//! dashboard, `rebuild`) names `devsandbox access approve`; `Ask` (`run`
//! in-process on a TTY) shows the review on this terminal and a yes lets the
//! run go on; `FailOnAsk` (`run --fail-on-ask`, the daemon's `run` with
//! `ask`) fails with `NeedsApproval` so the verb client asks on its own
//! terminal and resends. A `Refused` after `rebuild` keeps the instance as
//! failed, so retrying means rebuilding it; a refused `run` left nothing.
//!
//! A claim with no credential here is wired anyway, so a later `login` works
//! without a rebuild, but for a phantom file filled from the login, which
//! the next rebuild writes (until then the tool logs in itself). The
//! package cache's hosts are wired outside
//! `brokered_here` (the cache holds no credential) but only on unix with the
//! helper embedded: without it nothing listens on the port `HTTPS_PROXY`
//! would name and every install would fail. `brokered_here` skips, with a
//! warning, claims the broker can't serve yet: off unix, and on an instance
//! placed here by another member.

use std::path::Path;

use anyhow::Result;

use crate::config::{parse_shorthand, SandboxProperties};
use crate::credentials::instance::{self, Intercept, InstanceClaim, Mount, Selected};
use crate::runtime::backend;
use crate::state::Instance;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Unapproved {
    #[default]
    Refuse,
    Ask,
    FailOnAsk,
}

#[derive(Debug)]
pub struct NeedsApproval(pub String);

impl std::fmt::Display for NeedsApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedsApproval {}

#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

pub(crate) fn unapproved_stop(e: &anyhow::Error) -> bool {
    e.is::<NeedsApproval>() || e.is::<Refused>()
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the unix credential check refuses unapproved claims"))]
fn unapproved(credential: &str, feature: &str, kind: &str, version: &str) -> String {
    let short = &version[..version.len().min(12)];
    format!("credential `{credential}` hasn't approved this version of feature `{feature}`'s `{kind}` claim ({short})")
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the unix daemon parses refusals"))]
pub(crate) fn parse_unapproved(message: &str) -> Option<(String, String)> {
    let (credential, rest) = message.strip_prefix("credential `")?.split_once('`')?;
    let version = rest.rsplit_once('(')?.1.strip_suffix(')')?;
    Some((credential.to_string(), version.to_string()))
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the unix credential check and daemon client word refusals"))]
pub(crate) fn refusal(message: &str, credential: &str, rebuilt: Option<&str>) -> String {
    match rebuilt {
        Some(instance) => {
            format!("{message}: run `devsandbox access approve {credential}`, then `devsandbox rebuild {instance}`")
        }
        None => format!("{message}: run `devsandbox access approve {credential}`, then try again"),
    }
}

pub(super) struct Wired {
    pub(super) incarnation: String,
    pub(super) claims: Vec<InstanceClaim>,
    pub(super) intercept: Option<Intercept>,
    pub(super) ca: Option<MemberCert>,
    pub(super) env: Vec<(String, String)>,
    pub(super) git: Vec<(String, String)>,
}

pub(super) struct MemberCert {
    pub(super) pem: String,
    pub(super) grew: bool,
}

pub(super) struct Proxying<'a> {
    pub(super) image: &'a str,
    pub(super) proxy_env: Vec<(String, String)>,
    pub(super) aliases: Vec<String>,
    pub(super) run_env_keys: Vec<String>,
    pub(super) owners: Vec<String>,
}

#[allow(clippy::too_many_arguments, reason = "wiring reads the sandbox, the instance's prior record, the found credentials and the proxy and approval modes")]
pub(super) fn wire(
    dir: &Path,
    props: &SandboxProperties,
    profile: Option<&str>,
    instance: &str,
    prior: Option<&Instance>,
    found: instance::Found,
    home: &str,
    owner: &str,
    targets: &[Mount],
    proxying: Proxying,
    unapproved: Unapproved,
) -> Result<Wired> {
    let incarnation = match prior.and_then(|i| i.incarnation.clone()) {
        Some(kept) => kept,
        None => instance::mint_incarnation()?,
    };
    let mut wired =
        Wired { incarnation, claims: Vec::new(), intercept: None, ca: None, env: Vec::new(), git: Vec::new() };
    let kept = match found.is_empty() {
        true => Vec::new(),
        false => brokered_here(dir, instance::select(found)?)?.unwrap_or_default(),
    };
    let cache_hosts = match cfg!(unix) && crate::devsbd::embedded() {
        true => props.cache_hosts(),
        false => Vec::new(),
    };
    if kept.is_empty() && cache_hosts.is_empty() {
        return Ok(wired);
    }
    let credentials = match kept.is_empty() {
        true => Vec::new(),
        false => check_credentials(props, profile, &kept, unapproved, prior.map(|_| instance))?,
    };
    let prior_claims = prior.map(|i| i.claims.as_slice()).unwrap_or_default();
    let prior_port = prior.and_then(|i| i.intercept.as_ref()).map(|i| i.port);
    let prior_git_port = prior.and_then(|i| i.intercept.as_ref()).and_then(|i| i.git.as_ref()).map(|g| g.port);
    let prior_lfs_port = prior.and_then(|i| i.intercept.as_ref()).and_then(|i| i.lfs);
    let planned = instance::plan(
        &kept,
        prior_claims,
        prior_port,
        prior_git_port,
        prior_lfs_port,
        &cache_hosts,
        instance::mint_phantom,
    )?;
    let mut claims = planned.claims;
    let now = Instance::now();
    for ((selected, record), credential) in kept.iter().zip(claims.iter_mut()).zip(&credentials) {
        wired.env.extend(instance::env(selected, record));
        let held = held(selected, credential.as_deref());
        if let instance::Held::Login(login) = &held {
            instance::mint_file_phantoms(selected, record, login, home, targets, instance::mint_phantom)?;
        }
        let rendered = instance::render_files(selected, record, home, owner, targets, &held, now);
        for w in rendered.warnings {
            super::notes::noted!("warning: {w}");
        }
        for n in rendered.notes {
            super::notes::noted!("note: {n}");
        }
        record.files = rendered.files;
    }
    wired.claims = claims;
    if let Some(shared) = planned.proxy {
        let exec_keys = props.remote_env.iter().flat_map(|e| e.keys()).chain(&proxying.run_env_keys);
        let overrides = instance::proxy_overrides(exec_keys);
        if !overrides.is_empty() {
            super::notes::noted!(
                "warning: `remoteEnv` or `--env` sets {}: every exec then goes around the credential broker's proxy port",
                overrides.iter().map(|k| format!("`{k}`")).collect::<Vec<_>>().join(", ")
            );
        }
        let intercept = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: planned.caches,
            git: planned.git,
            lfs: planned.lfs,
            proxy_env: proxying.proxy_env,
            bundle: probe_bundle(proxying.image),
            installed: None,
        };
        wired.env.extend(side_env(&intercept, &kept, &proxying.aliases));
        if let Some(git) = &intercept.git {
            wired.git = crate::credentials::git::entries(&git.hosts, &proxying.owners, git.port, &intercept.bundle);
            wired.env.push(("CARGO_NET_GIT_FETCH_WITH_CLI".into(), "true".into()));
        }
        wired.ca = member_cert(&intercept.bound_hosts());
        wired.intercept = Some(intercept);
    }
    Ok(wired)
}

fn side_env(intercept: &Intercept, kept: &[Selected], aliases: &[String]) -> Vec<(String, String)> {
    let mut env = instance::intercept_env(intercept, aliases);
    let knobs = kept.iter().flat_map(Selected::ca_envs).map(str::to_string);
    let cargo = crate::config::cache_hosts("cargo").iter().any(|h| intercept.caches.iter().any(|c| c == h));
    let cargo = cargo.then(|| "CARGO_HTTP_CAINFO".to_string());
    env.extend(knobs.chain(cargo).map(|var| (var, intercept.bundle.clone())));
    env
}

#[cfg(unix)]
fn data_dir() -> Result<std::path::PathBuf> {
    crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

#[cfg(unix)]
fn probe_bundle(image: &str) -> String {
    use crate::credentials::trust;
    let script = crate::runtime::fixed_path(trust::PROBE_SCRIPT);
    let args =
        ["run", "--rm", "--pull=never", "--network=none", "--user", "0:0", "--entrypoint", crate::runtime::SH, image, "-c", &script];
    let found = backend().output_quiet(&args).ok().and_then(|out| trust::parse_probe(&out));
    found.unwrap_or(trust::DEFAULT_BUNDLE).to_string()
}

#[cfg(not(unix))]
fn probe_bundle(_: &str) -> String {
    unreachable!("neither claims (`brokered_here`) nor cache hosts are wired off unix")
}

#[cfg(unix)]
fn member_cert(hosts: &[String]) -> Option<MemberCert> {
    let covered = || -> Result<(Option<String>, bool)> {
        let mut ca = crate::credentials::ca::MemberCa::load_or_create(&data_dir()?)?;
        let grew = ca.ensure_hosts(&hosts.iter().cloned().collect())?;
        Ok((ca.cert_pem().map(str::to_string), grew))
    };
    match covered() {
        Ok((Some(pem), grew)) => Some(MemberCert { pem, grew }),
        Ok((None, _)) => None,
        Err(e) => {
            super::notes::noted!(
                "warning: the member CA can't cover {}: {e:#}: TLS to them will fail in the sandbox",
                hosts.join(", ")
            );
            None
        }
    }
}

#[cfg(not(unix))]
fn member_cert(_: &[String]) -> Option<MemberCert> {
    None
}

#[cfg(unix)]
pub(super) fn install_trust(container: &str, intercept: &mut Intercept, pem: &str) {
    match install_in(container, &intercept.bundle, pem) {
        Ok(()) => intercept.installed = Some(crate::credentials::trust::fingerprint(pem)),
        Err(e) => super::notes::noted!("{}", install_warning(container, &intercept.bound_hosts(), &e)),
    }
}

#[cfg(unix)]
fn install_warning(container: &str, hosts: &[String], why: &str) -> String {
    format!(
        "warning: couldn't install the member CA in `{container}` ({why}): TLS to {} fails there until it is",
        hosts.join(", ")
    )
}

#[cfg(unix)]
fn install_in(container: &str, bundle: &str, pem: &str) -> Result<(), String> {
    use crate::credentials::trust;
    let script = crate::runtime::fixed_path(trust::INSTALL_SCRIPT);
    let args = ["exec", "-i", "-u", "root", container, crate::runtime::SH, "-c", &script, "sh", bundle];
    backend().run_with_stdin(&args, trust::install_input(pem).as_bytes()).map_err(|e| format!("{e:#}"))
}

#[cfg(unix)]
pub(super) fn reinstall_running(except: &str, pem: &str) {
    let Ok(state) = crate::state::State::load() else { return };
    let fingerprint = crate::credentials::trust::fingerprint(pem);
    for (key, info) in &state.instances {
        let Some(intercept) = &info.intercept else { continue };
        if key == except || intercept.installed.as_deref() == Some(fingerprint.as_str()) {
            continue;
        }
        if backend().is_running(&info.container).ok().flatten() == Some(true) {
            reinstall(key, &info.container, intercept, pem, &fingerprint);
        }
    }
}

#[cfg(unix)]
fn reinstall(key: &str, container: &str, intercept: &Intercept, pem: &str, fingerprint: &str) {
    if let Err(e) = install_in(container, &intercept.bundle, pem) {
        super::notes::noted!("{}", install_warning(container, &intercept.bound_hosts(), &e));
        return;
    }
    let saved = crate::state::State::update(|state| {
        if let Some(i) = state.instances.get_mut(key).and_then(|i| i.intercept.as_mut()) {
            i.installed = Some(fingerprint.to_string());
        }
        Ok(())
    });
    if let Err(e) = saved {
        super::notes::noted!("note: couldn't record the member CA installed in `{container}`: {e:#}");
    }
}

#[cfg(unix)]
pub(crate) fn refresh_trust(key: &str, info: &Instance) {
    let Some(intercept) = &info.intercept else { return };
    let Some(cert) = member_cert(&intercept.bound_hosts()) else { return };
    let fingerprint = crate::credentials::trust::fingerprint(&cert.pem);
    if intercept.installed.as_deref() != Some(fingerprint.as_str()) {
        reinstall(key, &info.container, intercept, &cert.pem, &fingerprint);
    }
    if cert.grew {
        reinstall_running(key, &cert.pem);
    }
}

#[cfg(unix)]
pub(super) fn install_git_config(container: &str, entries: &[(String, String)]) {
    use crate::credentials::git;
    if entries.is_empty() {
        return;
    }
    let script = crate::runtime::fixed_path(git::SYSTEM_SCRIPT);
    let args = ["exec", "-i", "-u", "root", container, crate::runtime::SH, "-c", &script];
    if let Err(e) = backend().run_with_stdin(&args, git::system_config(entries).as_bytes()) {
        super::notes::noted!(
            "warning: couldn't write `{}` in `{container}` ({e:#}): git run with a cleared env there misses \
             the git-host claim's settings",
            git::SYSTEM_FILE
        );
    }
}

pub(crate) fn signs_git(props: &SandboxProperties) -> bool {
    props.ssh_keys.iter().flatten().any(|k| k.signing_only || k.destinations.is_none())
}

pub(crate) fn git_check_command(info: &Instance, no_signing_key: bool) -> Option<Vec<String>> {
    let intercept = info.intercept.as_ref()?;
    let git = intercept.git.as_ref()?;
    let mut cmd: Vec<String> = vec![crate::devsbd::BIN.into(), "git-check".into()];
    cmd.extend(["--proxy".into(), format!("http://127.0.0.1:{}", git.port), "--ca".into(), intercept.bundle.clone()]);
    for host in &git.hosts {
        cmd.extend(["--host".into(), host.clone()]);
    }
    if no_signing_key {
        cmd.push("--no-signing-key".into());
    }
    cmd.push("--".into());
    cmd.push(info.workspace.clone());
    cmd.extend(info.folders.iter().map(|f| f.target.clone()));
    Some(cmd)
}

#[cfg(unix)]
pub(crate) fn git_check(info: &Instance, no_signing_key: bool) -> Vec<String> {
    let Some(cmd) = git_check_command(info, no_signing_key).filter(|_| info.devsbd_arch.is_some()) else {
        return Vec::new();
    };
    let argv = crate::commands::exec::exec_argv_with(info, false, false, &cmd, false);
    let out = backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default();
    out.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect()
}

#[cfg(not(unix))]
pub(crate) fn git_check(_: &Instance, _: bool) -> Vec<String> {
    Vec::new()
}

fn brokered_here(dir: &Path, kept: Vec<Selected>) -> Result<Option<Vec<Selected>>> {
    let why = if cfg!(unix) {
        let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))?;
        crate::worker_policy::fleet_root_of(&data, dir)?
            .map(|_| format!("isn't brokered on a placed instance ({})", crate::NOT_SUPPORTED_YET))
    } else {
        Some("needs the host daemon, which is unix-only".to_string())
    };
    let Some(why) = why else { return Ok(Some(kept)) };
    for s in &kept {
        super::notes::noted!("warning: {}: the `{}` claim {why}: skipped", features_label(&s.features()), s.claim.kind);
    }
    Ok(None)
}

#[cfg(unix)]
fn held(selected: &Selected, credential: Option<&str>) -> instance::Held {
    match (instance::needs_login(selected), credential) {
        (true, Some(name)) => match data_dir() {
            Ok(data) => held_in(&data, name),
            Err(e) => instance::Held::Unusable(format!("the credential store can't be found: {e:#}")),
        },
        _ => instance::Held::Nothing,
    }
}

#[cfg(not(unix))]
fn held(_: &Selected, _: Option<&str>) -> instance::Held {
    instance::Held::Nothing
}

#[cfg(unix)]
fn held_in(data: &Path, name: &str) -> instance::Held {
    use crate::credentials::store::{Record, Store};
    use instance::Held;
    match Store::in_data(data).get(name) {
        Ok(Some(Record::OAuth(t))) => Held::Login(instance::Login {
            credential: name.to_string(),
            access: t.access_token.expose().to_string(),
            expires_at: t.expires_at,
            refresh: t.refresh_token.is_some(),
            id: t.id_claims.map(|c| (c.header, c.claims)),
        }),
        Ok(Some(Record::Static { .. })) => Held::Unusable(format!("credential `{name}` holds a pasted token, not a login")),
        Ok(None) => Held::Unusable(format!("credential `{name}` holds no secret")),
        Err(e) => Held::Unusable(format!("credential `{name}`'s secret can't be read: {e:#}")),
    }
}

#[cfg(unix)]
fn check_credentials(
    props: &SandboxProperties,
    profile: Option<&str>,
    kept: &[Selected],
    unapproved: Unapproved,
    rebuilt: Option<&str>,
) -> Result<Vec<Option<String>>> {
    let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))?;
    let path = crate::credentials::home::path(&data);
    check_credentials_at(&path, props, profile, kept, unapproved, rebuilt, &mut crate::commands::login::Stdio)
}

#[cfg(unix)]
fn check_credentials_at(
    path: &Path,
    props: &SandboxProperties,
    profile: Option<&str>,
    kept: &[Selected],
    mode: Unapproved,
    rebuilt: Option<&str>,
    term: &mut dyn crate::commands::login::Term,
) -> Result<Vec<Option<String>>> {
    use crate::credentials::home;
    let creds = home::load(path)?;
    use crate::credentials::{claim::TokenKind, tokens};
    let mut resolved = Vec::new();
    for s in kept {
        let (claim, label) = (&s.claim, features_label(&s.features()));
        let kind = claim.kind.as_str();
        let access = props.access.as_ref().and_then(|a| a.get(kind));
        let named = access.and_then(|a| a.credential.as_deref());
        let wanted = access.and_then(|a| a.as_.as_deref()).map(TokenKind::parse).transpose()?;
        let Some((name, entry)) = home::resolve(&creds, kind, named, profile)? else {
            let any = [TokenKind::App, TokenKind::User];
            tokens::pick(claim.pinned.tokens.as_ref(), &any, wanted, kind, named.unwrap_or(kind))?;
            super::notes::noted!("warning: {label}: no `{kind}` credential here: {}", no_credential(s, named.unwrap_or(kind)));
            resolved.push(None);
            continue;
        };
        let version = claim.version();
        if s.builtin && entry.approved_claim(&version).is_none() {
            home::update(path, |h| home::record_builtin(h, name, &claim.canonical()))?;
        } else if entry.approved_claim(&version).is_none() {
            let canonical = claim.canonical();
            home::update(path, |h| home::record_pending(h, name, &canonical))?;
            let what = unapproved(name, &s.wirings[0].0, kind, &version);
            match mode {
                Unapproved::FailOnAsk => return Err(NeedsApproval(what).into()),
                Unapproved::Ask if term.tty() => {
                    if !crate::commands::access::ask_approve(path, name, Some(&version), term)? {
                        return Err(Refused(refusal(&what, name, rebuilt)).into());
                    }
                }
                Unapproved::Ask | Unapproved::Refuse => return Err(Refused(refusal(&what, name, rebuilt)).into()),
            }
        }
        tokens::pick(claim.pinned.tokens.as_ref(), &tokens::offered(&entry.as_)?, wanted, kind, name)?;
        resolved.push(Some(name.to_string()));
    }
    Ok(resolved)
}

#[cfg(not(unix))]
fn check_credentials(
    _: &SandboxProperties,
    _: Option<&str>,
    kept: &[Selected],
    _: Unapproved,
    _: Option<&str>,
) -> Result<Vec<Option<String>>> {
    Ok(vec![None; kept.len()])
}

#[cfg(unix)]
fn no_credential(selected: &Selected, name: &str) -> String {
    match instance::needs_login(selected) {
        true => format!(
            "the sandbox is wired for it, so its tool can log in itself now, or `devsandbox login {name}` stores one \
             and the next rebuild writes the phantom file filled from it"
        ),
        false => format!("`devsandbox login {name}` stores one; the sandbox is wired for it, no rebuild needed"),
    }
}

fn features_label(features: &[String]) -> String {
    match features {
        [one] => format!("feature `{one}`"),
        many => format!("features {}", many.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", ")),
    }
}

pub(super) fn mount_targets(
    workspace: &str,
    volumes: &[String],
    mounts: &[String],
    own_volumes: &[String],
    own_dirs: &[std::path::PathBuf],
) -> Vec<Mount> {
    let shared = |target: String| Mount { target, per_instance: false };
    let volume_targets = volumes.iter().map(|v| shared(v.split(':').nth(1).unwrap_or("/").to_string()));
    let own = |kind: Option<&str>, source: Option<&str>| match (kind, source) {
        (Some("volume"), Some(name)) => own_volumes.iter().any(|v| v == name),
        (Some("bind"), Some(source)) => Path::new(source).canonicalize().is_ok_and(|c| own_dirs.contains(&c)),
        _ => false,
    };
    let mount_targets = mounts.iter().map(|m| match parse_shorthand(m) {
        Ok((kind, source, target, _)) => Mount { per_instance: own(kind.as_deref(), source.as_deref()), target },
        Err(_) => shared(unparsed_target(m).unwrap_or("/").to_string()),
    });
    std::iter::once(shared(workspace.to_string())).chain(volume_targets).chain(mount_targets).collect()
}

fn unparsed_target(spec: &str) -> Option<&str> {
    spec.split(',').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        ["target", "destination", "dst"].contains(&key.trim()).then(|| value.trim()).filter(|v| !v.is_empty())
    })
}

pub(super) fn warn_foreign_files(container: &str, claims: &[InstanceClaim]) {
    const SCRIPT: &str = "if [ -L \"$1\" ] || { [ -e \"$1\" ] && ! { [ -f \"$1\" ] && grep -qF -- \"$2\" \"$1\"; }; }; \
                          then echo foreign; fi";
    for (claim, file) in claims.iter().flat_map(|c| c.files.iter().map(move |f| (c, f))) {
        let script = crate::runtime::fixed_path(SCRIPT);
        let args =
            ["exec", "-u", &file.owner, container, crate::runtime::SH, "-c", &script, "sh", &file.path, &claim.phantom];
        if backend().output_quiet(&args).is_ok_and(|out| out.trim() == "foreign") {
            super::notes::noted!(
                "warning: `{}` is already in the image and not a phantom file: left alone, so the `{}` claim's \
                 tools there won't use the broker",
                file.path, claim.kind
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::instance::sel;

    #[test]
    fn mount_targets_cover_workspace_volumes_and_mounts() {
        let got = mount_targets(
            "/workspaces/repo",
            &["/host/.git:/host/.git".into()],
            &["type=volume,source=v,target=/home/dev/.cache".into(), "type=bind,source=/a,target=/b".into()],
            &[],
            &[],
        );
        let targets: Vec<&str> = got.iter().map(|m| m.target.as_str()).collect();
        assert_eq!(targets, ["/workspaces/repo", "/host/.git", "/home/dev/.cache", "/b"]);
        assert!(got.iter().all(|m| !m.per_instance));
    }

    #[cfg(unix)]
    #[test]
    fn a_mount_is_per_instance_when_its_exact_source_is_the_instances_own() {
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-own-{}", std::process::id()));
        let own_dir = dir.join("shared-volumes/zidane/web-1");
        std::fs::create_dir_all(&own_dir).unwrap();
        let own_dir = own_dir.canonicalize().unwrap();
        let mounts = [
            "type=volume,source=zidane-abc123,target=/home/dev/.config/zidane".to_string(),
            "type=volume,source=zidane-abc123-old,target=/v2".into(),
            "source=zidane-abc123,target=/v3".into(),
            format!("type=bind,source={},target=/b1", own_dir.display()),
            format!("type=bind,source={}/../web-1,target=/b2", own_dir.display()),
            format!("type=bind,source={},target=/b3", own_dir.parent().unwrap().display()),
            format!("type=bind,source={}/sub,target=/b4", own_dir.display()),
            "type=tmpfs,target=/t".into(),
        ];
        let got = mount_targets("/w", &["zidane-abc123:/v4".into()], &mounts, &["zidane-abc123".into()], std::slice::from_ref(&own_dir));
        let own: Vec<&str> = got.iter().filter(|m| m.per_instance).map(|m| m.target.as_str()).collect();
        assert_eq!(own, ["/home/dev/.config/zidane", "/b1", "/b2"], "the exact source, never its parent, a child or an untyped mount");

        let swapped = dir.join("shared-volumes/zidane/web-2");
        std::fs::create_dir_all(&swapped).unwrap();
        let recorded = swapped.canonicalize().unwrap();
        std::fs::remove_dir(&swapped).unwrap();
        std::os::unix::fs::symlink(dir.join("shared-volumes"), &swapped).unwrap();
        let link = std::fs::canonicalize(dir.join("shared-volumes/zidane")).unwrap().join("web-1-link");
        std::os::unix::fs::symlink(&own_dir, &link).unwrap();
        let mounts = [
            format!("type=bind,source={},target=/s1", recorded.display()),
            format!("type=bind,source={},target=/s2", link.display()),
            format!("type=bind,source={},target=/s3", dir.join("gone").display()),
        ];
        let got = mount_targets("/w", &[], &mounts, &[], &[recorded.clone(), own_dir.clone(), dir.join("gone")]);
        let own: Vec<&str> = got.iter().filter(|m| m.per_instance).map(|m| m.target.as_str()).collect();
        assert_eq!(own, ["/s2"], "by canonical source only: a recorded dir swapped for a symlink elsewhere, or gone, isn't trusted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unparseable_mount_counts_as_shared_and_one_without_a_target_covers_everything() {
        let mounts = [
            "type=volume,source=zidane-abc123,target=/home/dev/.config/zidane,volume-nocopy".to_string(),
            "type=volume,source=zidane-abc123,volume-subpath=x".into(),
        ];
        let got = mount_targets("/w", &["no-colon".into()], &mounts, &["zidane-abc123".into()], &[]);
        assert_eq!(
            got,
            [
                Mount { target: "/w".into(), per_instance: false },
                Mount { target: "/".into(), per_instance: false },
                Mount { target: "/home/dev/.config/zidane".into(), per_instance: false },
                Mount { target: "/".into(), per_instance: false },
            ]
        );
    }

    fn cache_side(caches: &str) -> Intercept {
        let config = crate::config::Config::parse(&format!("[sandbox.s]\nimage = \"x\"\ncaches = {caches}\n")).unwrap();
        let props = config.resolve_sandbox("s").unwrap().properties;
        let planned = instance::plan(&[], &[], None, None, None, &props.cache_hosts(), |_| unreachable!()).unwrap();
        let shared = planned.proxy.expect("a shared port");
        Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: planned.caches,
            git: planned.git,
            lfs: planned.lfs,
            proxy_env: Vec::new(),
            bundle: "/etc/ssl/certs/ca-certificates.crt".into(),
            installed: None,
        }
    }

    #[test]
    fn caches_without_claims_route_their_registries_through_the_shared_port() {
        let i = cache_side(r#"["cargo", "npm", "go"]"#);
        assert_eq!(i.caches, ["index.crates.io", "registry.npmjs.org", "static.crates.io"]);
        assert_eq!(i.bound_hosts(), i.caches);
        let env = side_env(&i, &[], &["db".into()]);
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
        assert_eq!(get("HTTPS_PROXY"), Some("http://127.0.0.1:29000"));
        assert_eq!(get("NO_PROXY"), Some("localhost,127.0.0.1,::1,db"));
        assert_eq!(get("NODE_EXTRA_CA_CERTS"), Some("/etc/ssl/certs/ca-certificates.crt"));
        assert_eq!(get("CARGO_HTTP_CAINFO"), Some("/etc/ssl/certs/ca-certificates.crt"));

        let i = cache_side(r#"["yarn"]"#);
        assert_eq!(i.caches, ["registry.npmjs.org", "registry.yarnpkg.com"]);
        assert!(!side_env(&i, &[], &[]).iter().any(|(k, _)| k == "CARGO_HTTP_CAINFO"));
    }

    #[test]
    fn a_claim_keeps_its_ca_variable_next_to_cache_hosts() {
        let mut claim = crate::credentials::home::tests::sentry();
        claim.wiring.ca = Some(crate::credentials::claim::Ca { env: "SENTRY_CA".into() });
        let kept = vec![("./s".to_string(), claim)];
        let cargo = vec!["index.crates.io".to_string(), "static.crates.io".to_string()];
        let planned = instance::plan(&sel(&kept), &[], None, None, None, &cargo, |_| Ok("p".into())).unwrap();
        let shared = planned.proxy.unwrap();
        assert_eq!(shared.hosts, ["de.sentry.io", "index.crates.io", "sentry.io", "static.crates.io", "us.sentry.io"]);
        let i = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: planned.caches,
            git: None,
            lfs: None,
            proxy_env: Vec::new(),
            bundle: "/b".into(),
            installed: None,
        };
        let env = side_env(&i, &sel(&kept), &[]);
        assert!(env.contains(&("SENTRY_CA".into(), "/b".into())), "{env:?}");
        assert!(env.contains(&("CARGO_HTTP_CAINFO".into(), "/b".into())), "{env:?}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unapproved_version_is_recorded_pending_and_refused() {
        use crate::credentials::home::{self, Entry, Home};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let claim = crate::credentials::home::tests::sentry();
        let kept = vec![("./s".to_string(), claim.clone())];
        let props = |toml: &str| {
            let config = crate::config::Config::parse(&format!("[sandbox.s]\nimage = \"x\"\n{toml}")).unwrap();
            config.resolve_sandbox("s").unwrap().properties
        };
        check_credentials_at(&path, &props(""), None, &sel(&kept), Unapproved::Refuse, None, &mut no_term()).unwrap();

        home::update(&path, |h: &mut Home| Ok(h.insert("sentry-work".into(), Entry::new("sentry", None)))).unwrap();
        let err = check_credentials_at(&path, &props(""), None, &sel(&kept), Unapproved::Refuse, None, &mut no_term()).unwrap_err();
        assert!(unapproved_stop(&err), "{err}");
        assert!(err.to_string().ends_with("run `devsandbox access approve sentry-work`, then try again"), "{err}");
        assert_eq!(home::load(&path).unwrap()["sentry-work"].pending[0].version, claim.version());
        let err = check_credentials_at(&path, &props(""), None, &sel(&kept), Unapproved::Refuse, Some("web"), &mut no_term()).unwrap_err();
        assert!(unapproved_stop(&err), "{err}");
        assert!(err.to_string().ends_with("run `devsandbox access approve sentry-work`, then `devsandbox rebuild web`"), "{err}");

        home::update(&path, |h: &mut Home| {
            let e = h.get_mut("sentry-work").unwrap();
            let v = e.pending[0].clone();
            Ok(e.approve(v))
        })
        .unwrap();
        check_credentials_at(&path, &props(""), None, &sel(&kept), Unapproved::Refuse, None, &mut no_term()).unwrap();
        home::update(&path, |h: &mut Home| Ok(h.insert("gh".into(), Entry::new("github", None)))).unwrap();
        let err = check_credentials_at(&path, &props("[sandbox.s.access.sentry]\ncredential = \"gh\"\n"), None, &sel(&kept), Unapproved::Refuse, None, &mut no_term())
            .unwrap_err()
            .to_string();
        assert!(err.contains("a `github` credential"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn token_kinds_are_checked_against_the_claim_and_the_home() {
        use crate::credentials::home::{self, Entry, Home, Version};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-as-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let gh = crate::credentials::home::tests::github();
        let kept = vec![("./gh".to_string(), gh.clone())];
        let props = |toml: &str| {
            let config = crate::config::Config::parse(&format!("[sandbox.s]\nimage = \"x\"\n{toml}")).unwrap();
            config.resolve_sandbox("s").unwrap().properties
        };
        let check = |toml: &str| check_credentials_at(&path, &props(toml), None, &sel(&kept), Unapproved::Refuse, None, &mut no_term()).map_err(|e| e.to_string());
        let app = "[sandbox.s.access.github]\nas = \"app\"\n";
        let user = "[sandbox.s.access.github]\nas = \"user\"\n";
        check("").unwrap();
        assert!(check(app).unwrap_err().contains("installation tokens: not supported yet!"));

        let mut entry = Entry::new("github", None);
        entry.approve(Version::of(&gh));
        home::update(&path, |h: &mut Home| Ok(h.insert("gh".into(), entry))).unwrap();
        check("").unwrap();
        check(user).unwrap();
        let err = check(app).unwrap_err();
        assert!(err.contains("credential `gh` offers `as = [\"user\"]`, not `app`"), "{err}");
        home::update(&path, |h: &mut Home| {
            h.get_mut("gh").unwrap().as_ = vec!["app".into()];
            Ok(())
        })
        .unwrap();
        assert!(check("").unwrap_err().contains("installation tokens"), "app when user isn't offered");
        assert!(check(user).unwrap_err().contains("offers `as = [\"app\"]`, not `user`"));

        let sentry = vec![("./s".to_string(), crate::credentials::home::tests::sentry())];
        let err = check_credentials_at(&path, &props("[sandbox.s.access.sentry]\nas = \"user\"\n"), None, &sel(&sentry), Unapproved::Refuse, None, &mut no_term())
            .unwrap_err()
            .to_string();
        assert!(err.contains("the `sentry` claim declares no token kinds"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_builtin_version_is_recorded_approved_without_asking() {
        use crate::credentials::home::{self, Entry, Home};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-builtin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let wiring = serde_json::json!({ "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"] } });
        let claim = crate::credentials::claim::parse("anthropic", &wiring).unwrap();
        let other = crate::credentials::claim::parse("anthropic", &serde_json::json!({ "phantom": { "env": ["Z"] } })).unwrap();
        let kept = instance::select(vec![("./cc".into(), claim.clone()), ("./z".into(), other)]).unwrap();
        let props = crate::config::Config::parse("[sandbox.s]\nimage = \"x\"\n").unwrap().resolve_sandbox("s").unwrap().properties;
        home::update(&path, |h: &mut Home| Ok(h.insert("claude".into(), Entry::new("anthropic", None)))).unwrap();
        for mode in [Unapproved::Refuse, Unapproved::FailOnAsk, Unapproved::Ask] {
            check_credentials_at(&path, &props, None, &kept, mode, None, &mut no_term()).unwrap();
        }
        let entry = home::load(&path).unwrap()["claude"].clone();
        assert_eq!(entry.approved.len(), 1, "recorded once");
        assert_eq!(entry.approved_claim(&claim.version()), Some(claim.canonical().as_str()));
        assert!(entry.pending.is_empty(), "never pending");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_credential_a_claim_resolves_to_gives_its_login_for_the_phantom_files() {
        use crate::credentials::home::{self, Entry, Home};
        use crate::credentials::store::{IdClaims, OAuthToken, Record, Secret, Store};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-held-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = home::path(&dir);
        let kept = instance::select(vec![("./codex".into(), instance::tests::codex()), ("./claude-code".into(), crate::credentials::claim::parse("anthropic", &serde_json::json!({ "phantom": { "env": ["T"] } })).unwrap())]).unwrap();
        assert_eq!(kept.iter().map(instance::needs_login).collect::<Vec<_>>(), [true, false], "only a file with login variables reads the store");
        assert!(no_credential(&kept[0], "chatgpt").ends_with("its tool can log in itself now, or `devsandbox login chatgpt` stores one and the next rebuild writes the phantom file filled from it"));
        assert!(no_credential(&kept[1], "claude").ends_with("no rebuild needed"));
        let props = crate::config::Config::parse("[sandbox.s]\nimage = \"x\"\n").unwrap().resolve_sandbox("s").unwrap().properties;
        let check = || check_credentials_at(&path, &props, None, &kept, Unapproved::Refuse, None, &mut no_term()).unwrap();
        assert_eq!(check(), [None, None]);
        home::update(&path, |h: &mut Home| Ok(h.insert("chatgpt".into(), Entry::new("chatgpt", None)))).unwrap();
        assert_eq!(check(), [Some("chatgpt".to_string()), None]);

        let login = instance::tests::chatgpt_login("acct-1");
        let (header, claims) = login.id.clone().unwrap();
        let record = OAuthToken {
            access_token: Secret::new(login.access.clone()),
            refresh_token: Some(Secret::new("rt_REAL".into())),
            expires_at: login.expires_at,
            refresh_expires_at: None,
            token_url: "https://auth.openai.com/oauth/token".into(),
            client_id: "app_EMoamEEZ73f0CkXaXp7hrann".into(),
            scope: None,
            body: crate::credentials::claim::Body::Json,
            id_claims: Some(IdClaims { header, claims }),
        };
        let store = Store::in_data(&dir);
        store.put("chatgpt", &Record::OAuth(record)).unwrap();
        store.put("pasted", &Record::token(Secret::new("sk-x".into()))).unwrap();
        let instance::Held::Login(held) = held_in(&dir, "chatgpt") else { panic!("a login") };
        assert_eq!((held.access, held.expires_at, held.refresh, held.id), (login.access, login.expires_at, true, login.id));
        let why = |name: &str| match held_in(&dir, name) {
            instance::Held::Unusable(why) => why,
            _ => panic!("{name}: unusable"),
        };
        assert_eq!(why("pasted"), "credential `pasted` holds a pasted token, not a login");
        assert_eq!(why("gone"), "credential `gone` holds no secret");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn no_term() -> crate::commands::login::tests::Script {
        crate::commands::login::tests::Script::new(false, &[], None)
    }

    #[cfg(unix)]
    #[test]
    fn an_unapproved_version_is_asked_about_or_failed_for_the_client() {
        use crate::commands::login::tests::Script;
        use crate::credentials::home::{self, Entry, Home, Version};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-ask-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let old = crate::credentials::home::tests::sentry();
        let mut new = old.clone();
        new.pinned.never.pop();
        let kept = vec![("./s".to_string(), new.clone())];
        let props = crate::config::Config::parse("[sandbox.s]\nimage = \"x\"\n").unwrap().resolve_sandbox("s").unwrap().properties;
        let mut entry = Entry::new("sentry", None);
        entry.approve(Version::of(&old));
        home::update(&path, |h: &mut Home| Ok(h.insert("sentry-work".into(), entry))).unwrap();
        let approved = || home::load(&path).unwrap()["sentry-work"].approved_claim(&new.version()).is_some();
        let check = |mode, term: &mut Script| check_credentials_at(&path, &props, None, &sel(&kept), mode, None, term);

        let err = check(Unapproved::FailOnAsk, &mut Script::new(true, &[], None)).unwrap_err();
        let message = err.downcast_ref::<NeedsApproval>().expect("NeedsApproval").0.clone();
        assert_eq!(parse_unapproved(&message), Some(("sentry-work".into(), new.version()[..12].to_string())));
        assert!(!message.contains("access approve"), "the client adds it on a no: {message}");
        assert!(unapproved_stop(&err));
        assert!(refusal(&message, "sentry-work", None).ends_with("run `devsandbox access approve sentry-work`, then try again"));

        let err = check(Unapproved::Ask, &mut no_term()).unwrap_err().to_string();
        assert!(err.contains("run `devsandbox access approve sentry-work`"), "{err}");

        let mut term = Script::new(true, &["Refuse"], None);
        let err = check(Unapproved::Ask, &mut term).unwrap_err();
        assert!(unapproved_stop(&err), "a no is a refusal: {err}");
        let err = err.to_string();
        assert!(err.contains("run `devsandbox access approve sentry-work`"), "{err}");
        assert!(term.shown.contains("against approved"), "{}", term.shown);
        assert!(term.shown.ends_with("Approve this claim for `sentry-work`?"), "{}", term.shown);
        assert!(!approved());
        assert_eq!(home::load(&path).unwrap()["sentry-work"].pending.len(), 1);

        check(Unapproved::Ask, &mut Script::new(true, &["Approve"], None)).unwrap();
        assert!(approved());
        assert!(home::load(&path).unwrap()["sentry-work"].pending.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
