//! Embeds the prebuilt devsbd helpers (docs/architecture/helper/overview.md,
//! *Embedding*), the web dashboard's built page (`embed_web`) and the
//! target's Tailscale sidecar (`embed_devsbts`; both
//! docs/architecture/web/server.md), and stamps this build for the fleet
//! link's `Hello` (`stamp_build`, docs/architecture/daemon/fleet.md). Never
//! builds any: they come from `DEVSANDBOX_DEVSBD_DIR`, `DEVSANDBOX_WEB_DIR`
//! and `DEVSANDBOX_DEVSBTS_DIR` (`scripts/build-*.sh`, or CI). A missing one
//! embeds as an empty blob or table so plain `cargo build`/`cargo install`
//! still work; `DEVSANDBOX_*_REQUIRED=1` makes it a build error (CI,
//! releases). A failed git lookup stamps `unknown`, never a build failure.
//!
//! The helper can't know its own hash, so the sha256 of the unpatched
//! binary is written into its `BUILD_HASH` slot before compression:
//! `MARKER` + `PLACEHOLDER` must match devsbd/src/main.rs's bytes, and
//! exactly one slot must exist: zero is a stale or foreign binary, several
//! leave it unclear which copy the helper reads. The sidecar goes in byte
//! for byte: a darwin/arm64 Go binary carries an ad-hoc code signature
//! that any patch breaks. A no-change build reruns nothing
//! (docs/development.md, *Building*).

use sha2::{Digest, Sha256};
use std::process::Command;
use std::{env, fs, path::Path, path::PathBuf};

fn main() {
    stamp_build();
    embed_web();
    embed_devsbts();
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_DEVSBD_DIR");
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_DEVSBD_REQUIRED");
    let required = env::var_os("DEVSANDBOX_DEVSBD_REQUIRED").is_some_and(|v| v == "1");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dir = env::var_os("DEVSANDBOX_DEVSBD_DIR").map(PathBuf::from);
    for arch in ["x86_64", "aarch64"] {
        let bin = dir.as_ref().map(|d| d.join(arch).join("devsbd"));
        let raw = match &bin {
            Some(p) => {
                let arch_dir = p.parent().expect("<dir>/<arch>/devsbd has a parent");
                if p.exists() {
                    println!("cargo:rerun-if-changed={}", p.display());
                } else if fs::create_dir_all(arch_dir).is_ok() {
                    println!("cargo:rerun-if-changed={}", arch_dir.display());
                } else {
                    println!("cargo:rerun-if-changed={}", p.display());
                }
                fs::read(p).unwrap_or_default()
            }
            None => Vec::new(),
        };
        if raw.is_empty() && required {
            panic!(
                "DEVSANDBOX_DEVSBD_REQUIRED=1 but no devsbd helper for {arch}: {} is missing or \
                 empty; run scripts/build-devsbd.sh",
                bin.as_ref().map_or_else(
                    || "DEVSANDBOX_DEVSBD_DIR (unset)".to_string(),
                    |p| p.display().to_string()
                )
            );
        }
        let (zst, hash) = if raw.is_empty() {
            (Vec::new(), String::new())
        } else {
            let hash: String = Sha256::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
            let patched = patch_hash(raw, &hash, arch);
            let zst = zstd::encode_all(&patched[..], 19).expect("zstd compress devsbd");
            (zst, hash)
        };
        write_if_changed(&out.join(format!("devsbd-{arch}.zst")), &zst);
        write_if_changed(&out.join(format!("devsbd-{arch}.sha256")), hash.as_bytes());
    }
}

fn stamp_build() {
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_PUBLISHED");
    let published = env::var_os("DEVSANDBOX_PUBLISHED").is_some_and(|v| v == "1");
    println!("cargo:rustc-env=DEVSANDBOX_BUILD_KIND={}", if published { "published" } else { "dev" });
    let cfg = |key: &str| env::var(key).unwrap_or_else(|_| "unknown".into());
    println!("cargo:rustc-env=DEVSANDBOX_BUILD_PLATFORM={}/{}", cfg("CARGO_CFG_TARGET_OS"), cfg("CARGO_CFG_TARGET_ARCH"));
    let git = |args: &[&str]| -> Option<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(env::var_os("CARGO_MANIFEST_DIR")?)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        out.status.success().then(|| text.trim().to_string()).filter(|t| !t.is_empty())
    };
    let hash = git(&["rev-parse", "--short=12", "HEAD"])
        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=DEVSANDBOX_BUILD_GIT={hash}");
    let mut watched = vec![git(&["rev-parse", "--git-path", "HEAD"]), git(&["rev-parse", "--git-path", "packed-refs"])];
    if let Some(head_ref) = git(&["symbolic-ref", "-q", "HEAD"]) {
        watched.push(git(&["rev-parse", "--git-path", &head_ref]));
    }
    let root = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_default();
    for path in watched.into_iter().flatten() {
        let path = root.join(path);
        if path.exists() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn embed_devsbts() {
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_DEVSBTS_DIR");
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_DEVSBTS_REQUIRED");
    let required = env::var_os("DEVSANDBOX_DEVSBTS_REQUIRED").is_some_and(|v| v == "1");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let target = go_target(&env::var("CARGO_CFG_TARGET_OS").unwrap_or_default(), &env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default());
    let dir = env::var_os("DEVSANDBOX_DEVSBTS_DIR").map(PathBuf::from);
    let bin = target.as_ref().and_then(|t| dir.as_ref().map(|d| d.join(t).join("devsbts")));
    let raw = match &bin {
        Some(p) => {
            let target_dir = p.parent().expect("<dir>/<goos>-<goarch>/devsbts has a parent");
            if p.exists() {
                println!("cargo:rerun-if-changed={}", p.display());
            } else if fs::create_dir_all(target_dir).is_ok() {
                println!("cargo:rerun-if-changed={}", target_dir.display());
            } else {
                println!("cargo:rerun-if-changed={}", p.display());
            }
            fs::read(p).unwrap_or_default()
        }
        None => Vec::new(),
    };
    if let Some(target) = &target
        && raw.is_empty()
        && required
    {
        panic!(
            "DEVSANDBOX_DEVSBTS_REQUIRED=1 but no devsbts sidecar for {target}: {} is missing or \
             empty; run scripts/build-devsbts.sh",
            bin.as_ref().map_or_else(
                || "DEVSANDBOX_DEVSBTS_DIR (unset)".to_string(),
                |p| p.display().to_string()
            )
        );
    }
    let (zst_path, hash_path) = (out.join("devsbts.zst"), out.join("devsbts.sha256"));
    if raw.is_empty() {
        write_if_changed(&zst_path, &[]);
        write_if_changed(&hash_path, &[]);
        return;
    }
    let hash: String = Sha256::digest(&raw).iter().map(|b| format!("{b:02x}")).collect();
    let embedded = fs::read(&hash_path).is_ok_and(|h| h == hash.as_bytes())
        && fs::metadata(&zst_path).is_ok_and(|m| m.len() > 0);
    if embedded {
        return;
    }
    write_if_changed(&zst_path, &zstd::encode_all(&raw[..], 19).expect("zstd compress devsbts"));
    write_if_changed(&hash_path, hash.as_bytes());
}

fn go_target(os: &str, arch: &str) -> Option<String> {
    let goos = match os {
        "macos" => "darwin",
        "linux" => "linux",
        _ => return None,
    };
    let goarch = match arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return None,
    };
    Some(format!("{goos}-{goarch}"))
}

fn embed_web() {
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_WEB_DIR");
    println!("cargo:rerun-if-env-changed=DEVSANDBOX_WEB_REQUIRED");
    let required = env::var_os("DEVSANDBOX_WEB_REQUIRED").is_some_and(|v| v == "1");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dir = env::var_os("DEVSANDBOX_WEB_DIR").map(PathBuf::from);
    let mut files = Vec::new();
    if let Some(dir) = &dir {
        if dir.exists() || fs::create_dir_all(dir).is_ok() {
            println!("cargo:rerun-if-changed={}", dir.display());
        }
        if let Ok(root) = fs::canonicalize(dir) {
            walk_web(&root, &root, &mut files, required);
        }
    }
    files.sort();
    if required && !files.iter().any(|(url, _)| url == "/index.html") {
        panic!(
            "DEVSANDBOX_WEB_REQUIRED=1 but no web page: {} has no index.html; run scripts/build-web.sh",
            dir.map_or_else(|| "DEVSANDBOX_WEB_DIR (unset)".to_string(), |d| d.display().to_string())
        );
    }
    let mut table = String::from("pub static ASSETS: &[Asset] = &[\n");
    for (url, path) in &files {
        table.push_str(&format!("    ({url:?}, include_bytes!({path:?}), {:?}),\n", content_type(url)));
    }
    table.push_str("];\n");
    write_if_changed(&out.join("web_assets.rs"), table.as_bytes());
}

fn walk_web(root: &Path, dir: &Path, files: &mut Vec<(String, String)>, required: bool) {
    let refuse = |path: &Path, why: &str| {
        if required {
            panic!("DEVSANDBOX_WEB_REQUIRED=1 but {} {why}; rerun scripts/build-web.sh", path.display());
        }
        println!("cargo:warning=web page: {} {why}: not embedded", path.display());
    };
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            refuse(&path, "is a symlink");
            continue;
        }
        if kind.is_dir() {
            walk_web(root, &path, files, required);
            continue;
        }
        let Ok(rel) = path.strip_prefix(root) else { continue };
        let parts: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
        match (parts, path.to_str()) {
            (Some(parts), Some(abs)) => files.push((format!("/{}", parts.join("/")), abs.to_string())),
            _ => refuse(&path, "has a name that isn't UTF-8"),
        }
    }
}

fn content_type(url: &str) -> &'static str {
    match url.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("json") => "application/json",
        _ => "application/octet-stream",
    }
}

fn write_if_changed(path: &Path, bytes: &[u8]) {
    if fs::read(path).ok().as_deref() != Some(bytes) {
        fs::write(path, bytes).unwrap();
    }
}

const MARKER: &[u8] = b"DEVSBD_BUILD_HASH:";
const PLACEHOLDER: &[u8] = b"unpatched-devsbd-build-hash-placeholder-------------------------";

fn patch_hash(mut bin: Vec<u8>, hash: &str, arch: &str) -> Vec<u8> {
    let slot = [MARKER, PLACEHOLDER].concat();
    let hits: Vec<usize> = bin
        .windows(slot.len())
        .enumerate()
        .filter(|(_, w)| *w == slot)
        .map(|(i, _)| i)
        .collect();
    let [at] = hits[..] else {
        panic!(
            "devsbd {arch}: expected 1 BUILD_HASH slot, found {}; rerun scripts/build-devsbd.sh",
            hits.len()
        );
    };
    let start = at + MARKER.len();
    bin[start..start + PLACEHOLDER.len()].copy_from_slice(hash.as_bytes());
    bin
}
