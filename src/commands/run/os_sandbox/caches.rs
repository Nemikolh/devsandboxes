//! Where the package tools of a host instance keep what they download
//! (docs/architecture/instances/os-sandbox.md, *Tools' caches*): in the
//! instance's own `cache` dir, as the home's are read-only inside, and what
//! is cached there would be run by the user's next build outside.
//!
//! [`CACHES`] is the one list of the variables that move them. A cache the
//! user opened with `os-sandbox-write` stays in use: its variable is then
//! set to that place, since a tool left to find it by itself could follow
//! `XDG_CACHE_HOME` to the instance's.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::Env;
use crate::worker_policy::resolve;

struct Usual {
    below: &'static [(&'static str, &'static str)],
    home: &'static str,
}

struct Cache {
    vars: &'static [&'static str],
    own: &'static str,
    holds: &'static str,
    linux: Usual,
    mac: Usual,
}

const fn below(below: &'static [(&'static str, &'static str)], home: &'static str) -> Usual {
    Usual { below, home }
}

const fn usual(home: &'static str) -> Usual {
    below(&[], home)
}

const PNPM: &[(&str, &str)] = &[("PNPM_HOME", "store"), ("XDG_DATA_HOME", "pnpm/store")];
const YARN: &[(&str, &str)] = &[("XDG_DATA_HOME", "yarn/berry")];
const BUN: &[(&str, &str)] = &[("BUN_INSTALL", "install/cache"), ("XDG_CACHE_HOME", ".bun/install/cache")];
const GO_MODULES: &[(&str, &str)] = &[("GOPATH", "pkg/mod")];
const UV: &[(&str, &str)] = &[("XDG_CACHE_HOME", "uv")];

const CACHES: &[Cache] = &[
    Cache { vars: &["CARGO_HOME"], own: "cargo", holds: "", linux: usual(".cargo"), mac: usual(".cargo") },
    Cache { vars: &["npm_config_cache"], own: "npm", holds: "", linux: usual(".npm"), mac: usual(".npm") },
    Cache {
        vars: &["npm_config_store_dir", "pnpm_config_store_dir"],
        own: "pnpm-store",
        holds: "",
        linux: below(PNPM, ".local/share/pnpm/store"),
        mac: below(PNPM, "Library/pnpm/store"),
    },
    Cache { vars: &["YARN_GLOBAL_FOLDER"], own: "yarn-berry", holds: "", linux: below(YARN, ".yarn/berry"), mac: below(YARN, ".yarn/berry") },
    Cache {
        vars: &["BUN_INSTALL_CACHE_DIR"],
        own: "bun",
        holds: "",
        linux: below(BUN, ".bun/install/cache"),
        mac: below(BUN, ".bun/install/cache"),
    },
    Cache {
        vars: &["DENO_DIR"],
        own: "deno",
        holds: "",
        linux: below(&[("XDG_CACHE_HOME", "deno")], ".cache/deno"),
        mac: usual("Library/Caches/deno"),
    },
    Cache { vars: &["GOPATH"], own: "go", holds: "pkg", linux: usual("go"), mac: usual("go") },
    Cache { vars: &["GOMODCACHE"], own: "go/pkg/mod", holds: "", linux: below(GO_MODULES, "go/pkg/mod"), mac: below(GO_MODULES, "go/pkg/mod") },
    Cache {
        vars: &["GOCACHE"],
        own: "go-build",
        holds: "",
        linux: below(&[("XDG_CACHE_HOME", "go-build")], ".cache/go-build"),
        mac: usual("Library/Caches/go-build"),
    },
    Cache {
        vars: &["PIP_CACHE_DIR"],
        own: "pip",
        holds: "",
        linux: below(&[("XDG_CACHE_HOME", "pip")], ".cache/pip"),
        mac: usual("Library/Caches/pip"),
    },
    Cache { vars: &["UV_CACHE_DIR"], own: "uv", holds: "", linux: below(UV, ".cache/uv"), mac: below(UV, ".cache/uv") },
    Cache { vars: &["XDG_CACHE_HOME"], own: "", holds: "", linux: usual(".cache"), mac: usual(".cache") },
];

pub(super) fn same_variable(a: &OsStr, b: &str) -> bool {
    let any_case = |name: &str| ["npm_config_", "pnpm_config_"].iter().any(|p| name.to_ascii_lowercase().starts_with(p));
    a == b || (any_case(b) && a.eq_ignore_ascii_case(b))
}

pub(super) fn moves(name: &str) -> bool {
    CACHES.iter().flat_map(|c| c.vars).any(|var| same_variable(OsStr::new(name), var))
}

impl Cache {
    fn outside(&self, env: &Env, home: &Path, mac: bool) -> PathBuf {
        let said = |name: &str| {
            let value = env.iter().find(|(k, _)| same_variable(k, name))?.1;
            std::env::split_paths(value).next().filter(|p| p.is_absolute())
        };
        let usual = if mac { &self.mac } else { &self.linux };
        let own = self.vars.iter().find_map(|name| said(name));
        let moved = || usual.below.iter().find_map(|(name, rest)| Some(said(name)?.join(rest)));
        own.or_else(moved).unwrap_or_else(|| home.join(usual.home))
    }

    fn inside(&self, own: &Path) -> PathBuf {
        if self.own.is_empty() { own.to_path_buf() } else { own.join(self.own) }
    }
}

fn overlap(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

fn is_opened(at: &Path, all: &[Option<PathBuf>], opened: &[PathBuf]) -> bool {
    let of_a_narrower_one = |path: &PathBuf| {
        let mut narrower = all.iter().flatten().filter(|other| *other != at && other.starts_with(at));
        !at.starts_with(path) && narrower.any(|other| overlap(other, path))
    };
    opened.iter().any(|path| overlap(at, path) && !of_a_narrower_one(path))
}

pub(super) fn set(env: &mut Env, home: &Path, own: &Path, opened: &[PathBuf], mac: bool) {
    let outside: Vec<PathBuf> = CACHES.iter().map(|c| c.outside(env, home, mac)).collect();
    let held: Vec<Option<PathBuf>> = CACHES.iter().zip(&outside).map(|(c, dir)| resolve(&dir.join(c.holds))).collect();
    for ((cache, outside), held_at) in CACHES.iter().zip(outside).zip(&held) {
        let stays = held_at.as_ref().is_some_and(|at| is_opened(at, &held, opened));
        let dir = if stays { outside } else { cache.inside(own) };
        env.retain(|name, _| !cache.vars.iter().any(|var| same_variable(name, var)));
        env.extend(cache.vars.iter().map(|var| (var.into(), dir.clone().into())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "/nowhere/u";
    const OWN: &str = "/nowhere/data/web/cache";

    fn moved(host: &[(&str, &str)], opened: &[&str], mac: bool) -> Vec<(String, String)> {
        let mut env: Env = host.iter().map(|(k, v)| (k.into(), v.into())).collect();
        let opened: Vec<PathBuf> = opened.iter().map(PathBuf::from).collect();
        set(&mut env, Path::new(HOME), Path::new(OWN), &opened, mac);
        env.into_iter().map(|(k, v)| (k.into_string().unwrap(), v.into_string().unwrap())).collect()
    }

    #[track_caller]
    fn stays(host: &[(&str, &str)], opened: &[&str], mac: bool, want: &[(&str, &str)]) {
        let got = moved(host, opened, mac);
        let outside: Vec<(&str, &str)> = got.iter().map(|(k, v)| (k.as_str(), v.as_str())).filter(|(_, v)| !v.starts_with(OWN)).collect();
        assert_eq!(outside, want, "{host:?} {opened:?}");
    }

    #[test]
    fn every_tool_downloads_to_the_instances_own_dir_wherever_it_did_before() {
        let want = [
            ("BUN_INSTALL_CACHE_DIR", "/bun"),
            ("CARGO_HOME", "/cargo"),
            ("DENO_DIR", "/deno"),
            ("GOCACHE", "/go-build"),
            ("GOMODCACHE", "/go/pkg/mod"),
            ("GOPATH", "/go"),
            ("PIP_CACHE_DIR", "/pip"),
            ("UV_CACHE_DIR", "/uv"),
            ("XDG_CACHE_HOME", ""),
            ("YARN_GLOBAL_FOLDER", "/yarn-berry"),
            ("npm_config_cache", "/npm"),
            ("npm_config_store_dir", "/pnpm-store"),
            ("pnpm_config_store_dir", "/pnpm-store"),
        ]
        .map(|(var, dir)| (var.to_string(), format!("{OWN}{dir}")));
        let host = [("CARGO_HOME", "/opt/cargo"), ("NPM_CONFIG_CACHE", "/opt/npm"), ("XDG_CACHE_HOME", "/opt/cache")];
        for mac in [false, true] {
            assert_eq!(moved(&[], &[], mac), want);
            assert_eq!(moved(&host, &["/nowhere/logs"], mac), want);
        }
    }

    #[test]
    fn yarns_cache_folder_is_not_set_as_it_would_replace_one_committed_to_the_repo() {
        assert!(CACHES.iter().all(|c| !c.vars.contains(&"YARN_CACHE_FOLDER")));
    }

    #[test]
    fn a_cache_opened_where_the_tool_usually_keeps_it_stays_in_use() {
        stays(&[], &["/nowhere/u/.npm"], false, &[("npm_config_cache", "/nowhere/u/.npm")]);
        stays(&[], &["/nowhere/u/.cache/uv"], false, &[("UV_CACHE_DIR", "/nowhere/u/.cache/uv")]);
        stays(&[], &["/nowhere/u/.cache/pip"], true, &[("XDG_CACHE_HOME", "/nowhere/u/.cache")]);
        stays(&[], &["/nowhere/u/Library/Caches/pip"], true, &[("PIP_CACHE_DIR", "/nowhere/u/Library/Caches/pip")]);
        let all_of_it = [
            ("DENO_DIR", "/nowhere/u/.cache/deno"),
            ("GOCACHE", "/nowhere/u/.cache/go-build"),
            ("PIP_CACHE_DIR", "/nowhere/u/.cache/pip"),
            ("UV_CACHE_DIR", "/nowhere/u/.cache/uv"),
            ("XDG_CACHE_HOME", "/nowhere/u/.cache"),
        ];
        stays(&[], &["/nowhere/u/.cache"], false, &all_of_it);
    }

    #[test]
    fn a_cache_opened_where_the_callers_env_moved_it_stays_in_use() {
        stays(&[("NPM_CONFIG_CACHE", "/srv/npm")], &["/srv/npm"], false, &[("npm_config_cache", "/srv/npm")]);
        stays(&[("npm_config_cache", "/srv/npm")], &["/nowhere/u/.npm"], false, &[]);
        stays(&[("XDG_CACHE_HOME", "/srv/c")], &["/srv/c/uv"], false, &[("UV_CACHE_DIR", "/srv/c/uv")]);
        stays(&[("GOPATH", "/srv/go:/srv/go2")], &["/srv/go/pkg/mod"], false, &[("GOMODCACHE", "/srv/go/pkg/mod")]);
    }

    #[test]
    fn opening_a_part_of_a_tools_dir_counts_for_the_narrowest_one_around_it() {
        stays(&[], &["/nowhere/u/.cargo/registry"], false, &[("CARGO_HOME", "/nowhere/u/.cargo")]);
        stays(&[], &["/nowhere/u/.cache/ms-playwright"], false, &[("XDG_CACHE_HOME", "/nowhere/u/.cache")]);
        stays(&[], &["/nowhere/u/go/src/app"], false, &[]);
        stays(&[], &["/nowhere/u/go"], false, &[("GOMODCACHE", "/nowhere/u/go/pkg/mod"), ("GOPATH", "/nowhere/u/go")]);
    }

    #[test]
    fn npm_reads_its_variables_in_any_case_and_the_others_dont() {
        assert!(same_variable(OsStr::new("NPM_CONFIG_CACHE"), "npm_config_cache"));
        assert!(same_variable(OsStr::new("npm_config_cache"), "NPM_CONFIG_CACHE"));
        assert!(!same_variable(OsStr::new("cargo_home"), "CARGO_HOME"));
    }
}
