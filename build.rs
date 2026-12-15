//! Embeds prebuilt devsbd helpers (docs/architecture/helper/overview.md). Never invokes
//! cargo itself: helpers come from `DEVSANDBOX_DEVSBD_DIR`
//! (`<arch>/devsbd`), built separately by `scripts/build-devsbd.sh` or CI.
//! A missing helper yields an empty blob so plain `cargo build`/`cargo
//! install` still work; the runtime treats that as "helper unavailable".
//! `DEVSANDBOX_DEVSBD_REQUIRED=1` turns a missing/empty helper into a build
//! error (CI, where a release must ship the helper).
//!
//! The helper can't know its own hash, so the sha256 of the unpatched binary
//! is written into its `BUILD_HASH` slot (devsbd/src/main.rs, whose bytes
//! `MARKER` + `PLACEHOLDER` must match) before compression; `devsbd version`
//! then reports exactly `devsbd::hash(arch)`. Exactly one slot must exist: zero
//! is a stale or foreign binary, several leave it unclear which copy the
//! helper reads.
//!
//! Reruns are scoped so a no-change build recompiles nothing: a missing path
//! is never watched (`rerun-if-changed` on it is always stale; the empty arch
//! dir is watched instead, not an ancestor like `target/` that every build
//! modifies), and outputs are only rewritten when their bytes differ (a write
//! bumps the mtime `include_bytes!` fingerprints).
//!
//! Also stamps this build for the fleet link's `Hello`
//! (`serve::fleet::update::HELLO`): `DEVSANDBOX_BUILD_GIT`, the short git
//! hash of `HEAD` (`unknown` without git or a repo: never a build failure),
//! `DEVSANDBOX_BUILD_KIND`, `published` when `DEVSANDBOX_PUBLISHED=1`
//! (the release workflow's build of a tagged version) else `dev`, and
//! `DEVSANDBOX_BUILD_PLATFORM`, the target's `<os>/<arch>` as
//! `std::env::consts` names them (`linux/x86_64`). The git hash is watched
//! through `HEAD`, the ref it names (worktree-aware, via `git rev-parse
//! --git-path`) and `packed-refs`, so a commit or checkout reruns the script.
//!
//! Embeds the web dashboard's built page (`embed_web`) as the helper is:
//! never built here, `DEVSANDBOX_WEB_DIR` holds Vite's output
//! (`scripts/build-web.sh`), every file under it becomes a row of
//! `web_assets.rs`'s `ASSETS` (URL path, `include_bytes!`, content type).
//! A missing dir is an empty table; `DEVSANDBOX_WEB_REQUIRED=1` makes a
//! table without `/index.html` a build error. Symlinks are never followed
//! and names that aren't UTF-8 can't be URL paths: both are left out with
//! a warning, or a build error under `DEVSANDBOX_WEB_REQUIRED=1`. The dir
//! is watched (created empty when missing, as the helper's arch dir), so a
//! rebuilt page reruns the script.

use sha2::{Digest, Sha256};
use std::process::Command;
use std::{env, fs, path::Path, path::PathBuf};

fn main() {
    stamp_build();
    embed_web();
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
