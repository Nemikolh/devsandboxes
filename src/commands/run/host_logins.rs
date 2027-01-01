//! devsandbox's own logins in a host instance's `exec`
//! (docs/architecture/credentials/host.md): which are granted, asked of the
//! credential home at each `exec` so that a `devsandbox login` reaches the
//! next one; what the instance's record and the daemon need for them; and
//! the files that hold the member CA. The env itself is
//! `credentials::host_logins`'s. gh and Codex are wired only where they are
//! installed, so that no other instance has their hosts go through us.
//!
//! Nothing here fails an `exec`, it warns in one line. Where one of ours
//! can't stand the user's own does, except in the OS's sandbox, which hides
//! those: there the line says that there is none. The record is only ever
//! changed under the state lock, from what it holds then, so two `exec`s at
//! once hand out the same phantoms.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::{Access, Config};
use crate::credentials::ca::MemberCa;
use crate::credentials::host_logins::{
    self as logins, BUNDLE_VARS, CHATGPT, CLAUDE, CODEX_CA, CODEX_HOME, CodexSide, GITHUB, GitSide, Logins, NODE_CA, Repos, ToolsSide,
};
use crate::credentials::instance::{self, Held, Intercept, Login, NATIVE_WIRING, ProxyPort, Selected};
use crate::credentials::{ON_HOST_KINDS, claim::Claim, claim::TokenKind, git, home, store::Store, tokens, trust};
use crate::state::{Instance, State};

use super::codex_home::{CodexHome, Holds};
use super::{go_build, os_sandbox};

const SHELLS: [&str; 4] = ["sh", "bash", "zsh", "fish"];

pub(super) fn env(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str) -> Vec<(String, String)> {
    let wired = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .and_then(|data| wire(&data, key, info, base, &Tools::installed(base, &info.folder), crate::serve::client::login_port));
    match wired {
        Ok(wired) => {
            if let Some(pem) = &wired.reissued {
                super::claims::reinstall_running(key, pem);
            }
            let note = no_login(key, info, base, program, &wired.absent);
            if let Some(note) = note.or_else(|| gh_refused(key, info, program, wired.gh_refused.as_deref()?)) {
                crate::note!("{note}");
            }
            wired.env
        }
        Err(e) => {
            crate::warning!("`{key}` runs without devsandbox's logins: {e:#}");
            Vec::new()
        }
    }
}

#[derive(Default)]
pub(super) struct Wired {
    pub env: Vec<(String, String)>,
    reissued: Option<String>,
    absent: Vec<&'static str>,
    gh_refused: Option<String>,
}

#[derive(Default)]
pub(super) struct Tools {
    gh: Option<PathBuf>,
    codex: Option<PathBuf>,
    gos_ca_check: bool,
}

impl Tools {
    fn installed(base: &BTreeMap<String, String>, folder: &Path) -> Tools {
        let find = |program: &str| os_sandbox::find_program(program, base.get("PATH").map(String::as_str), folder);
        Tools { gh: find("gh"), codex: find("codex"), gos_ca_check: cfg!(target_os = "macos") }
    }

    fn gh_trusts_our_ca(&self, gh: &Path) -> Result<(), String> {
        let (major, minor) = go_build::READS_CA_FILE;
        let needed = format!("on macOS only a gh built with Go {major}.{minor} or later trusts devsandbox's certificate");
        match go_build::go_version(gh) {
            _ if !self.gos_ca_check => Ok(()),
            Some(built) if built >= go_build::READS_CA_FILE => Ok(()),
            Some((major, minor)) => Err(format!("{needed}, and `{}` is built with Go {major}.{minor}: update it", gh.display())),
            None => Err(format!(
                "{needed}, and `{}` doesn't say what built it, as a script or a version manager's shim: put gh itself first on `PATH`",
                gh.display()
            )),
        }
    }
}

fn no_login(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str, absent: &[&str]) -> Option<String> {
    if info.os_sandbox.off {
        return None;
    }
    let program = Path::new(program).file_name()?.to_str()?;
    let off = |kind: &str, access: &BTreeMap<String, Access>| access.get(kind).and_then(|a| a.enabled) == Some(false);
    let logged_in = |dir: &str, file: &str| base.get(dir).is_some_and(|dir| Path::new(dir).join(file).exists());
    let agent = |name: &str, kind: &str, own: bool| {
        (!own && !off(kind, &access(info).unwrap_or_default())).then(|| {
            format!("{name} has no login in the sandbox of `{key}`, which can't reach yours: `devsandbox login {kind}` gives it one")
        })
    };
    match program {
        "claude" if absent.contains(&CLAUDE) => {
            agent("Claude Code", CLAUDE, logged_in("CLAUDE_CONFIG_DIR", ".credentials.json") || logins::keeps_own_claude(base).is_some())
        }
        "codex" if absent.contains(&CHATGPT) => {
            let own = logins::keeps_own_codex(base, &BTreeMap::new()).is_some();
            agent("Codex", CHATGPT, logged_in(CODEX_HOME, logins::CODEX_AUTH) || own)
        }
        "gh" if logged_in(os_sandbox::GH_DIR, "hosts.yml") || logins::keeps_own_gh(base).is_some() => None,
        _ if (["gh", "git"].contains(&program) || SHELLS.contains(&program)) && absent.contains(&GITHUB) => {
            let access = access(info).ok()?;
            let fence = crate::broker::policy::fence_of(info, access.get(GITHUB).unwrap_or(&Access::default()));
            let tool = if program == "gh" { "gh" } else { "git" };
            (!fence.is_empty() && !off(GITHUB, &access)).then(|| {
                format!(
                    "{tool} has no `{GITHUB}` login in the sandbox of `{key}`, which can't reach yours: `devsandbox login {GITHUB}` \
                     gives it one (`access.{GITHUB}.enabled = false` drops this note)"
                )
            })
        }
        _ => None,
    }
}

fn gh_refused(key: &str, info: &Instance, program: &str, why: &str) -> Option<String> {
    let program = Path::new(program).file_name()?.to_str()?;
    (program == "gh" || SHELLS.contains(&program)).then(|| match info.os_sandbox.off {
        true => format!("gh in `{key}` keeps your own login: {why}"),
        false => format!("gh has no login in the sandbox of `{key}`, though git has: {why}"),
    })
}

fn without(key: &str, info: &Instance, kind: &str, why: &str) -> String {
    match info.os_sandbox.off {
        true => format!("`{key}` keeps your own `{kind}` login: {why}"),
        false => format!("`{key}` has no `{kind}` login, as its sandbox can't reach yours: {why}"),
    }
}

pub(super) fn wire(
    data: &Path,
    key: &str,
    info: &Instance,
    base: &BTreeMap<String, String>,
    tools: &Tools,
    port: impl FnOnce() -> Result<u16>,
) -> Result<Wired> {
    let state = data.join("state.toml");
    let creds = home::load(&home::path(data))?;
    let recorded = |kind: &str| info.claims.iter().any(|c| c.kind == kind);
    let codex_home = CodexHome::of(data, &info.instance_id);
    let codex_logged_out = || match codex_home.log_out() {
        Err(e) if recorded(CHATGPT) => crate::warning!("`{key}`: {e:#}"),
        _ => {}
    };
    if !creds.values().any(|e| ON_HOST_KINDS.contains(&e.kind.as_str())) {
        codex_logged_out();
        if !info.claims.is_empty() {
            record(&state, key, info, &Granted::default(), None)?;
        }
        return Ok(Wired { absent: vec![CLAUDE, GITHUB, CHATGPT], ..Wired::default() });
    }
    let access = access(info)?;
    let (mut granted, mut absent) = (Granted::default(), Vec::new());
    for kind in [CLAUDE, GITHUB, CHATGPT] {
        let unused = kind == CHATGPT && tools.codex.is_none();
        match grant(data, &creds, kind, access.get(kind), info.profile.as_deref()) {
            Ok(Grant::Claim(claim, login)) => {
                granted.claims.push(Selected::of(NATIVE_WIRING, *claim));
                granted.codex = granted.codex.or(login);
            }
            Ok(Grant::None) => absent.push(kind),
            _ if unused => {}
            Ok(Grant::Unapproved(why)) => crate::note!("{}", without(key, info, kind, &why)),
            Err(e) => crate::warning!("{}", unusable(key, kind, &e)),
        }
    }
    if absent.contains(&CHATGPT) {
        codex_logged_out();
    }

    let own = |kind: &'static str| move |why: &str| format!("`{key}` keeps your own `{kind}` login: {why}");
    let claude = here(&granted, CLAUDE, own(CLAUDE), || logins::keeps_own_claude(base));
    let mut codex = tools.codex.is_some() && here(&granted, CHATGPT, own(CHATGPT), || logins::keeps_own_codex(base, &info.exec_env()));
    let mut made_inside = false;
    if granted.has(CHATGPT) && (codex || recorded(CHATGPT)) {
        match codex_home.holds() {
            Ok(Holds::Nothing | Holds::Ours(_)) => {}
            Ok(Holds::Theirs) => {
                if codex {
                    crate::note!("{}", codex_made_inside(key, info, &codex_home));
                }
                (codex, made_inside) = (false, true);
            }
            Err(e) => {
                if codex {
                    crate::warning!("{}", unusable(key, CHATGPT, &e));
                }
                codex = false;
            }
        }
    }
    let fence = crate::broker::policy::fence_of(info, access.get(GITHUB).unwrap_or(&Access::default()));
    let github = granted.has(GITHUB) && !fence.is_empty();
    let mut refused = None;
    let gh = github
        && tools.gh.as_deref().is_some_and(|gh| match logins::keeps_own_gh(base) {
            Some(why) => {
                crate::note!(
                    "gh in `{key}` keeps your own login: {why} (`access.{GITHUB}.enabled = false` drops this note, and git's login with it)"
                );
                false
            }
            None => {
                refused = tools.gh_trusts_our_ca(gh).err();
                refused.is_none()
            }
        });
    let proxied = claude || codex || gh;
    let git = github && here(&granted, GITHUB, |why| without(key, info, GITHUB, why), || logins::keeps_own_git(base, proxied));
    granted.claims.retain(|s| match s.claim.kind.as_str() {
        CLAUDE => claude || recorded(CLAUDE),
        CHATGPT => codex || (recorded(CHATGPT) && !made_inside),
        kind => git || gh || recorded(kind),
    });
    if !proxied && !git {
        if granted.claims.len() != info.claims.len() {
            record(&state, key, info, &granted, None)?;
        }
        return Ok(Wired { absent, gh_refused: refused, ..Wired::default() });
    }
    granted.gh = gh;

    let port = port()?;
    let mut ca = MemberCa::load_or_create(data)?;
    let mut bound = granted.tool_hosts(info.intercept.as_ref());
    bound.extend(granted.has(GITHUB).then(|| git::GITHUB.to_string()));
    let grew = ca.ensure_hosts(&bound.into_iter().collect())?;
    let pem = ca.cert_pem().context("the member CA has no certificate")?;
    let files = CaFiles::of(data, &info.instance_id);
    write_if_changed(&files.member, pem)?;
    let proxy_env = logins::proxy_env(base);
    let listening = Listening { port, proxy_env: &proxy_env, bundle: &files.member, fingerprint: trust::fingerprint(pem) };
    let mut now = record(&state, key, info, &granted, Some(&listening))?;
    let codex = match codex.then(|| log_codex_in(&codex_home, &granted, &now.claims)).transpose() {
        Ok(dir) => dir,
        Err(e) => {
            crate::warning!("{}", unusable(key, CHATGPT, &e));
            granted.claims.retain(|s| s.claim.kind != CHATGPT);
            now = record(&state, key, info, &granted, Some(&listening))?;
            None
        }
    };

    let phantom = |kind: &str| -> Result<String> {
        let claim = now.claims.iter().find(|c| c.kind == kind);
        Ok(claim.with_context(|| format!("no `{kind}` claim was recorded"))?.phantom.clone())
    };
    let roots = trust::host_roots();
    let git = match git {
        true => Some(GitSide {
            repos: Repos::fenced(&fence, now.remotes.iter()),
            phantom: phantom(GITHUB)?,
            ca: shown(&files.member)?,
            lfs_ca: shown(&lfs_ca(&files, &roots, own_git_ca(&info.folder, base), pem)?)?,
        }),
        false => None,
    };
    let tools = match claude || codex.is_some() || gh {
        true => {
            let bundle = |var: &str| shown(&bundle(&files, &roots, own_file(base, var), pem)?);
            let [ssl, requests, deno] = BUNDLE_VARS;
            Some(ToolsSide {
                hosts: granted.hosts_of(|kind| match kind {
                    CLAUDE => claude,
                    CHATGPT => codex.is_some(),
                    _ => gh,
                }),
                node_ca: shown(&node_ca(&files, own_file(base, NODE_CA), pem)?)?,
                bundles: [bundle(ssl)?, bundle(requests)?, bundle(deno)?],
                claude: claude.then(|| phantom(CLAUDE)).transpose()?,
                gh: gh.then(|| phantom(GITHUB)).transpose()?,
                codex: codex.map(|dir| anyhow::Ok(CodexSide { home: shown(&dir)?, ca: bundle(CODEX_CA)? })).transpose()?,
            })
        }
        false => None,
    };
    let env = Logins { instance_id: &info.instance_id, secret: &now.secret, port, proxy_env: &proxy_env, git, tools }.env(base)?;
    Ok(Wired { env, reissued: grew.then(|| pem.to_string()), absent, gh_refused: refused })
}

fn shown(path: &Path) -> Result<String> {
    path.to_str().map(str::to_string).with_context(|| format!("`{}` isn't UTF-8", path.display()))
}

fn unusable(key: &str, kind: &str, why: &anyhow::Error) -> String {
    format!("`{key}` runs without devsandbox's `{kind}` login: {why:#}")
}

fn codex_made_inside(key: &str, info: &Instance, home: &CodexHome) -> String {
    let used = match info.os_sandbox.off {
        true => "keeps your own login",
        false => "uses the login made there",
    };
    format!(
        "Codex in `{key}` {used}, not devsandbox's: `{}` holds one made in `{key}`, and deleting it gives Codex devsandbox's \
         (`access.{CHATGPT}.enabled = false` drops this note)",
        home.auth_path().display()
    )
}

fn log_codex_in(home: &CodexHome, granted: &Granted, claims: &[instance::InstanceClaim]) -> Result<PathBuf> {
    let (selected, login) = granted.codex_login().context("no login was found for it")?;
    let claim = claims.iter().find(|c| c.kind == CHATGPT).context("no `chatgpt` claim was recorded")?;
    let rendered = instance::render_files(selected, claim, "", "", &[], &Held::Login(login.clone()), Instance::now());
    if let Some(unwritten) = rendered.unwritten.first() {
        bail!("{}", unwritten.why);
    }
    home.log_in(&rendered.files.first().context("its claim names no file")?.content)
}

#[derive(Default)]
struct Granted {
    claims: Vec<Selected>,
    codex: Option<Login>,
    gh: bool,
}

impl Granted {
    fn has(&self, kind: &str) -> bool {
        self.claims.iter().any(|s| s.claim.kind == kind)
    }

    fn codex_login(&self) -> Option<(&Selected, &Login)> {
        self.claims.iter().find(|s| s.claim.kind == CHATGPT).zip(self.codex.as_ref())
    }

    fn hosts_of(&self, wanted: impl Fn(&str) -> bool) -> Vec<String> {
        let claims = self.claims.iter().map(|s| &s.claim).filter(|c| wanted(&c.kind));
        let hosts = claims.flat_map(|c| c.pinned.upstreams.iter().map(|u| u.host.clone()));
        hosts.filter(|host| host != git::GITHUB).collect()
    }

    fn tool_hosts(&self, before: Option<&Intercept>) -> Vec<String> {
        let api = self.hosts_of(|kind| kind == GITHUB);
        let another_shells_gh = before.is_some_and(|i| api.iter().any(|host| i.hosts.contains(host)));
        self.hosts_of(|kind| kind != GITHUB || self.gh || another_shells_gh)
    }
}

fn access(info: &Instance) -> Result<BTreeMap<String, Access>> {
    let dir = info.config_dir.as_deref().context("the instance records no config dir")?;
    Ok(Config::load(dir)?.resolve_sandbox(&info.sandbox)?.properties.access.unwrap_or_default())
}

fn here(granted: &Granted, kind: &str, said: impl FnOnce(&str) -> String, own: impl FnOnce() -> Option<String>) -> bool {
    if !granted.has(kind) {
        return false;
    }
    let Some(why) = own() else { return true };
    crate::note!("{} (`access.{kind}.enabled = false` drops this note)", said(&why));
    false
}

enum Grant {
    None,
    Unapproved(String),
    Claim(Box<Claim>, Option<Login>),
}

fn grant(data: &Path, creds: &home::Home, kind: &str, access: Option<&Access>, profile: Option<&str>) -> Result<Grant> {
    if access.and_then(|a| a.enabled) == Some(false) {
        return Ok(Grant::None);
    }
    let named = access.and_then(|a| a.credential.as_deref());
    let Some(found) = home::resolve(creds, kind, named, profile)? else { return Ok(Grant::None) };
    let (name, entry) = (found.name, found.entry);
    let broken = match &found.key.profile {
        Some(profile) => entry.for_.get(profile).and_then(|s| s.broken.as_ref()),
        None => entry.broken.as_ref(),
    };
    if let Some(broken) = broken {
        bail!("credential `{name}` stopped working ({}): `devsandbox login {name}` renews it", broken.reason);
    }
    if Store::in_data(data).get(&found.key.to_string())?.is_none() {
        bail!("credential `{name}` holds no secret: `devsandbox login {name}` stores one");
    }
    let claim = match kind {
        GITHUB => {
            let approved = entry.latest_approved().map(|v| logins::github_claim(&v.claim));
            match approved {
                Some(Ok(claim)) => claim,
                Some(Err(e)) => return Ok(Grant::Unapproved(format!("credential `{name}`: {e:#}"))),
                None => {
                    return Ok(Grant::Unapproved(format!(
                        "credential `{name}` has approved no claim (`devsandbox login {name} --feature <ref>` does)"
                    )));
                }
            }
        }
        CHATGPT => logins::codex_claim()?,
        _ => logins::claude_claim()?,
    };
    let wanted = access.and_then(|a| a.as_.as_deref()).map(TokenKind::parse).transpose()?;
    tokens::pick(claim.pinned.tokens.as_ref(), &tokens::offered(&entry.as_)?, wanted, kind, name)?;
    let login = (kind == CHATGPT).then(|| codex_login(data, &found.key.to_string(), &claim)).transpose()?;
    if kind != GITHUB && entry.approved_claim(&claim.version()).is_none() {
        home::update(&home::path(data), |h| home::record_builtin(h, name, &claim.canonical()))?;
    }
    Ok(Grant::Claim(Box::new(claim), login))
}

fn codex_login(data: &Path, credential: &str, claim: &Claim) -> Result<Login> {
    match super::claims::held_in(data, credential) {
        Held::Login(login) => match instance::cannot_fill(&Selected::of(NATIVE_WIRING, claim.clone()), &login) {
            Some(why) => bail!("{why}"),
            None => Ok(login),
        },
        Held::Unusable(why) => bail!("{why}"),
        Held::Nothing => bail!("credential `{credential}` holds no login"),
    }
}

struct Listening<'a> {
    port: u16,
    proxy_env: &'a [(String, String)],
    bundle: &'a Path,
    fingerprint: String,
}

#[derive(Default)]
struct Recorded {
    claims: Vec<instance::InstanceClaim>,
    secret: String,
    remotes: Vec<crate::state::FolderRemotes>,
}

fn record(state: &Path, key: &str, info: &Instance, granted: &Granted, at: Option<&Listening>) -> Result<Recorded> {
    State::update_at(state, |s| {
        let remotes = super::remotes::instance_folders(info).filter_map(|f| s.folder_remotes.get(&super::remotes::folder_key(f)));
        let remotes = remotes.cloned().collect();
        let fresh = s.instances.values_mut().find(|i| i.instance_id == info.instance_id);
        let inst = fresh.with_context(|| format!("instance `{key}` is gone"))?;
        let mut claims = instance::plan(&granted.claims, &inst.claims, None, None, None, &[], instance::mint_phantom)?.claims;
        if let (Some((selected, login)), Some(claim)) = (granted.codex_login(), claims.iter_mut().find(|c| c.kind == CHATGPT)) {
            instance::mint_file_phantoms(selected, claim, login, "", &[], instance::mint_phantom)?;
        }
        if inst.incarnation.is_none() && !claims.is_empty() {
            inst.incarnation = Some(instance::mint_incarnation()?);
        }
        inst.claims = claims;
        let hosts = granted.tool_hosts(inst.intercept.as_ref());
        let github = granted.claims.iter().find(|s| s.claim.kind == GITHUB);
        let git_on = |port: u16| github.map(|_| ProxyPort { port, hosts: vec![git::GITHUB.to_string()] });
        let lfs_on = |port: u16| github.and_then(|g| g.claim.pinned.lfs.as_ref()).map(|_| port);
        let Some(at) = at else {
            if let Some(i) = &mut inst.intercept {
                (i.git, i.lfs, i.hosts) = (git_on(i.port), lfs_on(i.port), hosts);
            }
            return Ok(Recorded::default());
        };
        let kept = inst.intercept.as_ref().filter(|i| i.port == at.port).and_then(|i| i.secret.clone());
        let secret = match kept {
            Some(secret) => secret,
            None => logins::mint_secret()?,
        };
        inst.intercept = Some(Intercept {
            port: at.port,
            hosts,
            caches: Vec::new(),
            git: git_on(at.port),
            lfs: lfs_on(at.port),
            proxy_env: at.proxy_env.to_vec(),
            bundle: at.bundle.to_string_lossy().into_owned(),
            installed: Some(at.fingerprint.clone()),
            secret: Some(secret.clone()),
        });
        Ok(Recorded { claims: inst.claims.clone(), secret, remotes })
    })
}

struct CaFiles {
    dir: PathBuf,
    member: PathBuf,
    node: PathBuf,
    lfs: PathBuf,
}

impl CaFiles {
    fn of(data: &Path, instance_id: &str) -> CaFiles {
        let dir = os_sandbox::own_dir(data, instance_id).join("ca");
        CaFiles { member: dir.join("member.pem"), node: dir.join("node.pem"), lfs: dir.join("lfs.pem"), dir }
    }
}

fn own_file(base: &BTreeMap<String, String>, var: &str) -> Option<String> {
    base.get(var).filter(|path| !path.is_empty()).and_then(|path| std::fs::read_to_string(path).ok())
}

fn node_ca(files: &CaFiles, own: Option<String>, member: &str) -> Result<PathBuf> {
    let Some(own) = own else { return Ok(files.member.clone()) };
    write_if_changed(&files.node, &format!("{}\n{member}", own.trim_end()))?;
    Ok(files.node.clone())
}

fn bundle(files: &CaFiles, roots: &str, own: Option<String>, member: &str) -> Result<PathBuf> {
    let name = match &own {
        Some(own) => format!("bundle-{}.pem", &trust::fingerprint(own)[..16]),
        None => "bundle.pem".to_string(),
    };
    let path = files.dir.join(name);
    write_if_changed(&path, &with_roots(roots, own, member))?;
    Ok(path)
}

fn with_roots(roots: &str, own: Option<String>, member: &str) -> String {
    let own = own.map(|pem| format!("{}\n", pem.trim_end())).unwrap_or_default();
    format!("{roots}{own}{member}")
}

fn own_git_ca(folder: &Path, base: &BTreeMap<String, String>) -> Option<String> {
    let mut cmd = super::git::host_git(folder).ok()?;
    cmd.envs(base.iter().filter(|(k, _)| ["HOME", "XDG_CONFIG_HOME"].contains(&k.as_str()) || k.starts_with("GIT_CONFIG")));
    let url = format!("https://{}/", git::GITHUB);
    let out = cmd.args(["config", "--type=path", "--get-urlmatch", "http.sslCAInfo", &url]).stderr(std::process::Stdio::null()).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    std::fs::read_to_string(folder.join(path.trim_end_matches('\n'))).ok()
}

fn lfs_ca(files: &CaFiles, roots: &str, own: Option<String>, member: &str) -> Result<PathBuf> {
    write_if_changed(&files.lfs, &with_roots(roots, own, member))?;
    Ok(files.lfs.clone())
}

fn write_if_changed(path: &Path, text: &str) -> Result<()> {
    if std::fs::read_to_string(path).is_ok_and(|now| now == text) {
        return Ok(());
    }
    let dir = path.parent().context("a CA file has no parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    crate::serve::locked_file::write_atomic_mode(path, text, 0o600)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, ServerName};
    use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

    use super::super::os_sandbox;
    use super::super::tests::{fake_github_api, http_backend};
    use super::*;
    use crate::broker::redact::{base64, basic_auth};
    use crate::broker::serve::Service;
    use crate::broker::serve::tests::{Seen, upstream_server};
    use crate::broker::upstream::Upstream;
    use crate::credentials::home::{Broken, Entry, Version};
    use crate::credentials::store::{Record, Secret};
    use crate::serve::host_logins::HostLogins;
    use crate::state::{Container, FolderRemote, FolderRemotes};

    const GIT_TOKEN: &str = "github_pat_REAL0123456789";
    const CLAUDE_TOKEN: &str = "sk-ant-oat01-REAL0123456789";
    const APP: &str = "https://github.com/allowed-org/app.git";

    struct Rig {
        root: PathBuf,
        data: PathBuf,
        tools: Tools,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    impl Rig {
        fn new(tag: &str, instances: &[&str]) -> Rig {
            Rig::under(&std::env::temp_dir(), tag, instances)
        }

        fn out_of_temp(tag: &str, instances: &[&str]) -> Rig {
            let target = std::env::current_exe().unwrap().ancestors().nth(3).unwrap().join("tmp");
            Rig::under(&target, tag, instances)
        }

        fn under(dir: &Path, tag: &str, instances: &[&str]) -> Rig {
            let root = dir.join(format!("dsv-host-logins-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for dir in ["data/devsandbox", "cfg", "repo", "home", "tmp"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            let root = root.canonicalize().unwrap();
            let rig = Rig { data: root.join("data/devsandbox"), root, tools: Tools::default() };
            rig.config("");
            let mut state = State::default();
            for name in instances {
                let mut inst = crate::broker::policy::tests::instance(name, Vec::new());
                inst.container = Container::OnHost;
                inst.profile = None;
                inst.incarnation = None;
                inst.config_dir = Some(rig.root.join("cfg"));
                inst.base_folder = rig.root.join("repo");
                inst.folder = rig.root.join("repo");
                inst.github_repos = vec!["allowed-org/app".into()];
                state.instances.insert(name.to_string(), inst);
            }
            let origin = FolderRemote { name: "origin".into(), urls: vec!["git@github.com:allowed-org/app.git".into()], pushurls: Vec::new() };
            let remotes = FolderRemotes { remotes: vec![origin], ..Default::default() };
            state.folder_remotes.insert(super::super::remotes::folder_key(&rig.root.join("repo")), remotes);
            State::update_at(&rig.state(), |s| {
                *s = state;
                Ok(())
            })
            .unwrap();
            rig
        }

        fn state(&self) -> PathBuf {
            self.data.join("state.toml")
        }

        fn config(&self, access: &str) {
            let text = format!("[sandbox.web]\nfolder = \"../repo\"\nisolation = \"none\"\n{access}\n");
            std::fs::write(self.root.join("cfg/devsandboxes.toml"), text).unwrap();
        }

        fn login(&self, name: &str, kind: &str, token: &str, change: impl FnOnce(&mut Entry)) {
            let mut entry = Entry::new(kind, None);
            if kind == GITHUB {
                entry.approve(Version::of(&crate::credentials::home::tests::github()));
            }
            change(&mut entry);
            home::update(&home::path(&self.data), |h| {
                h.insert(name.into(), entry);
                Ok(())
            })
            .unwrap();
            Store::in_data(&self.data).put(name, &Record::token(Secret::new(token.into()))).unwrap();
        }

        fn logins(&self) {
            self.login("github", GITHUB, GIT_TOKEN, |_| {});
            self.login("claude", CLAUDE, CLAUDE_TOKEN, |_| {});
        }

        fn instance(&self, key: &str) -> Instance {
            State::load_at(&self.state()).unwrap().instances[key].clone()
        }

        fn base(&self, extra: &[(&str, &str)]) -> BTreeMap<String, String> {
            let mut env = BTreeMap::from([
                ("PATH".to_string(), std::env::var("PATH").unwrap()),
                ("HOME".to_string(), self.root.join("home").to_string_lossy().into_owned()),
                ("TMPDIR".to_string(), self.root.join("tmp").to_string_lossy().into_owned()),
                ("GIT_CONFIG_NOSYSTEM".to_string(), "1".to_string()),
                ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
            ]);
            env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
            env
        }

        fn exec(&self, key: &str, base: &BTreeMap<String, String>, port: impl FnOnce() -> Result<u16>) -> Result<BTreeMap<String, String>> {
            let wired = wire(&self.data, key, &self.instance(key), base, &self.tools, port)?;
            let mut env = base.clone();
            env.extend(wired.env);
            Ok(env)
        }

        fn issue_ca(&self, instance_id: &str) {
            let mut ca = MemberCa::load_or_create(&self.data).unwrap();
            let claude = logins::claude_claim().unwrap();
            let hosts = claude.pinned.upstreams.iter().map(|u| u.host.clone()).chain([git::GITHUB.to_string()]);
            ca.ensure_hosts(&hosts.collect()).unwrap();
            let files = CaFiles::of(&self.data, instance_id);
            write_if_changed(&files.member, ca.cert_pem().unwrap()).unwrap();
            lfs_ca(&files, &trust::host_roots(), None, ca.cert_pem().unwrap()).unwrap();
            bundle(&files, &trust::host_roots(), None, ca.cert_pem().unwrap()).unwrap();
        }

        fn upstream_repo(&self, base: &BTreeMap<String, String>) -> (PathBuf, PathBuf) {
            let (upstream, work) = (self.root.join("upstream"), self.root.join("repo"));
            let bare = upstream.join("allowed-org/app.git");
            std::fs::create_dir_all(&bare).unwrap();
            self.git_ok(base, &bare, &["init", "-q", "--bare", "-b", "main"]);
            self.git_ok(base, &bare, &["config", "http.receivepack", "true"]);
            self.git_ok(base, &work, &["init", "-q", "-b", "main"]);
            self.git_ok(base, &work, &["commit", "-q", "--allow-empty", "-m", "first"]);
            self.git_ok(base, &work, &["push", "-q", bare.to_str().unwrap(), "main"]);
            (upstream, bare)
        }

        fn daemon(&self, upstreams: &[(&str, u16)]) -> Arc<HostLogins> {
            let mut roots = RootCertStore::empty();
            let ca = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker/ca.pem");
            roots.add(CertificateDer::from_pem_file(ca).unwrap()).unwrap();
            let upstream = Upstream::new(roots, None, Default::default()).unwrap();
            let mut service = Service::new(self.state(), Ok(upstream)).unwrap();
            for (host, port) in upstreams {
                service = service.with_private_host(host, &format!("localhost:{port}"));
            }
            let spawn = Box::new(|serve: Box<dyn FnOnce() + Send>| {
                std::thread::spawn(serve);
            });
            HostLogins::new(self.state(), Arc::new(service), spawn, |_| {})
        }

        #[track_caller]
        fn git(&self, env: &BTreeMap<String, String>, dir: &Path, args: &[&str]) -> (bool, String) {
            let out = Command::new("git")
                .env_clear()
                .envs(env)
                .args(IDENTITY)
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
        }

        #[track_caller]
        fn git_ok(&self, env: &BTreeMap<String, String>, dir: &Path, args: &[&str]) -> String {
            let (ok, out) = self.git(env, dir, args);
            assert!(ok, "git {args:?}: {out}");
            out
        }
    }

    const IDENTITY: [&str; 6] = ["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];

    struct Inside<'a> {
        rig: &'a Rig,
        host: os_sandbox::Host,
        daemon: Arc<HostLogins>,
    }

    impl<'a> Inside<'a> {
        fn new(rig: &'a Rig, daemon: Arc<HostLogins>) -> Result<Inside<'a>, String> {
            Inside::with(rig, daemon, &rig.base(&[]))
        }

        fn with(rig: &'a Rig, daemon: Arc<HostLogins>, base: &BTreeMap<String, String>) -> Result<Inside<'a>, String> {
            let mut env = base.clone();
            env.insert("XDG_DATA_HOME".into(), shown(&rig.root.join("data")).unwrap());
            let host = os_sandbox::Host::with_env(&env);
            host.ready().map_err(|e| format!("{e:#}"))?;
            Ok(Inside { rig, host, daemon })
        }

        #[track_caller]
        fn run(&self, dir: &Path, argv: &[&str]) -> (bool, String, String) {
            let info = self.rig.instance("web");
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let logins = |base: &BTreeMap<String, String>| {
                wire(&self.rig.data, "web", &info, base, &self.rig.tools, || self.daemon.listen()).unwrap().env
            };
            let mut ready = os_sandbox::command(&self.host, "web", &info, &argv, dir, "1790000000-a1b2", logins).unwrap().unwrap();
            ready.command.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
            let out = ready.spawn().unwrap().child.wait_with_output().unwrap();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            (out.status.success(), text(&out.stdout), text(&out.stderr))
        }

        #[track_caller]
        fn sh(&self, script: &str) -> (bool, String, String) {
            self.run(&self.rig.root.join("repo"), &["/bin/sh", "-c", script])
        }

        #[track_caller]
        fn git_ok(&self, dir: &Path, args: &[&str]) {
            let ran = self.run(dir, &[&["git"], &IDENTITY[..], args].concat());
            assert!(ran.0, "git {args:?} inside: {ran:?}");
        }

        #[track_caller]
        fn sees_no_login_of_ours(&self, tokens: &[&str]) {
            let own = os_sandbox::own_dir(&self.rig.data, "web-id");
            let files: Vec<PathBuf> = files_under(&self.rig.data).into_iter().filter(|f| !f.starts_with(&own)).collect();
            for known in [home::path(&self.rig.data), self.rig.state()] {
                assert!(files.contains(&known), "{} isn't in {files:?}", known.display());
            }
            let held = |token: &&str| files.iter().any(|f| String::from_utf8_lossy(&std::fs::read(f).unwrap()).contains(*token));
            assert!(tokens.iter().all(held), "control: the store is among {files:?}");
            for file in &files {
                let ran = self.sh(&format!("/bin/cat '{}'", file.display()));
                assert!(!ran.0 && ran.1.is_empty(), "{} is readable: {ran:?}", file.display());
            }
            let env = self.sh("/usr/bin/env").1;
            assert!(env.contains("HOME=") && tokens.iter().all(|t| !env.contains(t)), "{env}");
        }

        #[track_caller]
        fn reads_its_ca_and_cant_change_it(&self) {
            let files = files_under(&os_sandbox::own_dir(&self.rig.data, "web-id").join("ca"));
            assert!(files.contains(&CaFiles::of(&self.rig.data, "web-id").member), "{files:?}");
            for file in &files {
                let text = std::fs::read_to_string(file).unwrap();
                let ran = self.sh(&format!("/bin/cat '{0}' && echo mine >> '{0}'", file.display()));
                assert!(!ran.0 && ran.1 == text, "{}: {ran:?}", file.display());
                assert_eq!(std::fs::read_to_string(file).unwrap(), text);
            }
        }
    }

    fn files_under(dir: &Path) -> Vec<PathBuf> {
        let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap());
        let below = |e: std::fs::DirEntry| match e.file_type().unwrap() {
            t if t.is_dir() => files_under(&e.path()),
            t if t.is_file() => vec![e.path()],
            _ => Vec::new(),
        };
        entries.flat_map(below).collect()
    }

    fn no_daemon() -> Result<u16> {
        panic!("nothing is wired, so no port is asked for")
    }

    fn recording_proxy() -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let heads: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = heads.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let mut conn = conn.unwrap();
                if let Ok(head) = crate::devsbd::httpproxy::read_head(&mut conn) {
                    seen.lock().unwrap().push(String::from_utf8(head).unwrap());
                }
                let _ = conn.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        });
        (port, heads)
    }

    fn authorizations(seen: &Seen) -> BTreeSet<String> {
        let seen = seen.lock().unwrap();
        let fields = seen.iter().flat_map(|(head, _)| head.lines()).filter_map(|l| l.split_once(": "));
        fields.filter(|(n, _)| n.eq_ignore_ascii_case("authorization")).map(|(_, v)| v.to_string()).collect()
    }

    fn proxy_of(url: &str) -> (u16, String) {
        let (userinfo, at) = url.strip_prefix("http://").unwrap().rsplit_once('@').unwrap();
        let port = at.strip_prefix("127.0.0.1:").unwrap().parse().unwrap();
        (port, format!("Proxy-Authorization: Basic {}\r\n", String::from_utf8(base64(userinfo.as_bytes())).unwrap()))
    }

    fn git_proxy(env: &BTreeMap<String, String>) -> String {
        let key = format!("http.{APP}.proxy");
        git::env_entries(env).into_iter().find(|(k, _)| *k == key).expect("git is wired").1
    }

    fn dial(port: u16) -> TcpStream {
        let conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        conn
    }

    fn ask(conn: &mut TcpStream, head: &str) -> String {
        conn.write_all(head.as_bytes()).unwrap();
        String::from_utf8(crate::devsbd::httpproxy::read_head(conn).unwrap()).unwrap()
    }

    fn connect(proxy: &str, host: &str) -> (TcpStream, String) {
        let (port, auth) = proxy_of(proxy);
        let mut conn = dial(port);
        let answer = ask(&mut conn, &format!("CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n{auth}\r\n"));
        (conn, answer)
    }

    fn https(proxy: &str, ca: &str, host: &str, request: &str) -> String {
        let (conn, answer) = connect(proxy, host);
        assert!(answer.starts_with("HTTP/1.1 200 "), "{answer}");
        let mut roots = RootCertStore::empty();
        for cert in CertificateDer::pem_file_iter(ca).unwrap() {
            roots.add(cert.unwrap()).unwrap();
        }
        let config = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_string()).unwrap();
        let mut tls = StreamOwned::new(ClientConnection::new(Arc::new(config), name).unwrap(), conn);
        tls.write_all(request.as_bytes()).unwrap();
        let mut answer = Vec::new();
        let _ = tls.read_to_end(&mut answer);
        String::from_utf8_lossy(&answer).into_owned()
    }

    #[test]
    fn with_no_credential_an_exec_adds_nothing_and_asks_nobody() {
        let rig = Rig::new("none", &["web"]);
        let base = rig.base(&[("CLAUDE_CODE_OAUTH_TOKEN", "mine")]);
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base);
        std::fs::remove_file(rig.root.join("cfg/devsandboxes.toml")).unwrap();
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base, "not even the config is needed");
        rig.login("sentry", "sentry", "t", |_| {});
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base, "a login these don't use");
    }

    #[test]
    fn a_login_that_cant_be_used_leaves_the_users_own() {
        let rig = Rig::new("unusable", &["web"]);
        let base = rig.base(&[]);
        let unwired = |why: &str| assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base, "{why}");
        rig.login("github", GITHUB, GIT_TOKEN, |e| e.approved.clear());
        unwired("no approved claim");
        rig.login("github", GITHUB, GIT_TOKEN, |e| e.broken = Some(Broken { at: "now".into(), reason: "refused".into() }));
        unwired("broken");
        rig.login("github", GITHUB, GIT_TOKEN, |e| e.profiles = Some(vec!["work".into()]));
        unwired("granted to another profile");
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        rig.login("second", GITHUB, GIT_TOKEN, |_| {});
        unwired("two of them and none named");
        rig.config("access.github.credential = \"second\"\naccess.github.enabled = false");
        unwired("turned off");
        rig.config("access.github.credential = \"second\"");
        Store::in_data(&rig.data).remove("second").unwrap();
        unwired("no secret");
        rig.login("second", GITHUB, GIT_TOKEN, |_| {});
        assert_ne!(rig.exec("web", &base, || Ok(40123)).unwrap(), base);
        rig.login("claude", CLAUDE, CLAUDE_TOKEN, |_| {});
        let own = rig.base(&[("ANTHROPIC_API_KEY", "k"), ("GIT_SSL_NO_VERIFY", "1")]);
        assert_eq!(rig.exec("web", &own, no_daemon).unwrap(), own);
        assert_eq!(rig.instance("web").claims.len(), 1, "another shell's git stays wired");
    }

    #[test]
    fn a_sandboxed_exec_says_what_has_no_login_and_only_for_what_would_use_one() {
        let rig = Rig::new("said", &["web"]);
        let mut info = rig.instance("web");
        info.github_repos = vec!["allowed-org/app".into()];
        let both = [CLAUDE, GITHUB, CHATGPT];
        let base = rig.base(&[]);
        let said = |info: &Instance, base: &BTreeMap<String, String>, program: &str, absent: &[&str]| no_login("web", info, base, program, absent);
        for (program, login) in [("claude", "`devsandbox login anthropic`"), ("/usr/bin/git", "`devsandbox login github`"), ("/bin/zsh", "`devsandbox login github`"), ("gh", "`devsandbox login github`"), ("codex", "`devsandbox login chatgpt`")] {
            let note = said(&info, &base, program, &both).unwrap();
            assert!(note.contains(login), "{program}: {note}");
        }
        assert_eq!(said(&info, &base, "cargo", &both), None);
        assert_eq!(said(&info, &base, "claude", &[GITHUB]), None, "it is wired");
        assert_eq!(said(&info, &rig.base(&[("ANTHROPIC_API_KEY", "k")]), "claude", &both), None);
        let logged_in = rig.root.join("home");
        std::fs::write(logged_in.join(".credentials.json"), "{}").unwrap();
        assert_eq!(said(&info, &rig.base(&[("CLAUDE_CONFIG_DIR", logged_in.to_str().unwrap())]), "claude", &both), None);
        for (program, var, file) in [("codex", CODEX_HOME, "auth.json"), ("gh", os_sandbox::GH_DIR, "hosts.yml")] {
            let base = rig.base(&[(var, logged_in.to_str().unwrap())]);
            assert!(said(&info, &base, program, &both).is_some(), "{program}");
            std::fs::write(logged_in.join(file), "{}").unwrap();
            assert_eq!(said(&info, &base, program, &both), None, "{program} has a login made there");
        }
        assert_eq!(said(&info, &rig.base(&[("CODEX_API_KEY", "k")]), "codex", &both), None);
        assert_eq!(said(&info, &rig.base(&[("GH_TOKEN", "k")]), "gh", &both), None);
        for program in ["gh", "/bin/zsh"] {
            assert!(gh_refused("web", &info, program, "it is old").unwrap().ends_with("though git has: it is old"));
        }
        assert_eq!(gh_refused("web", &info, "git", "it is old"), None);
        rig.config("access.github.enabled = false\naccess.anthropic.enabled = false\naccess.chatgpt.enabled = false");
        for program in ["git", "gh", "claude", "codex"] {
            assert_eq!(said(&info, &base, program, &both), None, "{program} is turned off");
        }
        rig.config("");
        assert!(without("web", &info, GITHUB, "x").contains("has no `github` login"));
        info.os_sandbox.off = true;
        assert_eq!(said(&info, &base, "git", &both), None);
        assert!(without("web", &info, GITHUB, "x").contains("keeps your own"));
        info.os_sandbox.off = false;
        info.github_repos.clear();
        assert_eq!(said(&info, &base, "git", &both), None, "no repo of GitHub's");
    }

    #[test]
    fn execs_agree_on_the_phantoms_and_a_login_gone_is_unwired() {
        let rig = Rig::new("agree", &["web", "api"]);
        rig.logins();
        let base = rig.base(&[]);
        rig.issue_ca("web-id");
        let envs: Vec<_> = std::thread::scope(|s| {
            let started: Vec<_> = (0..4).map(|_| s.spawn(|| rig.exec("web", &base, || Ok(40123)).unwrap())).collect();
            started.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert!(envs.iter().all(|e| *e == envs[0]), "{envs:#?}");
        let inst = rig.instance("web");
        let intercept = inst.intercept.clone().unwrap();
        assert_eq!(inst.claims.iter().map(|c| c.kind.as_str()).collect::<Vec<_>>(), [CLAUDE, GITHUB]);
        let hosts: BTreeSet<&str> = intercept.hosts.iter().map(String::as_str).collect();
        assert_eq!(hosts, BTreeSet::from(["api.anthropic.com", "platform.claude.com", "claude.com", "claude.ai"]), "none of GitHub's");
        assert_eq!((intercept.git.unwrap().hosts, intercept.lfs), (vec!["github.com".to_string()], Some(40123)));
        assert!(inst.incarnation.is_some());
        let creds = home::load(&home::path(&rig.data)).unwrap();
        assert!(creds["claude"].approved_claim(&logins::claude_claim().unwrap().version()).is_some());

        let written = std::fs::metadata(rig.state()).unwrap().modified().unwrap();
        assert_eq!(rig.exec("web", &base, || Ok(40123)).unwrap(), envs[0]);
        assert_eq!(std::fs::metadata(rig.state()).unwrap().modified().unwrap(), written, "nothing changed, nothing written");
        assert_ne!(rig.exec("api", &base, || Ok(40123)).unwrap()["HTTPS_PROXY"], envs[0]["HTTPS_PROXY"]);
        let moved = rig.exec("web", &base, || Ok(40124)).unwrap();
        assert_eq!(moved["CLAUDE_CODE_OAUTH_TOKEN"], envs[0]["CLAUDE_CODE_OAUTH_TOKEN"]);
        let password = |url: &str| url.split('@').next().unwrap().to_string();
        assert_ne!(password(&moved["HTTPS_PROXY"]), password(&envs[0]["HTTPS_PROXY"]), "whoever took the old port may know it");

        home::update(&home::path(&rig.data), |h| {
            h.clear();
            Ok(())
        })
        .unwrap();
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base);
        let inst = rig.instance("web");
        assert!(inst.claims.is_empty());
        let left = inst.intercept.unwrap();
        assert!(left.secret.is_some() && left.hosts.is_empty() && left.git.is_none(), "a shell still open keeps its proxy: {left:?}");
    }

    #[test]
    fn the_ca_file_holds_the_users_own_certificates_first_and_goes_with_the_instance() {
        let rig = Rig::new("ca", &["web"]);
        rig.logins();
        let own = rig.root.join("home/own.pem");
        std::fs::write(&own, "OWN").unwrap();
        let plain = rig.exec("web", &rig.base(&[]), || Ok(40123)).unwrap();
        let with_own = rig.exec("web", &rig.base(&[(NODE_CA, own.to_str().unwrap())]), || Ok(40123)).unwrap();
        let member = std::fs::read_to_string(&plain[NODE_CA]).unwrap();
        assert!(member.starts_with("-----BEGIN CERTIFICATE-----"));
        assert_eq!(std::fs::read_to_string(&with_own[NODE_CA]).unwrap(), format!("OWN\n{member}"));
        std::fs::write(&plain[NODE_CA], "stale").unwrap();
        rig.exec("web", &rig.base(&[]), || Ok(40123)).unwrap();
        assert_eq!(std::fs::read_to_string(&plain[NODE_CA]).unwrap(), member);
        let lfs = CaFiles::of(&rig.data, "web-id").lfs;
        assert_eq!(std::fs::read_to_string(&lfs).unwrap(), format!("{}{member}", trust::host_roots()));
        let base = rig.base(&[]);
        rig.git_ok(&base, &rig.root.join("repo"), &["init", "-q"]);
        std::fs::write(rig.root.join("home/.gitconfig"), "[http]\n\tsslCAInfo = ~/own.pem\n").unwrap();
        rig.exec("web", &base, || Ok(40123)).unwrap();
        assert_eq!(std::fs::read_to_string(&lfs).unwrap(), format!("{}OWN\n{member}", trust::host_roots()));
        os_sandbox::forget(&rig.data, "web-id").unwrap();
        assert!(!Path::new(&plain[NODE_CA]).exists() && !Path::new(&with_own[NODE_CA]).exists() && !lfs.exists());
        os_sandbox::forget(&rig.data, "web-id").unwrap();
    }

    #[test]
    fn every_other_tool_gets_the_hosts_roots_the_users_own_file_and_ours() {
        let rig = Rig::new("bundles", &["web"]);
        rig.logins();
        let (corp, other) = (rig.root.join("home/corp.pem"), rig.root.join("home/other.pem"));
        std::fs::write(&corp, "CORP\n").unwrap();
        std::fs::write(&other, "OTHER").unwrap();
        let read = |env: &BTreeMap<String, String>, var: &str| std::fs::read_to_string(&env[var]).unwrap();
        let plain = rig.exec("web", &rig.base(&[("DENO_CERT", "/nowhere.pem")]), || Ok(40123)).unwrap();
        let member = read(&plain, NODE_CA);
        for var in BUNDLE_VARS {
            assert_eq!(plain[var], plain["SSL_CERT_FILE"], "one file for the same content");
            assert_eq!(read(&plain, var), format!("{}{member}", trust::host_roots()));
        }
        let own = [("SSL_CERT_FILE", corp.to_str().unwrap()), ("REQUESTS_CA_BUNDLE", other.to_str().unwrap())];
        let env = rig.exec("web", &rig.base(&own), || Ok(40123)).unwrap();
        assert_eq!(read(&env, "SSL_CERT_FILE"), format!("{}CORP\n{member}", trust::host_roots()));
        assert_eq!(read(&env, "REQUESTS_CA_BUNDLE"), format!("{}OTHER\n{member}", trust::host_roots()));
        assert_eq!(env["DENO_CERT"], plain["DENO_CERT"]);
        assert_eq!(read(&plain, "SSL_CERT_FILE"), read(&env, "DENO_CERT"), "another shell's stays as it was");

        rig.config("access.anthropic.enabled = false");
        let git_only = rig.exec("web", &rig.base(&[]), || Ok(40123)).unwrap();
        assert!(!git_only.contains_key("SSL_CERT_FILE") && !git_only.contains_key("HTTPS_PROXY"));
    }

    #[test]
    fn gh_is_wired_where_it_is_installed_and_the_user_set_no_login_of_their_own() {
        let mut rig = Rig::new("gh", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let hosts = |rig: &Rig| rig.instance("web").intercept.unwrap().hosts.into_iter().collect::<BTreeSet<_>>();
        let base = rig.base(&[]);
        let without = rig.exec("web", &base, || Ok(40123)).unwrap();
        assert!(!without.contains_key("GH_TOKEN") && !without.contains_key("HTTPS_PROXY"));
        assert!(git::is_config_var("GIT_CONFIG_COUNT") && without.contains_key("GIT_CONFIG_COUNT"), "git is");
        assert_eq!(hosts(&rig), BTreeSet::new());

        rig.tools.gh = Some("/usr/bin/gh".into());
        let env = rig.exec("web", &base, || Ok(40123)).unwrap();
        assert_eq!(env["GH_TOKEN"], rig.instance("web").claims[0].phantom);
        assert_eq!(env["GH_TELEMETRY"], "false");
        assert!(env.contains_key("HTTPS_PROXY") && !env.contains_key(logins::CLAUDE_TOKEN) && !env.contains_key(CODEX_HOME));
        let api = hosts(&rig);
        assert!(api.contains("api.github.com") && !api.contains("github.com"), "{api:?}");

        for var in ["GH_TOKEN", "GITHUB_TOKEN", "GH_HOST"] {
            let own = rig.base(&[(var, "mine")]);
            let env = rig.exec("web", &own, || Ok(40123)).unwrap();
            assert_eq!(env[var], "mine");
            assert!(!env.contains_key("HTTPS_PROXY") && !env.contains_key("GH_TELEMETRY"), "{var}");
            assert!(env.contains_key("GIT_CONFIG_COUNT"), "{var}: git stays wired");
            assert_eq!(hosts(&rig), api, "{var}: another shell's gh does too");
        }
        State::update_at(&rig.state(), |s| {
            s.instances.get_mut("web").unwrap().github_repos.clear();
            s.folder_remotes.clear();
            Ok(())
        })
        .unwrap();
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base, "no repo of GitHub's");
    }

    #[test]
    fn a_gh_whose_go_doesnt_read_our_ca_is_left_alone_with_the_reason() {
        let mut rig = Rig::new("gh-go", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let gh = rig.root.join("home/gh");
        let base = rig.base(&[]);
        for (program, checked, refused) in [
            (go_build::tests::program("go1.27.1"), true, None),
            (go_build::tests::program("go1.26.4"), true, Some("is built with Go 1.26")),
            (b"#!/bin/sh\n".to_vec(), true, Some("doesn't say what built it")),
            (go_build::tests::program("go1.26.4"), false, None),
        ] {
            std::fs::write(&gh, program).unwrap();
            rig.tools = Tools { gh: Some(gh.clone()), codex: None, gos_ca_check: checked };
            let wired = wire(&rig.data, "web", &rig.instance("web"), &base, &rig.tools, || Ok(40123)).unwrap();
            let names: BTreeSet<&str> = wired.env.iter().map(|(k, _)| k.as_str()).collect();
            assert!(names.contains("GIT_CONFIG_COUNT"));
            assert_eq!(names.contains("GH_TOKEN"), refused.is_none(), "{refused:?}");
            match refused {
                Some(why) => assert!(wired.gh_refused.as_deref().unwrap().contains(why), "{:?}", wired.gh_refused),
                None => assert_eq!(wired.gh_refused, None),
            }
        }
        rig.tools = Tools { gh: Some(gh), codex: None, gos_ca_check: true };
        std::fs::write(rig.root.join("home/gh"), "a shim").unwrap();
        let own = wire(&rig.data, "web", &rig.instance("web"), &rig.base(&[("GH_TOKEN", "mine")]), &rig.tools, || Ok(40123)).unwrap();
        assert_eq!(own.gh_refused, None, "with a login of the user's own there is nothing to say");
    }

    fn with_codex(tag: &str) -> Rig {
        let mut rig = Rig::new(tag, &["web"]);
        crate::commands::run::claims::tests::chatgpt_logged_in(&rig.data);
        rig.tools.codex = Some("/usr/bin/codex".into());
        rig
    }

    #[test]
    fn codex_gets_a_home_of_its_own_with_phantoms_where_it_is_installed() {
        let mut rig = with_codex("codex");
        let users = rig.root.join("home/.codex");
        std::fs::create_dir(&users).unwrap();
        let base = rig.base(&[(CODEX_HOME, users.to_str().unwrap())]);
        rig.tools.codex = None;
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base);
        assert!(rig.instance("web").claims.is_empty());

        rig.tools.codex = Some("/usr/bin/codex".into());
        let env = rig.exec("web", &base, || Ok(40123)).unwrap();
        let home = CodexHome::of(&rig.data, "web-id");
        assert_eq!(Path::new(&env[CODEX_HOME]), home.auth_path().parent().unwrap());
        assert_eq!(std::fs::read_dir(&users).unwrap().count(), 0, "the user's own is never written to");
        assert_eq!(env[CODEX_CA], env["SSL_CERT_FILE"]);
        let auth = std::fs::read_to_string(home.auth_path()).unwrap();
        assert!(matches!(home.holds().unwrap(), Holds::Ours(_)), "{auth}");
        let real = instance::tests::chatgpt_login("acct-1").access;
        assert!(!auth.contains(&real) && !auth.contains("rt_REAL") && auth.contains("acct-1"), "{auth}");
        let inst = rig.instance("web");
        let hosts: BTreeSet<String> = inst.intercept.unwrap().hosts.into_iter().collect();
        assert_eq!(hosts, BTreeSet::from(["chatgpt.com".to_string(), "auth.openai.com".to_string()]));
        assert!(auth.contains(&inst.claims[0].phantom));
        assert_eq!(rig.exec("web", &base, || Ok(40123)).unwrap(), env);
        assert_eq!(std::fs::read_to_string(home.auth_path()).unwrap(), auth, "the same phantoms, so the same file");

        for var in ["CODEX_API_KEY", "CODEX_ACCESS_TOKEN"] {
            let own = rig.base(&[(var, "mine")]);
            assert_eq!(rig.exec("web", &own, no_daemon).unwrap(), own);
        }
        assert_eq!(rig.instance("web").claims.len(), 1, "another shell's Codex stays wired");
        rig.config("access.chatgpt.enabled = false");
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base);
        assert!(!home.auth_path().exists() && rig.instance("web").claims.is_empty());

        rig.config("");
        rig.exec("web", &base, || Ok(40123)).unwrap();
        assert!(home.auth_path().exists());
        home::update(&home::path(&rig.data), |h| {
            h.clear();
            Ok(())
        })
        .unwrap();
        assert_eq!(rig.exec("web", &base, no_daemon).unwrap(), base);
        assert!(!home.auth_path().exists(), "gone with the login");
    }

    #[test]
    fn a_login_codex_made_inside_is_its_own_and_its_hosts_arent_brokered() {
        let rig = with_codex("codex-own");
        rig.login("claude", CLAUDE, CLAUDE_TOKEN, |_| {});
        let base = rig.base(&[]);
        rig.exec("web", &base, || Ok(40123)).unwrap();
        let home = CodexHome::of(&rig.data, "web-id");
        let theirs = r#"{"OPENAI_API_KEY":"sk-proj-REAL"}"#;
        std::fs::write(home.auth_path(), theirs).unwrap();
        let env = rig.exec("web", &base, || Ok(40123)).unwrap();
        assert!(!env.contains_key(CODEX_HOME) && env.contains_key(logins::CLAUDE_TOKEN));
        let inst = rig.instance("web");
        assert_eq!(inst.claims.iter().map(|c| c.kind.as_str()).collect::<Vec<_>>(), [CLAUDE]);
        assert!(!inst.intercept.unwrap().hosts.iter().any(|h| h.contains("openai") || h.contains("chatgpt")));
        home::update(&home::path(&rig.data), |h| {
            h.clear();
            Ok(())
        })
        .unwrap();
        rig.exec("web", &base, no_daemon).unwrap();
        assert_eq!(std::fs::read_to_string(home.auth_path()).unwrap(), theirs);
    }

    #[test]
    fn a_link_planted_for_codexs_login_costs_codex_its_login_and_nobody_else() {
        let rig = with_codex("codex-link");
        rig.login("claude", CLAUDE, CLAUDE_TOKEN, |_| {});
        let base = rig.base(&[]);
        rig.exec("web", &base, || Ok(40123)).unwrap();
        let auth = CodexHome::of(&rig.data, "web-id").auth_path();
        let (dir, outside) = (auth.parent().unwrap(), rig.root.join("home/victim"));
        let ours = std::fs::read_to_string(&auth).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("auth.json"), &ours).unwrap();
        let untouched = |what: &str| {
            let env = rig.exec("web", &base, || Ok(40123)).unwrap();
            assert!(!env.contains_key(CODEX_HOME) && env.contains_key(logins::CLAUDE_TOKEN), "{what}");
            rig.config("access.chatgpt.enabled = false");
            rig.exec("web", &base, || Ok(40123)).unwrap();
            rig.config("");
            assert_eq!(std::fs::read_to_string(outside.join("auth.json")).unwrap(), ours, "{what}");
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 1, "{what}");
        };
        std::fs::remove_file(&auth).unwrap();
        std::os::unix::fs::symlink(outside.join("auth.json"), &auth).unwrap();
        untouched("the file");
        std::fs::remove_dir_all(dir).unwrap();
        std::os::unix::fs::symlink(&outside, dir).unwrap();
        untouched("the dir");
    }

    fn real_gh(rig: &mut Rig) -> Result<bool, String> {
        rig.tools = Tools { codex: None, ..Tools::installed(&rig.base(&[]), &rig.root.join("repo")) };
        let gh = rig.tools.gh.as_deref().ok_or("gh isn't installed")?;
        Ok(rig.tools.gh_trusts_our_ca(gh).is_ok())
    }

    fn for_gh(rig: &Rig, way_out: u16) -> BTreeMap<String, String> {
        rig.base(&[
            ("GH_CONFIG_DIR", rig.root.join("home/gh-config").to_str().unwrap()),
            ("GH_NO_UPDATE_NOTIFIER", "1"),
            ("GH_PROMPT_DISABLED", "1"),
            ("HTTPS_PROXY", &format!("http://127.0.0.1:{way_out}")),
        ])
    }

    fn github_with_a_user(head: &str, body: &[u8]) -> Vec<u8> {
        if !head.starts_with("GET /user ") {
            return fake_github_api(head, body);
        }
        let user = r#"{"login":"octo","id":7}"#;
        let len = user.len();
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{user}").into_bytes()
    }

    #[track_caller]
    fn only_the_real_token_was_sent(seen: &Seen) {
        let sent = authorizations(seen);
        assert!(!sent.is_empty() && sent.iter().all(|a| a.ends_with(&format!(" {GIT_TOKEN}"))), "{sent:?}");
    }

    const GH_CALLS: [(&[&str], &str); 2] =
        [(&["gh", "api", "user", "--jq", ".login"], "octo"), (&["gh", "api", "repos/allowed-org/app", "--jq", ".full_name"], "allowed-org/app")];

    #[test_utils::host_test]
    fn gh_end_to_end_reaches_the_fenced_repo_with_a_token_it_never_saw() -> Result<(), String> {
        let mut rig = Rig::new("gh-e2e", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        if !real_gh(&mut rig)? {
            return Ok(());
        }
        let (theirs, theirs_saw) = recording_proxy();
        let (port, seen) = upstream_server(github_with_a_user);
        let daemon = rig.daemon(&[("api.github.com", port)]);
        let env = rig.exec("web", &for_gh(&rig, theirs), || daemon.listen()).unwrap();
        assert!(!env.values().any(|v| v.contains(GIT_TOKEN)), "{env:?}");
        let gh = |argv: &[&str]| {
            let out = Command::new(rig.tools.gh.as_ref().unwrap()).env_clear().envs(&env).args(&argv[1..]).current_dir(&rig.root).output().unwrap();
            (out.status.success(), String::from_utf8_lossy(&out.stdout).trim().to_string(), String::from_utf8_lossy(&out.stderr).into_owned())
        };
        for (argv, want) in GH_CALLS {
            let ran = gh(argv);
            assert!(ran.0 && ran.1 == want, "{argv:?}: {ran:?}");
        }
        assert!(!gh(&["gh", "api", "repos/other/lib/issues", "-f", "title=t"]).0, "a write outside the instance's repos");
        assert!(!seen.lock().unwrap().iter().any(|(head, _)| head.starts_with("POST ")), "it never reached GitHub");
        only_the_real_token_was_sent(&seen);
        assert_eq!(*theirs_saw.lock().unwrap(), Vec::<String>::new());
        daemon.close();
        Ok(())
    }

    #[test_utils::host_test]
    fn gh_inside_the_os_sandbox_uses_a_login_it_cant_read() -> Result<(), String> {
        let mut rig = Rig::out_of_temp("gh-inside", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        if !real_gh(&mut rig)? {
            return Ok(());
        }
        rig.git_ok(&rig.base(&[]), &rig.root.join("repo"), &["init", "-q"]);
        let (theirs, theirs_saw) = recording_proxy();
        let (port, seen) = upstream_server(github_with_a_user);
        let inside = Inside::with(&rig, rig.daemon(&[("api.github.com", port)]), &for_gh(&rig, theirs))?;
        for (argv, want) in GH_CALLS {
            let ran = inside.run(&rig.root.join("repo"), argv);
            assert!(ran.0 && ran.1.trim() == want, "{argv:?}: {ran:?}");
        }
        inside.sees_no_login_of_ours(&[GIT_TOKEN]);
        inside.reads_its_ca_and_cant_change_it();
        only_the_real_token_was_sent(&seen);
        assert_eq!(*theirs_saw.lock().unwrap(), Vec::<String>::new());
        inside.daemon.close();
        Ok(())
    }

    const CODEX: &str = "#!/bin/sh
token=$(sed -n 's/.*\"access_token\": \"\\([^\"]*\\)\".*/\\1/p' \"$CODEX_HOME/auth.json\")
exec curl -sS --max-time 20 --cacert \"$CODEX_CA_CERTIFICATE\" -H \"Authorization: Bearer $token\" \\
  https://chatgpt.com/backend-api/codex/models
";

    #[test_utils::host_test]
    fn a_codex_shaped_request_inside_the_os_sandbox_uses_a_login_it_cant_read() -> Result<(), String> {
        if !Command::new("curl").arg("--version").output().is_ok_and(|out| out.status.success()) {
            return Err("curl isn't installed".into());
        }
        let mut rig = Rig::out_of_temp("codex-inside", &["web"]);
        let login = crate::commands::run::claims::tests::chatgpt_logged_in(&rig.data);
        let store = Store::in_data(&rig.data);
        let Some(Record::OAuth(mut token)) = store.get("chatgpt").unwrap() else { panic!("no login was stored") };
        token.expires_at = Some(Instance::now() + 3600);
        store.put("chatgpt", &Record::OAuth(token)).unwrap();
        let repo = rig.root.join("repo");
        rig.git_ok(&rig.base(&[]), &repo, &["init", "-q"]);
        std::fs::create_dir(repo.join("bin")).unwrap();
        std::fs::write(repo.join("codex.sh"), CODEX).unwrap();
        let installed = Command::new("install").args(["-m", "755", "codex.sh", "bin/codex"]).current_dir(&repo).status().unwrap();
        assert!(installed.success());
        let path = format!("{}:{}", repo.join("bin").display(), std::env::var("PATH").unwrap());
        let base = rig.base(&[("PATH", &path)]);
        rig.tools = Tools { gh: None, ..Tools::installed(&base, &repo) };
        assert_eq!(rig.tools.codex, Some(repo.join("bin/codex")));

        let (port, seen) = upstream_server(|_, _| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi".to_vec());
        let inside = Inside::with(&rig, rig.daemon(&[("chatgpt.com", port)]), &base)?;
        let ran = inside.run(&repo, &["codex"]);
        assert!(ran.0 && ran.1 == "hi", "{ran:?}");
        inside.sees_no_login_of_ours(&["rt_REAL"]);
        let auth = inside.sh("/bin/cat \"$CODEX_HOME/auth.json\"").1;
        assert!(auth.contains("dsbx_chatgpt_") && !auth.contains("rt_REAL") && !auth.contains(&login.access), "{auth}");
        assert_eq!(authorizations(&seen), BTreeSet::from([format!("Bearer {}", login.access)]));
        inside.daemon.close();
        Ok(())
    }

    #[test]
    fn git_end_to_end_uses_ours_in_the_fenced_repo_only() {
        let rig = Rig::new("git-e2e", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let base = rig.base(&[]);
        let (upstream, bare) = rig.upstream_repo(&base);
        let (theirs, theirs_saw) = recording_proxy();
        let gitconfig = format!(
            "[http]\n\tproxy = http://127.0.0.1:{theirs}\n\
             [credential]\n\thelper = \"!f() {{ echo asked >>\\\"$HOME/asked\\\"; cat >>\\\"$HOME/asked\\\"; }}; f\"\n"
        );
        std::fs::write(rig.root.join("home/.gitconfig"), gitconfig).unwrap();

        let (port, seen) = upstream_server(move |head, body| http_backend(&upstream, GIT_TOKEN, head, body));
        let (api, _) = upstream_server(|_, _| b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec());
        let daemon = rig.daemon(&[("github.com", port), ("api.github.com", api)]);
        let env = rig.exec("web", &base, || daemon.listen()).unwrap();

        rig.git_ok(&env, &rig.root, &["clone", "-q", APP, "clone"]);
        let clone = rig.root.join("clone");
        rig.git_ok(&env, &clone, &["remote", "set-url", "origin", "git@github.com:allowed-org/app.git"]);
        rig.git_ok(&env, &clone, &["commit", "-q", "--allow-empty", "-m", "second"]);
        rig.git_ok(&env, &clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
        rig.git_ok(&env, &clone, &["fetch", "-q", "origin"]);
        assert_eq!(rig.git_ok(&base, &bare, &["log", "-1", "--format=%s", "refs/heads/feature"]).trim(), "second");
        let real = format!("Basic {}", String::from_utf8(basic_auth(b"x-access-token", GIT_TOKEN.as_bytes())).unwrap());
        assert_eq!(authorizations(&seen), BTreeSet::from([real]));
        assert_eq!(*theirs_saw.lock().unwrap(), Vec::<String>::new());
        assert!(!rig.root.join("home/asked").exists(), "neither login nor proxy password reaches the user's helper");

        let before = seen.lock().unwrap().len();
        for other in ["https://github.com/allowed-org/app2.git", "https://github.com/other/lib"] {
            assert!(!rig.git(&env, &rig.root, &["ls-remote", other]).0);
            let heads = std::mem::take(&mut *theirs_saw.lock().unwrap());
            assert!(!heads.is_empty() && heads.iter().all(|h| h.starts_with("CONNECT github.com:443 ")), "{other}: {heads:?}");
            assert!(heads.iter().all(|h| !h.to_ascii_lowercase().contains("proxy-authorization")), "{heads:?}");
        }
        assert_eq!(seen.lock().unwrap().len(), before);

        State::update_at(&rig.state(), |s| {
            let secret = &mut s.instances.get_mut("web").unwrap().intercept.as_mut().unwrap().secret;
            *secret = Some("another".into());
            Ok(())
        })
        .unwrap();
        let (ok, out) = rig.git(&env, &rig.root, &["ls-remote", APP]);
        assert!(!ok && out.contains("407"), "{out}");
        assert_eq!(seen.lock().unwrap().len(), before);
        daemon.close();
    }

    #[test_utils::host_test]
    fn git_inside_the_os_sandbox_uses_a_login_it_cant_read() -> Result<(), String> {
        let rig = Rig::out_of_temp("git-inside", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let base = rig.base(&[]);
        let (upstream, bare) = rig.upstream_repo(&base);
        let (theirs, theirs_saw) = recording_proxy();
        std::fs::write(rig.root.join("home/.gitconfig"), format!("[http]\n\tproxy = http://127.0.0.1:{theirs}\n")).unwrap();
        let (port, seen) = upstream_server(move |head, body| http_backend(&upstream, GIT_TOKEN, head, body));
        let (api, _) = upstream_server(|_, _| not_found());
        let inside = Inside::new(&rig, rig.daemon(&[("github.com", port), ("api.github.com", api)]))?;

        let repo = rig.root.join("repo");
        inside.git_ok(&repo, &["clone", "-q", APP, "clone"]);
        let clone = repo.join("clone");
        inside.git_ok(&clone, &["remote", "set-url", "origin", "git@github.com:allowed-org/app.git"]);
        inside.git_ok(&clone, &["commit", "-q", "--allow-empty", "-m", "second"]);
        inside.git_ok(&clone, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
        assert_eq!(rig.git_ok(&base, &bare, &["log", "-1", "--format=%s", "refs/heads/feature"]).trim(), "second");

        inside.sees_no_login_of_ours(&[GIT_TOKEN]);
        inside.reads_its_ca_and_cant_change_it();
        inside.git_ok(&clone, &["fetch", "-q", "origin", "feature"]);
        let real = format!("Basic {}", String::from_utf8(basic_auth(b"x-access-token", GIT_TOKEN.as_bytes())).unwrap());
        assert_eq!(authorizations(&seen), BTreeSet::from([real]));
        assert_eq!(*theirs_saw.lock().unwrap(), Vec::<String>::new());

        let before = seen.lock().unwrap().len();
        let other = inside.run(&repo, &["git", "ls-remote", "https://github.com/allowed-org/app2.git"]);
        let heads = std::mem::take(&mut *theirs_saw.lock().unwrap());
        assert!(!other.0 && !heads.is_empty() && heads.iter().all(|h| h.starts_with("CONNECT github.com:443 ")), "{other:?} {heads:?}");
        assert!(heads.iter().all(|h| !h.to_ascii_lowercase().contains("proxy-authorization")), "{heads:?}");
        assert_eq!(seen.lock().unwrap().len(), before);
        inside.daemon.close();
        Ok(())
    }

    #[test_utils::host_test]
    fn a_claude_shaped_request_inside_the_os_sandbox_uses_a_login_it_cant_read() -> Result<(), String> {
        if !Command::new("curl").arg("--version").output().is_ok_and(|out| out.status.success()) {
            return Err("curl isn't installed".into());
        }
        let rig = Rig::out_of_temp("claude-inside", &["web"]);
        rig.login("claude", CLAUDE, CLAUDE_TOKEN, |_| {});
        rig.git_ok(&rig.base(&[]), &rig.root.join("repo"), &["init", "-q"]);
        let (port, seen) = upstream_server(|_, _| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi".to_vec());
        let inside = Inside::new(&rig, rig.daemon(&[("api.anthropic.com", port)]))?;

        let request = "curl -sS --max-time 20 --cacert \"$NODE_EXTRA_CA_CERTS\" -H \"Authorization: Bearer $CLAUDE_CODE_OAUTH_TOKEN\" \
                       https://api.anthropic.com/v1/models";
        let ran = inside.sh(request);
        assert!(ran.0 && ran.1 == "hi", "{ran:?}");
        inside.sees_no_login_of_ours(&[CLAUDE_TOKEN]);
        inside.reads_its_ca_and_cant_change_it();
        let ran = inside.sh(request);
        assert!(ran.0 && ran.1 == "hi", "{ran:?}");
        assert_eq!(authorizations(&seen), BTreeSet::from([format!("Bearer {CLAUDE_TOKEN}")]));
        assert_eq!(seen.lock().unwrap().len(), 2);

        let seeded = inside.sh("/bin/cat \"$CLAUDE_CONFIG_DIR/.claude.json\"");
        assert!(seeded.0 && seeded.1.contains("hasCompletedOnboarding"), "{seeded:?}");
        inside.daemon.close();
        Ok(())
    }

    fn not_found() -> Vec<u8> {
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    }

    type Objects = Arc<Mutex<BTreeMap<String, Vec<u8>>>>;

    fn lfs_batch(objects: &Objects, head: &str, body: &[u8]) -> Vec<u8> {
        let real = format!("Basic {}", String::from_utf8(basic_auth(b"x-access-token", GIT_TOKEN.as_bytes())).unwrap());
        let sent = head.lines().filter_map(|l| l.split_once(": ")).find(|(n, _)| n.eq_ignore_ascii_case("authorization"));
        if sent.is_none_or(|(_, v)| v != real) {
            return b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"mock\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        }
        if !head.starts_with("POST /allowed-org/app.git/info/lfs/objects/batch ") {
            return not_found();
        }
        let asked: serde_json::Value = serde_json::from_slice(body).unwrap();
        let operation = asked["operation"].as_str().unwrap();
        let stored = objects.lock().unwrap();
        let answer = |o: &serde_json::Value| {
            let oid = o["oid"].as_str().unwrap();
            let action = serde_json::json!({ "href": format!("https://storage.test/{oid}"), "header": { "X-Sig": "sig" }, "expires_in": 600 });
            match stored.contains_key(oid) == (operation == "download") {
                true => serde_json::json!({ "oid": oid, "size": o["size"], "actions": { operation: action } }),
                false => serde_json::json!({ "oid": oid, "size": o["size"] }),
            }
        };
        let objects: Vec<serde_json::Value> = asked["objects"].as_array().unwrap().iter().map(answer).collect();
        let body = serde_json::json!({ "transfer": "basic", "objects": objects }).to_string();
        let kind = "Content-Type: application/vnd.git-lfs+json";
        format!("HTTP/1.1 200 OK\r\n{kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).into_bytes()
    }

    fn lfs_storage(objects: &Objects, head: &str, body: &[u8]) -> Vec<u8> {
        let mut line = head.split(' ');
        let (method, oid) = (line.next().unwrap(), line.next().unwrap().trim_start_matches('/').to_string());
        let mut objects = objects.lock().unwrap();
        if method == "PUT" {
            objects.insert(oid, body.to_vec());
            return b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec();
        }
        let Some(object) = objects.get(&oid) else { return not_found() };
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", object.len());
        [head.as_bytes(), object].concat()
    }

    #[test_utils::host_test]
    fn git_lfs_end_to_end_in_the_fenced_repo() -> Result<(), String> {
        if !Command::new("git-lfs").arg("version").output().is_ok_and(|out| out.status.success()) {
            return Err("git-lfs isn't installed".into());
        }
        let rig = Rig::new("git-lfs-e2e", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let base = rig.base(&[]);
        let (upstream, _) = rig.upstream_repo(&base);
        let objects: Objects = Arc::default();
        let (batches, stored) = (objects.clone(), objects.clone());
        let (port, seen) = upstream_server(move |head, body| match head.lines().next().unwrap().contains("/info/lfs/") {
            true => lfs_batch(&batches, head, body),
            false => http_backend(&upstream, GIT_TOKEN, head, body),
        });
        let (storage, storage_seen) = upstream_server(move |head, body| lfs_storage(&stored, head, body));
        let (api, _) = upstream_server(|_, _| not_found());
        let daemon = rig.daemon(&[("github.com", port), ("storage.test", storage), ("api.github.com", api)]);
        let env = rig.exec("web", &base, || daemon.listen()).unwrap();

        rig.git_ok(&env, &rig.root, &["lfs", "install", "--skip-repo"]);
        rig.git_ok(&env, &rig.root, &["clone", "-q", APP, "one"]);
        let one = rig.root.join("one");
        rig.git_ok(&env, &one, &["lfs", "install", "--local"]);
        rig.git_ok(&env, &one, &["remote", "set-url", "origin", "git@github.com:allowed-org/app.git"]);
        let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();
        std::fs::write(one.join(".gitattributes"), "*.bin filter=lfs diff=lfs merge=lfs -text\n").unwrap();
        std::fs::write(one.join("big.bin"), &content).unwrap();
        rig.git_ok(&env, &one, &["add", "."]);
        rig.git_ok(&env, &one, &["commit", "-q", "-m", "an object"]);
        assert!(rig.git_ok(&env, &one, &["show", "HEAD:big.bin"]).starts_with("version https://git-lfs"), "a pointer is what git holds");
        rig.git_ok(&env, &one, &["push", "-q", "origin", "HEAD:refs/heads/feature"]);
        assert_eq!(objects.lock().unwrap().values().collect::<Vec<_>>(), [&content], "uploaded by the push");

        rig.git_ok(&env, &rig.root, &["clone", "-q", "-b", "feature", APP, "two"]);
        assert!(std::fs::read(rig.root.join("two/big.bin")).unwrap() == content, "downloaded by the clone");
        let real = format!("Basic {}", String::from_utf8(basic_auth(b"x-access-token", GIT_TOKEN.as_bytes())).unwrap());
        assert_eq!(authorizations(&seen), BTreeSet::from([real]));
        let transfers = storage_seen.lock().unwrap();
        assert_eq!(transfers.iter().map(|(head, _)| head.split(' ').next().unwrap()).collect::<Vec<_>>(), ["PUT", "GET"]);
        assert!(transfers.iter().all(|(head, _)| head.to_ascii_lowercase().contains("x-sig: sig")), "{transfers:?}");
        daemon.close();
        Ok(())
    }

    #[test]
    fn a_claude_shaped_request_gets_the_real_token_and_other_hosts_the_users_way_out() {
        let rig = Rig::new("claude-e2e", &["web", "api"]);
        rig.logins();
        let (port, seen) = upstream_server(|_, _| b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi".to_vec());
        let daemon = rig.daemon(&[("api.anthropic.com", port)]);
        let (theirs, theirs_saw) = recording_proxy();
        let base = rig.base(&[("HTTPS_PROXY", &format!("http://me:pw@127.0.0.1:{theirs}")), ("NO_PROXY", "api.anthropic.com")]);
        let env = rig.exec("web", &base, || daemon.listen()).unwrap();
        let api = rig.exec("api", &base, || daemon.listen()).unwrap();
        let request = |env: &BTreeMap<String, String>, phantom: &str| {
            let head = format!("GET /v1/models HTTP/1.1\r\nHost: api.anthropic.com\r\nAuthorization: Bearer {phantom}\r\nConnection: close\r\n\r\n");
            https(&env["HTTPS_PROXY"], &env[NODE_CA], "api.anthropic.com", &head)
        };

        let answer = request(&env, &env[logins::CLAUDE_TOKEN]);
        assert!(answer.starts_with("HTTP/1.1 200 ") && answer.ends_with("hi"), "{answer}");
        assert_eq!(authorizations(&seen), BTreeSet::from([format!("Bearer {CLAUDE_TOKEN}")]));
        let answer = request(&api, &env[logins::CLAUDE_TOKEN]);
        assert!(!answer.starts_with("HTTP/1.1 200 "), "one instance's phantom on another's password: {answer}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        for direct in ["github.com", "api.github.com"] {
            let (_, answer) = connect(&env["HTTPS_PROXY"], direct);
            assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
            let heads = std::mem::take(&mut *theirs_saw.lock().unwrap());
            assert!(heads.len() == 1 && heads[0].starts_with(&format!("CONNECT {direct}:443 ")), "{heads:?}");
            assert!(heads[0].contains(&format!("Basic {}", String::from_utf8(base64(b"me:pw")).unwrap())), "{heads:?}");
        }
        let log = std::fs::read_to_string(rig.data.join("access.log")).unwrap_or_default();
        for secret in [CLAUDE_TOKEN, &env[logins::CLAUDE_TOKEN], &rig.instance("web").intercept.unwrap().secret.unwrap()] {
            assert!(!log.contains(secret), "{log}");
        }
        daemon.close();
    }

    #[test]
    fn a_connection_proves_its_instance_or_gets_nothing() {
        let rig = Rig::new("prove", &["web", "api"]);
        rig.logins();
        let daemon = rig.daemon(&[]);
        let base = rig.base(&[]);
        let web = rig.exec("web", &base, || daemon.listen()).unwrap();
        let api = rig.exec("api", &base, || daemon.listen()).unwrap();
        let (port, auth) = proxy_of(&web["HTTPS_PROXY"]);
        let connect_line = "CONNECT github.com:443 HTTP/1.1\r\n";
        let secret_of = |env: &BTreeMap<String, String>| env["HTTPS_PROXY"].rsplit_once('@').unwrap().0.rsplit_once(':').unwrap().1.to_string();
        let crossed = proxy_of(&logins::Route::Tools.proxy_url("web-id", &secret_of(&api), port)).1;

        let mut conn = dial(port);
        for wrong in ["", "Proxy-Authorization: Basic bm8=\r\n", "Proxy-Authorization: Bearer x\r\n", &crossed] {
            let answer = ask(&mut conn, &format!("{connect_line}{wrong}\r\n"));
            assert!(answer.starts_with("HTTP/1.1 407 "), "{wrong}: {answer}");
            assert!(answer.contains("Proxy-Authenticate: Basic realm=\"devsandbox\"\r\n"), "{answer}");
        }
        let mut conn = dial(port);
        ask(&mut conn, &format!("{connect_line}\r\n"));
        let (_, git_auth) = proxy_of(&git_proxy(&web));
        let answer = ask(&mut conn, &format!("{connect_line}{git_auth}\r\n"));
        assert!(answer.starts_with("HTTP/1.1 200 "), "the same connection, asked again: {answer}");

        let once = |head: String| ask(&mut dial(port), &head);
        assert!(once(format!("{connect_line}{auth}{auth}\r\n")).starts_with("HTTP/1.1 407 "), "one password, not two");
        assert!(once("GET http://example.test/ HTTP/1.1\r\nHost: example.test\r\n\r\n".into()).starts_with("HTTP/1.1 407 "));
        assert!(once(format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")).starts_with("HTTP/1.1 403 "));
        assert!(once(format!("GET /0123456789 HTTP/1.1\r\n{auth}\r\n")).starts_with("HTTP/1.1 403 "), "no such transfer");
        assert!(once("nonsense\r\n\r\n".into()).starts_with("HTTP/1.1 400 "));

        State::update_at(&rig.state(), |s| {
            let inst = s.instances.remove("web").unwrap();
            s.instances.insert("renamed".into(), inst);
            Ok(())
        })
        .unwrap();
        assert!(once(format!("{connect_line}{git_auth}\r\n")).starts_with("HTTP/1.1 200 "), "a rename keeps the open shells");
        State::update_at(&rig.state(), |s| {
            s.instances.remove("renamed");
            Ok(())
        })
        .unwrap();
        assert!(once(format!("{connect_line}{git_auth}\r\n")).starts_with("HTTP/1.1 407 "), "gone with the instance");
        daemon.close();
    }

    #[test]
    fn an_lfs_transfer_is_served_on_the_same_port_by_its_handle_alone() {
        let rig = Rig::new("lfs", &["web"]);
        rig.login("github", GITHUB, GIT_TOKEN, |_| {});
        let (api, _) = upstream_server(|_, _| {
            let action = serde_json::json!({ "href": "https://storage.test/obj", "header": { "X-Sig": "sig" }, "expires_in": 600 });
            let body = serde_json::json!({ "transfer": "basic", "objects": [{ "oid": "a", "size": 5, "actions": { "download": action } }] }).to_string();
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
        });
        let (storage, storage_seen) = upstream_server(|_, _| b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nbytes".to_vec());
        let daemon = rig.daemon(&[("github.com", api), ("storage.test", storage)]);
        let env = rig.exec("web", &rig.base(&[]), || daemon.listen()).unwrap();
        let inst = rig.instance("web");
        let basic = String::from_utf8(basic_auth(b"x-access-token", inst.claims[0].phantom.as_bytes())).unwrap();
        let body = r#"{"operation":"download","transfers":["basic"],"objects":[{"oid":"a","size":5}]}"#;
        let request = format!(
            "POST /allowed-org/app.git/info/lfs/objects/batch HTTP/1.1\r\nHost: github.com\r\nAuthorization: Basic {basic}\r\n\
             Content-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let answer = https(&git_proxy(&env), &inst.intercept.unwrap().bundle, "github.com", &request);
        let port = daemon.listen().unwrap();
        let href = answer.split('"').find(|s| s.starts_with("http://127.0.0.1:")).unwrap_or_else(|| panic!("{answer}"));
        let handle = href.strip_prefix(&format!("http://127.0.0.1:{port}")).expect("the one port").to_string();
        let mut conn = dial(port);
        conn.write_all(format!("GET {handle} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
        let mut got = String::new();
        conn.read_to_string(&mut got).unwrap();
        assert!(got.starts_with("HTTP/1.1 200 ") && got.ends_with("bytes"), "{got}");
        assert!(storage_seen.lock().unwrap()[0].0.to_ascii_lowercase().contains("x-sig: sig"));
        daemon.close();
    }

    fn bind_once_no_forked_child_holds(port: u16) -> TcpListener {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
                Ok(listener) => return listener,
                Err(e) if std::time::Instant::now() > deadline => panic!("127.0.0.1:{port} is still held: {e}"),
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    }

    #[test]
    fn the_port_outlives_the_daemon_and_a_taken_one_is_replaced() {
        let rig = Rig::new("port", &["web"]);
        rig.logins();
        let first = rig.daemon(&[]);
        first.resume();
        assert_eq!(State::load_at(&rig.state()).unwrap().login_port, None, "nothing wired, nothing bound");
        assert_eq!(first.wired(), 0);
        let port = first.listen().unwrap();
        assert_eq!(first.listen().unwrap(), port);
        assert!(!instance::PORTS.contains(&port));
        rig.exec("web", &rig.base(&[]), || Ok(port)).unwrap();
        assert_eq!(first.wired(), 1);
        first.close();
        assert!(first.listen().is_err(), "a daemon that stops doesn't listen again");
        drop(bind_once_no_forked_child_holds(port));

        let second = rig.daemon(&[]);
        second.resume();
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok(), "back on the recorded port with no exec asking");
        second.close();

        let _squatter = bind_once_no_forked_child_holds(port);
        let third = rig.daemon(&[]);
        let other = third.listen().unwrap();
        assert_ne!(other, port);
        assert_eq!(State::load_at(&rig.state()).unwrap().login_port, Some(other));
        third.close();
    }
}
