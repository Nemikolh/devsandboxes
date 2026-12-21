//! Whether `run` adds devsandbox's native claims, and which kinds
//! (docs/architecture/instances/images-and-features.md, *Credential claims*;
//! the conditions and why: docs/architecture/credentials/decisions.md,
//! *Native claims*). Wiring one must never break the sandbox nor silently
//! replace what it sets, so a condition drops every native kind at once
//! (they share the intercept), and `access.<kind>.enabled` overrides per
//! kind only what the sandbox could live with. The decision is pure over
//! [`Input`]; the host reads behind it are injectable, and test builds
//! answer no helper so in-process runs never wire the test-only kind,
//! unless the test's thread sets [`WIRE_NATIVES`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::config::Access;
use crate::credentials::claim::{Claim, Mode};
use crate::credentials::instance::{self, Found, NATIVE_WIRING};

const DOCKER_PROXY_KEYS: [&str; 4] = ["httpProxy", "httpsProxy", "allProxy", "noProxy"];
const DOCKER_DEFAULT_HOST: &str = "unix:///var/run/docker.sock";
const PODMAN_PROXY_VARS: [&str; 8] =
    ["http_proxy", "https_proxy", "ftp_proxy", "no_proxy", "HTTP_PROXY", "HTTPS_PROXY", "FTP_PROXY", "NO_PROXY"];

pub(crate) struct Input<'a> {
    pub(crate) helper: bool,
    pub(crate) placed: bool,
    pub(crate) home: Option<String>,
    pub(crate) intercepted: bool,
    pub(crate) layers: Vec<(&'static str, Vec<(&'a str, &'a str)>)>,
    pub(crate) remote: Vec<&'a str>,
    pub(crate) injected: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skip {
    NoHelper,
    Placed,
    Home(String),
    Sets { layer: &'static str, var: String },
    Around(String),
    Injected(String),
}

impl Skip {
    fn hard(&self) -> bool {
        matches!(self, Skip::NoHelper | Skip::Placed | Skip::Home(_))
    }

    fn what(&self) -> String {
        match self {
            Skip::NoHelper => "native claims need a unix host and devsandbox's embedded helper".to_string(),
            Skip::Placed => format!("native claims on a placed instance: {}", crate::NOT_SUPPORTED_YET),
            Skip::Home(e) => format!("{e}, so its auth routes would be refused where the sandbox's own login works"),
            Skip::Sets { layer, var } => format!("{layer} sets `{var}`, which the wiring would replace"),
            Skip::Around(var) => format!("`remoteEnv` sets `{var}`, which goes around the wiring"),
            Skip::Injected(what) => format!("{what}, which the wiring would replace"),
        }
    }
}

pub(super) struct Sandbox<'a, 'f> {
    pub(super) placement: Option<&'f str>,
    pub(super) found: &'f Found,
    pub(super) cache_hosts: &'f [String],
    pub(super) image_env: &'a [(String, String)],
    pub(super) container_env: &'a BTreeMap<String, String>,
    pub(super) run_env: &'a BTreeMap<String, String>,
    pub(super) remote_env: Option<&'a BTreeMap<String, String>>,
}

impl<'a> Sandbox<'a, '_> {
    fn input(&self, helper: bool) -> Input<'a> {
        let pairs = |m: &'a BTreeMap<String, String>| m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        Input {
            helper,
            placed: self.placement.is_some(),
            home: None,
            intercepted: intercepted(self.found, self.cache_hosts),
            layers: vec![
                ("the image `ENV`", self.image_env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()),
                ("`containerEnv`", pairs(self.container_env)),
                ("`--env`", pairs(self.run_env)),
            ],
            remote: self.remote_env.into_iter().flat_map(|r| r.keys()).map(String::as_str).collect(),
            injected: None,
        }
    }
}

pub(crate) fn intercepted(found: &Found, cache_hosts: &[String]) -> bool {
    !cache_hosts.is_empty() || found.iter().any(|(label, c)| label != NATIVE_WIRING && c.pinned.mode == Mode::Intercept)
}

fn replaced(var: &str) -> bool {
    instance::PROXY_VARS.contains(&var) || var == "NODE_USE_ENV_PROXY" || instance::CA_VARS.contains(&var)
}

pub(crate) fn skip(input: &Input) -> Option<Skip> {
    if !input.helper {
        return Some(Skip::NoHelper);
    }
    if input.placed {
        return Some(Skip::Placed);
    }
    if let Some(e) = &input.home {
        return Some(Skip::Home(e.clone()));
    }
    if input.intercepted {
        return None;
    }
    for (layer, vars) in &input.layers {
        if let Some((var, _)) = vars.iter().find(|(k, v)| !v.is_empty() && replaced(k)) {
            return Some(Skip::Sets { layer, var: var.to_string() });
        }
    }
    if let Some(var) = input.remote.iter().find(|k| replaced(k)) {
        return Some(Skip::Around(var.to_string()));
    }
    input.injected.clone().map(Skip::Injected)
}

pub(crate) fn wired(input: &Input, access: Option<&BTreeMap<String, Access>>) -> Vec<&'static Claim> {
    wired_of(crate::credentials::builtin::native(), skip(input), access)
}

fn wired_of(
    natives: impl IntoIterator<Item = &'static Claim>,
    skip: Option<Skip>,
    access: Option<&BTreeMap<String, Access>>,
) -> Vec<&'static Claim> {
    let enabled = |kind: &str| access.and_then(|a| a.get(kind)).and_then(|a| a.enabled);
    let mut wired = Vec::new();
    let mut skipped: Vec<&str> = Vec::new();
    for claim in natives {
        let kind = claim.kind.as_str();
        let key = crate::credentials::toml_key(kind);
        match (enabled(kind), &skip) {
            (Some(false), _) => {}
            (_, None) => wired.push(claim),
            (Some(true), Some(s)) if !s.hard() => {
                super::notes::noted!("warning: `access.{key}.enabled = true` wires devsandbox's `{kind}` claim anyway: {}", s.what());
                wired.push(claim);
            }
            (Some(true), Some(s)) => super::notes::noted!("warning: `access.{key}.enabled = true` can't apply: {}", s.what()),
            (None, Some(_)) => skipped.push(kind),
        }
    }
    if let Some(s) = skip.filter(|s| *s != Skip::NoHelper && !skipped.is_empty()) {
        super::notes::noted!("{}", skip_note(&skipped, &s));
    }
    wired
}

fn skip_note(kinds: &[&str], skip: &Skip) -> String {
    let (label, key) = match kinds {
        [one] => (format!("devsandbox's `{one}` wiring is"), crate::credentials::toml_key(one)),
        many => {
            let named: Vec<String> = many.iter().map(|k| format!("`{k}`")).collect();
            (format!("devsandbox's {} wirings are", named.join(", ")), "<kind>".to_string())
        }
    };
    let hint = match skip.hard() {
        true => format!("`access.{key}.enabled = false` drops this note"),
        false => format!("`access.{key}.enabled`: `true` wires it anyway, `false` drops this note"),
    };
    format!("note: {label} skipped ({hint}): {}", skip.what())
}

pub(super) fn gather<'a>(dir: &Path, sandbox: &Sandbox<'a, '_>) -> Input<'a> {
    let helper = helper();
    if !helper {
        return sandbox.input(helper);
    }
    let data = crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"));
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    host_input(dir, sandbox, data, || injected(crate::runtime::backend().name(), |k| std::env::var(k).ok(), read))
}

#[cfg(test)]
thread_local! {
    pub(crate) static WIRE_NATIVES: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn helper() -> bool {
    #[cfg(test)]
    if !WIRE_NATIVES.with(std::cell::Cell::get) {
        return false;
    }
    cfg!(unix) && crate::devsbd::embedded()
}

#[cfg(unix)]
fn host_input<'a>(
    dir: &Path,
    sandbox: &Sandbox<'a, '_>,
    data: Result<PathBuf>,
    injected: impl FnOnce() -> Option<String>,
) -> Input<'a> {
    let mut input = sandbox.input(true);
    let data = match data {
        Ok(data) => data,
        Err(e) => {
            input.home = Some(format!("`credentials.toml` can't be found ({e:#})"));
            return input;
        }
    };
    input.placed |= crate::worker_policy::fleet_root_of(&data, dir).ok().flatten().is_some();
    input.home = crate::credentials::home::load(&crate::credentials::home::path(&data)).err().map(|e| format!("{e:#}"));
    input.injected = injected();
    input
}

#[cfg(not(unix))]
fn host_input<'a>(_: &Path, sandbox: &Sandbox<'a, '_>, _: Result<PathBuf>, _: impl FnOnce() -> Option<String>) -> Input<'a> {
    sandbox.input(false)
}

pub(crate) fn injected(
    backend: &str,
    env: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> Option<String>,
) -> Option<String> {
    let env = |k: &str| env(k).filter(|v| !v.is_empty());
    match backend {
        "docker" => {
            let dir = env("DOCKER_CONFIG").map(PathBuf::from).or_else(|| env("HOME").map(|h| Path::new(&h).join(".docker")))?;
            let path = dir.join("config.json");
            let config = read(&path)?;
            let host = docker_host(&dir, &config, env, &read);
            let (entry, key) = docker_proxy(&config, &host)?;
            Some(format!("docker's client config `{}` sets `proxies.\"{entry}\".{key}`", path.display()))
        }
        "podman" => PODMAN_PROXY_VARS
            .iter()
            .find(|var| env(var).is_some())
            .map(|var| format!("podman passes devsandbox's own `{var}` into the container")),
        _ => None,
    }
}

fn docker_host(
    dir: &Path,
    config: &str,
    env: impl Fn(&str) -> Option<String>,
    read: impl Fn(&Path) -> Option<String>,
) -> String {
    if let Some(host) = env("DOCKER_HOST") {
        return host;
    }
    let context = env("DOCKER_CONTEXT").or_else(|| crate::runtime::identity::docker_current_context(config));
    let endpoint = context.filter(|c| c != "default").and_then(|name| {
        let id: String = Sha256::digest(name.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let meta: serde_json::Value = serde_json::from_str(&read(&dir.join("contexts/meta").join(id).join("meta.json"))?).ok()?;
        meta.pointer("/Endpoints/docker/Host")?.as_str().filter(|h| !h.is_empty()).map(str::to_string)
    });
    endpoint.unwrap_or_else(|| DOCKER_DEFAULT_HOST.to_string())
}

fn docker_proxy(config: &str, host: &str) -> Option<(String, &'static str)> {
    let json: serde_json::Value = serde_json::from_str(config).ok()?;
    let proxies = json.get("proxies")?.as_object()?;
    let (entry, set) = proxies.get_key_value(host).or_else(|| proxies.get_key_value("default"))?;
    let key = DOCKER_PROXY_KEYS.into_iter().find(|k| set.get(k).and_then(|v| v.as_str()).is_some_and(|v| !v.is_empty()))?;
    Some((entry.clone(), key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::run::notes::capture;
    use crate::credentials::builtin::tests::native_claim;

    fn clear<'a>() -> Input<'a> {
        Input {
            helper: true,
            placed: false,
            home: None,
            intercepted: false,
            layers: Vec::new(),
            remote: Vec::new(),
            injected: None,
        }
    }

    fn with_layer<'a>(layer: &'static str, vars: &[(&'a str, &'a str)]) -> Input<'a> {
        Input { layers: vec![(layer, vars.to_vec())], ..clear() }
    }

    fn access(toml: &str) -> BTreeMap<String, Access> {
        toml::from_str(toml).unwrap()
    }

    fn natives() -> Vec<&'static Claim> {
        crate::credentials::builtin::native().filter(|c| c.kind == "native-test").collect()
    }

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    fn files(at: &'static [(&'static str, &'static str)]) -> impl Fn(&Path) -> Option<String> {
        move |p: &Path| at.iter().find(|(f, _)| p == Path::new(f)).map(|(_, c)| c.to_string())
    }

    #[test]
    fn hard_conditions_come_first_in_order() {
        assert_eq!(skip(&clear()), None);
        let all = Input { helper: false, placed: true, home: Some("invalid h".into()), intercepted: true, ..clear() };
        assert_eq!(skip(&all), Some(Skip::NoHelper));
        assert_eq!(skip(&Input { helper: true, ..all }), Some(Skip::Placed));
        let unreadable = Input { home: Some("invalid h".into()), intercepted: true, ..clear() };
        assert_eq!(skip(&unreadable), Some(Skip::Home("invalid h".into())), "a feature's intercept doesn't lift a hard one");
    }

    #[test]
    fn a_proxy_or_ca_variable_set_in_a_layer_skips() {
        let vars = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy", "NODE_USE_ENV_PROXY"];
        for var in vars.into_iter().chain(["NO_PROXY", "no_proxy"]).chain(instance::CA_VARS) {
            for layer in ["the image `ENV`", "`containerEnv`", "`--env`"] {
                assert_eq!(skip(&with_layer(layer, &[("PATH", "/bin"), (var, "x")])), Some(Skip::Sets { layer, var: var.into() }));
                assert_eq!(skip(&with_layer(layer, &[(var, "")])), None, "empty counts as unset: {var}");
            }
            let remote = Input { remote: vec!["PATH", var], ..clear() };
            assert_eq!(skip(&remote), Some(Skip::Around(var.into())), "any `remoteEnv` value goes around the wiring");
        }
        for var in ["SSL_CERT_FILE", "CURL_CA_BUNDLE", "FTP_PROXY", "https_PROXY"] {
            assert_eq!(skip(&with_layer("`containerEnv`", &[(var, "x")])), None, "{var}");
        }
        assert_eq!(Skip::Around("no_proxy".into()).what(), "`remoteEnv` sets `no_proxy`, which goes around the wiring");
        let docker = Input { injected: Some("docker's client config sets it".into()), ..clear() };
        assert_eq!(skip(&docker), Some(Skip::Injected("docker's client config sets it".into())));
    }

    #[test]
    fn soft_conditions_are_ignored_once_a_feature_claim_or_a_cache_intercepts() {
        let soft = Input {
            intercepted: true,
            remote: vec!["no_proxy"],
            injected: Some("podman passes it".into()),
            ..with_layer("`containerEnv`", &[("HTTPS_PROXY", "x")])
        };
        assert_eq!(skip(&soft), None);

        let sentry = vec![("./s".to_string(), crate::credentials::home::tests::sentry())];
        assert_eq!(sentry[0].1.pinned.mode, Mode::Intercept);
        assert!(intercepted(&sentry, &[]));
        assert!(intercepted(&Vec::new(), &["registry.npmjs.org".into()]));
        assert!(!intercepted(&Vec::new(), &[]));
        let native = vec![(NATIVE_WIRING.to_string(), native_claim())];
        assert!(!intercepted(&native, &[]), "a native claim is what's being decided");
        let base_url = vec![("./c".to_string(), crate::credentials::home::tests::sentry_cli())];
        assert_eq!(base_url[0].1.pinned.mode, Mode::BaseUrl);
        assert!(!intercepted(&base_url, &[]), "a base-URL claim sets up no proxy");
    }

    #[test]
    fn a_skip_is_noted_once_naming_the_condition_and_enabled() {
        let (got, lines) = capture(|| wired_of(natives(), None, None));
        assert_eq!((got.len(), lines.len()), (1, 0), "nothing skips: wired silently");

        let soft = Skip::Sets { layer: "`containerEnv`", var: "HTTPS_PROXY".into() };
        let (got, lines) = capture(|| wired_of(natives(), Some(soft.clone()), None));
        assert!(got.is_empty());
        assert_eq!(
            lines,
            ["note: devsandbox's `native-test` wiring is skipped (`access.native-test.enabled`: `true` wires it anyway, \
              `false` drops this note): `containerEnv` sets `HTTPS_PROXY`, which the wiring would replace"]
        );

        let (got, lines) = capture(|| wired_of(natives(), Some(Skip::Placed), None));
        assert!(got.is_empty());
        let [line] = &lines[..] else { panic!("{lines:?}") };
        assert!(line.starts_with("note: devsandbox's `native-test` wiring is skipped (`access.native-test.enabled = false` drops this note): native claims on a placed instance: not supported yet!"), "{line}");

        let (got, lines) = capture(|| wired_of(natives(), Some(Skip::NoHelper), None));
        assert!(got.is_empty() && lines.is_empty(), "no helper: silent everywhere: {lines:?}");

        let two = [native_claim(), Claim { kind: "native-two".into(), ..native_claim() }];
        let two: Vec<&'static Claim> = two.map(|c| &*Box::leak(Box::new(c))).into();
        let (got, lines) = capture(|| wired_of(two, Some(soft), None));
        assert!(got.is_empty());
        assert_eq!(lines.len(), 1, "one note for every kind: {lines:?}");
        assert!(lines[0].starts_with("note: devsandbox's `native-test`, `native-two` wirings are skipped (`access.<kind>.enabled`"), "{}", lines[0]);
    }

    #[test]
    fn every_shipped_native_kind_is_wired_and_each_opts_out_alone() {
        let kinds = |got: &[&Claim]| got.iter().map(|c| c.kind.clone()).collect::<Vec<_>>();
        let (got, lines) = capture(|| wired(&clear(), None));
        assert_eq!((kinds(&got), lines), (vec!["mcp:linear".to_string(), "mcp:notion".into(), "mcp:sentry".into(), "mcp:cloudflare".into(), "mcp:intercom".into(), "mcp:intercom-eu".into(), "mcp:paypal".into(), "mcp:stripe".into(), "mcp:atlassian".into(), "native-test".into()], vec![]));
        let off = access("[\"mcp:linear\"]\nenabled = false\n");
        let (got, lines) = capture(|| wired(&clear(), Some(&off)));
        assert_eq!((kinds(&got), lines), (vec!["mcp:notion".to_string(), "mcp:sentry".into(), "mcp:cloudflare".into(), "mcp:intercom".into(), "mcp:intercom-eu".into(), "mcp:paypal".into(), "mcp:stripe".into(), "mcp:atlassian".into(), "native-test".into()], vec![]));
        let (got, lines) = capture(|| wired(&with_layer("`containerEnv`", &[("HTTPS_PROXY", "x")]), Some(&off)));
        assert!(got.is_empty());
        let [line] = &lines[..] else { panic!("{lines:?}") };
        assert!(line.starts_with("note: devsandbox's `mcp:notion`, `mcp:sentry`, `mcp:cloudflare`, `mcp:intercom`, `mcp:intercom-eu`, `mcp:paypal`, `mcp:stripe`, `mcp:atlassian`, `native-test` wirings are skipped"), "{line}");
    }

    #[test]
    fn enabled_false_drops_the_kind_silently_and_true_passes_soft_conditions_only() {
        let off = access("[native-test]\nenabled = false\n");
        let (got, lines) = capture(|| wired_of(natives(), None, Some(&off)));
        assert!(got.is_empty() && lines.is_empty(), "{lines:?}");
        let (got, lines) = capture(|| wired_of(natives(), Some(Skip::Placed), Some(&off)));
        assert!(got.is_empty() && lines.is_empty(), "{lines:?}");

        let on = access("[native-test]\nenabled = true\n");
        let soft = Skip::Injected("podman passes devsandbox's own `HTTPS_PROXY` into the container".into());
        let (got, lines) = capture(|| wired_of(natives(), Some(soft), Some(&on)));
        assert_eq!(got, [crate::credentials::builtin::by_kind("native-test").unwrap()]);
        assert_eq!(
            lines,
            ["warning: `access.native-test.enabled = true` wires devsandbox's `native-test` claim anyway: podman passes \
              devsandbox's own `HTTPS_PROXY` into the container, which the wiring would replace"]
        );
        let (got, _) = capture(|| wired_of(natives(), Some(Skip::Around("HTTPS_PROXY".into())), Some(&on)));
        assert_eq!(got.len(), 1, "a `remoteEnv` proxy is soft too");
        for hard in [Skip::NoHelper, Skip::Placed, Skip::Home("invalid /h/credentials.toml".into())] {
            let (got, lines) = capture(|| wired_of(natives(), Some(hard.clone()), Some(&on)));
            assert!(got.is_empty(), "{hard:?}");
            let [line] = &lines[..] else { panic!("{lines:?}") };
            assert!(line.starts_with("warning: `access.native-test.enabled = true` can't apply: "), "{line}");
            assert!(line.ends_with(&hard.what()), "{line}");
        }
        let (_, lines) = capture(|| wired_of(natives(), Some(Skip::Home("invalid /h/credentials.toml".into())), Some(&on)));
        assert!(lines[0].contains("invalid /h/credentials.toml, so its auth routes would be refused"), "{lines:?}");
    }

    #[test]
    fn docker_proxies_come_from_the_daemon_hosts_entry_else_default() {
        let config = r#"{ "auths": {}, "proxies": {
            "default": { "httpsProxy": "http://corp:3128" },
            "tcp://remote:2376": { "noProxy": "*.corp" },
            "unix:///other.sock": { "httpProxy": "" }
        } }"#;
        assert_eq!(docker_proxy(config, DOCKER_DEFAULT_HOST), Some(("default".into(), "httpsProxy")));
        assert_eq!(docker_proxy(config, "tcp://remote:2376"), Some(("tcp://remote:2376".into(), "noProxy")));
        assert_eq!(docker_proxy(config, "unix:///other.sock"), None, "the host's entry replaces default; empty sets nothing");
        for key in DOCKER_PROXY_KEYS {
            let one = format!(r#"{{ "proxies": {{ "default": {{ "{key}": "x" }} }} }}"#);
            assert_eq!(docker_proxy(&one, DOCKER_DEFAULT_HOST), Some(("default".into(), key)));
        }
        assert_eq!(docker_proxy(r#"{ "proxies": { "default": { "ftpProxy": "x" } } }"#, DOCKER_DEFAULT_HOST), None);
        assert_eq!(docker_proxy(r#"{ "auths": {} }"#, DOCKER_DEFAULT_HOST), None);
        assert_eq!(docker_proxy("not json", DOCKER_DEFAULT_HOST), None);
    }

    const COLIMA_META: &str = r#"{ "Name": "colima", "Endpoints": { "docker": { "Host": "unix:///u/.colima/docker.sock" } } }"#;

    fn colima_meta_path() -> String {
        let id: String = Sha256::digest(b"colima").iter().map(|b| format!("{b:02x}")).collect();
        format!("/cfg/contexts/meta/{id}/meta.json")
    }

    #[test]
    fn the_daemon_host_is_docker_host_else_the_active_contexts_endpoint_else_the_default_socket() {
        let meta: &'static str = Box::leak(colima_meta_path().into_boxed_str());
        let read = files(&[]);
        let with_meta = |path: &'static str| move |p: &Path| (p == Path::new(path)).then(|| COLIMA_META.to_string());
        let dir = Path::new("/cfg");
        let current = r#"{ "currentContext": "colima" }"#;
        assert_eq!(docker_host(dir, "{}", env(&[]), &read), DOCKER_DEFAULT_HOST);
        assert_eq!(docker_host(dir, current, env(&[]), with_meta(meta)), "unix:///u/.colima/docker.sock");
        assert_eq!(docker_host(dir, "{}", env(&[("DOCKER_CONTEXT", "colima")]), with_meta(meta)), "unix:///u/.colima/docker.sock");
        let other = r#"{ "currentContext": "other" }"#;
        assert_eq!(docker_host(dir, other, env(&[("DOCKER_CONTEXT", "colima")]), with_meta(meta)), "unix:///u/.colima/docker.sock", "`DOCKER_CONTEXT` over `currentContext`");
        assert_eq!(docker_host(dir, current, env(&[("DOCKER_HOST", "tcp://h:2376")]), with_meta(meta)), "tcp://h:2376", "`DOCKER_HOST` over any context, as docker's CLI");
        assert_eq!(docker_host(dir, r#"{ "currentContext": "default" }"#, env(&[]), with_meta(meta)), DOCKER_DEFAULT_HOST);
        assert_eq!(docker_host(dir, current, env(&[]), &read), DOCKER_DEFAULT_HOST, "a context with no meta");
    }

    #[test]
    fn the_runtimes_injected_proxy_is_read_where_the_runtime_reads_it() {
        let config = r#"{ "proxies": { "default": { "httpsProxy": "http://corp:3128" } } }"#;
        let at = |want: &'static str| move |p: &Path| (p == Path::new(want)).then(|| config.to_string());
        assert_eq!(
            injected("docker", env(&[("DOCKER_CONFIG", "/cfg"), ("HOME", "/home/u")]), at("/cfg/config.json")).as_deref(),
            Some("docker's client config `/cfg/config.json` sets `proxies.\"default\".httpsProxy`")
        );
        assert!(injected("docker", env(&[("HOME", "/home/u")]), at("/home/u/.docker/config.json")).is_some());
        assert!(injected("docker", env(&[("DOCKER_CONFIG", ""), ("HOME", "/home/u")]), at("/home/u/.docker/config.json")).is_some());
        assert!(injected("docker", env(&[("HOME", "/home/u")]), at("/elsewhere")).is_none(), "no config file");
        let per_host = r#"{ "proxies": { "default": { "httpsProxy": "x" }, "tcp://h:2376": {} } }"#;
        let read = |_: &Path| Some(per_host.to_string());
        assert!(injected("docker", env(&[("HOME", "/h"), ("DOCKER_HOST", "tcp://h:2376")]), read).is_none());
        assert!(injected("docker", env(&[("HOME", "/h"), ("DOCKER_HOST", "")]), read).is_some(), "an empty `DOCKER_HOST` is unset");
        assert!(injected("docker", env(&[("HOME", "/h")]), read).is_some());

        let meta: &'static str = Box::leak(colima_meta_path().into_boxed_str());
        let by_context = r#"{ "currentContext": "colima", "proxies": { "default": { "httpsProxy": "x" }, "unix:///u/.colima/docker.sock": { "noProxy": "corp" } } }"#;
        let read = files(Box::leak(vec![("/cfg/config.json", by_context), (meta, COLIMA_META)].into_boxed_slice()));
        assert_eq!(
            injected("docker", env(&[("DOCKER_CONFIG", "/cfg")]), read).as_deref(),
            Some("docker's client config `/cfg/config.json` sets `proxies.\"unix:///u/.colima/docker.sock\".noProxy`")
        );

        let none = |_: &Path| None;
        assert_eq!(
            injected("podman", env(&[("https_proxy", "http://corp:3128")]), none).as_deref(),
            Some("podman passes devsandbox's own `https_proxy` into the container")
        );
        for var in PODMAN_PROXY_VARS {
            let pairs: &'static [(&'static str, &'static str)] = Box::leak(vec![(var, "x")].into_boxed_slice());
            assert!(injected("podman", env(pairs), none).is_some(), "{var}");
        }
        assert!(injected("podman", env(&[("ALL_PROXY", "x"), ("all_proxy", "x")]), none).is_none(), "podman doesn't pass it");
        assert!(injected("podman", env(&[("HTTPS_PROXY", "")]), none).is_none());
        assert!(injected("podman", env(&[("DOCKER_CONFIG", "/cfg")]), at("/cfg/config.json")).is_none(), "podman reads no docker config");
        assert!(injected("container", env(&[("HTTPS_PROXY", "x")]), none).is_none(), "Apple's runtime injects none");
    }

    fn sandbox<'f>(found: &'f Found, cache_hosts: &'f [String], placement: Option<&'f str>) -> Sandbox<'static, 'f> {
        static EMPTY: std::sync::LazyLock<BTreeMap<String, String>> = std::sync::LazyLock::new(BTreeMap::new);
        Sandbox { placement, found, cache_hosts, image_env: &[], container_env: &EMPTY, run_env: &EMPTY, remote_env: None }
    }

    #[test]
    fn the_sandboxs_layers_keep_their_values_and_remote_env_its_keys() {
        let image = vec![("HTTPS_PROXY".to_string(), "x".to_string())];
        let one = |k: &str| BTreeMap::from([(k.to_string(), "v".to_string())]);
        let (container, run, remote) = (one("A"), one("B"), one("no_proxy"));
        let found = Vec::new();
        let s = Sandbox { image_env: &image, container_env: &container, run_env: &run, remote_env: Some(&remote), ..sandbox(&found, &[], None) };
        let input = s.input(true);
        assert_eq!(
            input.layers,
            [("the image `ENV`", vec![("HTTPS_PROXY", "x")]), ("`containerEnv`", vec![("A", "v")]), ("`--env`", vec![("B", "v")])]
        );
        assert_eq!(input.remote, ["no_proxy"]);
    }

    #[test]
    fn gather_in_test_builds_reads_nothing_and_answers_no_helper() {
        let found = Vec::new();
        let input = gather(Path::new("/nonexistent"), &sandbox(&found, &[], Some("P-1")));
        assert!(!input.helper && input.placed && input.home.is_none() && input.injected.is_none());
        assert_eq!(skip(&input), Some(Skip::NoHelper));
    }

    #[cfg(unix)]
    #[test]
    fn the_host_side_reads_the_fleet_root_the_home_and_the_runtimes_proxy() {
        let data = std::env::temp_dir().join(format!("dsv-run-native-host-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data);
        let own = data.join("configs/app");
        let placed = data.join("fleet/abc/app");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(&placed).unwrap();
        let (none, sentry) = (Vec::new(), vec![("./s".to_string(), crate::credentials::home::tests::sentry())]);
        let caches = ["registry.npmjs.org".to_string()];

        let input = host_input(&own, &sandbox(&none, &[], None), Ok(data.clone()), || Some("docker sets it".into()));
        assert!(input.helper && !input.placed && input.home.is_none() && !input.intercepted, "no credentials.toml reads as empty");
        assert_eq!(skip(&input), Some(Skip::Injected("docker sets it".into())));
        assert!(host_input(&own, &sandbox(&sentry, &[], None), Ok(data.clone()), || None).intercepted);
        assert!(host_input(&own, &sandbox(&none, &caches, None), Ok(data.clone()), || None).intercepted);
        assert!(host_input(&own, &sandbox(&none, &[], Some("P-1")), Ok(data.clone()), || None).placed, "a placement id");
        assert!(host_input(&placed, &sandbox(&none, &[], None), Ok(data.clone()), || None).placed, "a config root under the fleet dir");

        std::fs::write(crate::credentials::home::path(&data), "not = [toml").unwrap();
        let home = host_input(&own, &sandbox(&none, &[], None), Ok(data.clone()), || None).home.unwrap();
        assert!(home.starts_with("invalid ") && home.contains("TOML parse error"), "the full chain: {home}");

        let lost = host_input(&own, &sandbox(&none, &[], None), Err(anyhow::anyhow!("no HOME")), || panic!("not read"));
        assert_eq!(lost.home.as_deref(), Some("`credentials.toml` can't be found (no HOME)"));
        assert!(matches!(skip(&lost), Some(Skip::Home(_))));
        let _ = std::fs::remove_dir_all(&data);
    }
}
