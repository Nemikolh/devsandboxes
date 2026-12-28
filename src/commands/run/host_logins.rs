//! devsandbox's own logins in a host instance's `exec`
//! (docs/architecture/credentials/host.md): which are granted, asked of the
//! credential home at each `exec` so that a `devsandbox login` reaches the
//! next one; what the instance's record and the daemon need for them; and
//! the member CA's file. The env itself is `credentials::host_logins`'s.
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
use crate::credentials::host_logins::{self as logins, CLAUDE, ClaudeSide, GITHUB, GitSide, Logins, NODE_CA, Repos};
use crate::credentials::instance::{self, Intercept, NATIVE_WIRING, ProxyPort, Selected};
use crate::credentials::{claim::TokenKind, git, home, store::Store, tokens, trust};
use crate::state::{Instance, State};

pub(super) fn env(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str) -> Vec<(String, String)> {
    let wired = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
        .and_then(|data| wire(&data, key, info, base, crate::serve::client::login_port));
    match wired {
        Ok(wired) => {
            if let Some(pem) = &wired.reissued {
                super::claims::reinstall_running(key, pem);
            }
            if let Some(note) = no_login(key, info, base, program, &wired.absent) {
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
}

fn no_login(key: &str, info: &Instance, base: &BTreeMap<String, String>, program: &str, absent: &[&str]) -> Option<String> {
    if info.os_sandbox.off {
        return None;
    }
    let program = Path::new(program).file_name()?.to_str()?;
    let off = |kind: &str, access: &BTreeMap<String, Access>| access.get(kind).and_then(|a| a.enabled) == Some(false);
    if program == "claude" && absent.contains(&CLAUDE) {
        let logged_in = base.get("CLAUDE_CONFIG_DIR").is_some_and(|dir| Path::new(dir).join(".credentials.json").exists());
        if logged_in || logins::keeps_own_claude(base).is_some() || off(CLAUDE, &access(info).unwrap_or_default()) {
            return None;
        }
        return Some(format!(
            "Claude Code has no login in the sandbox of `{key}`, which can't reach yours: `devsandbox login {CLAUDE}` gives it one"
        ));
    }
    if ["git", "sh", "bash", "zsh", "fish"].contains(&program) && absent.contains(&GITHUB) {
        let access = access(info).ok()?;
        let fence = crate::broker::policy::fence_of(info, access.get(GITHUB).unwrap_or(&Access::default()));
        return (!fence.is_empty() && !off(GITHUB, &access)).then(|| {
            format!(
                "git has no `{GITHUB}` login in the sandbox of `{key}`, which can't reach yours: `devsandbox login {GITHUB}` gives \
                 it one (`access.{GITHUB}.enabled = false` drops this note)"
            )
        });
    }
    None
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
    port: impl FnOnce() -> Result<u16>,
) -> Result<Wired> {
    let state = data.join("state.toml");
    let creds = home::load(&home::path(data))?;
    if !creds.values().any(|e| [GITHUB, CLAUDE].contains(&e.kind.as_str())) {
        if !info.claims.is_empty() {
            record(&state, key, info, &[], None)?;
        }
        return Ok(Wired { absent: vec![CLAUDE, GITHUB], ..Wired::default() });
    }
    let access = access(info)?;
    let (mut granted, mut absent) = (Vec::new(), Vec::new());
    for kind in [CLAUDE, GITHUB] {
        match grant(data, &creds, kind, access.get(kind), info.profile.as_deref()) {
            Ok(Grant::Claim(claim)) => granted.push(Selected::of(NATIVE_WIRING, *claim)),
            Ok(Grant::None) => absent.push(kind),
            Ok(Grant::Unapproved(why)) => crate::note!("{}", without(key, info, kind, &why)),
            Err(e) => crate::warning!("`{key}` runs without devsandbox's `{kind}` login: {e:#}"),
        }
    }

    let claude = here(&granted, CLAUDE, |why| format!("`{key}` keeps your own `{CLAUDE}` login: {why}"), || logins::keeps_own_claude(base));
    let fence = crate::broker::policy::fence_of(info, access.get(GITHUB).unwrap_or(&Access::default()));
    let git = !fence.is_empty() && here(&granted, GITHUB, |why| without(key, info, GITHUB, why), || logins::keeps_own_git(base, claude));
    granted.retain(|s| {
        let kind = s.claim.kind.as_str();
        (kind == CLAUDE && claude) || (kind == GITHUB && git) || info.claims.iter().any(|c| c.kind == kind)
    });
    if !claude && !git {
        if granted.len() != info.claims.len() {
            record(&state, key, info, &granted, None)?;
        }
        return Ok(Wired { absent, ..Wired::default() });
    }

    let port = port()?;
    let claude_hosts = hosts_of(&granted, CLAUDE);
    let mut ca = MemberCa::load_or_create(data)?;
    let bound = claude_hosts.iter().cloned().chain((!hosts_of(&granted, GITHUB).is_empty()).then(|| git::GITHUB.to_string()));
    let grew = ca.ensure_hosts(&bound.collect())?;
    let pem = ca.cert_pem().context("the member CA has no certificate")?;
    let files = CaFiles::of(data, &info.instance_id);
    write_if_changed(&files.member, pem)?;
    let proxy_env = logins::proxy_env(base);
    let listening = Listening { port, proxy_env: &proxy_env, bundle: &files.member, fingerprint: trust::fingerprint(pem) };
    let recorded = record(&state, key, info, &granted, Some(&listening))?;

    let phantom = |kind: &str| -> Result<String> {
        let claim = recorded.claims.iter().find(|c| c.kind == kind);
        Ok(claim.with_context(|| format!("no `{kind}` claim was recorded"))?.phantom.clone())
    };
    let shown = |path: &Path| path.to_str().map(str::to_string).with_context(|| format!("`{}` isn't UTF-8", path.display()));
    let git = match git {
        true => Some(GitSide {
            repos: Repos::fenced(&fence, recorded.remotes.iter()),
            phantom: phantom(GITHUB)?,
            ca: shown(&files.member)?,
            lfs_ca: shown(&lfs_ca(&files, own_git_ca(&info.folder, base), pem)?)?,
        }),
        false => None,
    };
    let claude = match claude {
        true => Some(ClaudeSide {
            hosts: claude_hosts,
            phantom: phantom(CLAUDE)?,
            ca: shown(&node_ca(&files, base.get(NODE_CA).map(String::as_str), pem)?)?,
        }),
        false => None,
    };
    let env = Logins { instance_id: &info.instance_id, secret: &recorded.secret, port, proxy_env: &proxy_env, git, claude }.env(base)?;
    Ok(Wired { env, reissued: grew.then(|| pem.to_string()), absent })
}

fn access(info: &Instance) -> Result<BTreeMap<String, Access>> {
    let dir = info.config_dir.as_deref().context("the instance records no config dir")?;
    Ok(Config::load(dir)?.resolve_sandbox(&info.sandbox)?.properties.access.unwrap_or_default())
}

fn here(granted: &[Selected], kind: &str, said: impl FnOnce(&str) -> String, own: impl FnOnce() -> Option<String>) -> bool {
    if !granted.iter().any(|s| s.claim.kind == kind) {
        return false;
    }
    let Some(why) = own() else { return true };
    crate::note!("{} (`access.{kind}.enabled = false` drops this note)", said(&why));
    false
}

fn hosts_of(granted: &[Selected], kind: &str) -> Vec<String> {
    let claims = granted.iter().map(|s| &s.claim).filter(|c| c.kind == kind);
    claims.flat_map(|c| c.pinned.upstreams.iter().map(|u| u.host.clone())).collect()
}

enum Grant {
    None,
    Unapproved(String),
    Claim(Box<crate::credentials::claim::Claim>),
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
        _ => logins::claude_claim()?,
    };
    let wanted = access.and_then(|a| a.as_.as_deref()).map(TokenKind::parse).transpose()?;
    tokens::pick(claim.pinned.tokens.as_ref(), &tokens::offered(&entry.as_)?, wanted, kind, name)?;
    if kind == CLAUDE && entry.approved_claim(&claim.version()).is_none() {
        home::update(&home::path(data), |h| home::record_builtin(h, name, &claim.canonical()))?;
    }
    Ok(Grant::Claim(Box::new(claim)))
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

fn record(state: &Path, key: &str, info: &Instance, granted: &[Selected], at: Option<&Listening>) -> Result<Recorded> {
    State::update_at(state, |s| {
        let remotes = super::remotes::instance_folders(info).filter_map(|f| s.folder_remotes.get(&super::remotes::folder_key(f)));
        let remotes = remotes.cloned().collect();
        let fresh = s.instances.values_mut().find(|i| i.instance_id == info.instance_id);
        let inst = fresh.with_context(|| format!("instance `{key}` is gone"))?;
        let claims = instance::plan(granted, &inst.claims, None, None, None, &[], instance::mint_phantom)?.claims;
        if inst.incarnation.is_none() && !claims.is_empty() {
            inst.incarnation = Some(instance::mint_incarnation()?);
        }
        inst.claims = claims;
        let hosts = hosts_of(granted, CLAUDE);
        let github = granted.iter().find(|s| s.claim.kind == GITHUB);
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
    member: PathBuf,
    node: PathBuf,
    lfs: PathBuf,
}

impl CaFiles {
    fn of(data: &Path, instance_id: &str) -> CaFiles {
        let dir = super::os_sandbox::own_dir(data, instance_id).join("ca");
        CaFiles { member: dir.join("member.pem"), node: dir.join("node.pem"), lfs: dir.join("lfs.pem") }
    }
}

fn node_ca(files: &CaFiles, own: Option<&str>, member: &str) -> Result<PathBuf> {
    let Some(own) = own.filter(|p| !p.is_empty()).and_then(|p| std::fs::read_to_string(p).ok()) else {
        return Ok(files.member.clone());
    };
    write_if_changed(&files.node, &format!("{}\n{member}", own.trim_end()))?;
    Ok(files.node.clone())
}

fn own_git_ca(folder: &Path, base: &BTreeMap<String, String>) -> Option<String> {
    let mut cmd = super::git::host_git(folder).ok()?;
    cmd.envs(base.iter().filter(|(k, _)| ["HOME", "XDG_CONFIG_HOME"].contains(&k.as_str()) || k.starts_with("GIT_CONFIG")));
    let url = format!("https://{}/", git::GITHUB);
    let out = cmd.args(["config", "--type=path", "--get-urlmatch", "http.sslCAInfo", &url]).stderr(std::process::Stdio::null()).output().ok()?;
    let path = String::from_utf8(out.stdout).ok()?;
    std::fs::read_to_string(folder.join(path.trim_end_matches('\n'))).ok()
}

fn lfs_ca(files: &CaFiles, own: Option<String>, member: &str) -> Result<PathBuf> {
    let own = own.map(|pem| format!("{}\n", pem.trim_end())).unwrap_or_default();
    write_if_changed(&files.lfs, &format!("{}{own}{member}", trust::host_roots()))?;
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
    use super::super::tests::http_backend;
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
            let rig = Rig { data: root.join("data/devsandbox"), root };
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
            let wired = wire(&self.data, key, &self.instance(key), base, port)?;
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
            lfs_ca(&files, None, ca.cert_pem().unwrap()).unwrap();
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
            let host = os_sandbox::Host::with_env(&rig.base(&[("XDG_DATA_HOME", rig.root.join("data").to_str().unwrap())]));
            host.ready().map_err(|e| format!("{e:#}"))?;
            Ok(Inside { rig, host, daemon })
        }

        #[track_caller]
        fn run(&self, dir: &Path, argv: &[&str]) -> (bool, String, String) {
            let info = self.rig.instance("web");
            let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
            let logins = |base: &BTreeMap<String, String>| wire(&self.rig.data, "web", &info, base, || self.daemon.listen()).unwrap().env;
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
        let both = [CLAUDE, GITHUB];
        let base = rig.base(&[]);
        let said = |info: &Instance, base: &BTreeMap<String, String>, program: &str, absent: &[&str]| no_login("web", info, base, program, absent);
        for (program, login) in [("claude", "`devsandbox login anthropic`"), ("/usr/bin/git", "`devsandbox login github`"), ("/bin/zsh", "`devsandbox login github`")] {
            let note = said(&info, &base, program, &both).unwrap();
            assert!(note.contains(login), "{program}: {note}");
        }
        assert_eq!(said(&info, &base, "cargo", &both), None);
        assert_eq!(said(&info, &base, "claude", &[GITHUB]), None, "it is wired");
        assert_eq!(said(&info, &rig.base(&[("ANTHROPIC_API_KEY", "k")]), "claude", &both), None);
        let logged_in = rig.root.join("home");
        std::fs::write(logged_in.join(".credentials.json"), "{}").unwrap();
        assert_eq!(said(&info, &rig.base(&[("CLAUDE_CONFIG_DIR", logged_in.to_str().unwrap())]), "claude", &both), None);
        rig.config("access.github.enabled = false\naccess.anthropic.enabled = false");
        assert_eq!((said(&info, &base, "git", &both), said(&info, &base, "claude", &both)), (None, None), "turned off");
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
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_err());

        let second = rig.daemon(&[]);
        second.resume();
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, port)).is_ok(), "back on the recorded port with no exec asking");
        second.close();

        let _squatter = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
        let third = rig.daemon(&[]);
        let other = third.listen().unwrap();
        assert_ne!(other, port);
        assert_eq!(State::load_at(&rig.state()).unwrap().login_port, Some(other));
        third.close();
    }
}
