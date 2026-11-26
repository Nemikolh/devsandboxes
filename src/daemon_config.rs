//! The per-user global config, `<data>/devsandbox/daemon.config.toml`: settings
//! that belong to the user rather than to one `-C` config root (the daemon is
//! per user). Read by `devsandbox serve`; top-level so other per-user code can
//! read it too.
// Only `serve` (unix-only) reads it so far.
#![cfg_attr(not(unix), allow(dead_code))]

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

/// Unknown keys are ignored (no `deny_unknown_fields`) so a file written for a
/// newer binary still loads in an older one.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct DaemonConfig {
    pub serve: ServeConfig,
    pub packages: PackagesConfig,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ServeConfig {
    /// No idle exit, as `serve --keep-alive`.
    pub keep_alive: bool,
}

/// The package cache's store (`broker::packages`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct PackagesConfig {
    /// The store's cap in GiB; past it the least recently used tarballs go.
    pub max_gib: u64,
}

impl Default for PackagesConfig {
    fn default() -> Self {
        PackagesConfig { max_gib: 20 }
    }
}

impl PackagesConfig {
    // Nothing opens the store outside tests yet.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn max_bytes(&self) -> u64 {
        self.max_gib.saturating_mul(1 << 30)
    }
}

/// [`path_from`] over the process env.
pub fn path() -> Result<PathBuf> {
    path_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))
}

/// `<data>/devsandbox/daemon.config.toml`, next to `state.toml`.
fn path_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    Ok(data_dir_from(xdg_data_home, home)?.join("daemon.config.toml"))
}

/// `<data>/devsandbox`, the dir of `state.toml`: `State::path`'s base-dir logic
/// over the given `$XDG_DATA_HOME` / `$HOME`. Shared by the daemon's other
/// per-user files (`serve::forward_store`).
pub fn data_dir_from(xdg_data_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let base = xdg_data_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".local/share")))
        .context("cannot determine user data dir ($XDG_DATA_HOME or $HOME)")?;
    Ok(base.join("devsandbox"))
}

/// `member.key` in the data dir `data` (`<data>/devsandbox`, next to
/// `member.toml`): this member's private key (fleet identity,
/// `serve::fleet::identity::FileKeyStore`). Here, not in `serve`, because
/// the run pipeline guards it on every platform (`key_guard`).
pub fn member_key(data: &Path) -> PathBuf {
    data.join(MEMBER_KEY)
}

pub const MEMBER_KEY: &str = "member.key";

/// The sibling of the key file `key` named with `suffix` appended
/// (`member.key.next`, `member.key.lock`).
pub fn member_key_sibling(key: &Path, suffix: &str) -> PathBuf {
    let mut name = key.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    key.with_file_name(name)
}

/// Every file of the member key at `key`: the key, a pending rotation's
/// next key (`.next`) and the lock both are made under (`.lock`).
pub fn member_key_files(key: &Path) -> [PathBuf; 3] {
    [key.to_path_buf(), member_key_sibling(key, ".next"), member_key_sibling(key, ".lock")]
}

/// The home's credentials (`credentials::home`): grants and approved
/// claims. No secret in it, but a container that could write it would
/// approve its own claims.
pub const CREDENTIALS: &str = "credentials.toml";
/// The file store's secrets (`credentials::store`), 0600.
pub const CREDENTIAL_STORE: &str = "credentials-store.toml";
/// Reserved for the broker's remembered answers (credential-broker,
/// *Permission requests*), guarded before anything writes it.
pub const ACCESS: &str = "access.json";
/// The member CA's key (`credentials::ca`), 0600.
pub const MEMBER_CA_KEY: &str = "member-ca.key";
/// The member CA's cert and the hosts it covers (`credentials::ca`),
/// written under `member-ca.lock` like the key. Public, but a container
/// that could write it would get its own CA installed in the others.
pub const MEMBER_CA_CERT: &str = "member-ca.toml";

/// Every credential-broker file in the data dir `data` no container may
/// reach, with the locks they're written under (`serve::locked_file`'s
/// `<stem>.lock`).
pub fn credential_files(data: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for name in [CREDENTIALS, CREDENTIAL_STORE, ACCESS, MEMBER_CA_KEY, MEMBER_CA_CERT] {
        let file = data.join(name);
        let lock = file.with_extension("lock");
        files.push(file);
        if !files.contains(&lock) {
            files.push(lock);
        }
    }
    files
}

/// [`package_store_from`] over the process env.
pub fn package_store() -> Result<PathBuf> {
    package_store_from(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))
}

/// `<cache>/devsandbox/packages` (`$XDG_CACHE_HOME`, else `~/.cache`): the
/// package cache's store, one per machine. Here, not in `broker`, because
/// the run pipeline guards it on every platform (`key_guard`): a container
/// that could write it would poison every other instance's installs.
pub fn package_store_from(xdg_cache_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let base = xdg_cache_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine user cache dir ($XDG_CACHE_HOME or $HOME)")?;
    Ok(base.join("devsandbox/packages"))
}

/// The global config; a missing file is the defaults.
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
    fn member_key_files_sit_in_the_data_dir() {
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
                "member-ca.key",
                "member-ca.lock",
                "member-ca.toml"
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
