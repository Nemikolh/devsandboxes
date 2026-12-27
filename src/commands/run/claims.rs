//! `run`'s side of credential claims
//! (docs/architecture/instances/images-and-features.md, *Credential claims*):
//! which of the features' and devsandbox's native claims ([`with_native`])
//! apply here, the home's credential and approval each resolves to, and the
//! phantoms, listeners, env and phantom files the instance gets
//! (`credentials::instance`, pure); for intercept claims and the package
//! cache's hosts the shared proxy port, its env, and the member CA's trust
//! (`credentials::trust`); for git-host claims git's own port, its settings
//! and the boot check (`credentials::git`).
//!
//! `Unapproved` is what `run` does with a claim version its credential hasn't
//! approved, once recorded pending: `Refuse` (off a TTY, `--json`, the
//! dashboard, `rebuild`) names `devsandbox access approve`; `Ask` (`run`
//! in-process on a TTY) shows the review on this terminal and a yes lets the
//! run go on; `FailOnAsk` (`run --fail-on-ask`, the daemon's `run` with
//! `ask`) fails with `NeedsApproval` so the verb client asks on its own
//! terminal and resends. A claim with no credential here is wired anyway,
//! so a later `login` works without a rebuild; a native one no feature
//! wires warns nothing then, nor fails the run on a broken credential. A
//! placed instance's claims go to its placer's home (`wire_placed`).

use std::path::Path;

use anyhow::Result;

use crate::config::{parse_shorthand, SandboxProperties};
use crate::credentials::claim::Claim;
use crate::credentials::instance::{self, Intercept, InstanceClaim, Mount, NATIVE_WIRING, Selected};
use crate::runtime::{Backend, ContainerRef};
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
    pub(super) resend: Option<instance::Resend>,
}

pub(super) struct MemberCert {
    pub(super) pem: String,
    pub(super) grew: bool,
}

pub(super) struct Proxying<'a> {
    pub rt: &'a dyn Backend,
    pub(super) image: &'a str,
    pub(super) isolation_args: &'a [String],
    pub(super) proxy_env: Vec<(String, String)>,
    pub(super) aliases: Vec<String>,
    pub(super) run_env_keys: Vec<String>,
    pub(super) owners: Vec<String>,
}

#[allow(clippy::too_many_arguments, reason = "wiring reads the sandbox, the instance's prior record, the found credentials, the proxy and approval modes and the placement")]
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
    placement: Option<&str>,
) -> Result<Wired> {
    let incarnation = match prior.and_then(|i| i.incarnation.clone()) {
        Some(kept) => kept,
        None => instance::mint_incarnation()?,
    };
    let mut wired =
        Wired { incarnation, claims: Vec::new(), intercept: None, ca: None, env: Vec::new(), git: Vec::new(), resend: None };
    let (kept, home_of) = match found.is_empty() {
        true => (Vec::new(), Home::Here),
        false => brokered_here(dir, instance::select(found)?, placement)?,
    };
    let cache_hosts = match cfg!(unix) && crate::devsbd::embedded() {
        true => props.cache_hosts(),
        false => Vec::new(),
    };
    if kept.is_empty() && cache_hosts.is_empty() {
        return Ok(wired);
    }
    let credentials = match (&home_of, kept.is_empty()) {
        (Home::Here, false) => check_credentials(props, profile, &kept, unapproved, prior.map(|_| instance))?,
        _ => Vec::new(),
    };
    #[cfg(unix)]
    if let Some(prior) = prior {
        warn_replaced(instance, prior, &granted_of(&kept, &credentials));
    }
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
    #[cfg(unix)]
    if let Home::Placer { member, placement } = &home_of {
        let asked = |wire: &crate::serve::fleet::wiring::WireRequest| {
            crate::serve::fleet::wiring::ask(&crate::serve::endpoint::socket_dir()?, member, placement, wire)
        };
        let at = PlacedAt { home, owner, targets, lfs: planned.lfs, placer: member, instance, rebuilt: prior.is_some() };
        wired.resend = wire_placed(&kept, &mut claims, &at, now, asked)?;
    }
    for (selected, record) in kept.iter().zip(claims.iter()) {
        wired.env.extend(instance::env(selected, record));
    }
    for ((selected, record), credential) in kept.iter().zip(claims.iter_mut()).zip(&credentials) {
        let held = held(selected, credential.as_deref());
        if let instance::Held::Login(login) = &held {
            instance::mint_file_phantoms(selected, record, login, home, targets, instance::mint_phantom)?;
        }
        let rendered = instance::render_files(selected, record, home, owner, targets, &held, now);
        for w in &rendered.warnings {
            super::notes::noted!("warning: {w}");
        }
        for n in rendered.notes() {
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
            bundle: probe_bundle(proxying.rt, proxying.image, proxying.isolation_args),
            installed: None,
            secret: None,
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
fn probe_bundle(rt: &dyn Backend, image: &str, isolation_args: &[String]) -> String {
    use crate::credentials::trust;
    let script = crate::runtime::fixed_path(trust::PROBE_SCRIPT);
    let mut args = vec!["run", "--rm", "--pull=never", "--network=none"];
    args.extend(isolation_args.iter().map(String::as_str));
    args.extend(["--user", "0:0", "--entrypoint", crate::runtime::SH, image, "-c", &script]);
    let found = rt.output_quiet(&args).ok().and_then(|out| trust::parse_probe(&out));
    found.unwrap_or(trust::DEFAULT_BUNDLE).to_string()
}

#[cfg(not(unix))]
fn probe_bundle(_: &dyn Backend, _: &str, _: &[String]) -> String {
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
pub(super) fn install_trust(rt: &dyn Backend, container: &str, intercept: &mut Intercept, pem: &str) {
    match install_in(rt, container, &intercept.bundle, pem) {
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
fn install_in(rt: &dyn Backend, container: &str, bundle: &str, pem: &str) -> Result<(), String> {
    use crate::credentials::trust;
    let script = crate::runtime::fixed_path(trust::INSTALL_SCRIPT);
    let args = ["exec", "-i", "-u", "root", container, crate::runtime::SH, "-c", &script, "sh", bundle];
    rt.run_with_stdin(&args, trust::install_input(pem).as_bytes()).map_err(|e| format!("{e:#}"))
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
        let Some(container) = info.container_ref() else { continue };
        if container.backend().is_running(&container.name).ok().flatten() == Some(true) {
            reinstall(key, &container, intercept, pem, &fingerprint);
        }
    }
}

#[cfg(unix)]
fn reinstall(key: &str, container: &ContainerRef, intercept: &Intercept, pem: &str, fingerprint: &str) {
    if let Err(e) = install_in(container.backend(), &container.name, &intercept.bundle, pem) {
        super::notes::noted!("{}", install_warning(&container.name, &intercept.bound_hosts(), &e));
        return;
    }
    let saved = crate::state::State::update(|state| {
        if let Some(i) = state.instances.get_mut(key).and_then(|i| i.intercept.as_mut()) {
            i.installed = Some(fingerprint.to_string());
        }
        Ok(())
    });
    if let Err(e) = saved {
        super::notes::noted!("note: couldn't record the member CA installed in `{}`: {e:#}", container.name);
    }
}

#[cfg(unix)]
pub(crate) fn refresh_trust(key: &str, info: &Instance) {
    let (Some(intercept), Some(container)) = (&info.intercept, info.container_ref()) else { return };
    let Some(cert) = member_cert(&intercept.bound_hosts()) else { return };
    let fingerprint = crate::credentials::trust::fingerprint(&cert.pem);
    if intercept.installed.as_deref() != Some(fingerprint.as_str()) {
        reinstall(key, &container, intercept, &cert.pem, &fingerprint);
    }
    if cert.grew {
        reinstall_running(key, &cert.pem);
    }
}

#[cfg(unix)]
pub(crate) fn warn_replaced_on_start(key: &str, info: &Instance, props: &SandboxProperties) {
    let Ok(data) = data_dir() else { return };
    for line in replaced_on_start(&data, key, info, props) {
        super::notes::noted!("{line}");
    }
}

#[cfg(unix)]
fn replaced_on_start(data: &Path, key: &str, info: &Instance, props: &SandboxProperties) -> Vec<String> {
    let Some(incarnation) = info.incarnation.as_deref().filter(|_| info.placement.is_none()) else { return Vec::new() };
    let wired: Vec<&str> = info.claims.iter().map(|c| c.kind.as_str()).collect();
    let home = crate::credentials::home::path(data);
    let granted = |kinds: &[&str]| granted_in(&home, props, info.profile.as_deref(), kinds);
    replaced_lines(data, key, &info.instance_id, incarnation, &wired, granted)
}

#[cfg(unix)]
fn granted_of<'a>(kept: &'a [Selected], credentials: &[Option<String>]) -> Vec<&'a str> {
    kept.iter().zip(credentials).filter(|(_, c)| c.is_some()).map(|(s, _)| s.claim.kind.as_str()).collect()
}

#[cfg(unix)]
fn warn_replaced(instance: &str, prior: &Instance, granted: &[&str]) {
    let (Some(incarnation), Ok(data)) = (prior.incarnation.as_deref(), data_dir()) else { return };
    let all = |kinds: &[&str]| kinds.iter().map(|k| k.to_string()).collect();
    for line in replaced_lines(&data, instance, &prior.instance_id, incarnation, granted, all) {
        super::notes::noted!("{line}");
    }
}

#[cfg(unix)]
fn replaced_lines(
    data: &Path,
    instance: &str,
    instance_id: &str,
    incarnation: &str,
    wired: &[&str],
    granted: impl FnOnce(&[&str]) -> Vec<String>,
) -> Vec<String> {
    use crate::credentials::{builtin, replaced};
    match replaced::load(&replaced::path(data)) {
        Ok(recorded) => {
            let kinds: Vec<&str> = recorded.kinds_of(instance_id, incarnation).into_iter().filter(|k| wired.contains(k)).collect();
            if kinds.is_empty() {
                return Vec::new();
            }
            let granted = granted(&kinds);
            kinds.into_iter().filter(|k| granted.iter().any(|g| g == k)).map(|k| replaced_warning(instance, k)).collect()
        }
        Err(e) => {
            let bare: Vec<&str> =
                wired.iter().copied().filter(|k| builtin::by_kind(k).is_some_and(|c| !c.pinned.bare.is_empty())).collect();
            if bare.is_empty() || granted(&bare).is_empty() {
                return Vec::new();
            }
            vec![format!("warning: {e:#}: the logins `{instance}` held before the host's aren't known")]
        }
    }
}

#[cfg(unix)]
fn granted_in(home: &Path, props: &SandboxProperties, profile: Option<&str>, kinds: &[&str]) -> Vec<String> {
    use crate::credentials::home as creds;
    let Ok(loaded) = creds::load(home) else { return Vec::new() };
    let granted = |kind: &str| {
        let named = props.access.as_ref().and_then(|a| a.get(kind)).and_then(|a| a.credential.as_deref());
        matches!(creds::resolve(&loaded, kind, named, profile), Ok(Some(_)))
    };
    kinds.iter().filter(|k| granted(k)).map(|k| k.to_string()).collect()
}

#[cfg(unix)]
fn replaced_warning(instance: &str, kind: &str) -> String {
    let revoke = crate::credentials::builtin::by_kind(kind).and_then(|c| c.pinned.revoke.as_deref());
    format!(
        "warning: {instance} still holds its own login from before the host's ({kind}): devsandbox uses the host's, \
         but the sandbox's token stays valid until you revoke it ({}); deleting the agent's token file doesn't revoke it",
        revoke.unwrap_or("in the provider's connected apps")
    )
}

#[cfg(unix)]
pub(super) fn install_git_config(rt: &dyn Backend, container: &str, entries: &[(String, String)]) {
    use crate::credentials::git;
    if entries.is_empty() {
        return;
    }
    let script = crate::runtime::fixed_path(git::SYSTEM_SCRIPT);
    let args = ["exec", "-i", "-u", "root", container, crate::runtime::SH, "-c", &script];
    if let Err(e) = rt.run_with_stdin(&args, git::system_config(entries).as_bytes()) {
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
    let Some(container) = info.container_ref() else { return Vec::new() };
    let argv = crate::commands::exec::exec_argv_with(&container.name, info, false, false, &cmd, false);
    let out = container.backend().output_quiet(&argv.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default();
    out.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect()
}

#[cfg(not(unix))]
pub(crate) fn git_check(_: &Instance, _: bool) -> Vec<String> {
    Vec::new()
}

enum Home {
    Here,
    #[cfg(unix)]
    Placer { member: String, placement: String },
}

fn skipped(kept: &[Selected], why: &str) {
    for s in kept.iter().filter(|s| s.wired_by_feature()) {
        super::notes::noted!("warning: {}: the `{}` claim {why}: skipped", features_label(&s.features(), &s.claim.kind), s.claim.kind);
    }
}

#[cfg(unix)]
fn brokered_here(dir: &Path, kept: Vec<Selected>, placement: Option<&str>) -> Result<(Vec<Selected>, Home)> {
    let data = data_dir()?;
    if crate::worker_policy::fleet_root_of(&data, dir)?.is_none() {
        return Ok((kept, Home::Here));
    }
    let not_yet = format!("isn't brokered on a placed instance ({})", crate::NOT_SUPPORTED_YET);
    let (Some(member), Some(placement)) = (crate::serve::fleet::packages::placer_of(&data, dir), placement) else {
        skipped(&kept, &not_yet);
        return Ok((Vec::new(), Home::Here));
    };
    let (kept, base_url): (Vec<Selected>, Vec<Selected>) =
        kept.into_iter().partition(|s| s.claim.pinned.mode == crate::credentials::claim::Mode::Intercept);
    skipped(&base_url, &not_yet);
    Ok((kept, Home::Placer { member, placement: placement.to_string() }))
}

#[cfg(not(unix))]
fn brokered_here(_: &Path, kept: Vec<Selected>, _: Option<&str>) -> Result<(Vec<Selected>, Home)> {
    skipped(&kept, "needs the host daemon, which is unix-only");
    Ok((Vec::new(), Home::Here))
}

#[cfg(unix)]
struct PlacedAt<'a> {
    home: &'a str,
    owner: &'a str,
    targets: &'a [Mount],
    lfs: Option<u16>,
    placer: &'a str,
    instance: &'a str,
    rebuilt: bool,
}

#[cfg(unix)]
fn wire_request(kept: &[Selected], claims: &[InstanceClaim], at: &PlacedAt) -> crate::serve::fleet::wiring::WireRequest {
    use crate::serve::fleet::wiring::{WireClaim, WireRequest};
    let claims = kept
        .iter()
        .zip(claims)
        .map(|(s, r)| WireClaim {
            kind: r.kind.clone(),
            features: r.features.clone(),
            claim: r.claim.clone(),
            phantom: r.phantom.clone(),
            minted: r.minted.clone(),
            files: instance::login_files(s, at.home, at.targets)
                .into_iter()
                .map(|(feature, f)| instance::Template { feature: feature.to_string(), path: f.path.clone(), template: f.template.clone() })
                .collect(),
        })
        .collect();
    WireRequest { claims, home: at.home.to_string(), instance: at.instance.to_string(), lfs: at.lfs }
}

#[cfg(unix)]
fn wire_placed(
    kept: &[Selected],
    claims: &mut [InstanceClaim],
    at: &PlacedAt,
    now: u64,
    ask: impl FnOnce(&crate::serve::fleet::wiring::WireRequest) -> Result<crate::serve::fleet::wiring::WireAnswer>,
) -> Result<Option<instance::Resend>> {
    use crate::serve::fleet::wiring;
    if kept.is_empty() {
        return Ok(None);
    }
    let request = wire_request(kept, claims, at);
    let (answer, resend) = match ask(&request) {
        Ok(answer) => (answer, None),
        Err(e) => {
            let kinds: Vec<String> = claims.iter().map(|c| format!("`{}`", c.kind)).collect();
            super::notes::noted!(
                "warning: `{}`, which placed this sandbox, wasn't asked about its claims ({e:#}): {} wired with no \
                 credential; it is asked again once reachable",
                at.placer,
                kinds.join(", ")
            );
            (Default::default(), Some(wiring::resend_of(&request, at.owner)))
        }
    };
    if let Some(r) = &answer.refused {
        return Err(Refused(placed_refusal(&r.why, &r.credential, at.placer, at.rebuilt.then_some(at.instance))).into());
    }
    for line in &answer.notes {
        super::notes::noted!("{line}");
    }
    for (selected, record) in kept.iter().zip(claims.iter_mut()) {
        let rendered = instance::render_files(selected, record, at.home, at.owner, at.targets, &instance::Held::Nothing, now);
        for w in rendered.warnings {
            super::notes::noted!("warning: {w}");
        }
        record.files = rendered.files;
        let why = answer.claims.iter().find(|c| c.kind == record.kind).and_then(|c| c.why.as_deref());
        if let Some(why) = why {
            super::notes::noted!(
                "warning: {}: the `{}` claim is wired with no credential: `{}` refused it: {why}",
                features_label(&selected.features(), &record.kind),
                record.kind,
                at.placer
            );
        }
    }
    wiring::apply(claims, &request, &answer, at.owner);
    Ok(resend)
}

#[cfg(unix)]
fn placed_refusal(why: &str, credential: &str, placer: &str, rebuilt: Option<&str>) -> String {
    let then = match rebuilt {
        Some(instance) => format!("`devsandbox rebuild {instance}`"),
        None => "try again".to_string(),
    };
    format!("{why}: run `devsandbox access approve {credential}` on `{placer}`, which placed this sandbox, then {then}")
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
pub(crate) fn found_at(props: &SandboxProperties, root: &Path) -> Result<instance::Found> {
    use anyhow::Context;
    let enabled = super::image::enabled_features(props, |reference, source| {
        crate::features::resolve(source, root).with_context(|| format!("fetching feature `{reference}`"))
    });
    let mut found = Vec::new();
    for (reference, feature) in enabled {
        found.extend(feature?.metadata.credentials.iter().map(|c| (reference.clone(), c.clone())));
    }
    Ok(found)
}

pub(super) fn with_native(found: instance::Found, props: &SandboxProperties, input: &super::native::Input) -> instance::Found {
    add_native(found, super::native::wired(input, props.access.as_ref()))
}

fn add_native(mut found: instance::Found, natives: impl IntoIterator<Item = &'static Claim>) -> instance::Found {
    found.extend(natives.into_iter().map(|c| (NATIVE_WIRING.to_string(), c.clone())));
    found
}

#[cfg(unix)]
pub(super) fn has_claims(props: &SandboxProperties, profile: Option<&str>, found: &instance::Found) -> bool {
    let home = || data_dir().map(|data| crate::credentials::home::path(&data));
    has_claims_at(home, props, profile, found)
}

#[cfg(not(unix))]
pub(super) fn has_claims(_: &SandboxProperties, _: Option<&str>, found: &instance::Found) -> bool {
    found.iter().any(|(label, _)| label != NATIVE_WIRING)
}

#[cfg(unix)]
fn has_claims_at(
    home: impl FnOnce() -> Result<std::path::PathBuf>,
    props: &SandboxProperties,
    profile: Option<&str>,
    found: &instance::Found,
) -> bool {
    use crate::credentials::home as creds;
    if found.iter().any(|(label, _)| label != NATIVE_WIRING) {
        return true;
    }
    let natives: Vec<&str> = found.iter().map(|(_, c)| c.kind.as_str()).collect();
    if natives.is_empty() {
        return false;
    }
    let Ok(loaded) = home().and_then(|path| creds::load(&path)) else { return false };
    natives.into_iter().any(|kind| {
        let named = props.access.as_ref().and_then(|a| a.get(kind)).and_then(|a| a.credential.as_deref());
        matches!(creds::resolve(&loaded, kind, named, profile), Ok(Some(_)))
    })
}

#[cfg(unix)]
pub(crate) fn held_in(data: &Path, name: &str) -> instance::Held {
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
    check_credentials_for(path, props, profile, kept, mode, rebuilt, term, None)
}

#[cfg(unix)]
pub(crate) struct Asked<'a> {
    pub(crate) placer: &'a str,
    pub(crate) origin: &'a crate::credentials::home::Origin,
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments, reason = "the check reads the home, the sandbox, the profile and the approval mode, and words its notes for a placed sandbox")]
pub(crate) fn check_credentials_for(
    path: &Path,
    props: &SandboxProperties,
    profile: Option<&str>,
    kept: &[Selected],
    mode: Unapproved,
    rebuilt: Option<&str>,
    term: &mut dyn crate::commands::login::Term,
    asked: Option<&Asked>,
) -> Result<Vec<Option<String>>> {
    use crate::credentials::home;
    let creds = home::load(path)?;
    use crate::credentials::{claim::TokenKind, tokens};
    let mut check = |s: &Selected| -> Result<Option<String>> {
        let (claim, label) = (&s.claim, features_label(&s.features(), &s.claim.kind));
        let kind = claim.kind.as_str();
        let access = props.access.as_ref().and_then(|a| a.get(kind));
        let named = access.and_then(|a| a.credential.as_deref());
        let wanted = access.and_then(|a| a.as_.as_deref()).map(TokenKind::parse).transpose()?;
        let Some(found) = home::resolve(&creds, kind, named, profile)? else {
            let any = [TokenKind::App, TokenKind::User];
            tokens::pick(claim.pinned.tokens.as_ref(), &any, wanted, kind, named.unwrap_or(kind))?;
            match asked {
                _ if !s.wired_by_feature() => {}
                Some(a) => super::notes::noted!(
                    "warning: {label}: no `{kind}` credential on `{}`, which placed this sandbox: the claim is wired with none",
                    a.placer
                ),
                None => super::notes::noted!("warning: {label}: no `{kind}` credential here: {}", no_credential(s, named.unwrap_or(kind))),
            }
            return Ok(None);
        };
        let (name, entry) = (found.name, found.entry);
        let version = claim.version();
        if s.builtin && entry.approved_claim(&version).is_none() {
            home::update(path, |h| home::record_builtin(h, name, &claim.canonical()))?;
        } else if entry.approved_claim(&version).is_none() {
            settle_unapproved(path, name, s, mode, rebuilt, term, asked.map(|a| a.origin))?;
        }
        tokens::pick(claim.pinned.tokens.as_ref(), &tokens::offered(&entry.as_)?, wanted, kind, name)?;
        Ok(Some(found.key.to_string()))
    };
    let mut resolved = Vec::new();
    for s in kept {
        match check(s) {
            Ok(credential) => resolved.push(credential),
            Err(e) if native_only(s) => {
                wired_without(s, &e);
                resolved.push(None);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(resolved)
}

#[cfg(unix)]
fn native_only(s: &Selected) -> bool {
    s.native() && !s.wired_by_feature()
}

#[cfg(unix)]
fn wired_without(s: &Selected, why: &anyhow::Error) {
    let kind = &s.claim.kind;
    super::notes::noted!("warning: {}: the `{kind}` claim is wired with no credential: {why:#}", features_label(&s.features(), kind));
}

#[cfg(unix)]
fn settle_unapproved(
    path: &Path,
    name: &str,
    s: &Selected,
    mode: Unapproved,
    rebuilt: Option<&str>,
    term: &mut dyn crate::commands::login::Term,
    origin: Option<&crate::credentials::home::Origin>,
) -> Result<()> {
    use crate::credentials::home;
    let (canonical, version) = (s.claim.canonical(), s.claim.version());
    home::update(path, |h| home::record_pending_from(h, name, &canonical, origin))?;
    let what = unapproved(name, &s.wirings[0].0, &s.claim.kind, &version);
    match mode {
        Unapproved::FailOnAsk => Err(NeedsApproval(what).into()),
        Unapproved::Ask if term.tty() => match crate::commands::access::ask_approve(path, name, Some(&version), term)? {
            true => Ok(()),
            false => Err(Refused(refusal(&what, name, rebuilt)).into()),
        },
        Unapproved::Ask | Unapproved::Refuse => Err(Refused(refusal(&what, name, rebuilt)).into()),
    }
}

#[cfg(unix)]
pub(super) fn approve_before_build(
    dir: &Path,
    props: &SandboxProperties,
    profile: Option<&str>,
    rebuilt: Option<&str>,
    unapproved: Unapproved,
) -> Result<()> {
    let data = data_dir()?;
    if crate::worker_policy::fleet_root_of(&data, dir)?.is_some() {
        return Ok(());
    }
    let found = found_at(props, dir)?;
    if found.is_empty() {
        return Ok(());
    }
    let path = crate::credentials::home::path(&data);
    approve_pending(&path, props, profile, &instance::select(found)?, unapproved, rebuilt, &mut crate::commands::login::Stdio)
}

#[cfg(not(unix))]
pub(super) fn approve_before_build(_: &Path, _: &SandboxProperties, _: Option<&str>, _: Option<&str>, _: Unapproved) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
fn approve_pending(
    path: &Path,
    props: &SandboxProperties,
    profile: Option<&str>,
    kept: &[Selected],
    mode: Unapproved,
    rebuilt: Option<&str>,
    term: &mut dyn crate::commands::login::Term,
) -> Result<()> {
    use crate::credentials::home;
    let approvable: Vec<&Selected> = kept.iter().filter(|s| !s.builtin).collect();
    if approvable.is_empty() {
        return Ok(());
    }
    let creds = home::load(path)?;
    for s in approvable {
        let kind = s.claim.kind.as_str();
        let named = props.access.as_ref().and_then(|a| a.get(kind)).and_then(|a| a.credential.as_deref());
        let Some(found) = home::resolve(&creds, kind, named, profile)? else { continue };
        if found.entry.approved_claim(&s.claim.version()).is_none() {
            settle_unapproved(path, found.name, s, mode, rebuilt, term, None)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn profile_secrets_upgrade_note(config: &crate::config::Config) {
    let declared: Vec<&str> = config.profiles.keys().map(String::as_str).collect();
    if let (Ok(data), Ok(state)) = (data_dir(), crate::state::State::path()) {
        profile_secrets_upgrade_note_at(&crate::credentials::home::path(&data), &state, &declared);
    }
}

#[cfg(unix)]
fn profile_secrets_upgrade_note_at(home: &Path, state: &Path, declared: &[&str]) {
    let Ok(creds) = crate::credentials::home::load(home) else { return };
    let lines = crate::state::State::update_at(state, |s| {
        let mut known = crate::credentials::home::Known::of_host(state.parent().unwrap_or(state), s);
        known.profiles.extend(declared.iter().map(|p| p.to_string()));
        let mut lines = Vec::new();
        for (name, entry) in &creds {
            let users = known.shared_users(entry);
            let profileless = known.shared_by_profileless(entry);
            if users.is_empty() || users.len() + usize::from(profileless) < 2 || s.profile_secrets_upgrade_noted.contains(name) {
                continue;
            }
            s.profile_secrets_upgrade_noted.insert(name.clone());
            let also = if profileless { " and instances without a profile" } else { "" };
            lines.push(format!(
                "note: credential `{name}`'s shared secret serves profiles {}{also}: a login from a sandbox on one of \
                 those profiles now adds that profile's own secret (`{name}@<profile>`) instead of replacing the shared \
                 one; `devsandbox login {name} --shared` replaces the shared one",
                users.join(", ")
            ));
        }
        Ok(lines)
    });
    for line in lines.unwrap_or_default() {
        super::notes::noted!("{line}");
    }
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

pub(crate) fn features_label(features: &[String], kind: &str) -> String {
    let refs: Vec<&String> = features.iter().filter(|f| *f != NATIVE_WIRING).collect();
    let by_features = match refs[..] {
        [] => None,
        [one] => Some(instance::wiring_label(one, kind)),
        ref many => Some(format!("features {}", many.iter().map(|f| format!("`{f}`")).collect::<Vec<_>>().join(", "))),
    };
    let native = features.iter().any(|f| f == NATIVE_WIRING).then(|| instance::wiring_label(NATIVE_WIRING, kind));
    match (by_features, native) {
        (Some(f), Some(n)) => format!("{f} and {n}"),
        (f, n) => f.or(n).unwrap_or_default(),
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

pub(super) fn warn_foreign_files(rt: &dyn Backend, container: &str, claims: &[InstanceClaim]) {
    const SCRIPT: &str = "if [ -L \"$1\" ] || { [ -e \"$1\" ] && ! { [ -f \"$1\" ] && grep -qF -- \"$2\" \"$1\"; }; }; \
                          then echo foreign; fi";
    for (claim, file) in claims.iter().flat_map(|c| c.files.iter().map(move |f| (c, f))) {
        let script = crate::runtime::fixed_path(SCRIPT);
        let args =
            ["exec", "-u", &file.owner, container, crate::runtime::SH, "-c", &script, "sh", &file.path, &claim.phantom];
        if rt.output_quiet(&args).is_ok_and(|out| out.trim() == "foreign") {
            super::notes::noted!(
                "warning: `{}` is already in the image and not a phantom file: left alone, so the `{}` claim's \
                 tools there won't use the broker",
                file.path, claim.kind
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::credentials::builtin::native as all_natives;
    use crate::credentials::instance::sel;

    fn test_native() -> impl Iterator<Item = &'static Claim> {
        all_natives().filter(|c| c.kind == "native-test")
    }

    fn props_of(toml: &str) -> SandboxProperties {
        crate::config::Config::parse(&format!("[sandbox.s]\nimage = \"x\"\n{toml}")).unwrap().resolve_sandbox("s").unwrap().properties
    }

    #[test]
    fn natives_are_added_after_the_features_claims_only_where_run_wires_them() {
        let sentry = vec![("./s".to_string(), crate::credentials::home::tests::sentry())];
        assert_eq!(add_native(sentry.clone(), []), sentry);
        let added = add_native(sentry.clone(), all_natives());
        let labels: Vec<(&str, &str)> = added.iter().map(|(l, c)| (l.as_str(), c.kind.as_str())).collect();
        assert_eq!(
            labels,
            [
                ("./s", "sentry"),
                (NATIVE_WIRING, "mcp:linear"),
                (NATIVE_WIRING, "mcp:notion"),
                (NATIVE_WIRING, "mcp:sentry"),
                (NATIVE_WIRING, "mcp:cloudflare"),
                (NATIVE_WIRING, "mcp:intercom"),
                (NATIVE_WIRING, "mcp:intercom-eu"),
                (NATIVE_WIRING, "mcp:paypal"),
                (NATIVE_WIRING, "mcp:stripe"),
                (NATIVE_WIRING, "mcp:atlassian"),
                (NATIVE_WIRING, "native-test")
            ]
        );
        assert_eq!(added[10].1, crate::credentials::builtin::tests::native_claim());

        let input = |helper, enabled: &str| {
            let props = props_of(enabled);
            let input = super::super::native::Input {
                helper,
                placed: false,
                home: None,
                intercepted: false,
                layers: Vec::new(),
                remote: Vec::new(),
                injected: None,
            };
            with_native(Vec::new(), &props, &input).len()
        };
        assert_eq!(input(true, ""), 10);
        assert_eq!(input(false, ""), 0);
        assert_eq!(input(true, "[sandbox.s.access.native-test]\nenabled = false\n"), 9, "opted out");
        #[cfg(unix)]
        {
            let found = found_at(&props_of(""), Path::new("/nonexistent")).unwrap();
            assert!(found.is_empty(), "the features' claims only, never a native one: {found:?}");
        }
    }

    #[test]
    fn a_skipped_native_claim_no_feature_wires_warns_nothing() {
        let natives = instance::select(add_native(Vec::new(), all_natives())).unwrap();
        let ((), lines) = crate::commands::run::notes::capture(|| skipped(&natives, "isn't brokered here"));
        assert!(lines.is_empty(), "{lines:?}");
        let wired = crate::credentials::claim::parse("native-test", &serde_json::json!({ "phantom": { "env": ["NATIVE_TOKEN"] } })).unwrap();
        let joined = instance::select(add_native(vec![("./agent".into(), wired)], all_natives())).unwrap();
        let ((), lines) = crate::commands::run::notes::capture(|| skipped(&joined, "isn't brokered here"));
        assert_eq!(
            lines,
            ["warning: feature `./agent` and devsandbox's `native-test` wiring: the `native-test` claim isn't brokered here: skipped"]
        );
    }

    #[test]
    fn a_label_names_the_features_and_devsandboxs_own_wiring() {
        let label = |f: &[&str]| features_label(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>(), "native-test");
        assert_eq!(label(&["./a"]), "feature `./a`");
        assert_eq!(label(&["./a", "./b"]), "features `./a`, `./b`");
        assert_eq!(label(&[NATIVE_WIRING]), "devsandbox's `native-test` wiring");
        assert_eq!(label(&["./a", NATIVE_WIRING]), "feature `./a` and devsandbox's `native-test` wiring");
        assert_eq!(label(&["./a", "./b", NATIVE_WIRING]), "features `./a`, `./b` and devsandbox's `native-test` wiring");
    }

    #[cfg(unix)]
    #[test]
    fn a_replaced_login_warns_on_start_while_its_wired_kind_is_granted_to_this_incarnation() {
        use crate::broker::policy::tests::{claims, instance as recorded};
        use crate::credentials::home::{self, Entry, Home};
        use crate::credentials::{builtin, replaced};
        let data = std::env::temp_dir().join(format!("dsv-run-claims-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let path = home::path(&data);
        let props = props_of("");
        let inst = recorded("web-1", claims(&[builtin::by_kind("mcp:linear").unwrap().clone()], &["p"]));
        let lines = |i: &Instance| replaced_on_start(&data, "web-1", i, &props);
        let work = || Some(vec!["work".to_string()]);
        assert!(lines(&inst).is_empty(), "nothing recorded");
        replaced::record(&data, "web-1-id", "inc-web-1", "mcp:linear").unwrap();
        replaced::record(&data, "web-1-id", "inc-web-1", "mcp:notion").unwrap();
        assert!(lines(&inst).is_empty(), "no credential: the agent's own login is the one in use");
        home::update(&path, |h: &mut Home| {
            h.insert("lin".into(), Entry::new("mcp:linear", work()));
            Ok(h.insert("notion".into(), Entry::new("mcp:notion", work())))
        })
        .unwrap();
        let warning = "warning: web-1 still holds its own login from before the host's (mcp:linear): devsandbox uses the host's, \
                       but the sandbox's token stays valid until you revoke it (Linear: Settings → Security & access → \
                       Authorized applications, then Revoke access); deleting the agent's token file doesn't revoke it";
        assert_eq!(lines(&inst), [warning], "`mcp:notion` is granted but not wired (`enabled = false`): no line");
        let reused = Instance { incarnation: Some("inc-after-rm".into()), ..inst.clone() };
        assert!(lines(&reused).is_empty(), "a reused id's new incarnation inherits nothing");
        let placed = Instance { placement: Some("P-0123456789AB".into()), ..inst.clone() };
        assert!(lines(&placed).is_empty(), "a placed instance's logins are its placer's");

        std::fs::write(replaced::path(&data), "{").unwrap();
        let corrupt = lines(&inst);
        assert!(matches!(&corrupt[..], [w] if w.contains("invalid") && w.contains("aren't known")), "once: {corrupt:?}");
        let sentry = recorded("web-1", claims(&[crate::credentials::home::tests::sentry()], &["p"]));
        assert!(lines(&sentry).is_empty(), "no claim with bare routes: nothing to warn about");
        home::update(&path, |h: &mut Home| Ok(h.remove("lin"))).unwrap();
        assert!(lines(&inst).is_empty(), "none granted: nothing to warn about");
        home::update(&path, |h: &mut Home| Ok(h.insert("lin".into(), Entry::new("mcp:linear", work())))).unwrap();

        replaced::record(&data, "web-1-id", "inc-web-1", "mcp:linear").unwrap();
        assert_eq!(lines(&inst), [warning]);
        replaced::forget_instance(&data, "web-1-id").unwrap();
        assert!(lines(&inst).is_empty(), "rm dropped the instance's record");
        assert!(replaced_warning("w", "sentry").contains("(in the provider's connected apps)"));
        let _ = std::fs::remove_dir_all(&data);
    }

    #[cfg(unix)]
    #[test]
    fn wire_warns_for_the_kinds_its_credential_check_granted() {
        let kept = instance::select(add_native(Vec::new(), all_natives())).unwrap();
        let credentials = [Some("lin".to_string()), None, None, None, None, None, None, None, None, Some("n".to_string())];
        assert_eq!(granted_of(&kept, &credentials), ["mcp:linear", "native-test"]);
        assert!(granted_of(&kept, &[]).is_empty(), "a placer's claims: no check here");
    }

    #[cfg(unix)]
    #[test]
    fn the_native_claims_intercept_atlassians_mcp_host_and_never_its_shared_oauth_host() {
        let kept = instance::select(add_native(Vec::new(), all_natives())).unwrap();
        let planned = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap();
        let hosts = planned.proxy.expect("intercept claims take the shared port").hosts;
        let atlassian: Vec<&str> = hosts.iter().map(String::as_str).filter(|h| h.ends_with("atlassian.com")).collect();
        assert_eq!(atlassian, ["mcp.atlassian.com"], "auth.atlassian.com serves every Atlassian app's login");
        assert!(hosts.iter().any(|h| h == "access.stripe.com"), "an auth server serving one MCP server is wired: {hosts:?}");
    }

    #[cfg(unix)]
    fn natives_only() -> Vec<Selected> {
        instance::select(add_native(Vec::new(), test_native())).unwrap()
    }

    #[cfg(unix)]
    fn upgrade_note_fixture(tag: &str, entries: Vec<(&str, crate::credentials::home::Entry)>) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        use crate::credentials::home;
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-upgrade-note-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        home::update(&path, |h: &mut home::Home| {
            h.extend(entries.into_iter().map(|(n, e)| (n.to_string(), e)));
            Ok(())
        })
        .unwrap();
        let state = dir.join("state.toml");
        (dir, path, state)
    }

    #[cfg(unix)]
    #[test]
    fn the_profile_secrets_upgrade_note_shows_once_per_credential_several_known_profiles_share() {
        use crate::credentials::home::{Entry, ProfileSecret};
        let mut own = Entry::new("chatgpt", None);
        own.for_.insert("personal".into(), ProfileSecret::default());
        own.for_.insert("oss".into(), ProfileSecret::default());
        let entries = vec![("anthropic", Entry::new("anthropic", None)), ("solo", Entry::new("sentry", Some(vec!["work".into()]))), ("chatgpt", own)];
        let (dir, path, state) = upgrade_note_fixture("once", entries);
        let note = |declared: &[&str]| {
            crate::commands::run::notes::capture(|| profile_secrets_upgrade_note_at(&path, &state, declared)).1
        };

        assert!(note(&["work"]).is_empty(), "one known profile: a login there replaces in place");
        assert!(note(&[]).is_empty());
        assert!(!state.exists(), "nothing noted: state.toml isn't written");
        let lines = note(&["oss", "personal", "work"]);
        assert_eq!(lines.len(), 1, "`chatgpt`'s other profiles hold their own, `solo` serves one: {lines:?}");
        assert!(lines[0].starts_with("note: credential `anthropic`'s shared secret serves profiles oss, personal, work: "));
        assert!(lines[0].contains("adds that profile's own secret (`anthropic@<profile>`)"));
        assert!(lines[0].ends_with("`devsandbox login anthropic --shared` replaces the shared one"));
        assert!(note(&["oss", "personal", "work"]).is_empty(), "shown once ever per credential");
        let noted = crate::state::State::load_at(&state).unwrap().profile_secrets_upgrade_noted;
        assert_eq!(noted.into_iter().collect::<Vec<_>>(), ["anthropic"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_profile_secrets_upgrade_note_counts_the_instances_and_the_credentials_own_profiles() {
        use crate::credentials::home::Entry;
        let entries = vec![("anthropic", Entry::new("anthropic", None)), ("gh", Entry::new("gh", Some(vec!["work".into(), "oss".into()])))];
        let (dir, path, state) = upgrade_note_fixture("known", entries);
        let note = || crate::commands::run::notes::capture(|| profile_secrets_upgrade_note_at(&path, &state, &[])).1;

        let lines = note();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("note: credential `gh`'s shared secret serves profiles oss, work: "), "{lines:?}");

        crate::state::State::update_at(&state, |s| {
            let on = |name: &str, profile: Option<&str>| crate::state::Instance {
                profile: profile.map(String::from),
                ..crate::commands::run::tests::instance(name)
            };
            s.instances.insert("p".into(), on("p", Some("personal")));
            s.instances.insert("b".into(), on("b", None));
            Ok(())
        })
        .unwrap();
        let lines = note();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("note: credential `anthropic`'s shared secret serves profiles personal and instances without a profile: "),
            "{lines:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_profile_secrets_upgrade_note_counts_the_profiles_picked_before() {
        use crate::credentials::home::Entry;
        let (dir, path, state) = upgrade_note_fixture("picked", vec![("anthropic", Entry::new("anthropic", None))]);
        let note = || crate::commands::run::notes::capture(|| profile_secrets_upgrade_note_at(&path, &state, &["work"])).1;
        assert!(note().is_empty());
        crate::state::State::update_at(&state, |s| {
            s.last_profile.insert("proj".into(), std::collections::BTreeMap::from([("api".to_string(), "personal".to_string())]));
            Ok(())
        })
        .unwrap();
        let lines = note();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].starts_with("note: credential `anthropic`'s shared secret serves profiles personal, work: "), "{lines:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_profile_secrets_upgrade_note_never_fails_on_an_unreadable_home_or_state() {
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-upgrade-note-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let home = crate::credentials::home::path(&dir);
        std::fs::write(&home, "[anthropic]\nkind = \"anthropic\"\n").unwrap();
        let state = dir.join("state.toml");
        std::fs::write(&state, "not toml [").unwrap();
        let lines = crate::commands::run::notes::capture(|| profile_secrets_upgrade_note_at(&home, &state, &["a", "b"])).1;
        assert!(lines.is_empty());
        std::fs::write(&home, "not toml [").unwrap();
        std::fs::remove_file(&state).unwrap();
        let lines = crate::commands::run::notes::capture(|| profile_secrets_upgrade_note_at(&home, &state, &["a", "b"])).1;
        assert!(lines.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_native_claim_is_wired_with_its_credential_and_silently_without_one() {
        use crate::credentials::home::{self, Entry, Home};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-native-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let kept = natives_only();
        let check = |props: &SandboxProperties| {
            crate::commands::run::notes::capture(|| check_credentials_at(&path, props, None, &kept, Unapproved::Refuse, None, &mut no_term()).unwrap())
        };
        assert_eq!(check(&props_of("")), (vec![None], vec![]), "no credential: wired, nothing warned");

        home::update(&path, |h: &mut Home| Ok(h.insert("n".into(), Entry::new("native-test", None)))).unwrap();
        assert_eq!(check(&props_of("")), (vec![Some("n".to_string())], vec![]));
        let native = crate::credentials::builtin::tests::native_claim();
        assert!(home::load(&path).unwrap()["n"].approved_claim(&native.version()).is_some(), "recorded as any built-in");

        let planned = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap();
        let rec = &planned.claims[0];
        assert!(rec.native && rec.builtin && rec.features == [NATIVE_WIRING], "{rec:?}");
        let shared = planned.proxy.expect("an intercept claim takes the shared port");
        assert_eq!(shared.hosts, ["native.example.com"]);
        let i = Intercept {
            port: shared.port,
            hosts: shared.hosts,
            caches: planned.caches,
            git: None,
            lfs: None,
            proxy_env: Vec::new(),
            bundle: "/b".into(),
            installed: None,
            secret: None,
        };
        let env = side_env(&i, &kept, &[]);
        assert!(env.contains(&("HTTPS_PROXY".into(), format!("http://127.0.0.1:{}", shared.port))), "{env:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_credential_warns_and_wires_a_native_claim_with_none_while_a_feature_claim_still_fails() {
        use crate::credentials::home::{self, Entry, Home};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-native-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let natives = natives_only();
        let check = |props: &SandboxProperties| {
            crate::commands::run::notes::capture(|| check_credentials_at(&path, props, None, &natives, Unapproved::Refuse, None, &mut no_term()).unwrap())
        };
        let warned = |lines: &[String], why: &str| {
            let [line] = lines else { panic!("one warning: {lines:?}") };
            assert!(line.starts_with("warning: devsandbox's `native-test` wiring: the `native-test` claim is wired with no credential: "), "{line}");
            assert!(line.contains(why), "{why:?} not in {line}");
        };

        let mut bogus = props_of("[sandbox.s.access.native-test]\nas = \"user\"\n");
        bogus.access.as_mut().unwrap().get_mut("native-test").unwrap().as_ = Some("bogus".into());
        let (got, lines) = check(&bogus);
        assert_eq!(got, [None]);
        warned(&lines, "bogus");
        let (got, lines) = check(&props_of("[sandbox.s.access.native-test]\nas = \"user\"\n"));
        assert_eq!(got, [None], "with no credential, a bad `as` still warns");
        warned(&lines, "declares no token kinds");

        home::update(&path, |h: &mut Home| {
            h.insert("n1".into(), Entry::new("native-test", None));
            h.insert("n2".into(), Entry::new("native-test", None));
            Ok(())
        })
        .unwrap();
        let (got, lines) = check(&props_of(""));
        assert_eq!(got, [None], "two granted: the run goes on");
        warned(&lines, "are all `native-test` credentials granted here");

        home::update(&path, |h: &mut Home| {
            h.insert("s1".into(), Entry::new("sentry", None));
            h.insert("s2".into(), Entry::new("sentry", None));
            Ok(())
        })
        .unwrap();
        let sentry = sel(&[("./s".to_string(), crate::credentials::home::tests::sentry())]);
        let err = check_credentials_at(&path, &props_of(""), None, &sentry, Unapproved::Refuse, None, &mut no_term()).unwrap_err();
        assert!(err.to_string().contains("are all `sentry` credentials granted here"), "{err}");
        let wired = crate::credentials::claim::parse("native-test", &serde_json::json!({ "phantom": { "env": ["NATIVE_TOKEN"] } })).unwrap();
        let joined = instance::select(add_native(vec![("./agent".into(), wired)], test_native())).unwrap();
        assert!(joined.len() == 1 && joined[0].native() && joined[0].wired_by_feature());
        let err = check_credentials_at(&path, &props_of(""), None, &joined, Unapproved::Refuse, None, &mut no_term()).unwrap_err();
        assert!(err.to_string().contains("are all `native-test` credentials granted here"), "a feature wiring the kind fails like any built-in: {err}");

        std::fs::write(&path, "not = [toml").unwrap();
        let unreadable = check_credentials_at(&path, &props_of(""), None, &natives, Unapproved::Refuse, None, &mut no_term());
        assert!(unreadable.is_err(), "`native::skip` keeps natives off an unreadable home, so reaching it fails");
        let mut both = sentry.clone();
        both.extend(natives.iter().cloned());
        assert!(check_credentials_at(&path, &props_of(""), None, &both, Unapproved::Refuse, None, &mut no_term()).is_err(), "a feature claim beside it fails");
        assert!(check_credentials_at(&path, &props_of(""), None, &joined, Unapproved::Refuse, None, &mut no_term()).is_err(), "and so does a jointly wired one");
        let (approved, lines) = crate::commands::run::notes::capture(|| approve_pending(&path, &props_of(""), None, &natives, Unapproved::Refuse, None, &mut no_term()));
        assert!(approved.is_ok() && lines.is_empty(), "nothing to approve before the build reads no home: {approved:?} {lines:?}");
        assert!(approve_pending(&path, &props_of(""), None, &both, Unapproved::Refuse, None, &mut no_term()).is_err(), "a feature claim's approval still reads it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_native_claim_counts_toward_the_claims_warnings_only_with_a_credential() {
        use crate::credentials::home::{self, Entry, Home};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-native-count-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let natives = add_native(Vec::new(), all_natives());
        let counts = |found: &instance::Found| has_claims_at(|| Ok(path.clone()), &props_of(""), None, found);
        assert!(!counts(&Vec::new()));
        assert!(!counts(&natives), "nobody logged in: no new warnings");
        assert!(counts(&vec![("./s".to_string(), crate::credentials::home::tests::sentry())]), "a feature's claim counts as before");
        assert!(!has_claims_at(|| anyhow::bail!("no data dir"), &props_of(""), None, &natives));

        home::update(&path, |h: &mut Home| Ok(h.insert("n".into(), Entry::new("native-test", Some(vec!["work".into()]))))).unwrap();
        assert!(!counts(&natives), "granted to another profile");
        assert!(has_claims_at(|| Ok(path.clone()), &props_of(""), Some("work"), &natives));
        std::fs::write(&path, "not = [toml").unwrap();
        assert!(!has_claims_at(|| Ok(path.clone()), &props_of(""), Some("work"), &natives), "an unreadable home counts nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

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
            secret: None,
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
            secret: None,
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
            client_secret: None,
            scope: None,
            resource: None,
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

    #[cfg(unix)]
    #[test]
    fn approval_before_build_settles_only_unapproved_versions_and_warns_nothing() {
        use crate::credentials::home::{self, Entry, Home, Version};
        let dir = std::env::temp_dir().join(format!("dsv-run-claims-early-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = home::path(&dir);
        let sentry = crate::credentials::home::tests::sentry();
        let anthropic =
            crate::credentials::claim::parse("anthropic", &serde_json::json!({ "phantom": { "env": ["CLAUDE_CODE_OAUTH_TOKEN"] } })).unwrap();
        let kept = instance::select(vec![
            ("./s".into(), sentry.clone()),
            ("./gh".into(), crate::credentials::home::tests::github()),
            ("./cc".into(), anthropic),
        ])
        .unwrap();
        let props = crate::config::Config::parse("[sandbox.s]\nimage = \"x\"\n").unwrap().resolve_sandbox("s").unwrap().properties;
        home::update(&path, |h: &mut Home| {
            h.insert("sentry-work".into(), Entry::new("sentry", None));
            h.insert("claude".into(), Entry::new("anthropic", None));
            Ok(())
        })
        .unwrap();
        let early = |mode| approve_pending(&path, &props, None, &kept, mode, None, &mut no_term());

        let (err, lines) = crate::commands::run::notes::capture(|| early(Unapproved::FailOnAsk).unwrap_err());
        assert!(err.is::<NeedsApproval>(), "{err}");
        assert!(lines.is_empty(), "the wiring warns about the missing `github` credential, not this pass: {lines:?}");
        let loaded = home::load(&path).unwrap();
        assert_eq!(loaded["sentry-work"].pending.len(), 1);
        assert!(loaded["claude"].approved.is_empty(), "a built-in is left to the wiring");

        home::update(&path, |h: &mut Home| {
            h.get_mut("sentry-work").unwrap().approve(Version::of(&sentry));
            Ok(())
        })
        .unwrap();
        early(Unapproved::Refuse).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    pub(crate) fn chatgpt_logged_in(data: &Path) -> instance::Login {
        use crate::credentials::home::{self, Entry, Home};
        use crate::credentials::store::{IdClaims, OAuthToken, Record, Secret, Store};
        std::fs::create_dir_all(data).unwrap();
        home::update(&home::path(data), |h: &mut Home| Ok(h.insert("chatgpt".into(), Entry::new("chatgpt", None)))).unwrap();
        let login = instance::tests::chatgpt_login("acct-1");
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
        Store::in_data(data).put("chatgpt", &Record::OAuth(record)).unwrap();
        login
    }

    #[cfg(unix)]
    fn placed(found: Vec<(String, crate::credentials::claim::Claim)>) -> (Vec<Selected>, Vec<InstanceClaim>) {
        let kept = instance::select(found).unwrap();
        let claims = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap().claims;
        (kept, claims)
    }

    #[cfg(unix)]
    fn codex_and_github() -> Vec<(String, crate::credentials::claim::Claim)> {
        vec![("./codex".into(), instance::tests::codex()), ("./github".into(), crate::credentials::home::tests::github())]
    }

    #[cfg(unix)]
    const AT_LAP: PlacedAt<'static> =
        PlacedAt { home: "/home/dev", owner: "dev", targets: &[], lfs: None, placer: "lap", instance: "web-2", rebuilt: false };

    #[cfg(unix)]
    #[test]
    fn a_placed_claim_takes_its_state_and_filled_files_from_the_placers_answer() {
        use crate::serve::fleet::wiring::{ClaimAnswer, Filled, WireAnswer};
        use instance::ClaimState;
        let (kept, mut claims) = placed(codex_and_github());
        let phantoms: Vec<String> = claims.iter().map(|c| c.phantom.clone()).collect();
        let mut sent = None;
        let auth = Filled { path: "/home/dev/.codex/auth.json".into(), content: "{\"filled\": true}".into() };
        let elsewhere = Filled { path: "/etc/passwd".into(), content: "x".into() };
        let minted = std::collections::BTreeMap::from([("refresh_token".to_string(), "dsbx_chatgpt_r".to_string())]);
        let answer = WireAnswer {
            claims: vec![
                ClaimAnswer { kind: "chatgpt".into(), state: ClaimState::Granted, why: None, minted: minted.clone(), files: vec![auth, elsewhere] },
                ClaimAnswer { kind: "github".into(), state: ClaimState::None, why: Some("why not".into()), minted: Default::default(), files: vec![] },
            ],
            notes: vec!["warning: from the placer".into()],
            refused: None,
        };
        let (resend, lines) = super::super::notes::capture(|| {
            wire_placed(&kept, &mut claims, &AT_LAP, 0, |w| {
                sent = Some(w.clone());
                Ok(answer)
            })
            .unwrap()
        });
        assert_eq!(resend, None, "answered: nothing to send again");
        let sent = sent.unwrap();
        assert_eq!(sent.home, "/home/dev");
        let templates: Vec<(&str, &str, &str)> = sent.claims.iter().flat_map(|c| c.files.iter().map(move |t| (c.kind.as_str(), t.feature.as_str(), t.path.as_str()))).collect();
        assert_eq!(templates, [("chatgpt", "./codex", ".codex/auth.json")], "only the login-filled files go to the placer");
        assert_eq!(sent.claims.iter().map(|c| c.phantom.clone()).collect::<Vec<_>>(), phantoms);
        assert_eq!(sent.instance, "web-2");
        assert!(lines.contains(&"warning: from the placer".to_string()), "{lines:?}");
        assert!(lines.contains(&"warning: feature `./github`: the `github` claim is wired with no credential: `lap` refused it: why not".to_string()), "{lines:?}");

        assert_eq!(claims[0].state, Some(ClaimState::Granted));
        assert_eq!(claims[0].minted, minted);
        let files: Vec<(&str, &str, bool)> = claims[0].files.iter().map(|f| (f.path.as_str(), f.owner.as_str(), f.from_login)).collect();
        assert_eq!(files, [("/home/dev/.codex/auth.json", "dev", true)], "an unasked path in the answer is dropped");
        assert_eq!(claims[1].state, Some(ClaimState::None));
        assert_eq!(claims[1].phantom, phantoms[1], "a none claim keeps its phantom");
        let [file] = &claims[1].files[..] else { panic!("{:?}", claims[1].files) };
        assert!(!file.from_login && file.content.contains(&phantoms[1]), "its plain phantom file is written: {file:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_none_claim_writes_no_login_file_and_an_unreachable_placer_makes_every_claim_none() {
        use crate::serve::fleet::wiring::{ClaimAnswer, WireAnswer};
        use instance::ClaimState;
        let (kept, mut claims) = placed(codex_and_github());
        let none = |kind: &str| ClaimAnswer { kind: kind.into(), state: ClaimState::None, why: None, minted: Default::default(), files: vec![] };
        let answer = WireAnswer { claims: vec![none("chatgpt"), none("github")], ..Default::default() };
        assert_eq!(wire_placed(&kept, &mut claims, &AT_LAP, 0, |_| Ok(answer)).unwrap(), None);
        assert_eq!(claims.iter().map(|c| c.state).collect::<Vec<_>>(), [Some(ClaimState::None); 2]);
        assert!(claims[0].files.is_empty(), "no auth.json without a login: {:?}", claims[0].files);

        let (kept, mut claims) = placed(codex_and_github());
        let (resend, lines) = super::super::notes::capture(|| {
            wire_placed(&kept, &mut claims, &AT_LAP, 0, |_| anyhow::bail!("cannot reach the member `lap`")).unwrap()
        });
        assert_eq!(claims.iter().map(|c| c.state).collect::<Vec<_>>(), [Some(ClaimState::None); 2]);
        assert!(claims[0].files.is_empty() && claims[1].files.len() == 1, "wired as none");
        let resend = resend.expect("unanswered (unreachable, or the answer lost): sent again");
        assert_eq!((resend.home.as_str(), resend.owner.as_str()), ("/home/dev", "dev"));
        let templates: Vec<(&str, &str)> = resend.files.iter().flat_map(|(k, ts)| ts.iter().map(move |t| (k.as_str(), t.path.as_str()))).collect();
        assert_eq!(templates, [("chatgpt", ".codex/auth.json")], "the templates it sent, kept for the resend");
        assert!(
            lines.iter().any(|l| l.starts_with("warning: `lap`, which placed this sandbox, wasn't asked about its claims (cannot reach the member `lap`): `chatgpt`, `github` wired with no credential")),
            "{lines:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_placed_rebuild_sends_the_instances_prior_phantoms_again() {
        let kept = instance::select(codex_and_github()).unwrap();
        let mut prior = instance::plan(&kept, &[], None, None, None, &[], instance::mint_phantom).unwrap().claims;
        prior[0].minted.insert("refresh_token".into(), instance::mint_phantom(&instance::tests::codex()).unwrap());
        let mut claims = instance::plan(&kept, &prior, None, None, None, &[], instance::mint_phantom).unwrap().claims;
        let mut sent = None;
        let rebuilt = PlacedAt { rebuilt: true, ..AT_LAP };
        wire_placed(&kept, &mut claims, &rebuilt, 0, |w| {
            sent = Some(w.clone());
            Ok(Default::default())
        })
        .unwrap();
        let sent: Vec<(String, std::collections::BTreeMap<String, String>)> = sent.unwrap().claims.into_iter().map(|c| (c.phantom, c.minted)).collect();
        let had: Vec<(String, std::collections::BTreeMap<String, String>)> = prior.into_iter().map(|c| (c.phantom, c.minted)).collect();
        assert_eq!(sent, had, "`wire` plans a rebuild over the prior record, so its phantoms go to the placer again");
    }

    #[cfg(unix)]
    #[test]
    fn an_unapproved_version_on_the_placer_refuses_the_run_naming_it() {
        use crate::serve::fleet::wiring::{Refusal, WireAnswer};
        let (kept, mut claims) = placed(codex_and_github());
        let why = "credential `gh` hasn't approved this version of feature `./github`'s `github` claim (0123456789ab)";
        let refused = || WireAnswer { refused: Some(Refusal { credential: "gh".into(), why: why.into() }), ..Default::default() };
        let err = wire_placed(&kept, &mut claims, &AT_LAP, 0, |_| Ok(refused())).unwrap_err();
        assert!(unapproved_stop(&err), "{err}");
        assert_eq!(err.to_string(), format!("{why}: run `devsandbox access approve gh` on `lap`, which placed this sandbox, then try again"));
        let rebuilt = PlacedAt { rebuilt: true, ..AT_LAP };
        let err = wire_placed(&kept, &mut claims, &rebuilt, 0, |_| Ok(refused())).unwrap_err().to_string();
        assert!(err.ends_with("then `devsandbox rebuild web-2`"), "{err}");
        assert!(!err.contains("docs/"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_placed_claim_is_wired_over_a_real_link_and_kept_on_both_sides() {
        use crate::serve::fleet::dialer::tests::{Pair, connected, wait_for};
        use crate::serve::fleet::placements::{self, Entry};
        use crate::serve::fleet::wiring;
        use instance::ClaimState;
        let pair = Pair::build("claims-wire", Vec::new(), |_| {}, |_| {}, |k, l| {
            crate::serve::fleet::membership_api::test_support::fleet_of("box", &[("lap", l), ("box", k)]);
        });
        pair.wait_box("box connected", connected);
        let lap = crate::serve::endpoint::fleet_socket(&pair.k_dir, "lap");
        wait_for("lap's link socket on K", std::time::Duration::from_secs(10), || lap.exists());
        let l_data = pair.base.join("l-data");
        let root = pair.base.join("l-root");
        std::fs::create_dir_all(root.join("codex")).unwrap();
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/features/codex/devcontainer-feature.json");
        std::fs::copy(fixture, root.join("codex/devcontainer-feature.json")).unwrap();
        std::fs::write(root.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n[sandbox.web.features]\n\"./codex\" = true\n").unwrap();
        let login = chatgpt_logged_in(&l_data);
        let id = placements::fresh_id().unwrap();
        let entry = Entry {
            id: id.clone(),
            machine: "box".into(),
            instance: String::new(),
            sandbox: "web".into(),
            root,
            profile: None,
            moved: None,
            remotes: Default::default(),
            github: Vec::new(),
            claims: Vec::new(),
            lfs: None,
            sent: None,
        };
        let path = l_data.join("placements.json");
        placements::update(&path, |all| placements::record(all, entry)).unwrap();

        let (kept, mut claims) = placed(vec![("./codex".into(), instance::tests::codex())]);
        wire_placed(&kept, &mut claims, &AT_LAP, 0, |w| wiring::ask(&pair.k_dir, "lap", &id, w)).unwrap();
        assert_eq!(claims[0].state, Some(ClaimState::Granted));
        let [auth] = &claims[0].files[..] else { panic!("{:?}", claims[0].files) };
        assert_eq!(auth.path, "/home/dev/.codex/auth.json");
        assert!(!auth.content.contains("rt_REAL") && !auth.content.contains(&login.access), "phantoms only: {}", auth.content);
        assert!(auth.content.contains(&claims[0].minted["refresh_token"]), "{}", auth.content);
        let kept_there = &placements::load(&path).unwrap()[0].claims;
        assert_eq!(kept_there.len(), 1);
        assert_eq!((&kept_there[0].kind, &kept_there[0].phantom, &kept_there[0].minted), (&claims[0].kind, &claims[0].phantom, &claims[0].minted));

        let (kept, mut claims) = placed(vec![("./codex".into(), instance::tests::codex())]);
        let (_, lines) = super::super::notes::capture(|| {
            wire_placed(&kept, &mut claims, &AT_LAP, 0, |w| wiring::ask(&pair.k_dir, "lap", "P-0000000000ZZ", w)).unwrap()
        });
        assert_eq!(claims[0].state, Some(ClaimState::None));
        assert!(lines.iter().any(|l| l.contains("(refused: this member placed no `P-0000000000ZZ`)")), "{lines:?}");
        pair.finish();
    }
}
