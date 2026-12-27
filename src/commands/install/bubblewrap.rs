//! bubblewrap for `isolation = "none"` on Linux: the distribution's package,
//! and on an Ubuntu whose kernel refuses it, the AppArmor profile Ubuntu
//! ships but doesn't load (docs/architecture/instances/missing-deps.md,
//! *bubblewrap*).
//!
//! What is missing is found by the check a `run` makes
//! ([`os_sandbox::check`]), before and after. Whether the profile will be
//! needed isn't known until the package is there, so the root script decides
//! that itself, and is shown with the decision in it. A profile someone else
//! put at [`PROFILE`] is never replaced.

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::commands::run::os_sandbox;
use crate::deps::{Dep, Missing};
use crate::runtime::{fixed_path, FIXED_PATH};

use super::agreed;
use super::root::{root_plan, run_as_root};

const BWRAP: &str = "/usr/bin/bwrap";
const PROFILE: &str = "/etc/apparmor.d/bwrap";
const EXTRA: &str = "/usr/share/apparmor/extra-profiles/bwrap-userns-restrict";
const LOADED_BY_UBUNTU: &str = "/etc/apparmor.d/bwrap-userns-restrict";
const RESTRICTED: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Manager {
    Apt,
    Dnf,
    Pacman,
}

impl Manager {
    fn among(is_file: impl Fn(&Path) -> bool) -> Option<Manager> {
        let known = [
            (Manager::Apt, "apt-get", "/etc/debian_version"),
            (Manager::Dnf, "dnf", "/etc/redhat-release"),
            (Manager::Pacman, "pacman", "/etc/arch-release"),
        ];
        let has = |program: &str| FIXED_PATH.split(':').any(|dir| is_file(&Path::new(dir).join(program)));
        known.into_iter().find(|(_, program, distribution)| has(program) && is_file(Path::new(distribution))).map(|(m, ..)| m)
    }

    fn here() -> Option<Manager> {
        Manager::among(Path::is_file)
    }

    fn package_script(self) -> &'static str {
        match self {
            Manager::Apt => "DEBIAN_FRONTEND=noninteractive apt-get install -y bubblewrap\n",
            Manager::Dnf => "dnf install -y bubblewrap\n",
            Manager::Pacman => "pacman -S --needed --noconfirm bubblewrap\n",
        }
    }
}

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no bwrap to install"))]
pub(crate) fn package_installable() -> bool {
    Manager::here().is_some()
}

#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS has no AppArmor"))]
pub(crate) fn profile_obstacle(tool: &Path) -> Option<String> {
    obstacle(tool, Manager::here(), |path| std::fs::read(path).ok())
}

fn obstacle(tool: &Path, manager: Option<Manager>, read: impl Fn(&str) -> Option<Vec<u8>>) -> Option<String> {
    if tool != Path::new(BWRAP) {
        return Some(format!("load one that lets `{}` create user namespaces", tool.display()));
    }
    if read(LOADED_BY_UBUNTU).is_some() {
        return Some(format!("`{LOADED_BY_UBUNTU}` should, so load it: `sudo apparmor_parser -r {LOADED_BY_UBUNTU}`"));
    }
    if manager != Some(Manager::Apt) {
        return Some(format!("load one that lets `{BWRAP}` create user namespaces"));
    }
    let theirs = read(PROFILE)?;
    (read(EXTRA) != Some(theirs)).then(|| {
        format!("`{PROFILE}` is there already and isn't known to be the one Ubuntu ships, so devsandbox leaves it alone: fix or remove it")
    })
}

fn profile_script(root: &str) -> String {
    format!(
        "if [ \"$(cat {root}{RESTRICTED} 2>/dev/null)\" = 1 ] && [ ! -e {root}{LOADED_BY_UBUNTU} ]; then\n\
         \x20 DEBIAN_FRONTEND=noninteractive apt-get install -y apparmor-profiles\n\
         \x20 if [ -e {root}{PROFILE} ] && ! cmp -s {root}{EXTRA} {root}{PROFILE}; then\n\
         \x20   echo '{PROFILE} is there already and is another profile: left alone' >&2\n\
         \x20 else\n\
         \x20   install -m 644 {root}{EXTRA} {root}{PROFILE}\n\
         \x20   apparmor_parser -r {root}{PROFILE}\n\
         \x20 fi\n\
         fi\n"
    )
}

fn script(manager: Manager, package: bool) -> String {
    let mut script = String::from("set -eu\n");
    if manager == Manager::Apt {
        script.push_str("apt-get update || echo 'some package lists are out of date' >&2\n");
    }
    if package {
        script.push_str(manager.package_script());
    }
    if manager == Manager::Apt {
        script.push_str(&profile_script(""));
    }
    fixed_path(&script)
}

pub fn install(yes: bool) -> Result<()> {
    let Err(refused) = os_sandbox::check() else {
        println!("the sandbox around `isolation = \"none\"` is already set up");
        return Ok(());
    };
    let missing = refused.downcast::<Missing>()?;
    let package = missing.deps.contains(&Dep::Bubblewrap);
    let manager = Manager::here().context("no package manager devsandbox knows is here")?;
    let (what, question) = match package {
        true => ("install bubblewrap", "Install bubblewrap?"),
        false => ("let bubblewrap past this host's AppArmor", "Load the AppArmor profile for bubblewrap?"),
    };
    let script = script(manager, package);
    agreed(&root_plan(what, &script), question, yes)?;
    run_as_root(&script)?;
    if let Err(e) = os_sandbox::check() {
        bail!("the script ran, but bubblewrap still can't be used: {e:#}");
    }
    println!("bubblewrap is set up");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn the_package_manager_is_the_distributions_own_and_not_one_that_happens_to_be_there() {
        let among = |files: &[&str]| Manager::among(|p| files.iter().any(|f| p == Path::new(f)));
        assert_eq!(among(&["/usr/bin/apt-get", "/etc/debian_version"]), Some(Manager::Apt));
        assert_eq!(among(&["/usr/bin/dnf", "/etc/redhat-release"]), Some(Manager::Dnf));
        assert_eq!(among(&["/usr/sbin/pacman", "/etc/arch-release"]), Some(Manager::Pacman));
        assert_eq!(among(&["/usr/bin/apt-get", "/usr/bin/dnf", "/etc/redhat-release"]), Some(Manager::Dnf), "apt on a Fedora");
        assert_eq!(among(&["/home/me/bin/apt-get", "/etc/debian_version"]), None, "one on the user's PATH");
        assert_eq!(among(&["/usr/bin/zypper"]), None);
    }

    #[test]
    fn a_script_asks_nothing_and_never_upgrades_part_of_an_arch() {
        let of = |manager| script(manager, true);
        assert!(of(Manager::Apt).contains("DEBIAN_FRONTEND=noninteractive apt-get install -y bubblewrap\n"));
        assert!(of(Manager::Dnf).contains("dnf install -y bubblewrap\n"));
        let arch = of(Manager::Pacman);
        assert!(arch.contains("pacman -S --needed --noconfirm bubblewrap\n") && !arch.contains("-Sy"), "{arch}");
        for manager in [Manager::Dnf, Manager::Pacman] {
            assert!(!of(manager).contains("apparmor"), "{manager:?}");
        }
        let profile_only = script(Manager::Apt, false);
        assert!(!profile_only.contains("-y bubblewrap") && profile_only.contains("apparmor_parser -r /etc/apparmor.d/bwrap\n"));
    }

    #[test]
    fn the_root_scripts_are_valid_sh_with_a_fixed_path() {
        for (manager, package) in [(Manager::Apt, true), (Manager::Apt, false), (Manager::Dnf, true), (Manager::Pacman, true)] {
            let script = script(manager, package);
            assert!(script.starts_with("PATH=/usr/sbin:/usr/bin:/sbin:/bin; export PATH; set -eu\n"), "{script}");
            let out = Command::new("/bin/sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(out.status.success(), "{}\n{script}", String::from_utf8_lossy(&out.stderr));
        }
    }

    struct Etc(std::path::PathBuf);

    impl Etc {
        fn new(name: &str, files: &[(&str, &str)]) -> Etc {
            use std::os::unix::fs::PermissionsExt;
            let root = std::env::temp_dir().join(format!("devsandbox-bwrap-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for dir in ["bin", "etc/apparmor.d"] {
                std::fs::create_dir_all(root.join(dir)).unwrap();
            }
            for stub in ["apt-get", "apparmor_parser"] {
                let path = root.join("bin").join(stub);
                std::fs::write(&path, format!("#!/bin/sh\necho \"{stub} $*\"\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            for (path, text) in files {
                let path = root.join(path.trim_start_matches('/'));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, text).unwrap();
            }
            Etc(root)
        }

        fn run(&self) -> String {
            let root = self.0.to_str().unwrap();
            let path = format!("{root}/bin:/usr/bin:/bin");
            let script = format!("set -eu\n{}", profile_script(root));
            let out = Command::new("/bin/sh").args(["-c", &script]).env("PATH", path).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap()
        }

        fn profile(&self) -> Option<String> {
            std::fs::read_to_string(self.0.join(PROFILE.trim_start_matches('/'))).ok()
        }
    }

    impl Drop for Etc {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_script_loads_the_profile_only_on_a_kernel_that_restricts_and_has_none() {
        let ubuntu_24_04 = Etc::new("24", &[(RESTRICTED, "1\n"), (EXTRA, "shipped")]);
        assert!(ubuntu_24_04.run().contains("apparmor_parser -r "));
        assert_eq!(ubuntu_24_04.profile().as_deref(), Some("shipped"));
        assert!(ubuntu_24_04.run().contains("apparmor_parser -r "), "the same file there already is loaded");

        let ubuntu_26_04 = Etc::new("26", &[(RESTRICTED, "1\n"), (LOADED_BY_UBUNTU, "own")]);
        let ubuntu_22_04 = Etc::new("22", &[(RESTRICTED, "0\n"), (EXTRA, "shipped")]);
        let debian = Etc::new("debian", &[]);
        for untouched in [ubuntu_26_04, ubuntu_22_04, debian] {
            assert_eq!((untouched.run().as_str(), untouched.profile()), ("", None));
        }
    }

    #[test]
    fn the_script_leaves_another_profile_as_it_is() {
        let etc = Etc::new("theirs", &[(RESTRICTED, "1\n"), (EXTRA, "shipped"), (PROFILE, "theirs")]);
        assert!(!etc.run().contains("apparmor_parser"));
        assert_eq!(etc.profile().as_deref(), Some("theirs"));
    }

    #[test]
    fn the_profile_is_offered_only_where_loading_it_would_help_and_replace_nothing() {
        let bwrap = Path::new(BWRAP);
        let why = |tool: &Path, manager, files: &[(&str, &str)]| {
            obstacle(tool, manager, |path| files.iter().find(|(p, _)| *p == path).map(|(_, t)| t.as_bytes().to_vec()))
        };
        let apt = Some(Manager::Apt);
        assert_eq!(why(bwrap, apt, &[]), None);
        assert_eq!(why(bwrap, apt, &[(EXTRA, "a"), (PROFILE, "a")]), None);
        assert!(why(bwrap, apt, &[(EXTRA, "a"), (PROFILE, "b")]).unwrap().contains("leaves it alone"));
        assert!(why(bwrap, apt, &[(PROFILE, "b")]).unwrap().contains("leaves it alone"), "nothing to compare it with");
        assert!(why(bwrap, apt, &[(LOADED_BY_UBUNTU, "a")]).unwrap().contains("apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict"));
        assert!(why(bwrap, None, &[]).is_some());
        assert!(why(Path::new("/usr/local/bin/bwrap"), apt, &[]).unwrap().contains("`/usr/local/bin/bwrap`"));
    }
}
