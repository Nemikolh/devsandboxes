//! The per-user global config, `<data>/devsandbox/daemon.config.toml`: settings
//! that belong to the user rather than to one `-C` config root (the daemon is
//! per user). Read by `devsandbox serve`; top-level so other per-user code can
//! read it too. Unknown keys are ignored so a file written for a newer binary
//! still loads in an older one.
//!
//! It also names the per-user files no container may reach (member key,
//! credentials, member CA, web devices, package store). They live here, not in `serve` or
//! `broker`, because the run pipeline guards them on every platform
//! (`key_guard`): a container that could write the credentials would approve
//! its own claims, the CA cert would get its own CA installed in the others,
//! the web devices would pair its own browser with the dashboard,
//! the package store would poison every other instance's installs.
#![cfg_attr(not(unix), allow(dead_code, reason = "only `serve` (unix-only) reads it so far"))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DaemonConfig {
    pub serve: ServeConfig,
    pub packages: PackagesConfig,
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
    Ok(data_dir_from(xdg_data_home, home)?.join("daemon.config.toml"))
}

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
pub const WEB_DEVICES: &str = "web-devices.json";
pub const MEMBER_CA_KEY: &str = "member-ca.key";
pub const MEMBER_CA_CERT: &str = "member-ca.toml";

pub fn credential_files(data: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for name in [CREDENTIALS, CREDENTIAL_STORE, ACCESS, ASKS, MEMBER_CA_KEY, MEMBER_CA_CERT, WEB_DEVICES] {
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

fn load_from(path: &Path) -> Result<DaemonConfig> {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse(&contents).with_context(|| format!("invalid daemon config {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DaemonConfig::default()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn parse(contents: &str) -> Result<DaemonConfig> {
    Ok(toml::from_str(contents)?)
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
