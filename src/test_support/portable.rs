//! What a runtime-gated test needs that asks nothing of the crate: the
//! skip-locally / fail-on-CI rule, a cleanup that outlives a panic, and
//! where podman's state is, for a child with its own `XDG_*` dirs. Shared
//! with `tests/two_runtimes.rs` through `#[path]`, as an integration test
//! can't reach the crate's `test_support`.

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

#[cfg(unix)]
pub fn podman_dirs(mut podman: std::process::Command) -> (std::path::PathBuf, std::path::PathBuf) {
    let out = podman.args(["info", "--format", "{{.Store.GraphRoot}}\n{{.Store.RunRoot}}"]).output().unwrap();
    assert!(out.status.success(), "podman info: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut lines = text.lines().map(std::path::Path::new);
    let (Some(graph), Some(run)) = (lines.next(), lines.next()) else { panic!("podman info: {text}") };
    let (Some(store), Some(run_dir)) = (graph.parent(), run.parent()) else { panic!("podman info: {text}") };
    (store.into(), run_dir.into())
}

pub fn with_cleanup<T>(cleanup: impl FnOnce(), body: impl FnOnce() -> T) -> T {
    let result = catch_unwind(AssertUnwindSafe(body));
    cleanup();
    result.unwrap_or_else(|panic| resume_unwind(panic))
}

pub fn skip(test: &str, why: &str) {
    if on_ci() {
        panic!("{test}: {why}; environment-gated tests must never skip on CI (`CI` is set)");
    }
    eprintln!("skipping {test}: {why}");
}

pub fn on_ci() -> bool {
    ci_flag(std::env::var("CI").ok().as_deref())
}

fn ci_flag(value: Option<&str>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ci_flag_treats_unset_empty_zero_and_false_as_not_ci() {
        for off in [None, Some(""), Some("0"), Some("false"), Some("FALSE")] {
            assert!(!ci_flag(off), "{off:?}");
        }
        for on in ["1", "true", "yes"] {
            assert!(ci_flag(Some(on)), "{on}");
        }
    }

    #[test]
    fn with_cleanup_runs_cleanup_when_body_panics() {
        let ran = std::cell::Cell::new(false);
        let outcome = catch_unwind(AssertUnwindSafe(|| with_cleanup(|| ran.set(true), || panic!("body"))));
        assert!(outcome.is_err());
        assert!(ran.get());
    }
}
