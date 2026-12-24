//! The key guard (docs/architecture/daemon/fleet.md, *Member identity*):
//! no container devsandbox creates or image it builds may reach the member
//! key files (`daemon_config::member_key_files`), the credential broker's
//! files beside them (`daemon_config::credential_files`), the daemon config
//! (its Tailscale auth key), the web dashboard's tailnet node state
//! (`daemon_config::tailnet_node_dir`), the package cache's store, nor the
//! git guard's files (`git_guard::guarded`). Unlike the worker policy, this
//! holds on every host, for every config and trust level, and no allowance
//! lifts it: the guard reads no fleet root and no `member.toml`.
//!
//! Refused: a bind or build path (context, dockerfile, `--build-context`,
//! `--secret`, `--ssh`) that is one of those files or a dir above them
//! (`$HOME`, the data dir, `/`), and for the node state, the store and the
//! git guard's tree a path inside them too (a writable bind of `blobs/` is
//! as good as the whole). A guarded file counts before it exists, as
//! written and as resolved. Every runtime `run`/`build` spawn passes
//! [`check_argv`] on its final argv; a config's `mounts` pass
//! [`check_mount`] before their missing sources are created. With no data
//! or cache dir in the env there is nothing to guard.

use std::fmt;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

use crate::worker_policy::{self, Arg};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exposure {
    pub what: &'static str,
    pub source: String,
    pub key: PathBuf,
    pub guards: &'static str,
}

impl fmt::Display for Exposure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "refused: {} `{}` covers `{}`; {} must never be reachable from a container (use a narrower \
             path that doesn't contain it)",
            self.what,
            self.source,
            self.key.display(),
            self.guards
        )
    }
}

impl std::error::Error for Exposure {}

const MEMBER_KEY: &str = "this member's private key (fleet identity)";
const CREDENTIALS: &str = "this host's credentials (credential broker)";
const PACKAGES: &str = "the package cache's store";
const GIT_GUARD: &str = "the git guard's record and set-aside items";
const TAILNET_NODE: &str = "the web dashboard's tailnet node state (its private key)";
const DAEMON_CONFIG: &str = "the daemon config (its Tailscale auth key)";

#[derive(Debug, Clone, Default)]
pub struct Guard {
    keys: Vec<(PathBuf, PathBuf, &'static str)>,
    trees: Vec<(PathBuf, PathBuf, &'static str)>,
    home: Option<PathBuf>,
}

impl Guard {
    pub fn from_env() -> Guard {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let guard = match crate::daemon_config::data_dir_from(std::env::var_os("XDG_DATA_HOME"), home.clone().map(Into::into)) {
            Ok(data) => Guard::for_data(&data, home),
            Err(_) => Guard { home, ..Guard::default() },
        };
        match crate::daemon_config::package_store() {
            Ok(store) => guard.with_package_store(&store),
            Err(_) => guard,
        }
    }

    pub fn for_data(data: &Path, home: Option<PathBuf>) -> Guard {
        let data = lexical(data);
        let key = crate::daemon_config::member_key(&data);
        let (git_guard_files, git_guard_tree) = crate::git_guard::guarded(&data);
        let keys = crate::daemon_config::member_key_files(&key)
            .into_iter()
            .map(|k| (k, MEMBER_KEY))
            .chain(crate::daemon_config::credential_files(&data).into_iter().map(|k| (k, CREDENTIALS)))
            .chain(git_guard_files.into_iter().map(|k| (k, GIT_GUARD)))
            .chain([(data.join(crate::daemon_config::DAEMON_CONFIG), DAEMON_CONFIG)])
            .map(|(k, guards)| {
                let resolved = worker_policy::resolve(&k).unwrap_or_else(|| k.clone());
                (k, resolved, guards)
            })
            .collect();
        Guard { keys, trees: Vec::new(), home }
            .with_tree(&git_guard_tree, GIT_GUARD)
            .with_tree(&crate::daemon_config::tailnet_node_dir(&data), TAILNET_NODE)
    }

    pub fn with_package_store(self, store: &Path) -> Guard {
        self.with_tree(store, PACKAGES)
    }

    fn with_tree(mut self, dir: &Path, guards: &'static str) -> Guard {
        let dir = lexical(dir);
        let resolved = worker_policy::resolve(&dir).unwrap_or_else(|| dir.clone());
        self.trees.push((dir, resolved, guards));
        self
    }

    pub fn check_path(&self, source: &str, what: &'static str) -> Result<(), Exposure> {
        for form in &source_forms(source, self.home.as_deref()) {
            for (key, resolved, guards) in &self.keys {
                if key.starts_with(form) || resolved.starts_with(form) {
                    return Err(Exposure { what, source: source.to_string(), key: key.clone(), guards });
                }
            }
            for (dir, resolved, guards) in &self.trees {
                if dir.starts_with(form) || resolved.starts_with(form) {
                    return Err(Exposure { what, source: source.to_string(), key: dir.clone(), guards });
                }
                if form.starts_with(dir) || form.starts_with(resolved) {
                    return Err(Exposure { what, source: source.to_string(), key: form.clone(), guards });
                }
            }
        }
        Ok(())
    }

    pub fn check_mount(&self, value: &str) -> Result<(), Exposure> {
        let fields = worker_policy::mount_fields(value);
        match (fields.kind, fields.source) {
            ("bind", Some(source)) => self.check_path(source, "bind mount of"),
            _ => Ok(()),
        }
    }

    pub fn check_argv(&self, argv: &[String]) -> Result<(), Exposure> {
        match argv.first().map(String::as_str) {
            Some("build") => self.check_build(argv),
            _ => self.check_run(argv),
        }
    }

    fn check_run(&self, argv: &[String]) -> Result<(), Exposure> {
        for arg in worker_policy::args(argv, worker_policy::RUN_SWITCHES, "runtime") {
            match arg {
                Ok(Arg::Flag("-v" | "--volume", Some(value))) => {
                    if let Some(source) = worker_policy::volume_source(value) {
                        self.check_path(source, "bind mount of")?;
                    }
                }
                Ok(Arg::Flag("--mount", Some(value))) => self.check_mount(value)?,
                Ok(Arg::Flag(..)) => {}
                Ok(Arg::Positional(_)) | Err(_) => break,
            }
        }
        Ok(())
    }

    fn check_build(&self, argv: &[String]) -> Result<(), Exposure> {
        let rest = argv.get(1..).unwrap_or_default();
        for (i, arg) in rest.iter().enumerate() {
            let (flag, inline) = worker_policy::split_flag(arg);
            let value = || inline.or_else(|| rest.get(i + 1).map(String::as_str));
            match flag {
                "-f" | "--file" => {
                    if let Some(file) = value().filter(|f| *f != "-") {
                        self.check_path(file, "build file")?;
                    }
                }
                "--build-context" => {
                    let source = value().and_then(|v| v.split_once('=')).map(|(_, s)| s).unwrap_or_default();
                    let source = source.strip_prefix("oci-layout://").unwrap_or(source);
                    if !source.is_empty() && !source.contains("://") {
                        self.check_path(source, "build context")?;
                    }
                }
                "--secret" => {
                    for part in value().unwrap_or_default().split(',') {
                        if let Some(("src" | "source", src)) = part.split_once('=') {
                            self.check_path(src, "build secret")?;
                        }
                    }
                }
                "--ssh" => {
                    if let Some((_, paths)) = value().and_then(|v| v.split_once('=')) {
                        for path in paths.split(',') {
                            self.check_path(path, "build ssh key")?;
                        }
                    }
                }
                _ => {}
            }
        }
        match rest.last().map(String::as_str) {
            Some(context) if context != "-" && !context.starts_with('-') && !context.contains("://") => {
                self.check_path(context, "build context")
            }
            _ => Ok(()),
        }
    }
}

pub fn check_argv(argv: &[String]) -> Result<()> {
    Guard::from_env().check_argv(argv)?;
    Ok(())
}

pub fn check_mount(value: &str) -> Result<()> {
    Guard::from_env().check_mount(value)?;
    Ok(())
}

pub(crate) fn source_forms(source: &str, home: Option<&Path>) -> Vec<PathBuf> {
    let expanded = match (source.strip_prefix('~'), home) {
        (Some(rest), Some(home)) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(source),
    };
    let written = lexical(&expanded);
    let resolved = [worker_policy::resolve(&written), worker_policy::resolve(&expanded)];
    std::iter::once(written).chain(resolved.into_iter().flatten()).collect()
}

pub(crate) fn lexical(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("dsv-keyguard-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let home = base.join("home");
        let data = home.join(".local/share/devsandbox");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(home.join("work/repo")).unwrap();
        std::fs::write(data.join("member.key"), "x").unwrap();
        let base = base.canonicalize().unwrap();
        (base.clone(), base.join("home"), base.join("home/.local/share/devsandbox"))
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| s.to_string()).collect()
    }

    fn run(extra: &[&str]) -> Vec<String> {
        let mut v = argv(&["run", "-d", "--name", "devsandbox-x", "--init", "-w", "/w"]);
        v.extend(extra.iter().map(|s| s.to_string()));
        v.extend(argv(&["alpine", "sh", "-c", "-v", "/:/r"]));
        v
    }

    #[test]
    fn binds_covering_the_key_are_refused() {
        let (_, home, data) = fixture("binds");
        let g = Guard::for_data(&data, Some(home.clone()));
        let s = |p: &Path| p.display().to_string();
        let key = data.join("member.key");
        let covering = [
            s(&key),
            s(&data.join("member.key.next")),
            s(&data.join("member.key.lock")),
            s(&data),
            s(&home.join(".local/share")),
            s(&home),
            "/".to_string(),
            "~".to_string(),
            "~/.local".to_string(),
            format!("{}/work/../.local", s(&home)),
            format!("{}/gone/..", s(&data)),
        ];
        for source in &covering {
            for extra in [
                vec!["-v".to_string(), format!("{source}:/h")],
                vec!["--volume".to_string(), format!("{source}:/h:ro")],
                vec![format!("--volume={source}:/h")],
                vec!["--mount".to_string(), format!("type=bind,source={source},target=/h,readonly")],
                vec!["--mount".to_string(), format!("src={source},dst=/h")],
                vec!["--runtime".to_string(), "runsc".into(), "-v".into(), format!("{source}:/h")],
            ] {
                let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
                let err = g.check_argv(&run(&extra)).unwrap_err();
                assert_eq!(err.source, *source, "{extra:?}");
                assert!(err.to_string().contains("private key (fleet identity)"), "{err}");
            }
        }
    }

    #[test]
    fn symlinks_to_the_data_dir_or_above_it_are_caught_where_they_point() {
        let (base, home, data) = fixture("symlinks");
        let g = Guard::for_data(&data, Some(home.clone()));
        let s = |p: &Path| p.display().to_string();
        let link = base.join("link");
        std::os::unix::fs::symlink(&data, &link).unwrap();
        let up = base.join("up");
        std::os::unix::fs::symlink(&home, &up).unwrap();
        for source in [s(&link), s(&up), format!("{}/.local", s(&up))] {
            let err = g.check_argv(&run(&["-v", &format!("{source}:/d")])).unwrap_err();
            assert!(err.key.ends_with("member.key"), "{source}: {err}");
        }
    }

    #[test]
    fn a_symlinked_data_dir_catches_the_bind_of_its_target_too() {
        let (base, _, _) = fixture("linked-data");
        let s = |p: &Path| p.display().to_string();
        let real = base.join("real-data");
        std::fs::create_dir_all(&real).unwrap();
        let linked = base.join("linked/devsandbox");
        std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &linked).unwrap();
        let g2 = Guard::for_data(&linked, None);
        assert!(g2.check_argv(&run(&["-v", &format!("{}:/d", s(&real))])).is_err());
        assert!(g2.check_argv(&run(&["-v", &format!("{}:/d", s(&base.join("linked")))])).is_err());
    }

    #[test]
    fn narrower_or_unrelated_paths_volumes_tmpfs_and_command_args_pass() {
        let (_, home, data) = fixture("narrower");
        let g = Guard::for_data(&data, Some(home.clone()));
        let s = |p: &Path| p.display().to_string();
        for extra in [
            vec!["-v".to_string(), format!("{}:/w", s(&home.join("work/repo")))],
            vec!["-v".to_string(), format!("{}:/w", s(&home.join("work")))],
            vec!["-v".to_string(), format!("{}:/f", s(&data.join("fleet/peer")))],
            vec!["-v".to_string(), format!("{}:/s", s(&data.join("seccomp-1.json")))],
            vec!["-v".to_string(), format!("{}:/k", s(&data.join("member.key.bak")))],
            vec!["-v".to_string(), "named:/data".to_string()],
            vec!["--mount".to_string(), "type=volume,source=v,target=/v".to_string()],
            vec!["--mount".to_string(), "type=tmpfs,target=/t".to_string()],
            vec!["-e".to_string(), "-v=/:/x".to_string(), "--label".to_string(), "/".to_string()],
        ] {
            let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
            assert_eq!(g.check_argv(&run(&extra)), Ok(()), "{extra:?}");
        }
    }

    #[test]
    fn builds_covering_the_key_are_refused() {
        let (_, home, data) = fixture("build");
        let g = Guard::for_data(&data, Some(home.clone()));
        let h = home.display().to_string();
        let repo = home.join("work/repo").display().to_string();
        let df = format!("{repo}/Dockerfile");
        let ok = argv(&["build", "-t", "t", "-f", &df, "--build-arg", "A=1", "--squash", &repo]);
        assert_eq!(g.check_argv(&ok), Ok(()));
        let ctx_ok = argv(&["build", "-t", "t", "--build-context", "img=docker-image://alpine", "-f", &df, &repo]);
        assert_eq!(g.check_argv(&ctx_ok), Ok(()));
        let key = data.join("member.key").display().to_string();
        for (bad, what) in [
            (argv(&["build", "-t", "t", "-f", &df, &h]), "build context"),
            (argv(&["build", "-t", "t", "-f", &df, "--no-cache", "/"]), "build context"),
            (argv(&["build", "-t", "t", "-f", &key, &repo]), "build file"),
            (argv(&["build", "-t", "t", "--squash", "--build-context", &format!("x={h}"), "-f", &df, &repo]), "build context"),
            (argv(&["build", "-t", "t", &format!("--build-context=x=oci-layout://{h}"), &repo]), "build context"),
            (argv(&["build", "-t", "t", "--secret", &format!("id=k,src={key}"), &repo]), "build secret"),
            (argv(&["build", "-t", "t", "--ssh", &format!("default={key}"), &repo]), "build ssh key"),
        ] {
            let err = g.check_argv(&bad).unwrap_err();
            assert_eq!(err.what, what, "{bad:?}");
        }
    }

    #[test]
    fn credential_files_are_refused_like_the_key_even_before_they_exist() {
        let (_, home, data) = fixture("creds");
        let g = Guard::for_data(&data, Some(home.clone()));
        let names = [
            "credentials.toml",
            "credentials.lock",
            "credentials-store.toml",
            "credentials-store.lock",
            "access.json",
            "asks.json",
            "asks.lock",
            "replaced.json",
            "replaced.lock",
            "member-ca.key",
            "member-ca.toml",
            "web-devices.json",
            "web-devices.lock",
        ];
        for name in names {
            let path = data.join(name).display().to_string();
            let err = g.check_argv(&run(&["-v", &format!("{path}:/c:ro")])).unwrap_err();
            assert_eq!(err.key, data.join(name));
            assert!(err.to_string().contains("this host's credentials (credential broker)"), "{err}");
            let err = g.check_argv(&argv(&["build", "-t", "t", "--secret", &format!("id=c,src={path}"), "/x"])).unwrap_err();
            assert_eq!(err.what, "build secret");
        }
        let err = g.check_argv(&run(&["-v", &format!("{}:/d", data.display())])).unwrap_err();
        assert!(err.key.ends_with("member.key"), "{err}");
        for ok in ["credentials.toml.bak", "access.log", "credentials"] {
            let path = data.join(ok).display().to_string();
            assert_eq!(g.check_argv(&run(&["-v", &format!("{path}:/c")])), Ok(()), "{ok}");
        }
    }

    #[test]
    fn the_package_store_is_refused_covered_or_inside_even_before_it_exists() {
        let (_, home, data) = fixture("packages");
        let store = home.join(".cache/devsandbox/packages");
        let g = Guard::for_data(&data, Some(home.clone())).with_package_store(&store);
        let s = |p: &Path| p.display().to_string();
        for source in [
            s(&store),
            s(&store.join("blobs")),
            s(&store.join("blobs/abc")),
            s(&home.join(".cache")),
            "~/.cache/devsandbox".to_string(),
        ] {
            let err = g.check_argv(&run(&["-v", &format!("{source}:/p")])).unwrap_err();
            assert!(err.to_string().contains("the package cache's store"), "{source}: {err}");
            if source.starts_with(&s(&store)) {
                assert_eq!(err.key, PathBuf::from(&source), "a path inside the store is named itself");
            }
            let err = g.check_argv(&argv(&["build", "-t", "t", &source])).unwrap_err();
            assert_eq!(err.what, "build context", "{source}");
        }
    }

    #[test]
    fn a_symlink_into_the_package_store_is_caught_where_it_points() {
        let (base, home, data) = fixture("packages-link");
        let store = home.join(".cache/devsandbox/packages");
        let s = |p: &Path| p.display().to_string();
        std::fs::create_dir_all(store.join("blobs")).unwrap();
        let g = Guard::for_data(&data, Some(home.clone())).with_package_store(&store);
        let link = base.join("blobs-link");
        std::os::unix::fs::symlink(store.join("blobs"), &link).unwrap();
        assert!(g.check_argv(&run(&["-v", &format!("{}:/p", s(&link))])).is_err());
    }

    #[test]
    fn package_store_siblings_stay_usable() {
        let (_, home, data) = fixture("packages-siblings");
        let store = home.join(".cache/devsandbox/packages");
        let g = Guard::for_data(&data, Some(home.clone())).with_package_store(&store);
        let s = |p: &Path| p.display().to_string();
        for ok in [
            home.join(".cache/devsandbox/features/ctx"),
            home.join(".cache/devsandbox/packages-old"),
            home.join(".cache/pnpm"),
        ] {
            assert_eq!(g.check_argv(&run(&["-v", &format!("{}:/c", s(&ok))])), Ok(()), "{}", ok.display());
        }
    }

    #[test]
    fn it_holds_without_a_fleet_root_and_under_full() {
        let (_, home, data) = fixture("full");
        std::fs::write(data.join("member.toml"), "trust = \"full\"\n[allow]\nbinds = [\"/\"]\nruntime-socket = true\n").unwrap();
        let cfg = home.join("work");
        assert!(worker_policy::Policy::detect(&data, &cfg, Vec::new()).unwrap().is_none());
        let g = Guard::for_data(&data, Some(home.clone()));
        assert!(g.check_argv(&run(&["-v", &format!("{}:/h", home.display())])).is_err());
        assert!(g.check_mount(&format!("type=bind,source={},target=/h", data.display())).is_err());
    }

    #[test]
    fn the_git_guard_record_and_tree_are_refused_covered_or_inside() {
        let (_, home, data) = fixture("git-guard");
        let g = Guard::for_data(&data, Some(home.clone()));
        let s = |p: &Path| p.display().to_string();
        for source in [
            s(&data.join("git-guard.toml")),
            s(&data.join("git-guard.lock")),
            s(&data.join("git-guard-lookups.toml")),
            s(&data.join("git-guard")),
            s(&data.join("git-guard/repo-0123abcd/last")),
            s(&data.join("git-guard/repo-0123abcd/G-0123456789AB/item")),
        ] {
            let err = g.check_argv(&run(&["-v", &format!("{source}:/g")])).unwrap_err();
            assert!(err.to_string().contains("the git guard's record and set-aside items"), "{source}: {err}");
            let err = g.check_argv(&argv(&["build", "-t", "t", &source])).unwrap_err();
            assert_eq!(err.what, "build context", "{source}");
        }
        for ok in ["git-guard.toml.bak", "git-guard-old", "git-hooks", "git-hooks/web-id", "git-hooks/web-id/repo-0123abcd/hooks"] {
            let path = data.join(ok).display().to_string();
            assert_eq!(g.check_argv(&run(&["-v", &format!("{path}:/g")])), Ok(()), "{ok}");
        }
    }

    #[test]
    fn the_tailnet_node_state_is_refused_covered_or_inside_even_before_it_exists() {
        let (_, home, data) = fixture("tsnet");
        let g = Guard::for_data(&data, Some(home.clone()));
        let s = |p: &Path| p.display().to_string();
        let node = data.join("tsnet");
        for source in [s(&node), s(&node.join("tailscaled.state")), s(&node.join("logs/sub")), format!("{}/x/..", s(&node))] {
            for extra in [
                vec!["-v".to_string(), format!("{source}:/t")],
                vec![format!("--volume={source}:/t:ro")],
                vec!["--mount".to_string(), format!("type=bind,source={source},target=/t")],
            ] {
                let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
                let err = g.check_argv(&run(&extra)).unwrap_err();
                assert!(err.to_string().contains("the web dashboard's tailnet node state (its private key)"), "{source}: {err}");
            }
            let err = g.check_argv(&argv(&["build", "-t", "t", &source])).unwrap_err();
            assert_eq!(err.what, "build context", "{source}");
            let err = g.check_argv(&argv(&["build", "-t", "t", "--secret", &format!("id=n,src={source}"), "/x"])).unwrap_err();
            assert_eq!(err.what, "build secret", "{source}");
        }
        for above in [s(&data), s(&home), "~".to_string(), "/".to_string()] {
            assert!(g.check_argv(&run(&["-v", &format!("{above}:/t")])).is_err(), "{above}");
        }
        for ok in ["tsnet-old", "tsnet.bak", "web-tailnet"] {
            let path = data.join(ok).display().to_string();
            assert_eq!(g.check_argv(&run(&["-v", &format!("{path}:/t")])), Ok(()), "{ok}");
        }
    }

    #[test]
    fn the_daemon_config_is_refused_like_the_credentials() {
        let (_, home, data) = fixture("daemon-config");
        let g = Guard::for_data(&data, Some(home.clone()));
        let path = data.join("daemon.config.toml");
        let err = g.check_argv(&run(&["-v", &format!("{}:/c:ro", path.display())])).unwrap_err();
        assert_eq!(err.key, path);
        assert!(err.to_string().contains("the daemon config (its Tailscale auth key)"), "{err}");
        let err = g.check_argv(&argv(&["build", "-t", "t", "-f", &path.display().to_string(), "/x"])).unwrap_err();
        assert_eq!(err.what, "build file");
        let sibling = data.join("daemon.config.toml.bak").display().to_string();
        assert_eq!(g.check_argv(&run(&["-v", &format!("{sibling}:/c")])), Ok(()));
    }

    #[test]
    fn without_a_data_dir_nothing_is_guarded() {
        assert_eq!(Guard::default().check_argv(&run(&["-v", "/:/r"])), Ok(()));
    }
}
