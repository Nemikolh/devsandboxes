//! What a host instance's processes may touch, as one ordered list of paths
//! (docs/architecture/instances/os-sandbox.md, *The policy*). Pure: `places`
//! finds the paths, `seatbelt` and `bwrap` write them out.
//!
//! Everything is readable and nothing writable until a [`Rule`] says
//! otherwise, and the deepest rule holding a path decides for it. A path
//! kept from being written needs more than its own rule: moving a directory
//! above it takes it out of the rule's reach, so each directory between it
//! and what is writable is a [`Policy::pins`], which can't be moved.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Access {
    Writable,
    SharedTemp,
    ReadOnly,
    Hidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Dir,
    File,
    Link,
    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Rule {
    pub path: PathBuf,
    pub access: Access,
    pub kind: Kind,
}

impl Rule {
    pub(super) fn new(path: impl Into<PathBuf>, access: Access, kind: Kind) -> Rule {
        Rule { path: path.into(), access, kind }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Policy {
    pub rules: Vec<Rule>,
    pub pins: Vec<PathBuf>,
    pub home: PathBuf,
    pub closed_sockets: Vec<PathBuf>,
    pub open_sockets: Vec<PathBuf>,
}

pub(super) fn depth(path: &Path) -> usize {
    path.components().count()
}

fn deepest(rules: &[Rule], path: &Path) -> Option<Access> {
    rules.iter().rev().find(|r| path.starts_with(&r.path)).map(|r| r.access)
}

impl Policy {
    pub(super) fn new(home: &Path, mut rules: Vec<Rule>, closed_sockets: Vec<PathBuf>, open_sockets: Vec<PathBuf>) -> Result<Policy> {
        for path in rules.iter().map(|r| &r.path).chain(&closed_sockets).chain(&open_sockets).chain([&home.to_path_buf()]) {
            check_name(path)?;
        }
        rules.sort_by(|a, b| (depth(&a.path), &a.path, b.access).cmp(&(depth(&b.path), &b.path, a.access)));
        rules.dedup_by(|b, a| a.path == b.path);
        let mut kept: Vec<Rule> = Vec::new();
        for rule in rules {
            let around = deepest(&kept, &rule.path);
            let says_more = match rule.access {
                Access::ReadOnly => around.is_some_and(|a| a != Access::ReadOnly),
                access => around != Some(access),
            };
            if says_more {
                kept.push(rule);
            }
        }
        let movable = |a: &&Path| matches!(deepest(&kept, a), Some(Access::Writable | Access::SharedTemp));
        let above = kept.iter().map(|r| &r.path).chain(&closed_sockets).flat_map(|p| p.ancestors().skip(1));
        let mut pins: Vec<PathBuf> = above.filter(movable).map(Path::to_path_buf).collect();
        pins.extend(kept.iter().filter(|r| r.access == Access::Writable).map(|r| r.path.clone()));
        pins.sort_by(|a, b| (depth(a), a).cmp(&(depth(b), b)));
        pins.dedup();
        Ok(Policy { rules: kept, pins, home: home.to_path_buf(), closed_sockets, open_sockets })
    }

    pub(super) fn access(&self, path: &Path) -> Option<Access> {
        deepest(&self.rules, path)
    }

    pub(super) fn ways_through(&self) -> Vec<PathBuf> {
        let shown = self.rules.iter().filter(|r| r.access != Access::Hidden);
        let above = shown.flat_map(|r| r.path.ancestors().skip(1));
        let mut out: Vec<PathBuf> = above.filter(|a| self.access(a) == Some(Access::Hidden)).map(Path::to_path_buf).collect();
        out.sort();
        out.dedup();
        out
    }
}

pub(super) fn check_name(path: &Path) -> Result<()> {
    match path.to_str() {
        Some(p) if path.is_absolute() && !p.contains(['\n', '\r', '\0']) => Ok(()),
        _ => bail!("the OS's sandbox can't be told about the path {path:?}: it isn't UTF-8, isn't absolute or has a line break"),
    }
}

pub(super) fn refused(path: &Path, home: &Path, hidden: &[PathBuf]) -> Option<String> {
    if home.starts_with(path) {
        return Some(match path == home {
            true => "it is your home directory".into(),
            false => "it holds your home directory".into(),
        });
    }
    if let Some(inside) = hidden.iter().find(|h| h.starts_with(path)) {
        return Some(format!("it holds `{}`, which a sandbox never sees", inside.display()));
    }
    let around = hidden.iter().find(|h| path.starts_with(h))?;
    Some(format!("it is inside `{}`, which a sandbox never sees", around.display()))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in super::super) fn sample() -> Policy {
        use Access::*;
        let rules = vec![
            Rule::new("/home/u/app/.git/hooks", ReadOnly, Kind::Dir),
            Rule::new("/home/u/app/.git/config", ReadOnly, Kind::File),
            Rule::new("/home/u/app/.git/commondir", ReadOnly, Kind::Absent),
            Rule::new("/home/u/app", Writable, Kind::Dir),
            Rule::new("/home/u/app/.git", Writable, Kind::Dir),
            Rule::new("/home/u/.data/on-host/web/tmp", Writable, Kind::Dir),
            Rule::new("/home/u/.data/on-host/web/ca", ReadOnly, Kind::Dir),
            Rule::new("/home/u/.data", Hidden, Kind::Dir),
            Rule::new("/home/u/.data/serve.sock", Hidden, Kind::File),
            Rule::new("/home/u/.netrc", Hidden, Kind::File),
            Rule::new("/opt/other/config", ReadOnly, Kind::File),
        ];
        Policy::new(Path::new("/home/u"), rules, vec!["/srv/agent.sock".into(), "/home/u/app/run/x.sock".into()], Vec::new()).unwrap()
    }

    fn paths(rules: &[Rule]) -> Vec<&str> {
        rules.iter().map(|r| r.path.to_str().unwrap()).collect()
    }

    #[test]
    fn outer_paths_come_first_and_a_rule_that_changes_nothing_is_dropped() {
        assert_eq!(
            paths(&sample().rules),
            [
                "/home/u/.data",
                "/home/u/.netrc",
                "/home/u/app",
                "/home/u/app/.git/commondir",
                "/home/u/app/.git/config",
                "/home/u/app/.git/hooks",
                "/home/u/.data/on-host/web/ca",
                "/home/u/.data/on-host/web/tmp",
            ]
        );
    }

    #[test]
    fn the_deepest_rule_decides() {
        let p = sample();
        for (path, access) in [
            ("/home/u/app/src/main.rs", Some(Access::Writable)),
            ("/home/u/app/.git/hooks/post-commit", Some(Access::ReadOnly)),
            ("/home/u/.data/state.toml", Some(Access::Hidden)),
            ("/home/u/.data/on-host/api/tmp", Some(Access::Hidden)),
            ("/home/u/.data/on-host/web/tmp/x", Some(Access::Writable)),
            ("/home/u/app2", None),
        ] {
            assert_eq!(p.access(Path::new(path)), access, "{path}");
        }
        let both = vec![Rule::new("/a/b", Access::Writable, Kind::Dir), Rule::new("/a/b", Access::Hidden, Kind::Dir)];
        let both = Policy::new(Path::new("/h"), both, Vec::new(), Vec::new()).unwrap();
        assert_eq!(both.access(Path::new("/a/b/c")), Some(Access::Hidden), "said twice, the stricter");
    }

    #[test]
    fn what_holds_a_protected_path_cant_be_moved() {
        let pins = sample().pins;
        let pins: Vec<&str> = pins.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(pins, ["/home/u/app", "/home/u/app/.git", "/home/u/app/run", "/home/u/.data/on-host/web/tmp"]);
    }

    #[test]
    fn the_way_to_what_shows_inside_a_hidden_dir_is_named() {
        let ways = sample().ways_through();
        assert_eq!(ways, ["/home/u/.data", "/home/u/.data/on-host", "/home/u/.data/on-host/web"].map(PathBuf::from));
    }

    #[test]
    fn a_path_that_could_end_a_rule_early_is_refused() {
        for bad in ["/home/u/a\nb", "/home/u/a\rb", "relative"] {
            let rules = vec![Rule::new(bad, Access::Writable, Kind::Dir)];
            assert!(Policy::new(Path::new("/home/u"), rules, Vec::new(), Vec::new()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_extra_writable_path_stays_clear_of_the_home_and_of_what_is_hidden() {
        let hidden = [PathBuf::from("/home/u/.ssh"), PathBuf::from("/home/u/.config/gh")];
        let why = |path: &str| refused(Path::new(path), Path::new("/home/u"), &hidden);
        for (path, said) in [
            ("/", "holds your home"),
            ("/home", "holds your home"),
            ("/home/u", "is your home"),
            ("/home/u/.config", "holds `/home/u/.config/gh`"),
            ("/home/u/.ssh", "holds `/home/u/.ssh`"),
            ("/home/u/.ssh/keys", "inside `/home/u/.ssh`"),
        ] {
            assert!(why(path).unwrap().contains(said), "{path}: {:?}", why(path));
        }
        for fine in ["/home/u/.cache", "/home/u/.ssh2", "/srv"] {
            assert_eq!(why(fine), None, "{fine}");
        }
    }
}
