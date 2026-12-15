//! Every host fetch of a repo's `origin`, from a URL the git guard trusts.
//!
//! A sandbox can rewrite `remote.origin.url` in its bind-mounted checkout;
//! host git fetching that URL would use the user's credential helpers and
//! keys on another private repo or a host path, and land the result in
//! `refs/remotes/origin/*`, which the sandbox reads. So the URL the config
//! holds is fetched only when `git_guard::origin_trusted` passes it, by value
//! with devsandbox's own refspec (a rewrite between check and fetch changes
//! nothing, and the config's `remote.origin.fetch` is never used). A
//! single-branch fetch writes no `FETCH_HEAD`: its mtime marks a *full*
//! fetch fresh.

use std::path::Path;

use anyhow::{Context, Result};

use super::git::{host_git, read_origin};
use crate::git_guard::Fetcher;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refs<'a> {
    All { prune: bool },
    Branch(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Fetched {
    NoOrigin,
    Done,
    Untrusted,
    Failed(String),
}

pub(crate) fn fetch_trusted_origin(repo: &Path, refs: Refs, by: &Fetcher) -> Result<Fetched> {
    fetch_with(repo, refs, &|common, url| crate::git_guard::origin_trusted(repo, common, url, by))
}

fn fetch_with(repo: &Path, refs: Refs, trusted: &dyn Fn(&Path, &str) -> bool) -> Result<Fetched> {
    let origin = read_origin(repo)?;
    let Some(url) = origin.url else { return Ok(Fetched::NoOrigin) };
    if !trusted(&origin.common, &url) {
        super::notes::noted!("{}", untrusted_warning(repo, &url));
        return Ok(Fetched::Untrusted);
    }
    let out = host_git(repo)?
        .args(fetch_args(&url, refs))
        .output()
        .context("failed to run git (is it installed?)")?;
    Ok(if out.status.success() {
        Fetched::Done
    } else {
        Fetched::Failed(String::from_utf8_lossy(&out.stderr).trim().to_string())
    })
}

fn untrusted_warning(repo: &Path, url: &str) -> String {
    format!(
        "warning: not fetching origin in `{}`: its URL `{url}` isn't one devsandbox can confirm is yours",
        repo.display()
    )
}

fn fetch_args(url: &str, refs: Refs) -> Vec<String> {
    let mut args = vec!["fetch".to_string(), "--quiet".to_string()];
    let refspec = match refs {
        Refs::All { prune } => {
            if prune {
                args.push("--prune".into());
            }
            "+refs/heads/*:refs/remotes/origin/*".to_string()
        }
        Refs::Branch(b) => {
            args.push("--no-write-fetch-head".into());
            format!("+refs/heads/{b}:refs/remotes/origin/{b}")
        }
    };
    args.extend(["--end-of-options".to_string(), url.to_string(), refspec]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::Command;

    #[test]
    fn fetch_args_name_the_url_and_own_refspec() {
        assert_eq!(
            fetch_args("git@h:o/r.git", Refs::All { prune: true }),
            ["fetch", "--quiet", "--prune", "--end-of-options", "git@h:o/r.git", "+refs/heads/*:refs/remotes/origin/*"]
        );
        assert_eq!(
            fetch_args("/r", Refs::All { prune: false }),
            ["fetch", "--quiet", "--end-of-options", "/r", "+refs/heads/*:refs/remotes/origin/*"]
        );
        assert_eq!(
            fetch_args("/r", Refs::Branch("pr/1")),
            ["fetch", "--quiet", "--no-write-fetch-head", "--end-of-options", "/r", "+refs/heads/pr/1:refs/remotes/origin/pr/1"]
        );
    }

    #[test]
    fn a_url_starting_with_a_dash_stays_a_url() {
        let args = fetch_args("--upload-pack=x", Refs::All { prune: false });
        let end = args.iter().position(|a| a == "--end-of-options").unwrap();
        assert_eq!(args[end + 1], "--upload-pack=x");
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn repos(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("devsandbox-origin-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for (bare, branch) in [("upstream.git", "main"), ("other.git", "secret")] {
            let seed = root.join(format!("seed-{branch}"));
            git(&root, &["init", "-q", "--bare", "-b", "main", bare]);
            git(&root, &["init", "-q", "-b", branch, seed.to_str().unwrap()]);
            git(&seed, &["commit", "-q", "--allow-empty", "-m", branch]);
            git(&seed, &["push", "-q", root.join(bare).to_str().unwrap(), branch]);
        }
        git(&root, &["clone", "-q", root.join("upstream.git").to_str().unwrap(), "base"]);
        (root.clone(), root.join("base"), root.join(crate::git_guard::RECORD))
    }

    fn record(base: &Path, record: &Path) {
        let warnings = crate::git_guard::record_for_tests(record, &[crate::git_guard::Bind { base, worktree: None, off: false }]);
        assert_eq!(warnings, Vec::<String>::new());
    }

    fn fetch(record: &Path, base: &Path, refs: Refs, off: bool) -> Fetched {
        let own = [(base.to_path_buf(), off)];
        let trusted = |common: &Path, url: &str| crate::git_guard::origin_trusted_for_tests(record, base, common, url, &own, Some(&[]), &[]);
        fetch_with(base, refs, &trusted).unwrap()
    }

    fn remote_refs(base: &Path) -> String {
        git(base, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/remotes"])
    }

    #[test]
    fn fetches_a_recorded_url_and_refuses_a_rewritten_one() {
        let (root, base, rec) = repos("recorded");
        let upstream = root.join("upstream.git");
        let seed = root.join("seed-main");
        record(&base, &rec);
        git(&seed, &["commit", "-q", "--allow-empty", "-m", "two"]);
        git(&seed, &["push", "-q", upstream.to_str().unwrap(), "main"]);

        assert_eq!(fetch(&rec, &base, Refs::All { prune: false }, false), Fetched::Done);
        assert_eq!(git(&base, &["rev-parse", "origin/main"]), git(&seed, &["rev-parse", "HEAD"]));
        assert_eq!(fetch(&rec, &base, Refs::All { prune: true }, false), Fetched::Done);
        assert_eq!(
            git(&base, &["symbolic-ref", "refs/remotes/origin/HEAD"]),
            "refs/remotes/origin/main",
            "origin/HEAD survives a prune"
        );

        let before = remote_refs(&base);
        let other = root.join("other.git");
        git(&base, &["remote", "set-url", "origin", &format!("file://{}", other.display())]);
        for refs in [Refs::All { prune: true }, Refs::Branch("secret")] {
            let (fetched, lines) = super::super::notes::capture(|| fetch(&rec, &base, refs, false));
            assert_eq!(fetched, Fetched::Untrusted);
            assert!(lines.iter().any(|l| l.contains("isn't one devsandbox can confirm is yours") && !l.contains("`devsandbox")), "{lines:?}");
        }
        assert_eq!(remote_refs(&base), before);

        git(&base, &["remote", "remove", "origin"]);
        assert_eq!(fetch(&rec, &base, Refs::All { prune: false }, false), Fetched::NoOrigin);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_github_url_passes_only_as_a_home_of_the_fence() {
        let (root, base, rec) = repos("github");
        record(&base, &rec);
        let common = base.join(".git");
        let trusted = |url: &str, fence: &[&str]| crate::git_guard::origin_trusted_for_tests(&rec, &base, &common, url, &[], Some(&[]), fence);
        assert!(trusted("https://github.com/o/app", &["o/app"]));
        assert!(!trusted("https://github.com/evil/app", &["o/app"]), "outside the fence and, with no cached answer, its fork networks");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fetches_with_no_record_or_with_the_guard_off() {
        let (root, base, rec) = repos("unguarded");
        let other = root.join("other.git");
        git(&base, &["remote", "set-url", "origin", &format!("file://{}", other.display())]);
        assert_eq!(fetch(&rec, &base, Refs::Branch("secret"), false), Fetched::Done, "no sandbox ever bound it");

        git(&base, &["update-ref", "-d", "refs/remotes/origin/secret"]);
        git(&base, &["remote", "set-url", "origin", root.join("upstream.git").to_str().unwrap()]);
        record(&base, &rec);
        git(&base, &["remote", "set-url", "origin", &format!("file://{}", other.display())]);
        assert_eq!(fetch(&rec, &base, Refs::Branch("secret"), false), Fetched::Untrusted);
        assert_eq!(fetch(&rec, &base, Refs::Branch("secret"), true), Fetched::Done, "`git-guard = false`");
        assert!(!git(&base, &["rev-parse", "refs/remotes/origin/secret"]).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn fetches_the_trusted_url_not_the_config_refspec() {
        let (root, base, rec) = repos("refspec");
        record(&base, &rec);
        git(&base, &["config", "remote.origin.fetch", "+refs/heads/*:refs/heads/x/*"]);
        git(&base, &["config", "--add", "remote.origin.url", "/elsewhere"]);
        assert_eq!(fetch(&rec, &base, Refs::Branch("main"), false), Fetched::Done);
        assert_eq!(git(&base, &["for-each-ref", "--format=%(refname)", "refs/heads/x"]), "");
        assert!(matches!(fetch(&rec, &base, Refs::Branch("missing"), false), Fetched::Failed(_)));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
