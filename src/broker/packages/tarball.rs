//! Which paths on a cache host name an immutable tarball: the only
//! requests the store keeps (docs/architecture/daemon/package-cache.md).
//! Everything else on these hosts (npm packuments, cargo's sparse index on
//! `index.crates.io`, search, audit) is metadata that changes, so it is
//! passed through.
//!
//! - npm and yarn (`registry.npmjs.org`, `registry.yarnpkg.com`):
//!   `/<name>/-/<file>.tgz`, `<name>` a package or `@scope/pkg` (also
//!   `@scope%2fpkg`, which older lockfiles carry). A published version's
//!   tarball can't be replaced: npm refuses to reuse a version.
//! - crates.io (`static.crates.io`): `/crates/<name>/<version>/download`,
//!   what cargo fetches since the index's `config.json` `dl` is
//!   `https://static.crates.io/crates` with no markers (cargo appends
//!   `/{crate}/{version}/download`), and `/crates/<name>/<name>-<version>.crate`,
//!   the object crates.io's API redirects to. crates.io never replaces a
//!   published version's file.
//!
//! A query string or an odd segment (empty, `.`, `..`, other percent
//! escapes) is never a tarball: what isn't recognized is passed through,
//! never kept under a guessed key.

/// Whether a request for origin-form `path` on `host` fetches an immutable
/// tarball.
pub fn is_tarball(host: &str, path: &str) -> bool {
    if path.contains('?') {
        return false;
    }
    let Some(path) = path.strip_prefix('/') else { return false };
    match host.to_ascii_lowercase().as_str() {
        "registry.npmjs.org" | "registry.yarnpkg.com" => npm(path),
        "static.crates.io" => crate_file(path),
        _ => false,
    }
}

fn npm(path: &str) -> bool {
    let Some((name, file)) = path.split_once("/-/") else { return false };
    let name_ok = match name.strip_prefix('@') {
        Some(scoped) => {
            let lower = scoped.to_ascii_lowercase();
            let split = lower.split_once('/').or_else(|| lower.split_once("%2f"));
            split.is_some_and(|(scope, pkg)| segment(scope) && segment(pkg))
        }
        None => segment(name),
    };
    name_ok && file.strip_suffix(".tgz").is_some_and(segment)
}

fn crate_file(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    match parts.as_slice() {
        ["crates", name, version, "download"] => segment(name) && segment(version),
        ["crates", name, file] => file
            .strip_suffix(".crate")
            .and_then(|f| f.strip_prefix(name))
            .and_then(|f| f.strip_prefix('-'))
            .is_some_and(|version| segment(name) && segment(version)),
        _ => false,
    }
}

/// One path segment of a name, version or file: no `/`, no percent escape,
/// not `.` or `..`.
fn segment(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~+".contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_tarballs() {
        for path in [
            "/left-pad/-/left-pad-1.3.0.tgz",
            "/@types/node/-/node-20.0.0.tgz",
            "/@types%2fnode/-/node-20.0.0.tgz",
            "/@types%2Fnode/-/node-20.0.0.tgz",
            "/esbuild/-/esbuild-0.21.0-beta.1.tgz",
        ] {
            assert!(is_tarball("registry.npmjs.org", path), "{path}");
            assert!(is_tarball("registry.yarnpkg.com", path), "{path}");
        }
        assert!(is_tarball("Registry.NPMJS.org", "/a/-/a-1.0.0.tgz"));
        for path in [
            "/left-pad",
            "/@types%2fnode",
            "/@types/node",
            "/left-pad/-/left-pad-1.3.0.tgz?x=1",
            "/left-pad/-/left-pad-1.3.0.tar",
            "/left-pad/-/.tgz",
            "/left-pad/-/sub/left-pad-1.3.0.tgz",
            "/../-/a-1.0.0.tgz",
            "/@/node/-/node-1.0.0.tgz",
            "/@types/-/node-1.0.0.tgz",
            "/a%2e/-/a-1.0.0.tgz",
            "/-/v1/search",
            "/-/npm/v1/security/advisories/bulk",
        ] {
            assert!(!is_tarball("registry.npmjs.org", path), "{path}");
        }
    }

    #[test]
    fn crates_downloads() {
        for path in ["/crates/serde/1.0.200/download", "/crates/serde/serde-1.0.200.crate", "/crates/a-b_c/a-b_c-0.1.0-rc.1.crate"] {
            assert!(is_tarball("static.crates.io", path), "{path}");
        }
        for path in [
            "/crates/serde/1.0.200",
            "/crates/serde/1.0.200/download?x",
            "/crates/serde/other-1.0.200.crate",
            "/crates/serde/serde-.crate",
            "/crates/../1.0.0/download",
            "/config.json",
        ] {
            assert!(!is_tarball("static.crates.io", path), "{path}");
        }
        // The sparse index is metadata.
        for path in ["/config.json", "/se/rd/serde", "/3/s/syn"] {
            assert!(!is_tarball("index.crates.io", path), "{path}");
        }
    }

    #[test]
    fn other_hosts_keep_nothing() {
        assert!(!is_tarball("example.com", "/left-pad/-/left-pad-1.3.0.tgz"));
        assert!(!is_tarball("crates.io", "/api/v1/crates/serde/1.0.200/download"));
    }
}
