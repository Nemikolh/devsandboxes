//! The per-user global config, `<data>/devsandbox/daemon.config.toml`: settings
//! that belong to the user rather than to one `-C` config root (the daemon is
//! per user). Read by `devsandbox serve`; top-level so other per-user code can
//! read it too. Unknown keys are ignored so a file written for a newer binary
//! still loads in an older one.
//!
//! It also names the per-user files no container may reach (member key,
//! credentials, member CA, web devices, package store, the tailnet node's
//! state, this file for its auth key). They live here, not in `serve` or
//! `broker`, because the run pipeline guards them on every platform
//! (`key_guard`): a container that could write the credentials would approve
//! its own claims, the CA cert would get its own CA installed in the others,
//! the web devices would pair its own browser with the dashboard, the
//! tailnet node's key or the auth key would put its own node on the tailnet,
//! the package store would poison every other instance's installs.
#![cfg_attr(not(unix), allow(dead_code, reason = "only `serve` (unix-only) reads it so far"))]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DaemonConfig {
    pub serve: ServeConfig,
    pub packages: PackagesConfig,
    pub web: WebConfig,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ServeConfig {
    pub keep_alive: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct PackagesConfig {
    pub max_gib: u64,
}

impl Default for PackagesConfig {
    fn default() -> Self {
        PackagesConfig { max_gib: 20 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct WebConfig {
    pub enabled: bool,
    pub port: u16,
    #[serde(deserialize_with = "reach_list")]
    pub reach: Option<WebReaches>,
    pub tailscale_auth_key: Option<AuthKey>,
}

#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct AuthKey(pub String);

impl AuthKey {
    pub fn given(&self) -> Option<&str> {
        Some(self.0.as_str()).filter(|k| !k.is_empty())
    }
}

pub const AUTH_KEY_ENV: [&str; 2] = ["TS_AUTHKEY", "TS_AUTH_KEY"];

pub fn inherited_auth_key(var: impl Fn(&str) -> Option<String>) -> Option<AuthKey> {
    AUTH_KEY_ENV.iter().filter_map(|name| var(name)).find(|k| !k.is_empty()).map(AuthKey)
}

pub fn auth_key(from_config: Option<AuthKey>, inherited: Option<&AuthKey>) -> Option<AuthKey> {
    from_config.filter(|k| k.given().is_some()).or_else(|| inherited.cloned())
}

impl std::fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthKey(<redacted>)")
    }
}

/// One of `[web] reach`'s toggles: where the web dashboard is reached, a
/// listener each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum WebReach {
    /// This machine: `127.0.0.1`.
    Local,
    /// The network, in plain HTTP: the LAN address only.
    Network,
    /// Your tailnet's devices, in HTTPS on its own node
    /// `devsandbox-<machine>`.
    Tailscale,
}

pub type WebReaches = BTreeSet<WebReach>;

pub fn reach_names(reaches: &WebReaches) -> String {
    reaches.iter().map(|r| r.as_str()).collect::<Vec<_>>().join(", ")
}

fn reach_list<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<WebReaches>, D::Error> {
    struct List;
    impl<'de> serde::de::Visitor<'de> for List {
        type Value = WebReaches;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of reaches, like `reach = [\"local\"]`")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<WebReaches, A::Error> {
            let mut reaches = WebReaches::new();
            while let Some(reach) = seq.next_element::<String>()? {
                reaches.insert(reach.parse().map_err(serde::de::Error::custom)?);
            }
            Ok(reaches)
        }
    }
    d.deserialize_seq(List).map(Some)
}

impl WebReach {
    pub const ALL: [WebReach; 3] = [WebReach::Local, WebReach::Network, WebReach::Tailscale];

    pub fn as_str(self) -> &'static str {
        match self {
            WebReach::Local => "local",
            WebReach::Network => "network",
            WebReach::Tailscale => "tailscale",
        }
    }
}

impl std::fmt::Display for WebReach {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WebReach {
    type Err = String;

    fn from_str(s: &str) -> Result<WebReach, String> {
        WebReach::ALL.into_iter().find(|r| r.as_str() == s).ok_or_else(|| {
            let accepted: Vec<String> = WebReach::ALL.iter().map(|r| format!("`{r}`")).collect();
            let (last, rest) = accepted.split_last().expect("WebReach::ALL is not empty");
            format!("`reach` must be {} or {last}, got `{}`", rest.join(", "), s.escape_debug())
        })
    }
}

pub const WEB_PORT: u16 = 7690;

impl Default for WebConfig {
    fn default() -> Self {
        WebConfig { enabled: false, port: WEB_PORT, reach: None, tailscale_auth_key: None }
    }
}

impl PackagesConfig {
    #[cfg_attr(not(test), allow(dead_code, reason = "nothing opens the store outside tests yet"))]
    pub fn max_bytes(&self) -> u64 {
        self.max_gib.saturating_mul(1 << 30)
    }
}

pub fn path() -> Result<PathBuf> {
    path_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

fn path_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    Ok(data_dir_from(xdg_data_home, home)?.join(DAEMON_CONFIG))
}

pub const DAEMON_CONFIG: &str = "daemon.config.toml";

pub fn data_dir_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let base = xdg_data_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".local/share")))
        .context("cannot determine user data dir ($XDG_DATA_HOME or $HOME)")?;
    Ok(base.join("devsandbox"))
}

pub fn member_key(data: &Path) -> PathBuf {
    data.join(MEMBER_KEY)
}

pub const MEMBER_KEY: &str = "member.key";

pub fn member_key_sibling(key: &Path, suffix: &str) -> PathBuf {
    let mut name = key.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    key.with_file_name(name)
}

pub fn member_key_files(key: &Path) -> [PathBuf; 3] {
    [key.to_path_buf(), member_key_sibling(key, ".next"), member_key_sibling(key, ".lock")]
}

pub const CREDENTIALS: &str = "credentials.toml";
pub const CREDENTIAL_STORE: &str = "credentials-store.toml";
pub const ACCESS: &str = "access.json";
pub const ASKS: &str = "asks.json";
pub const REPLACED: &str = "replaced.json";
pub const WEB_DEVICES: &str = "web-devices.json";
pub const MEMBER_CA_KEY: &str = "member-ca.key";
pub const MEMBER_CA_CERT: &str = "member-ca.toml";
pub const TAILNET_NODE: &str = "tsnet";

pub fn tailnet_node_dir(data: &Path) -> PathBuf {
    data.join(TAILNET_NODE)
}

pub fn credential_files(data: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for name in [CREDENTIALS, CREDENTIAL_STORE, ACCESS, ASKS, REPLACED, MEMBER_CA_KEY, MEMBER_CA_CERT, WEB_DEVICES] {
        let file = data.join(name);
        let lock = file.with_extension("lock");
        files.push(file);
        if !files.contains(&lock) {
            files.push(lock);
        }
    }
    files
}

pub fn package_store() -> Result<PathBuf> {
    package_store_from(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

pub fn package_store_from(xdg_cache_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let base = xdg_cache_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine user cache dir ($XDG_CACHE_HOME or $HOME)")?;
    Ok(base.join("devsandbox/packages"))
}

pub fn load() -> Result<DaemonConfig> {
    load_from(&path()?)
}

pub fn load_from(path: &Path) -> Result<DaemonConfig> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse(&contents).with_context(|| format!("invalid daemon config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DaemonConfig::default()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn parse(contents: &str) -> Result<DaemonConfig> {
    let config: DaemonConfig = toml::from_str(contents).map_err(|e| anyhow::anyhow!(located(contents, e.span(), e.message())))?;
    if config.web.enabled && config.web.reach.as_ref().is_some_and(BTreeSet::is_empty) {
        anyhow::bail!("`[web] reach` is empty while `enabled = true`: name at least one of `local`, `network` or `tailscale`");
    }
    Ok(config)
}

fn located(contents: &str, span: Option<std::ops::Range<usize>>, message: &str) -> String {
    let Some(before) = span.and_then(|s| contents.get(..s.start)) else { return message.to_string() };
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
    format!("line {line}, column {column}: {message}")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebChange {
    pub enabled: bool,
    pub port: Option<u16>,
    pub reach: Option<WebReaches>,
}

pub fn set_web(path: &Path, change: WebChange) -> Result<()> {
    let path = &through_links(path);
    let contents = match std::fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let edited = edit_web(&contents, change).with_context(|| format!("invalid daemon config {}", path.display()))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    }
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    let written = write_private(&tmp, edited.as_bytes()).with_context(|| format!("cannot write {}", tmp.display())).and_then(|()| {
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions()).with_context(|| format!("cannot set {}'s permissions", tmp.display()))?;
        }
        std::fs::rename(&tmp, path).with_context(|| format!("cannot write {}", path.display()))
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut options = std::fs::File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

fn through_links(path: &Path) -> PathBuf {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&at) {
            Ok(target) => at = at.parent().map_or_else(|| target.clone(), |dir| dir.join(&target)),
            Err(_) => break,
        }
    }
    at
}

fn edit_web(contents: &str, change: WebChange) -> Result<String> {
    parse(contents)?;
    let mut doc: toml_edit::DocumentMut =
        contents.parse().map_err(|e: toml_edit::TomlError| anyhow::anyhow!(located(contents, e.span(), e.message())))?;
    let web = doc
        .entry("web")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_like_mut()
        .context("`web` is not a table")?;
    set_keeping_decor(web, "enabled", change.enabled.into());
    if let Some(port) = change.port {
        set_keeping_decor(web, "port", i64::from(port).into());
    }
    if let Some(reaches) = change.reach {
        let list: toml_edit::Array = reaches.iter().map(|r| r.as_str()).collect();
        set_keeping_decor(web, "reach", list.into());
    }
    Ok(doc.to_string())
}

fn set_keeping_decor(table: &mut dyn toml_edit::TableLike, key: &str, mut value: toml_edit::Value) {
    if let Some(old) = table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
        *value.decor_mut() = old.decor().clone();
        *old = value;
    } else {
        table.insert(key, toml_edit::Item::Value(value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_key_files_are_the_key_its_pending_rotation_and_their_lock() {
        let key = member_key(Path::new("/d/devsandbox"));
        assert_eq!(key, PathBuf::from("/d/devsandbox/member.key"));
        assert_eq!(
            member_key_files(&key),
            ["/d/devsandbox/member.key", "/d/devsandbox/member.key.next", "/d/devsandbox/member.key.lock"]
                .map(PathBuf::from)
        );
    }

    #[test]
    fn credential_files_sit_in_the_data_dir_with_their_locks() {
        let files = credential_files(Path::new("/d"));
        let names: Vec<_> = files.iter().map(|f| f.strip_prefix("/d").unwrap().to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "credentials.toml",
                "credentials.lock",
                "credentials-store.toml",
                "credentials-store.lock",
                "access.json",
                "access.lock",
                "asks.json",
                "asks.lock",
                "replaced.json",
                "replaced.lock",
                "member-ca.key",
                "member-ca.lock",
                "member-ca.toml",
                "web-devices.json",
                "web-devices.lock"
            ]
        );
    }

    #[test]
    fn the_path_prefers_xdg_data_home_then_home() {
        let p = path_from(Some("/xdg".into()), Some("/home/u".into())).unwrap();
        assert_eq!(p, PathBuf::from("/xdg/devsandbox/daemon.config.toml"));
        let p = path_from(None, Some("/home/u".into())).unwrap();
        assert_eq!(p, PathBuf::from("/home/u/.local/share/devsandbox/daemon.config.toml"));
        assert!(path_from(None, None).is_err());
    }

    #[test]
    fn defaults() {
        let c = DaemonConfig::default();
        assert!(!c.serve.keep_alive);
        assert_eq!(c.packages.max_gib, 20);
        assert_eq!(c.packages.max_bytes(), 20 << 30);
        assert_eq!(parse("").unwrap(), c, "an empty file is the defaults");
        assert_eq!(parse("[serve]\n").unwrap(), c, "an empty table too");
    }

    #[test]
    fn web_defaults_and_parses() {
        let c = DaemonConfig::default();
        assert_eq!((c.web.enabled, c.web.port, c.web.reach.clone()), (false, 7690, None));
        assert_eq!(parse("[web]\n").unwrap(), c);
        let c = parse("[web]\nenabled = true\nport = 7699\nreach = [\"local\"]\n").unwrap();
        assert_eq!(c.web, WebConfig { enabled: true, port: 7699, reach: Some(set(&[WebReach::Local])), tailscale_auth_key: None });
        assert_eq!(parse("[web]\nreach = [\"network\"]\n").unwrap().web.reach, Some(set(&[WebReach::Network])));
        assert!(parse("[web]\nreach = [\"everywhere\"]\n").is_err());
        assert!(parse("[web]\nport = 70000\n").is_err());
    }

    fn set(reaches: &[WebReach]) -> WebReaches {
        reaches.iter().copied().collect()
    }

    #[test]
    fn reach_is_a_set_in_a_fixed_order_and_never_a_bare_string() {
        let reach = |file: &str| parse(file).map(|c| c.web.reach).map_err(|e| format!("{e:#}"));
        let both = set(&[WebReach::Local, WebReach::Tailscale]);
        assert_eq!(reach("[web]\nreach = [\"tailscale\", \"local\", \"tailscale\"]\n"), Ok(Some(both.clone())), "duplicates collapse");
        assert_eq!(both.into_iter().collect::<Vec<_>>(), [WebReach::Local, WebReach::Tailscale]);
        assert_eq!(
            reach("[web]\nreach = \"local\"\n"),
            Err("line 2, column 9: invalid type: string \"local\", expected a list of reaches, like `reach = [\"local\"]`".into())
        );
        assert_eq!(
            reach("[web]\nreach = [\"machine\"]\n"),
            Err("line 2, column 9: `reach` must be `local`, `network` or `tailscale`, got `machine`".into())
        );
        assert_eq!(reach("[web]\nreach = []\n"), Ok(Some(WebReaches::new())), "stopped, an empty list is kept");
        assert_eq!(
            reach("[web]\nenabled = true\nreach = []\n"),
            Err("`[web] reach` is empty while `enabled = true`: name at least one of `local`, `network` or `tailscale`".into())
        );
    }

    #[test]
    fn a_reach_reads_as_written_and_an_unknown_one_names_the_accepted() {
        for reach in WebReach::ALL {
            assert_eq!(reach.to_string().parse::<WebReach>(), Ok(reach));
        }
        assert_eq!("everywhere".parse::<WebReach>(), Err("`reach` must be `local`, `network` or `tailscale`, got `everywhere`".into()));
    }

    #[test]
    fn setting_web_keeps_the_rest_of_the_file_and_its_comments() {
        let start = WebChange { enabled: true, port: None, reach: None };
        assert_eq!(edit_web("", start.clone()).unwrap(), "[web]\nenabled = true\n");

        let file = "# mine\n[serve]\nkeep-alive = true # always\n\n# the dashboard\n[web]\n# on?\nenabled = false # for now\nport = 7691\n";
        let edited = edit_web(file, start.clone()).unwrap();
        assert_eq!(edited, file.replace("enabled = false", "enabled = true"));
        let moved = WebChange { enabled: true, port: Some(7699), reach: Some(set(&[WebReach::Tailscale, WebReach::Local])) };
        let edited = edit_web(&edited, moved).unwrap();
        assert!(edited.starts_with("# mine\n[serve]\nkeep-alive = true # always\n\n# the dashboard\n[web]\n# on?\nenabled = true # for now\nport = 7699\n"), "{edited}");
        let c = parse(&edited).unwrap();
        assert!(edited.ends_with("port = 7699\nreach = [\"local\", \"tailscale\"]\n"), "{edited}");
        assert_eq!(c.web, WebConfig { enabled: true, port: 7699, reach: Some(set(&[WebReach::Local, WebReach::Tailscale])), tailscale_auth_key: None });
        assert!(c.serve.keep_alive);
        let stopped = edit_web(&edited, WebChange { enabled: false, port: None, reach: None }).unwrap();
        assert_eq!(parse(&stopped).unwrap().web.port, 7699, "stopping keeps where");
        assert_eq!(parse(&stopped).unwrap().web.reach, Some(set(&[WebReach::Local, WebReach::Tailscale])), "and the reaches");
        assert!(!parse(&stopped).unwrap().web.enabled);

        let commented = "[web]\n# where\nreach = [\"network\"] # LAN\nenabled = false\n";
        let switched = edit_web(commented, WebChange { enabled: true, port: None, reach: Some(set(&[WebReach::Local])) }).unwrap();
        assert_eq!(switched, "[web]\n# where\nreach = [\"local\"] # LAN\nenabled = true\n", "the list replaced, its comments kept");

        assert!(edit_web("web = 1\n", start.clone()).is_err());
        assert!(edit_web("[serve]\nkeep-alive = \"yes\"\n", start).is_err(), "an invalid file is left alone");
    }

    #[test]
    fn the_tailscale_auth_key_parses_an_empty_one_is_none_and_debug_never_shows_it() {
        let c = parse("[web]\ntailscale-auth-key = \"tskey-auth-k1-s3cr3t\"\n").unwrap();
        let key = c.web.tailscale_auth_key.clone().unwrap();
        assert_eq!(key.given(), Some("tskey-auth-k1-s3cr3t"));
        assert!(!format!("{c:?}").contains("s3cr3t"), "{c:?}");
        assert_eq!(parse("[web]\ntailscale-auth-key = \"\"\n").unwrap().web.tailscale_auth_key.unwrap().given(), None);
        assert!(parse("[web]\ntailscale-auth-key = 1\n").is_err());
    }

    #[test]
    fn a_parse_error_says_where_and_what_but_never_quotes_the_file() {
        for file in [
            "[web]\nenabled = true\ntailscale-auth-key = \"tskey-auth-s3cr3t\n",
            "[web]\ntailscale-auth-key = tskey-auth-s3cr3t\n",
            "[web]\ntailscale-auth-key = \"tskey-auth-s3cr3t\" junk\n",
        ] {
            let parsed = format!("{:#}", parse(file).unwrap_err());
            let edited = format!("{:#}", edit_web(file, WebChange { enabled: true, port: None, reach: None }).unwrap_err());
            for err in [&parsed, &edited] {
                assert!(!err.contains("s3cr3t"), "{err}");
                assert!(err.starts_with("line "), "{err}");
            }
        }
        assert!(format!("{:#}", parse("[serve]\nkeep-alive = \"yes\"\n").unwrap_err()).starts_with("line 2, column 14: "));
    }

    #[test]
    fn the_inherited_auth_key_is_ts_authkey_else_ts_auth_key_and_the_configs_wins() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
        };
        let given = |k: Option<AuthKey>| k.map(|k| k.0);
        assert_eq!(given(inherited_auth_key(env(&[("TS_AUTHKEY", "a"), ("TS_AUTH_KEY", "b")]))), Some("a".into()));
        assert_eq!(given(inherited_auth_key(env(&[("TS_AUTHKEY", ""), ("TS_AUTH_KEY", "b")]))), Some("b".into()));
        assert_eq!(inherited_auth_key(env(&[("TS_AUTHKEY", "")])), None);
        let inherited = AuthKey("env".into());
        assert_eq!(given(auth_key(Some(AuthKey("file".into())), Some(&inherited))), Some("file".into()));
        assert_eq!(given(auth_key(Some(AuthKey(String::new())), Some(&inherited))), Some("env".into()));
        assert_eq!(given(auth_key(None, Some(&inherited))), Some("env".into()));
        assert_eq!(auth_key(None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("devsandbox-daemon-config-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daemon.config.toml");
        set_web(&path, WebChange { enabled: true, port: None, reach: None }).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn starting_and_stopping_keep_the_auth_key_and_its_comments() {
        let file = "[web]\n# headless login\ntailscale-auth-key = \"tskey-auth-k1-s3cr3t\" # tagged\nenabled = false\n";
        let started = edit_web(file, WebChange { enabled: true, port: Some(7699), reach: Some(set(&[WebReach::Tailscale])) }).unwrap();
        let stopped = edit_web(&started, WebChange { enabled: false, port: None, reach: None }).unwrap();
        for edited in [&started, &stopped] {
            assert!(edited.starts_with("[web]\n# headless login\ntailscale-auth-key = \"tskey-auth-k1-s3cr3t\" # tagged\n"), "{edited}");
            assert_eq!(parse(edited).unwrap().web.tailscale_auth_key.unwrap().given(), Some("tskey-auth-k1-s3cr3t"));
        }
    }

    #[test]
    fn set_web_writes_the_file() {
        let dir = std::env::temp_dir().join(format!("devsandbox-daemon-config-web-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daemon.config.toml");
        set_web(&path, WebChange { enabled: true, port: Some(7699), reach: None }).unwrap();
        assert_eq!(load_from(&path).unwrap().web, WebConfig { enabled: true, port: 7699, ..Default::default() });
        set_web(&path, WebChange { enabled: false, port: None, reach: None }).unwrap();
        assert!(!load_from(&path).unwrap().web.enabled);
        let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["daemon.config.toml"], "no temp file left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn set_web_writes_through_a_symlink_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("devsandbox-daemon-config-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("dotfiles")).unwrap();
        let target = dir.join("dotfiles/daemon.config.toml");
        std::fs::write(&target, "# mine\n[serve]\nkeep-alive = true\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("daemon.config.toml");
        std::os::unix::fs::symlink("dotfiles/daemon.config.toml", &link).unwrap();
        set_web(&link, WebChange { enabled: true, port: None, reach: None }).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "still a link");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "# mine\n[serve]\nkeep-alive = true\n\n[web]\nenabled = true\n");
        assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(dir.join("dotfiles")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["daemon.config.toml"], "no temp file left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_writes_never_share_a_temp_file() {
        let dir = std::env::temp_dir().join(format!("devsandbox-daemon-config-race-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("daemon.config.toml");
        let writers: Vec<_> = (0..8u16)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || set_web(&path, WebChange { enabled: i % 2 == 0, port: Some(7000 + i), reach: None }))
            })
            .collect();
        for w in writers {
            w.join().unwrap().unwrap();
        }
        assert!(load_from(&path).unwrap().web.port >= 7000);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn keep_alive_parses() {
        let c = parse("[serve]\nkeep-alive = true\n").unwrap();
        assert!(c.serve.keep_alive);
    }

    #[test]
    fn packages_max_gib_parses() {
        let c = parse("[packages]\nmax-gib = 5\n").unwrap();
        assert_eq!(c.packages.max_bytes(), 5 << 30);
        assert_eq!(parse("[packages]\n").unwrap().packages.max_gib, 20);
        assert!(parse("[packages]\nmax-gib = -1\n").is_err());
    }

    #[test]
    fn the_package_store_prefers_xdg_cache_home_then_home() {
        let p = package_store_from(Some("/xdg".into()), Some("/home/u".into())).unwrap();
        assert_eq!(p, PathBuf::from("/xdg/devsandbox/packages"));
        let p = package_store_from(None, Some("/home/u".into())).unwrap();
        assert_eq!(p, PathBuf::from("/home/u/.cache/devsandbox/packages"));
        assert!(package_store_from(None, None).is_err());
    }

    #[test]
    fn unknown_keys_are_ignored() {
        let c = parse("from-the-future = 1\n[serve]\nkeep-alive = true\nlater = \"x\"\n[other]\na = 1\n").unwrap();
        assert!(c.serve.keep_alive);
    }

    #[test]
    fn an_invalid_value_is_an_error() {
        assert!(parse("[serve]\nkeep-alive = \"yes\"").is_err());
        assert!(parse("not toml at all [").is_err());
    }

    #[test]
    fn loads_from_a_file() {
        let dir = std::env::temp_dir().join(format!("devsandbox-daemon-config-{}", std::process::id()));
        let path = dir.join("daemon.config.toml");
        assert_eq!(load_from(&path).unwrap(), DaemonConfig::default(), "missing: defaults");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "[serve]\nkeep-alive = true\n").unwrap();
        assert!(load_from(&path).unwrap().serve.keep_alive);
        std::fs::write(&path, "[serve]\nkeep-alive = 1\n").unwrap();
        let err = load_from(&path).unwrap_err();
        assert!(format!("{err:#}").contains("invalid daemon config"), "{err:#}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
