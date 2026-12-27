//! The logins of an instance with no container, by env alone
//! (docs/architecture/credentials/host.md): what `exec` sets so that git, in
//! the instance's own repos, and Claude Code use the broker, and how a
//! process started in such a shell gets back the env that was there before.
//! Pure: `commands::run::host_logins` does the I/O, `serve::host_logins`
//! listens.
//!
//! Unlike a container's wiring ([`super::git`]), git's settings name single
//! repos: every other one keeps the user's keys and keychain. git matches
//! `http.<url>` and `credential.<url>` by whole path segments, but
//! `url.<base>.insteadOf` by plain prefix, so only a URL ending in `.git`
//! is rewritten: one without would catch `org/repo2` for `org/repo`.
//!
//! git hands a proxy password that worked to its credential helpers, so
//! the helpers of the proxy's own URL are cleared wherever a proxy of ours
//! is set.
//!
//! git-lfs takes the proxy by repo but `sslCAInfo` by host only, so it has
//! a key of its own, [`LFS_CA_KEY`]: git-lfs drops the query, git doesn't.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::claim::{self, Claim, Mode, Wiring};
use super::{builtin, fence, git, instance};
use crate::broker::redact::base64;
use crate::state::FolderRemotes;

pub const GITHUB: &str = "github";

pub const CLAUDE: &str = "anthropic";

pub const CLAUDE_TOKEN: &str = "CLAUDE_CODE_OAUTH_TOKEN";

pub const NODE_CA: &str = "NODE_EXTRA_CA_CERTS";

pub const SET_VAR: &str = "DEVSANDBOX_EXEC_SET";

pub const LFS_CA_KEY: &str = "http.https://github.com/?lfs.sslCAInfo";

const SECRET_LEN: usize = 40;

pub fn mint_secret() -> Result<String> {
    instance::random_base62(SECRET_LEN)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Tools,
    Git,
}

impl Route {
    pub const ALL: [Route; 2] = [Route::Tools, Route::Git];

    fn user_prefix(self) -> &'static str {
        match self {
            Route::Tools => "devsandbox-tools-",
            Route::Git => "devsandbox-git-",
        }
    }

    pub fn user(self, instance_id: &str) -> String {
        format!("{}{instance_id}", self.user_prefix())
    }

    pub fn authorization(self, instance_id: &str, secret: &str) -> String {
        let plain = format!("{}:{secret}", self.user(instance_id));
        String::from_utf8(base64(plain.as_bytes())).expect("base64 is ascii")
    }

    pub fn proxy_url(self, instance_id: &str, secret: &str, port: u16) -> String {
        format!("http://{}:{secret}@127.0.0.1:{port}", self.user(instance_id))
    }
}

pub fn is_our_proxy(url: &str) -> bool {
    let userinfo = url.strip_prefix("http://").filter(|rest| rest.contains("@127.0.0.1:"));
    userinfo.is_some_and(|u| Route::ALL.iter().any(|r| u.starts_with(r.user_prefix())))
}

pub fn github_claim(approved: &str) -> Result<Claim> {
    let (kind, pinned) = claim::from_canonical(approved)?;
    if kind != GITHUB || pinned.mode != Mode::Intercept || !pinned.upstreams.iter().any(|u| u.host == git::GITHUB) {
        bail!("its approved claim doesn't cover git on `{}`", git::GITHUB);
    }
    let wiring = Wiring { git: Some(claim::Git { hosts: vec![git::GITHUB.to_string()] }), ..Default::default() };
    Ok(Claim { kind, pinned, wiring })
}

pub fn claude_claim() -> Result<Claim> {
    builtin::by_kind(CLAUDE).cloned().context("this devsandbox ships no `anthropic` claim")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Repos {
    pub names: Vec<String>,
    pub ssh: Vec<(String, String)>,
}

impl Repos {
    pub fn fenced<'a>(fence: &BTreeSet<String>, records: impl IntoIterator<Item = &'a FolderRemotes>) -> Repos {
        let mut names = fence.clone();
        let mut ssh = BTreeSet::new();
        let urls = records.into_iter().flat_map(|r| &r.remotes).flat_map(|r| r.urls.iter().chain(&r.pushurls));
        for url in urls {
            let Some((name, _)) = spelled(url).filter(|(_, repo)| fence.contains(repo)) else { continue };
            if fence::parse(url).is_some_and(|r| r.scheme == fence::Scheme::Ssh) && url.ends_with(".git") {
                ssh.insert((url.clone(), name.clone()));
            }
            names.insert(name);
        }
        Repos { names: names.into_iter().collect(), ssh: ssh.into_iter().collect() }
    }
}

fn spelled(url: &str) -> Option<(String, String)> {
    let (owner, repo) = fence::github_parts(url, &mut |_| None)?;
    let (_, name) = fence::parse(url)?.path.trim_matches('/').split_once('/')?;
    Some((format!("{owner}/{}", name.strip_suffix(".git").unwrap_or(name)), repo))
}

fn helper(phantom: &str) -> Result<String> {
    if phantom.is_empty() || !phantom.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
        bail!("the `{GITHUB}` phantom isn't safe in a shell command");
    }
    Ok(format!(
        "!f() {{ cat >/dev/null; if test \"$1\" = get; then echo username=x-access-token; echo password={phantom}; fi; }}; f"
    ))
}

fn repo_entries(repos: &Repos, proxy: &str, ca: &str, phantom: &str) -> Result<Vec<(String, String)>> {
    let helper = helper(phantom)?;
    let mut out = Vec::new();
    let mut set = |k: String, v: &str| out.push((k, v.to_string()));
    for name in &repos.names {
        let plain = format!("https://{}/{name}", git::GITHUB);
        let dotted = format!("{plain}.git");
        for url in [&plain, &dotted] {
            set(format!("http.{url}.proxy"), proxy);
            set(format!("http.{url}.proxyAuthMethod"), "basic");
            set(format!("http.{url}.sslCAInfo"), ca);
            set(format!("credential.{url}.helper"), "");
            set(format!("credential.{url}.helper"), &helper);
            set(format!("credential.{url}.useHttpPath"), "true");
        }
        set(format!("url.{dotted}.insteadOf"), &dotted);
        set(format!("url.{dotted}.pushInsteadOf"), &dotted);
    }
    for (url, name) in &repos.ssh {
        set(format!("url.https://{}/{name}.git.insteadOf", git::GITHUB), url);
        let github_io = format!("{url}hub.io");
        set(format!("url.{github_io}.insteadOf"), &github_io);
    }
    Ok(out)
}

pub struct GitSide {
    pub repos: Repos,
    pub phantom: String,
    pub ca: String,
    pub lfs_ca: String,
}

pub struct ClaudeSide {
    pub hosts: Vec<String>,
    pub phantom: String,
    pub ca: String,
}

pub struct Logins<'a> {
    pub instance_id: &'a str,
    pub secret: &'a str,
    pub port: u16,
    pub proxy_env: &'a [(String, String)],
    pub git: Option<GitSide>,
    pub claude: Option<ClaudeSide>,
}

impl Logins<'_> {
    pub fn env(&self, base: &BTreeMap<String, String>) -> Result<Vec<(String, String)>> {
        if self.git.is_none() && self.claude.is_none() {
            return Ok(Vec::new());
        }
        let url = |route: Route| route.proxy_url(self.instance_id, self.secret, self.port);
        let mut entries = match &self.git {
            Some(g) => repo_entries(&g.repos, &url(Route::Git), &g.ca, &g.phantom)?,
            None => Vec::new(),
        };
        entries.extend(self.git.iter().map(|g| (LFS_CA_KEY.to_string(), g.lfs_ca.clone())));
        entries.push((format!("credential.http://127.0.0.1:{}.helper", self.port), String::new()));
        let mut vars = Vec::new();
        if let Some(c) = &self.claude {
            let mut bound = c.hosts.clone();
            bound.extend(self.git.iter().map(|_| git::GITHUB.to_string()));
            let (proxy, no_proxy) = (url(Route::Tools), instance::no_proxy(self.proxy_env, &bound, &[]));
            let set = [
                (CLAUDE_TOKEN, &c.phantom),
                ("HTTPS_PROXY", &proxy),
                ("https_proxy", &proxy),
                ("NO_PROXY", &no_proxy),
                ("no_proxy", &no_proxy),
                (NODE_CA, &c.ca),
            ];
            vars.extend(set.map(|(k, v)| (k.to_string(), v.clone())));
        }
        let was = |(k, v): &(String, String)| (k.clone(), Changed { was: base.get(k).cloned(), set: v.clone() });
        let record = Set { vars: vars.iter().map(was).collect(), git: entries.clone() };
        vars.extend(git::config_env(base, &entries));
        vars.push((SET_VAR.to_string(), serde_json::to_string(&record).context("cannot record the env `exec` sets")?));
        Ok(vars)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Set {
    vars: BTreeMap<String, Changed>,
    git: Vec<(String, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Changed {
    was: Option<String>,
    set: String,
}

pub fn without_ours(env: &BTreeMap<String, String>) -> Vec<(String, Option<String>)> {
    let Some(record) = env.get(SET_VAR) else { return Vec::new() };
    let mut out = vec![(SET_VAR.to_string(), None)];
    let Ok(set) = serde_json::from_str::<Set>(record) else { return out };
    out.extend(set.vars.into_iter().filter(|(k, c)| env.get(k) == Some(&c.set)).map(|(k, c)| (k, c.was)));
    let theirs: Vec<(String, String)> = git::env_entries(env).into_iter().filter(|e| !set.git.contains(e)).collect();
    out.extend(env.keys().filter(|k| git::is_config_var(k)).map(|k| (k.clone(), None)));
    if !theirs.is_empty() {
        let kept = git::config_env(std::iter::empty(), &theirs);
        out.extend(kept.into_iter().map(|(k, v)| (k, Some(v))));
    }
    out
}

pub fn drop_inherited() {
    let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))).collect();
    for (key, value) in without_ours(&env) {
        match value {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
}

pub fn proxy_env(base: &BTreeMap<String, String>) -> Vec<(String, String)> {
    instance::original_proxy_env(base.iter().filter(|(_, v)| !is_our_proxy(v)))
}

fn set_in<'a>(env: &BTreeMap<String, String>, names: &[&'a str]) -> Option<&'a str> {
    names.iter().copied().find(|n| env.get(*n).is_some_and(|v| !v.is_empty()))
}

pub fn keeps_own_claude(env: &BTreeMap<String, String>) -> Option<String> {
    let own = set_in(env, &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL"]);
    let token = || {
        let token = env.get(CLAUDE_TOKEN).filter(|t| !t.is_empty())?;
        (!instance::looks_like_phantom(token, &[], &[])).then_some(CLAUDE_TOKEN)
    };
    own.or_else(token).map(|var| format!("`{var}` is set"))
}

pub fn keeps_own_git(env: &BTreeMap<String, String>, proxied: bool) -> Option<String> {
    if let Some(var) = set_in(env, &["GIT_SSL_CAINFO", "GIT_SSL_CAPATH", "GIT_SSL_NO_VERIFY"]) {
        return Some(format!("`{var}` is set"));
    }
    let var = set_in(env, &["no_proxy", "NO_PROXY"])?;
    (!proxied && instance::exempted(&env[var], git::GITHUB)).then(|| format!("`{var}` keeps `{}` off any proxy", git::GITHUB))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::FolderRemote;

    const PHANTOM: &str = "dsbx_github_0123456789ABCDEFabcdefgh";
    const CLAUDE_PHANTOM: &str = "sk-ant-oat01-dsbx_0123456789ABCDEFabcdefgh";

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn remotes(urls: &[&str], push: &[&str]) -> FolderRemotes {
        let owned = |l: &[&str]| l.iter().map(|u| u.to_string()).collect();
        FolderRemotes { remotes: vec![FolderRemote { name: "origin".into(), urls: owned(urls), pushurls: owned(push) }], ..Default::default() }
    }

    fn fence(repos: &[&str]) -> BTreeSet<String> {
        repos.iter().map(|r| r.to_string()).collect()
    }

    fn git_side(repos: Repos) -> GitSide {
        GitSide { repos, phantom: PHANTOM.into(), ca: "/data/on-host/web/ca/member.pem".into(), lfs_ca: "/data/on-host/web/ca/lfs.pem".into() }
    }

    fn claude_side() -> ClaudeSide {
        ClaudeSide { hosts: vec!["api.anthropic.com".into()], phantom: CLAUDE_PHANTOM.into(), ca: "/data/on-host/web/ca/member.pem".into() }
    }

    fn env_of(id: &str, base: &BTreeMap<String, String>, git: Option<GitSide>, claude: Option<ClaudeSide>) -> BTreeMap<String, String> {
        let proxy_env = proxy_env(base);
        let logins = Logins { instance_id: id, secret: "s3cret", port: 40123, proxy_env: &proxy_env, git, claude };
        let mut env = base.clone();
        env.extend(logins.env(base).unwrap());
        env
    }

    fn app() -> Repos {
        Repos::fenced(&fence(&["org/app"]), &[remotes(&["git@github.com:Org/App.git"], &[])])
    }

    fn dropped(env: &BTreeMap<String, String>) -> BTreeMap<String, String> {
        let mut env = env.clone();
        for (k, v) in without_ours(&env) {
            match v {
                Some(v) => env.insert(k, v),
                None => env.remove(&k),
            };
        }
        env
    }

    #[test]
    fn the_two_routes_of_two_instances_never_share_a_user() {
        let url = Route::Git.proxy_url("web-2", "abc", 40123);
        assert_eq!(url, "http://devsandbox-git-web-2:abc@127.0.0.1:40123");
        assert_eq!(Route::Tools.authorization("web", "abc"), String::from_utf8(base64(b"devsandbox-tools-web:abc")).unwrap());
        assert_ne!(Route::Tools.user("git-web"), Route::Git.user("web"));
        assert!(is_our_proxy(&url) && is_our_proxy(&Route::Tools.proxy_url("x", "y", 1)));
        for other in ["http://127.0.0.1:40123", "http://me:pw@127.0.0.1:3128", "http://devsandbox-git-x:y@corp:1", ""] {
            assert!(!is_our_proxy(other), "{other}");
        }
        let (a, b) = (mint_secret().unwrap(), mint_secret().unwrap());
        assert!(a != b && a.len() == SECRET_LEN && a.bytes().all(|c| c.is_ascii_alphanumeric()), "nothing to escape in a URL");
    }

    #[test]
    fn only_fenced_repos_are_wired_as_their_remotes_spell_them() {
        let records = [
            remotes(&["git@github.com:Org/App.git", "https://gitlab.com/x/y.git"], &["https://github.com/org/app"]),
            remotes(&["ssh://git@github.com/Up/Lib", "git@github.com:else/where.git"], &[]),
        ];
        let got = Repos::fenced(&fence(&["org/app", "up/lib", "listed/only"]), &records);
        assert_eq!(got.names, ["Org/App", "Up/Lib", "listed/only", "org/app", "up/lib"]);
        assert_eq!(got.ssh, [("git@github.com:Org/App.git".to_string(), "Org/App".to_string())], "without `.git` it would catch `Lib2`");
        assert_eq!(Repos::fenced(&fence(&[]), &records), Repos::default());
    }

    #[test]
    fn every_git_setting_names_one_repo_and_the_phantom_is_shell_safe() {
        let entries = repo_entries(&app(), "http://p", "/ca.pem", PHANTOM).unwrap();
        for (key, _) in &entries {
            let key = key.to_ascii_lowercase();
            assert!(key.contains("github.com/org/app") || key.contains("github.com:org/app"), "{key}");
        }
        let of = |key: &str| entries.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_str()).collect::<Vec<_>>();
        for url in ["https://github.com/Org/App", "https://github.com/Org/App.git", "https://github.com/org/app", "https://github.com/org/app.git"] {
            assert_eq!(of(&format!("http.{url}.proxy")), ["http://p"]);
            assert_eq!(of(&format!("http.{url}.sslCAInfo")), ["/ca.pem"]);
            assert_eq!(of(&format!("credential.{url}.useHttpPath")), ["true"], "else git-lfs asks without the path");
            let helpers = of(&format!("credential.{url}.helper"));
            assert!(helpers.len() == 2 && helpers[0].is_empty() && helpers[1].contains(PHANTOM), "{helpers:?}");
        }
        assert_eq!(of("url.https://github.com/Org/App.git.insteadOf"), ["https://github.com/Org/App.git", "git@github.com:Org/App.git"]);
        assert!(of("url.https://github.com/Org/App.insteadOf").is_empty());
        for bad in ["", "a b", "a;b", "$(x)", "a'b"] {
            assert!(repo_entries(&app(), "http://p", "/ca.pem", bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn git_alone_sets_no_proxy_and_claude_alone_keeps_the_proxy_password_out_of_helpers() {
        let base = map(&[("PATH", "/bin")]);
        let git = env_of("web", &base, Some(git_side(app())), None);
        let extra: Vec<&String> = git.keys().filter(|k| !base.contains_key(*k) && !git::is_config_var(k)).collect();
        assert_eq!(extra, [SET_VAR]);
        assert!(git::env_entries(&git).contains(&(LFS_CA_KEY.to_string(), "/data/on-host/web/ca/lfs.pem".to_string())));
        assert_eq!(dropped(&git), base);
        let claude = env_of("web", &base, None, Some(claude_side()));
        assert_eq!(git::env_entries(&claude), [("credential.http://127.0.0.1:40123.helper".to_string(), String::new())]);
        assert_eq!((claude["HTTPS_PROXY"].as_str(), &claude["https_proxy"]), ("http://devsandbox-tools-web:s3cret@127.0.0.1:40123", &claude["HTTPS_PROXY"]));
        assert_eq!((claude["NO_PROXY"].as_str(), claude["no_proxy"].as_str()), ("localhost,127.0.0.1,::1", "localhost,127.0.0.1,::1"));
        assert_eq!((claude[CLAUDE_TOKEN].as_str(), claude[NODE_CA].as_str()), (CLAUDE_PHANTOM, "/data/on-host/web/ca/member.pem"));
        assert_eq!(env_of("web", &base, None, None), base);
    }

    #[test]
    fn a_nested_exec_starts_from_the_env_before_ours_even_across_instances() {
        let base = map(&[
            ("PATH", "/bin"),
            ("HTTPS_PROXY", "http://me:pw@corp:3128"),
            ("no_proxy", "github.com,intra"),
            (NODE_CA, "/mine.pem"),
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "user.name"),
            ("GIT_CONFIG_VALUE_0", "Me"),
        ]);
        let first = env_of("web", &base, Some(git_side(app())), Some(claude_side()));
        assert_eq!(first["no_proxy"], "localhost,127.0.0.1,::1,intra");
        assert_eq!(git::env_entries(&first)[0], ("user.name".to_string(), "Me".to_string()));
        assert_eq!(dropped(&first), base);

        let mut inside = first.clone();
        inside.insert("PATH".into(), "/other".into());
        inside.insert("HTTPS_PROXY".into(), "http://theirs:1".into());
        let entries = git::config_env(&first, &[("core.editor".to_string(), "vi".to_string())]);
        inside.extend(entries);
        let back = dropped(&inside);
        assert_eq!((back["PATH"].as_str(), back["HTTPS_PROXY"].as_str()), ("/other", "http://theirs:1"), "changed in the shell since");
        let kept = [("user.name".to_string(), "Me".to_string()), ("core.editor".to_string(), "vi".to_string())];
        assert_eq!(git::env_entries(&back), kept);

        let second = env_of("api", &dropped(&first), None, Some(claude_side()));
        assert_eq!(second["HTTPS_PROXY"], "http://devsandbox-tools-api:s3cret@127.0.0.1:40123");
        assert_eq!(git::env_entries(&second).len(), 2, "none of the first's");
        assert_eq!(dropped(&second), base);

        let lost = map(&[("HTTPS_PROXY", &first["HTTPS_PROXY"]), ("NO_PROXY", "x")]);
        assert_eq!(proxy_env(&lost), [("NO_PROXY".to_string(), "x".to_string())], "never through ourselves");
        assert_eq!(without_ours(&map(&[(SET_VAR, "{")])), [(SET_VAR.to_string(), None)]);
        assert!(without_ours(&base).is_empty());
    }

    #[test]
    fn the_users_own_settings_keep_their_logins() {
        for var in ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_BASE_URL", CLAUDE_TOKEN] {
            assert_eq!(keeps_own_claude(&map(&[(var, "x")])), Some(format!("`{var}` is set")));
            assert_eq!(keeps_own_claude(&map(&[(var, "")])), None);
        }
        assert_eq!(keeps_own_claude(&map(&[(CLAUDE_TOKEN, CLAUDE_PHANTOM)])), None, "one of ours");
        for var in ["GIT_SSL_CAINFO", "GIT_SSL_CAPATH", "GIT_SSL_NO_VERIFY"] {
            assert_eq!(keeps_own_git(&map(&[(var, "1")]), true), Some(format!("`{var}` is set")));
        }
        for (list, exempt) in [("intra", false), ("github.com", true), ("a, .github.com", true), ("*", true)] {
            assert_eq!(keeps_own_git(&map(&[("NO_PROXY", list)]), false).is_some(), exempt, "{list}");
            assert_eq!(keeps_own_git(&map(&[("NO_PROXY", list)]), true), None, "{list}: ours replaces it");
        }
    }

    #[test]
    fn a_github_claim_is_the_approved_one_with_our_wiring() {
        let approved = crate::credentials::home::tests::github();
        let claim = github_claim(&approved.canonical()).unwrap();
        assert_eq!(claim.version(), approved.version());
        assert_eq!(claim.wiring.git.unwrap().hosts, [git::GITHUB]);
        assert!(claim.wiring.phantom.env.is_empty() && claim.wiring.phantom.files.is_empty());
        assert!(github_claim(&crate::credentials::home::tests::sentry().canonical()).is_err());
        assert!(github_claim("{}").is_err());
        assert_eq!(claude_claim().unwrap().kind, CLAUDE);
    }

    fn isolated_git(home: &std::path::Path, env: &BTreeMap<String, String>) -> std::process::Command {
        let mut cmd = std::process::Command::new("git");
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(env)
            .current_dir(home);
        cmd
    }

    #[test]
    fn git_itself_uses_ours_for_the_fenced_repo_and_the_users_for_any_other() {
        use std::io::Write;
        let home = std::env::temp_dir().join(format!("dsv-host-logins-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join(".gitconfig"),
            "[credential]\n\thelper = \"!f() { cat >/dev/null; echo username=me; echo password=mine; }; f\"\n\
             [url \"git@github.com:\"]\n\tinsteadOf = https://github.com/\n",
        )
        .unwrap();
        let env = env_of("web", &map(&[]), Some(git_side(app())), None);
        let resolved = |url: &str| {
            let out = isolated_git(&home, &env).args(["ls-remote", "--get-url", url]).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        for (url, want) in [
            ("git@github.com:Org/App.git", "https://github.com/Org/App.git"),
            ("https://github.com/Org/App.git", "https://github.com/Org/App.git"),
            ("https://github.com/org/app.git", "https://github.com/org/app.git"),
            ("https://github.com/Org/App", "git@github.com:Org/App"),
            ("https://github.com/Org/App2.git", "git@github.com:Org/App2.git"),
            ("git@github.com:Org/App2.git", "git@github.com:Org/App2.git"),
            ("git@github.com:Org/App.github.io", "git@github.com:Org/App.github.io"),
        ] {
            assert_eq!(resolved(url), want, "{url}");
        }
        let ca = |url: &str| {
            let out = isolated_git(&home, &env).args(["config", "--get-urlmatch", "http.sslCAInfo", url]).output().unwrap();
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        for (url, want) in [
            ("https://github.com/Org/App.git", "/data/on-host/web/ca/member.pem"),
            ("https://github.com/org/app/info/refs", "/data/on-host/web/ca/member.pem"),
            ("https://github.com/Org/App2.git", ""),
            ("https://github.com/", ""),
            ("https://github.com", ""),
        ] {
            assert_eq!(ca(url), want, "git-lfs's bundle isn't git's: {url}");
        }
        let all = isolated_git(&home, &env).args(["config", "--get-all", LFS_CA_KEY]).output().unwrap();
        assert_eq!(String::from_utf8(all.stdout).unwrap(), "/data/on-host/web/ca/lfs.pem\n", "git accepts the key");
        let password = |url: &str| {
            let mut cmd = isolated_git(&home, &env);
            let mut child = cmd
                .args(["credential", "fill"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(format!("url={url}\n\n").as_bytes()).unwrap();
            let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
            out.lines().find_map(|l| l.strip_prefix("password=")).unwrap_or_default().to_string()
        };
        for ours in ["https://github.com/Org/App.git", "https://github.com/Org/App", "https://github.com/org/app.git/info/lfs"] {
            assert_eq!(password(ours), PHANTOM, "{ours}");
        }
        for theirs in ["https://github.com/Org/App2.git", "https://github.com/Org/App2", "https://github.com", "https://gitlab.com/Org/App.git"] {
            assert_eq!(password(theirs), "mine", "{theirs}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}
