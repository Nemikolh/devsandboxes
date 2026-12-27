//! `devsandbox install deps`: what the sandboxes of a config need on this
//! host and don't have (docs/architecture/instances/missing-deps.md).
//!
//! A need is met when the check `run` makes passes, and what is missing is
//! what that check's refusal names ([`Missing`]), so this never disagrees
//! with a `run`. All of it is listed first; then each installer shows its
//! own plan and asks. What can't be set up here is named with why, the rest
//! still is, and the command fails. [`offer`] is the same for a refused
//! command, in a process of its own: what an installer prints isn't that
//! command's output.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use crate::commands::run::{isolation_on, os_sandbox, pin};
use crate::config::{Config, Isolation, SandboxProperties};
use crate::deps::{Dep, Missing};
use crate::runtime::installed::{installed_on, missing_note};
use crate::runtime::{default_runtime, of, Runtime};

use super::{bubblewrap, gvisor};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Need {
    Gvisor(Runtime),
    OsSandbox,
}

impl Need {
    fn check(self) -> Result<()> {
        match self {
            Need::Gvisor(rt) if !installed_on(rt) => bail!(missing_note(rt)),
            Need::Gvisor(rt) => isolation_on(of(rt), Some(Isolation::Gvisor)).map(drop),
            Need::OsSandbox => os_sandbox::check(),
        }
    }
}

fn need(props: &SandboxProperties, default: Runtime) -> Result<Option<Need>> {
    Ok(match props.isolation {
        Some(Isolation::Gvisor) => Some(Need::Gvisor(pin::runtime_for(None, props.runtime, default))),
        Some(Isolation::None) if props.os_sandbox != Some(false) => Some(Need::OsSandbox),
        Some(Isolation::Vm) => return Err(Isolation::Vm.unsupported()),
        Some(Isolation::None) | None => None,
    })
}

type Sandboxes = Vec<String>;

#[derive(Debug, Default, PartialEq)]
struct Found {
    needed: bool,
    missing: BTreeMap<Dep, Sandboxes>,
    cant: Vec<(Sandboxes, String)>,
}

fn find(config: &Config, default: Runtime, check: impl Fn(Need) -> Result<()>) -> Found {
    let mut found = Found::default();
    let mut needs = BTreeMap::<Need, Sandboxes>::new();
    for name in config.sandboxes.keys() {
        let shown = crate::git_guard::one_line(name);
        match config.resolve_sandbox(name).and_then(|s| need(&s.properties, default)) {
            Ok(Some(need)) => needs.entry(need).or_default().push(shown),
            Ok(None) => {}
            Err(e) => found.cant.push((vec![shown], format!("{e:#}"))),
        }
    }
    for (need, sandboxes) in needs {
        found.needed = true;
        match check(need).map_err(|e| e.downcast::<Missing>()) {
            Ok(()) => {}
            Err(Ok(missing)) => missing.deps.iter().for_each(|dep| found.missing.entry(*dep).or_default().extend(sandboxes.clone())),
            Err(Err(e)) => found.cant.push((sandboxes, format!("{e:#}"))),
        }
    }
    found
}

fn named(sandboxes: &[String]) -> String {
    sandboxes.iter().map(|s| format!("`{s}`")).collect::<Vec<_>>().join(", ")
}

fn listing(deps: impl IntoIterator<Item = (Dep, String)>) -> String {
    let lines: String = deps.into_iter().map(|(dep, of)| format!("\n  {dep}{of}")).collect();
    format!("missing on this host:{lines}")
}

fn install(dep: Dep, yes: bool) -> Result<()> {
    match dep {
        Dep::GvisorDocker => gvisor(Some(Runtime::Docker), false, yes),
        Dep::GvisorPodman => gvisor(Some(Runtime::Podman), false, yes),
        Dep::Bubblewrap | Dep::BubblewrapProfile => bubblewrap::install(yes),
    }
}

fn install_each(deps: &[Dep], install: impl Fn(Dep) -> Result<()>) -> Vec<String> {
    let tried = deps.iter().filter_map(|dep| install(*dep).err().map(|e| format!("{dep}: {e:#}")));
    tried.collect()
}

pub(crate) fn deps(dir: &Path, only: &[Dep], yes: bool) -> Result<()> {
    if !only.is_empty() {
        return ended(install_each(only, |dep| install(dep, yes)));
    }
    let config = Config::load(dir)?;
    let found = find(&config, default_runtime(), Need::check);
    for (sandboxes, why) in &found.cant {
        eprintln!("can't be set up here, for {}: {why}", named(sandboxes));
    }
    if !found.missing.is_empty() {
        eprintln!("{}", listing(found.missing.iter().map(|(dep, sandboxes)| (*dep, format!(", for {}", named(sandboxes))))));
    } else if found.cant.is_empty() {
        println!("{}", nothing_to_do(&found));
    }
    let missing: Vec<Dep> = found.missing.into_keys().collect();
    let mut failed: Vec<String> = found.cant.iter().map(|(sandboxes, _)| format!("what {} needs, see above", named(sandboxes))).collect();
    failed.extend(install_each(&missing, |dep| install(dep, yes)));
    ended(failed)
}

fn nothing_to_do(found: &Found) -> &'static str {
    match found.needed {
        true => "all that these sandboxes need is already set up",
        false => "no sandbox of this config needs anything installed",
    }
}

fn ended(failed: Vec<String>) -> Result<()> {
    if failed.is_empty() {
        return Ok(());
    }
    bail!("not set up:\n  {}", failed.join("\n  "))
}

pub(crate) fn install_argv(exe: String, dir: &Path, deps: &[Dep], yes: bool) -> Vec<String> {
    let only: Vec<&str> = deps.iter().map(|d| d.key()).collect();
    let mut argv = vec![exe, "-C".into(), dir.to_string_lossy().into_owned(), "install".into(), "deps".into()];
    argv.push(format!("--only={}", only.join(",")));
    if yes {
        argv.push("--yes".into());
    }
    argv
}

pub(crate) fn offer(dir: &Path, deps: &[Dep]) -> bool {
    eprintln!("{}", listing(deps.iter().map(|dep| (*dep, String::new()))));
    let installed = run_install(dir, deps);
    if let Err(e) = &installed {
        eprintln!("{e:#}");
    }
    installed.unwrap_or(false)
}

fn run_install(dir: &Path, deps: &[Dep]) -> Result<bool> {
    use std::os::fd::AsFd;
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    let exe = crate::exe::devsandbox().context("cannot find the devsandbox binary")?;
    let argv = install_argv(exe.to_string_lossy().into_owned(), dir, deps, false);
    let to_stderr = std::io::stderr().as_fd().try_clone_to_owned()?;
    let status = Command::new(&argv[0]).args(&argv[1..]).stdout(Stdio::from(to_stderr)).status()?;
    Ok(status.success())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn config(text: &str) -> Config {
        Config::parse(text).unwrap()
    }

    fn missing(dep: Dep) -> Result<()> {
        Err(Missing::refusal(Some(dep), "missing".into()))
    }

    #[test]
    fn a_need_follows_extends_the_runtime_pin_and_os_sandbox() {
        let config = config(
            "[template.safe]\nisolation = \"gvisor\"\n\
             [sandbox.a]\nextends = \"safe\"\nfolder = \".\"\nimage = \"i\"\n\
             [sandbox.b]\nextends = \"safe\"\nruntime = \"podman\"\nfolder = \".\"\nimage = \"i\"\n\
             [sandbox.c]\nfolder = \".\"\nimage = \"i\"\n\
             [sandbox.d]\nfolder = \".\"\nisolation = \"none\"\n\
             [sandbox.e]\nfolder = \".\"\nisolation = \"none\"\nos-sandbox = false\n",
        );
        let of = |name: &str| need(&config.resolve_sandbox(name).unwrap().properties, Runtime::Docker).unwrap();
        assert_eq!(of("a"), Some(Need::Gvisor(Runtime::Docker)));
        assert_eq!(of("b"), Some(Need::Gvisor(Runtime::Podman)));
        assert_eq!(of("c"), None);
        assert_eq!(of("d"), Some(Need::OsSandbox));
        assert_eq!(of("e"), None);
    }

    #[test]
    fn each_need_is_checked_once_and_what_cant_be_met_is_named_beside_what_can() {
        let config = config(
            "[sandbox.a]\nfolder = \".\"\nimage = \"i\"\nisolation = \"gvisor\"\n\
             [sandbox.b]\nfolder = \".\"\nimage = \"i\"\nisolation = \"gvisor\"\n\
             [sandbox.c]\nfolder = \".\"\nimage = \"i\"\nisolation = \"gvisor\"\nruntime = \"podman\"\n\
             [sandbox.d]\nfolder = \".\"\nisolation = \"none\"\n",
        );
        let checked = RefCell::new(Vec::new());
        let found = find(&config, Runtime::Docker, |need| {
            checked.borrow_mut().push(need);
            match need {
                Need::Gvisor(Runtime::Docker) => missing(Dep::GvisorDocker),
                Need::Gvisor(_) => bail!("rootful podman"),
                Need::OsSandbox => Ok(()),
            }
        });
        assert_eq!(checked.into_inner(), [Need::Gvisor(Runtime::Docker), Need::Gvisor(Runtime::Podman), Need::OsSandbox]);
        assert_eq!(found.missing, BTreeMap::from([(Dep::GvisorDocker, vec!["a".to_string(), "b".into()])]));
        assert_eq!(found.cant, [(vec!["c".to_string()], "rootful podman".to_string())]);
        assert!(ended(Vec::new()).is_ok() && ended(vec!["what `c` needs".into()]).is_err(), "the exit status says so");
    }

    #[test]
    fn nothing_needed_and_everything_there_are_told_apart() {
        let plain = find(&config("[sandbox.a]\nfolder = \".\"\nimage = \"i\"\n"), Runtime::Docker, |_| panic!("checked"));
        assert_eq!(plain, Found::default());
        assert!(nothing_to_do(&plain).contains("needs anything"));
        let there = find(&config("[sandbox.a]\nfolder = \".\"\nisolation = \"none\"\n"), Runtime::Docker, |_| Ok(()));
        assert!(there.missing.is_empty() && there.cant.is_empty());
        assert!(nothing_to_do(&there).contains("already set up"));
    }

    #[test]
    fn one_that_fails_leaves_the_others_to_be_installed() {
        let tried = RefCell::new(Vec::new());
        let failed = install_each(&[Dep::GvisorDocker, Dep::Bubblewrap], |dep| {
            tried.borrow_mut().push(dep);
            if dep == Dep::GvisorDocker { bail!("nothing changed") } else { Ok(()) }
        });
        assert_eq!(tried.into_inner(), [Dep::GvisorDocker, Dep::Bubblewrap]);
        assert_eq!(failed, ["gVisor for docker (with sudo): nothing changed"]);
    }

    #[test]
    fn a_list_names_each_dep_and_says_which_use_sudo() {
        let text = listing([(Dep::GvisorPodman, ", for `a`".to_string()), (Dep::Bubblewrap, String::new())]);
        assert_eq!(text, "missing on this host:\n  gVisor for podman, for `a`\n  bubblewrap (with sudo)");
    }
}
