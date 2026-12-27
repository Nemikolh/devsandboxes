//! What a sandbox needs from this host that devsandbox can install itself
//! (docs/architecture/instances/missing-deps.md): a closed list, [`Dep`]. A
//! config, a wire message or a file only ever picks from it, so none of them
//! can name a package, a path or a command that would then run as root.
//!
//! A refusal that an install would fix is a [`Missing`], an error with the
//! list in it; any other refusal stays plain text and offers nothing. It
//! travels as that error within a process, and from a daemon's subprocess
//! as a [`report`] in the file the daemon named in [`FILE_ENV`]. What is read
//! back is a whole valid list or nothing ([`parse`]).

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::OnceLock;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const FILE_ENV: &str = "DEVSANDBOX_DEPS_FILE";

pub const INSTALL: &str = "`devsandbox install deps`";

#[cfg_attr(not(unix), allow(dead_code, reason = "only the daemon and its clients read one, which are unix-only"))]
const MAX_REPORT: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Dep {
    GvisorDocker,
    GvisorPodman,
    Bubblewrap,
    BubblewrapProfile,
}

impl Dep {
    #[cfg_attr(not(unix), allow(dead_code, reason = "only `devsandbox install` and what runs it need it, which are unix-only"))]
    pub fn key(self) -> &'static str {
        match self {
            Dep::GvisorDocker => "gvisor-docker",
            Dep::GvisorPodman => "gvisor-podman",
            Dep::Bubblewrap => "bubblewrap",
            Dep::BubblewrapProfile => "bubblewrap-profile",
        }
    }

    fn what(self) -> &'static str {
        match self {
            Dep::GvisorDocker => "gVisor for docker",
            Dep::GvisorPodman => "gVisor for podman",
            Dep::Bubblewrap => "bubblewrap",
            Dep::BubblewrapProfile => "an AppArmor profile that lets bubblewrap work",
        }
    }

    pub fn needs_root(self) -> bool {
        self != Dep::GvisorPodman
    }
}

impl fmt::Display for Dep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.what(), if self.needs_root() { " (with sudo)" } else { "" })
    }
}

#[derive(Debug)]
pub struct Missing {
    pub deps: Vec<Dep>,
    message: String,
}

impl Missing {
    pub fn refusal(dep: Option<Dep>, message: String) -> anyhow::Error {
        match dep {
            Some(dep) => Missing { deps: vec![dep], message }.into(),
            None => anyhow::Error::msg(message),
        }
    }
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Missing {}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the daemon and its clients read one, which are unix-only"))]
pub fn parse(list: &Value) -> Option<Vec<Dep>> {
    let mut deps = Vec::<Dep>::deserialize(list).ok()?;
    deps.sort();
    deps.dedup();
    Some(deps)
}

pub fn go_on_once_installed<T>(mut go: impl FnMut() -> Result<T>, offer: impl FnOnce(&[Dep]) -> bool) -> Result<T> {
    match go() {
        Err(e) if e.downcast_ref::<Missing>().is_some_and(|m| offer(&m.deps)) => go(),
        done => done,
    }
}

static REPORT_TO: OnceLock<PathBuf> = OnceLock::new();

pub fn take_report_file(in_process: bool) {
    let Some(path) = std::env::var_os(FILE_ENV) else { return };
    unsafe { std::env::remove_var(FILE_ENV) };
    if in_process {
        let _ = REPORT_TO.set(path.into());
    }
}

pub fn report(deps: &[Dep]) {
    if let Some(path) = REPORT_TO.get()
        && let Ok(mut file) = OpenOptions::new().write(true).truncate(true).open(path)
        && let Ok(text) = serde_json::to_vec(deps)
    {
        let _ = file.write_all(&text);
    }
}

pub fn report_nothing_missing() {
    report(&[]);
}

#[cfg_attr(not(unix), allow(dead_code, reason = "only the daemon and its clients read one, which are unix-only"))]
pub fn read_report(file: &mut File) -> Option<Vec<Dep>> {
    let mut text = Vec::new();
    file.seek(SeekFrom::Start(0)).ok()?;
    file.take(MAX_REPORT).read_to_end(&mut text).ok()?;
    parse(&serde_json::from_slice(&text).ok()?)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use anyhow::{bail, Context};
    use clap::ValueEnum;
    use serde_json::json;

    use super::*;

    #[test]
    fn a_dep_has_one_name_on_the_command_line_and_on_the_wire() {
        for dep in Dep::value_variants() {
            assert_eq!(serde_json::to_value(dep).unwrap(), dep.key());
            assert_eq!(dep.to_possible_value().unwrap().get_name(), dep.key());
        }
    }

    #[test]
    fn a_list_with_anything_devsandbox_does_not_know_names_nothing() {
        let both = Some(vec![Dep::GvisorPodman, Dep::Bubblewrap]);
        assert_eq!(parse(&json!(["bubblewrap", "gvisor-podman", "bubblewrap"])), both);
        for forged in [json!(["bubblewrap", "curl"]), json!(["bubblewrap; rm -rf /"]), json!("bubblewrap"), json!([{"bubblewrap": 1}]), json!(null)] {
            assert_eq!(parse(&forged), None, "{forged}");
        }
    }

    #[test]
    fn a_report_that_is_empty_cut_or_endless_reads_as_none() {
        let path = std::env::temp_dir().join(format!("devsandbox-deps-report-{}", std::process::id()));
        let read = |text: &str| {
            std::fs::write(&path, text).unwrap();
            read_report(&mut File::open(&path).unwrap())
        };
        assert_eq!(read("[]"), Some(Vec::new()));
        assert_eq!(read("[\"bubblewrap-profile\"]"), Some(vec![Dep::BubblewrapProfile]));
        for bad in ["", "[\"bubble", "[\"sudo\"]", &format!("[\"bubblewrap\"{}]", " ".repeat(2000))] {
            assert_eq!(read(bad), None, "{bad:?}");
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn the_command_goes_on_once_after_an_install_and_never_asks_again() {
        let refused = || Err::<(), _>(Missing::refusal(Some(Dep::Bubblewrap), "no bwrap".into())).context("nothing was started");
        let (runs, offers) = (Cell::new(0), Cell::new(0));
        let offer = |yes: bool| {
            let offers = &offers;
            move |deps: &[Dep]| {
                assert_eq!(deps, [Dep::Bubblewrap]);
                offers.set(offers.get() + 1);
                yes
            }
        };
        let e = go_on_once_installed(|| { runs.set(runs.get() + 1); refused() }, offer(true)).unwrap_err();
        assert_eq!((runs.get(), offers.get()), (2, 1), "still refused: shown, not offered again");
        assert_eq!(format!("{e:#}"), "nothing was started: no bwrap");

        runs.set(0);
        go_on_once_installed(|| { runs.set(runs.get() + 1); refused() }, offer(false)).unwrap_err();
        assert_eq!(runs.get(), 1, "a no changes nothing");

        runs.set(0);
        let done = go_on_once_installed(|| { runs.set(runs.get() + 1); if runs.get() == 1 { refused() } else { Ok(()) } }, offer(true));
        assert!(done.is_ok());
    }

    #[test]
    fn a_refusal_no_install_would_fix_offers_nothing() {
        let plain = |e: fn() -> Result<()>| go_on_once_installed(e, |_| panic!("offered")).unwrap_err().to_string();
        assert_eq!(plain(|| Err(Missing::refusal(None, "rootless docker".into()))), "rootless docker");
        assert_eq!(plain(|| bail!("no such sandbox")), "no such sandbox");
    }
}
