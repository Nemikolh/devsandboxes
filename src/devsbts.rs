//! The Tailscale sidecar (`devsbts/`) `build.rs` embeds for this target
//! (docs/architecture/web/server.md, *The tailnet node*). An empty blob
//! means it wasn't built (no `scripts/build-devsbts.sh` before `cargo
//! build`, or a target without one): `available` is false.
//!
//! `binary` extracts it on demand to `<cache>/devsandbox/devsbts/<sha256>/
//! devsbts` and returns that path. The dirs it creates are 0700; the
//! `<sha256>` dir, new or not, must be a real dir (not a symlink) owned by
//! this uid with mode exactly 0700, else it errors, so no other user can
//! swap the file. A file already there is reused only when it is a regular
//! file (not a symlink), mode exactly 0700, with that hash; any other is
//! replaced, never run. Writes go to a 0700 temp file in the same dir,
//! renamed over the path, so concurrent extractions each leave a whole
//! file. On Linux, a path just extracted can briefly fail to exec with
//! ETXTBSY (another thread's fork still holding the write fd): the spawner
//! retries.
//!
//! The node keeps its key and login in `state_dir`. `logged_in_before`
//! (false on any unreadable state) says it has joined a tailnet here, so a
//! `tailscale` start needs no login: only then is it the default reach.

use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};

const ZST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/devsbts.zst"));
const HASH: &str = include_str!(concat!(env!("OUT_DIR"), "/devsbts.sha256"));
const STATE_FILE: &str = "tailscaled.state";
const CURRENT_PROFILE: &str = "_current-profile";

pub fn available() -> bool {
    !HASH.is_empty()
}

pub fn binary() -> Result<PathBuf> {
    if !available() {
        bail!("the Tailscale sidecar isn't in this build (built without scripts/build-devsbts.sh)");
    }
    let root = cache_dir_from(std::env::var_os("XDG_CACHE_HOME"), std::env::var_os("HOME"))?;
    extract(&root, ZST, HASH)
}

pub fn state_dir() -> Result<PathBuf> {
    Ok(crate::daemon_config::tailnet_node_dir(&crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"))?))
}

pub fn logged_in(state: &[u8]) -> bool {
    let Ok(serde_json::Value::Object(keys)) = serde_json::from_slice(state) else { return false };
    keys.get(CURRENT_PROFILE).and_then(serde_json::Value::as_str).is_some_and(|profile| !profile.is_empty())
}

pub fn logged_in_before() -> bool {
    state_dir().and_then(|dir| Ok(fs::read(dir.join(STATE_FILE))?)).is_ok_and(|state| logged_in(&state))
}

fn cache_dir_from(xdg_cache_home: Option<OsString>, home: Option<OsString>) -> Result<PathBuf> {
    let base = xdg_cache_home
        .map(PathBuf::from)
        .or_else(|| home.map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine user cache dir ($XDG_CACHE_HOME or $HOME)")?;
    Ok(base.join("devsandbox/devsbts"))
}

fn extract(root: &Path, zst: &[u8], hash: &str) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .with_context(|| format!("cannot create {}", root.display()))?;
    let dir = root.join(hash);
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e),
    }
    .with_context(|| format!("cannot create {}", dir.display()))?;
    let meta = fs::symlink_metadata(&dir).with_context(|| format!("cannot read {}", dir.display()))?;
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o7777 != 0o700 {
        bail!("{} isn't a private dir of this user's (owned by it, mode 0700): not extracting the Tailscale sidecar there", dir.display());
    }
    let path = dir.join("devsbts");
    if is_intact(&path, hash) {
        return Ok(path);
    }
    let raw = decompress(zst)?;
    if sha256_hex(&raw) != hash {
        bail!("the embedded Tailscale sidecar doesn't match its hash {hash}");
    }
    static TEMPS: AtomicU64 = AtomicU64::new(0);
    let n = TEMPS.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".devsbts.{}.{n}", std::process::id()));
    let written = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(&raw)?;
            f.set_permissions(fs::Permissions::from_mode(0o700))?;
            f.sync_all()
        })
        .and_then(|()| fs::rename(&tmp, &path));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("cannot write {}", path.display()));
    }
    Ok(path)
}

fn is_intact(path: &Path, hash: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    if !meta.is_file() || meta.permissions().mode() & 0o7777 != 0o700 {
        return false;
    }
    fs::read(path).is_ok_and(|bytes| sha256_hex(&bytes) == hash)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes)[..])
}

fn decompress(zst: &[u8]) -> Result<Vec<u8>> {
    let mut src = zst;
    let mut dec = ruzstd::decoding::StreamingDecoder::new(&mut src)
        .map_err(|e| anyhow::anyhow!("the embedded Tailscale sidecar isn't valid zstd: {e}"))?;
    let mut out = Vec::new();
    dec.read_to_end(&mut out).context("cannot decompress the embedded Tailscale sidecar")?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;
    use std::process::Command;

    const FAKE: &[u8] = b"#!/bin/sh\necho devsbts-fake \"$@\"\n";

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsb-devsbts-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake(bytes: &[u8]) -> (Vec<u8>, String) {
        (zstd::encode_all(bytes, 19).unwrap(), sha256_hex(bytes))
    }

    fn run(path: &Path) -> String {
        loop {
            match Command::new(path).arg("--x").output() {
                Ok(out) => return String::from_utf8(out.stdout).unwrap(),
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::yield_now(),
                Err(e) => panic!("{}: {e}", path.display()),
            }
        }
    }

    #[test]
    fn the_node_has_logged_in_once_its_state_names_a_current_profile() {
        let state = |profile: &str| format!("{{\n  \"_current-profile\": {profile},\n  \"_machinekey\": \"cHJpdmtleQ==\"\n}}");
        assert!(logged_in(state("\"OGQ2Mg==\"").as_bytes()));
        for never in [state("\"\""), state("null"), state("3"), "{\"_machinekey\": \"cHJpdmtleQ==\"}".into(), "{}".into(), "[]".into(), "".into(), "{".into()] {
            assert!(!logged_in(never.as_bytes()), "{never}");
        }
    }

    #[test]
    fn the_embedded_blob_and_hash_agree() {
        assert_eq!(available(), !ZST.is_empty());
        if available() {
            assert_eq!(sha256_hex(&decompress(ZST).unwrap()), HASH);
        }
    }

    #[test]
    fn the_cache_dir_is_xdg_cache_home_else_home_dot_cache() {
        let at = |x: Option<&str>, h: Option<&str>| cache_dir_from(x.map(Into::into), h.map(Into::into));
        assert_eq!(at(Some("/x"), Some("/h")).unwrap(), PathBuf::from("/x/devsandbox/devsbts"));
        assert_eq!(at(None, Some("/h")).unwrap(), PathBuf::from("/h/.cache/devsandbox/devsbts"));
        assert!(at(None, None).is_err());
    }

    #[test]
    fn an_extracted_sidecar_is_private_and_runs() {
        let root = scratch("runs");
        let (zst, hash) = fake(FAKE);
        let path = extract(&root, &zst, &hash).unwrap();
        assert_eq!(path, root.join(&hash).join("devsbts"));
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(fs::metadata(root.join(&hash)).unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(run(&path), "devsbts-fake --x\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_matching_file_is_reused_as_is() {
        let root = scratch("reuse");
        let (zst, hash) = fake(FAKE);
        let path = extract(&root, &zst, &hash).unwrap();
        let before = fs::metadata(&path).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(extract(&root, &zst, &hash).unwrap(), path);
        let after = fs::metadata(&path).unwrap();
        assert_eq!((after.ino(), after.modified().unwrap()), (before.ino(), before.modified().unwrap()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tampered_or_loosened_file_is_rewritten() {
        let root = scratch("tamper");
        let (zst, hash) = fake(FAKE);
        let path = extract(&root, &zst, &hash).unwrap();
        fs::write(&path, b"#!/bin/sh\necho evil\n").unwrap();
        extract(&root, &zst, &hash).unwrap();
        assert_eq!(fs::read(&path).unwrap(), FAKE);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o777)).unwrap();
        extract(&root, &zst, &hash).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o700);
        assert_eq!(run(&path), "devsbts-fake --x\n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlink_in_the_files_place_is_replaced_never_followed() {
        let root = scratch("symfile");
        let (zst, hash) = fake(FAKE);
        let target = root.join("elsewhere");
        fs::write(&target, FAKE).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        fs::DirBuilder::new().mode(0o700).create(root.join(&hash)).unwrap();
        let path = root.join(&hash).join("devsbts");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(!is_intact(&path, &hash));
        assert_eq!(extract(&root, &zst, &hash).unwrap(), path);
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(fs::read(&path).unwrap(), FAKE);
        assert_eq!(fs::read(&target).unwrap(), FAKE);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_hash_dir_open_to_others_is_refused() {
        let root = scratch("opendir");
        let (zst, hash) = fake(FAKE);
        fs::create_dir(root.join(&hash)).unwrap();
        fs::set_permissions(root.join(&hash), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(extract(&root, &zst, &hash).is_err());
        assert!(!root.join(&hash).join("devsbts").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlinked_hash_dir_is_refused() {
        let root = scratch("symdir");
        let (zst, hash) = fake(FAKE);
        let real = root.join("real");
        fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        std::os::unix::fs::symlink(&real, root.join(&hash)).unwrap();
        assert!(extract(&root, &zst, &hash).is_err());
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_embedded_sidecar_extracts_and_runs() {
        if !available() {
            return;
        }
        let root = scratch("real");
        let path = extract(&root, ZST, HASH).unwrap();
        let status = loop {
            match Command::new(&path).stdin(std::process::Stdio::null()).output() {
                Ok(out) => break out.status,
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) => std::thread::yield_now(),
                Err(e) => panic!("{}: {e}", path.display()),
            }
        };
        assert_eq!(status.code(), Some(2), "devsbts with no args exits with its usage");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_blob_that_doesnt_match_its_hash_writes_nothing() {
        let root = scratch("mismatch");
        let (zst, _) = fake(FAKE);
        let other = sha256_hex(b"something else");
        assert!(extract(&root, &zst, &other).is_err());
        assert_eq!(fs::read_dir(root.join(&other)).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_extractions_each_leave_a_whole_file() {
        let root = scratch("concurrent");
        let mut body = FAKE.to_vec();
        body.extend(std::iter::repeat_n(b'#', 4 << 20));
        body.push(b'\n');
        let (zst, hash) = fake(&body);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        let path = extract(&root, &zst, &hash).unwrap();
                        assert_eq!(sha256_hex(&fs::read(&path).unwrap()), hash);
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
        });
        let names: Vec<_> = fs::read_dir(root.join(&hash)).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["devsbts"]);
        let _ = fs::remove_dir_all(&root);
    }
}
