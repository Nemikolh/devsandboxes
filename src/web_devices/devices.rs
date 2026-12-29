//! `<data>/devsandbox/web-devices.json`: the paired devices. A device's
//! token is its cookie and is never stored, only its SHA-256, so a read of
//! the file lets no one in; a write could add a device, so the file is
//! 0600 and among `daemon_config::credential_files`, which `key_guard`
//! keeps out of every container. Every write is a read-modify-write under
//! the sibling `web-devices.lock` (`serve::locked_file::update_private`):
//! two daemons overlap during a handoff. A file that doesn't parse is an
//! error, never replaced, so no write drops the devices it held.
//! `last_seen` is written at most every [`LAST_SEEN_EVERY`] seconds, so
//! most verifies only read.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const VERSION: u32 = 1;
pub const LAST_SEEN_EVERY: u64 = 3600;
pub const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub paired: u64,
    pub last_seen: u64,
    pub host_terminals: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidName {
    Empty,
    TooLong,
    Control,
}

impl std::fmt::Display for InvalidName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InvalidName::Empty => f.write_str("a device name can't be empty"),
            InvalidName::TooLong => write!(f, "a device name is at most {MAX_NAME_CHARS} characters"),
            InvalidName::Control => f.write_str("a device name can't hold control or invisible formatting characters"),
        }
    }
}

impl std::error::Error for InvalidName {}

pub fn device_name(raw: &str) -> Result<String, InvalidName> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(InvalidName::Empty);
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(InvalidName::TooLong);
    }
    if name.chars().any(hidden) {
        return Err(InvalidName::Control);
    }
    Ok(name.to_string())
}

pub fn hidden(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{061C}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}'
                | '\u{E0000}'..='\u{E007F}'
        )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Stored {
    id: String,
    name: String,
    paired: u64,
    last_seen: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    host_terminals: bool,
    token_sha256: String,
}

impl Stored {
    fn view(&self) -> Device {
        Device {
            id: self.id.clone(),
            name: self.name.clone(),
            paired: self.paired,
            last_seen: self.last_seen,
            host_terminals: self.host_terminals,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Doc {
    version: u32,
    #[serde(default)]
    devices: Vec<Stored>,
}

fn parse(text: &str) -> Result<Vec<Stored>> {
    let doc: Doc = serde_json::from_str(text)?;
    if doc.version != VERSION {
        bail!("unsupported version {} (expected {VERSION})", doc.version);
    }
    Ok(doc.devices)
}

fn serialize(devices: &[Stored]) -> Result<String> {
    let doc = Doc { version: VERSION, devices: devices.to_vec() };
    Ok(serde_json::to_string_pretty(&doc).context("cannot serialize web devices")? + "\n")
}

fn load(path: &Path) -> Result<Vec<Stored>> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse(&text).with_context(|| format!("invalid {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn token_sha256(token: &str) -> String {
    hex::encode(&Sha256::digest(token.as_bytes())[..])
}

pub struct Devices {
    path: PathBuf,
}

impl Devices {
    pub fn new(data: &Path) -> Devices {
        Devices::at(data.join(crate::daemon_config::WEB_DEVICES))
    }

    pub fn at(path: PathBuf) -> Devices {
        Devices { path }
    }

    fn update<T>(&self, f: impl FnOnce(&mut Vec<Stored>) -> T) -> Result<T> {
        crate::serve::locked_file::update_private(&self.path, load, |d: &Vec<Stored>| serialize(d), f)
    }

    pub fn mint(&self, name: &str, now: u64) -> Result<(Device, String)> {
        let name = device_name(name)?;
        let token = super::random_hex32()?;
        let id = crate::broker::fresh_id("D-").map_err(anyhow::Error::msg)?;
        let stored = Stored { id, name, paired: now, last_seen: now, host_terminals: false, token_sha256: token_sha256(&token) };
        let device = stored.view();
        self.update(|devices| devices.push(stored))?;
        Ok((device, token))
    }

    pub fn list(&self) -> Result<Vec<Device>> {
        Ok(load(&self.path)?.iter().map(Stored::view).collect())
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<Option<Device>> {
        let name = device_name(name)?;
        self.update(|devices| {
            let device = devices.iter_mut().find(|d| d.id == id)?;
            device.name = name;
            Some(device.view())
        })
    }

    pub fn set_host_terminals(&self, id: &str, on: bool) -> Result<Option<Device>> {
        self.update(|devices| {
            let device = devices.iter_mut().find(|d| d.id == id)?;
            device.host_terminals = on;
            Some(device.view())
        })
    }

    pub fn revoke(&self, id: &str) -> Result<bool> {
        self.update(|devices| {
            let before = devices.len();
            devices.retain(|d| d.id != id);
            devices.len() < before
        })
    }

    pub fn verify(&self, token: &str, now: u64) -> Result<Option<Device>> {
        let hash = token_sha256(token);
        let Some(device) = load(&self.path)?.into_iter().find(|d| d.token_sha256 == hash) else {
            return Ok(None);
        };
        if now.saturating_sub(device.last_seen) <= LAST_SEEN_EVERY {
            return Ok(Some(device.view()));
        }
        self.update(|devices| {
            let device = devices.iter_mut().find(|d| d.token_sha256 == hash)?;
            device.last_seen = device.last_seen.max(now);
            Some(device.view())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> (PathBuf, Devices) {
        let dir = std::env::temp_dir().join(format!("dsv-web-devices-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let devices = Devices::new(&dir);
        (dir, devices)
    }

    #[test]
    fn a_missing_file_is_no_devices() {
        let (dir, devices) = fixture("missing");
        assert_eq!(devices.list().unwrap(), []);
        assert_eq!(devices.verify("x", 1).unwrap(), None);
        assert!(!devices.revoke("D-AAAAAAAAAAAA").unwrap());
        assert!(!dir.join("web-devices.json").exists(), "nothing changed, nothing written");
    }

    #[test]
    fn mint_stores_the_hash_not_the_token_in_a_0600_file() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, devices) = fixture("mint");
        let (device, token) = devices.mint("  iPhone · Safari ", 100).unwrap();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()), "{token}");
        assert!(device.id.starts_with("D-") && device.id.len() == 14, "{}", device.id);
        assert_eq!((device.name.as_str(), device.paired, device.last_seen), ("iPhone · Safari", 100, 100));
        let path = dir.join("web-devices.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&token), "{text}");
        assert!(text.contains(&token_sha256(&token)), "{text}");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o600);
        assert!(dir.join("web-devices.lock").exists());
        assert_eq!(devices.list().unwrap(), std::slice::from_ref(&device));
        assert_eq!(devices.verify(&token, 100).unwrap().map(|d| d.id), Some(device.id));
        assert_eq!(devices.verify(&token_sha256(&token), 100).unwrap(), None, "the hash isn't a token");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_writes_last_seen_only_after_an_hour() {
        let (dir, devices) = fixture("last-seen");
        let (device, token) = devices.mint("phone", 1000).unwrap();
        let path = dir.join("web-devices.json");
        let written = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(devices.verify(&token, 1000 + LAST_SEEN_EVERY).unwrap().map(|d| d.id), Some(device.id.clone()));
        assert_eq!(devices.list().unwrap()[0].last_seen, 1000);
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), written);
        assert_eq!(devices.verify(&token, 1001 + LAST_SEEN_EVERY).unwrap().map(|d| d.id), Some(device.id));
        assert_eq!(devices.list().unwrap()[0].last_seen, 1001 + LAST_SEEN_EVERY);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn host_terminals_are_off_at_pairing_and_one_devices_own() {
        let (dir, devices) = fixture("host-terminals");
        let (phone, token) = devices.mint("phone", 1).unwrap();
        let (other, others) = devices.mint("phone", 1).unwrap();
        assert!(!phone.host_terminals);
        let allowed = |token: &str| devices.verify(token, 1).unwrap().unwrap().host_terminals;
        assert!(!allowed(&token));
        assert!(devices.set_host_terminals(&phone.id, true).unwrap().unwrap().host_terminals);
        assert_eq!((allowed(&token), allowed(&others)), (true, false));
        assert!(devices.rename(&other.id, "tablet").unwrap().is_some_and(|d| !d.host_terminals));
        assert!(!devices.set_host_terminals(&phone.id, false).unwrap().unwrap().host_terminals);
        assert!(!allowed(&token));
        assert_eq!(devices.set_host_terminals("phone", true).unwrap(), None, "by id alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_validates_and_finds_by_id() {
        let (dir, devices) = fixture("rename");
        let (device, _) = devices.mint("phone", 1).unwrap();
        let renamed = devices.rename(&device.id, " laptop ").unwrap().unwrap();
        assert_eq!(renamed.name, "laptop");
        assert_eq!(devices.list().unwrap(), [renamed]);
        assert_eq!(devices.rename("D-ZZZZZZZZZZZZ", "x").unwrap(), None);
        for (bad, why) in [("   ", InvalidName::Empty), ("a\nb", InvalidName::Control), ("\u{7f}", InvalidName::Control)] {
            let err = devices.rename(&device.id, bad).unwrap_err();
            assert_eq!(err.downcast_ref::<InvalidName>(), Some(&why), "{bad:?}");
        }
        assert_eq!(device_name(&"é".repeat(64)).unwrap(), "é".repeat(64));
        assert_eq!(device_name(&"é".repeat(65)), Err(InvalidName::TooLong));
        assert!(InvalidName::TooLong.to_string().contains(&MAX_NAME_CHARS.to_string()));
        for c in [
            '\u{00AD}', '\u{061C}', '\u{180E}', '\u{200B}', '\u{200F}', '\u{2028}', '\u{2029}', '\u{202A}', '\u{202E}', '\u{2060}',
            '\u{2069}', '\u{FEFF}', '\u{E0000}', '\u{E007F}',
        ] {
            assert_eq!(device_name(&format!("iPhone{c}· Safari")), Err(InvalidName::Control), "U+{:04X}", c as u32);
        }
        assert_eq!(device_name("Pixel 8 · Chrome — café").unwrap(), "Pixel 8 · Chrome — café");
        assert!(devices.mint("", 1).unwrap_err().downcast_ref::<InvalidName>().is_some());
        assert_eq!(devices.list().unwrap()[0].name, "laptop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_revoked_device_no_longer_verifies() {
        let (dir, devices) = fixture("revoke");
        let (one, one_token) = devices.mint("one", 1).unwrap();
        let (two, two_token) = devices.mint("two", 1).unwrap();
        assert!(devices.revoke(&one.id).unwrap());
        assert!(!devices.revoke(&one.id).unwrap());
        assert_eq!(devices.verify(&one_token, 1).unwrap(), None);
        assert_eq!(devices.verify(&two_token, 1).unwrap().map(|d| d.id), Some(two.id.clone()));
        assert_eq!(devices.list().unwrap(), [two]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_malformed_file_is_an_error_and_stays() {
        let (dir, devices) = fixture("malformed");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("web-devices.json");
        for text in ["{", "{\"version\": 2}", "{\"version\": 1, \"bogus\": 1}"] {
            std::fs::write(&path, text).unwrap();
            assert!(format!("{:#}", devices.list().unwrap_err()).contains("invalid"), "{text}");
            assert!(devices.verify("x", 1).is_err());
            assert!(devices.mint("phone", 1).is_err());
            assert!(devices.revoke("D-AAAAAAAAAAAA").is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
