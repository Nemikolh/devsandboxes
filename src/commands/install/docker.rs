//! gVisor for this host's docker daemon, which runs as root and so must own
//! what it runs: one root script, shown before it runs, copies the unpacked
//! programs to [`DIR`], registers `runsc` there and reloads docker.
//!
//! The copies are checked once they are out of the user's reach, against
//! hashes of the verified archive's own bytes: a program of the user's that
//! rewrites the unpacked files in between makes the script fail, and
//! nothing is registered. A `runsc` registered by someone else is left alone
//! when a sandbox can use it, and replaced, said so in the question, when
//! it would lose a sandbox's files.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use crate::runtime::gvisor::{docker_runtimes, DockerRuntimes, Registration};
use crate::runtime::identity::Mode;
use crate::runtime::{fixed_path, of, Backend, Runtime, INFO_TIMEOUT};
use crate::serve::machines::ssh::quote;

use super::archive::{fetch, Release, Staging, Unpacked, VERSION};
use super::{agreed, can_agree, installed_version, is_pinned, restart_note, running, still_used};

const DIR: &str = "/usr/local/lib/devsandbox/gvisor";

const RELOAD: &str = "systemctl reload docker || echo 'docker was not reloaded: reload it yourself' >&2\n";

const RELOADED_WITHIN: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq, Eq)]
enum Found {
    Ready,
    Theirs(String),
    Missing { replaces: Option<String> },
}

fn is_ours(runsc: &Registration) -> bool {
    runsc.path.as_deref().is_some_and(|p| Path::new(p).starts_with(DIR))
}

fn find(runsc: Option<&Registration>, pinned: bool) -> Found {
    let Some(runsc) = runsc else { return Found::Missing { replaces: None } };
    if is_ours(runsc) {
        return if pinned && runsc.keeps_files() { Found::Ready } else { Found::Missing { replaces: None } };
    }
    let theirs = runsc.path.clone().unwrap_or_else(|| "a containerd shim".into());
    if runsc.keeps_files() { Found::Theirs(theirs) } else { Found::Missing { replaces: Some(theirs) } }
}

fn refusal(endpoint: &str, native: bool, mode: Option<Mode>) -> Option<String> {
    if !endpoint.starts_with("unix://") {
        Some(format!("docker talks to `{endpoint}`, not to a daemon of this host"))
    } else if !native {
        Some("docker runs in a VM or elsewhere here (Docker Desktop, or one like it), where this host's gVisor can't be used".into())
    } else if mode == Some(Mode::RootlessDocker) {
        Some(format!("gVisor on rootless docker: {}", crate::NOT_SUPPORTED_YET))
    } else {
        None
    }
}

fn check_docker(rt: &dyn Backend) -> Result<()> {
    let endpoint = rt.output_quiet(&["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"])?;
    let native = rt.engine_info(INFO_TIMEOUT)?.native;
    match refusal(&endpoint, native, rt.identity_fast_path()?.mode.ok()) {
        Some(why) => bail!("gVisor can't be set up here: {why}"),
        None => Ok(()),
    }
}

fn runtimes(rt: &dyn Backend) -> Result<DockerRuntimes> {
    docker_runtimes(&rt.output_quiet(&["info", "--format", "{{json .}}"])?)
}

fn copy_checked(src: &str, files: &[Unpacked]) -> String {
    let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    let sums: String = files.iter().map(|f| format!("{}  {}\n", f.sha256, f.name)).collect();
    format!(
        "for f in {}; do cat {}/\"$f\" > \"$f\"; done\n\
         sha256sum -c - >&2 <<'SUMS'\n{sums}SUMS\n",
        names.join(" "),
        quote(src)
    )
}

fn install_script(copied: Option<(&str, &[Unpacked])>) -> String {
    let mut script = String::from("set -eu\n");
    if let Some((src, files)) = copied {
        script.push_str(&format!(
            "umask 022\n\
             install -d -o 0 -g 0 -m 755 /usr/local/lib/devsandbox {DIR}\n\
             new=$(mktemp -d {DIR}/new.XXXXXX)\n\
             trap 'rm -rf \"$new\"' EXIT\n\
             cd \"$new\"\n\
             mkdir gvisor-bin\n\
             {}\
             chmod 755 runsc gvisor-bin gvisor-bin/*\n\
             rm -rf {DIR}/gvisor-bin\n\
             mv gvisor-bin {DIR}/gvisor-bin\n\
             mv -f runsc {DIR}/runsc\n\
             cd /\n",
            copy_checked(src, files)
        ));
    }
    script.push_str(&format!("{DIR}/runsc install -- --overlay2=none\n{RELOAD}"));
    fixed_path(&script)
}

fn remove_script(registered: bool) -> String {
    let unregister = if registered { format!("{DIR}/runsc uninstall\n{RELOAD}") } else { String::new() };
    fixed_path(&format!("set -eu\n{unregister}rm -rf {DIR}\nrmdir /usr/local/lib/devsandbox 2>/dev/null || true\n"))
}

fn root_plan(what: &str, script: &str) -> String {
    let as_root = if is_root() { "this script" } else { "this script with sudo" };
    let shown: String = script.lines().map(|line| format!("\n  {line}")).collect();
    format!("{what}, running {as_root}:\n{shown}\n")
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn run_as_root(script: &str) -> Result<()> {
    let mut cmd = if is_root() { Command::new("/bin/sh") } else { Command::new("sudo") };
    if !is_root() {
        cmd.args(["--", "/bin/sh"]);
    }
    let status = cmd.args(["-c", script]).status().context("failed to run the script as root (is sudo installed?)")?;
    if !status.success() {
        bail!("the root script failed with status {}", status.code().unwrap_or(1));
    }
    Ok(())
}

fn reloaded(rt: &dyn Backend, done: impl Fn(&DockerRuntimes) -> bool) -> bool {
    let deadline = std::time::Instant::now() + RELOADED_WITHIN;
    loop {
        if runtimes(rt).is_ok_and(|found| done(&found)) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

pub fn install(release: &Release, yes: bool) -> Result<()> {
    let rt = of(Runtime::Docker);
    check_docker(rt)?;
    let dir = Path::new(DIR);
    let pinned = is_pinned(installed_version(dir).as_deref());
    let replaces = match find(runtimes(rt)?.runsc.as_ref(), pinned) {
        Found::Ready => {
            println!("gVisor {VERSION} is already set up for docker");
            return Ok(());
        }
        Found::Theirs(path) => {
            println!("docker already has a `runsc` runtime sandboxes can use ({path}), not installed by devsandbox: nothing changed");
            return Ok(());
        }
        Found::Missing { replaces } => replaces,
    };
    let mut what = format!("set up gVisor {VERSION} for docker in {DIR}");
    if let Some(theirs) = &replaces {
        what.push_str(&format!(
            ", replacing docker's registration of `runsc` ({theirs}), which drops what a sandbox writes outside its mounts at each stop"
        ));
    }
    if !can_agree(yes) {
        let download = if pinned { String::new() } else { format!("{}, then ", release.describe()) };
        bail!("nothing changed: this would {download}{what}, as root, and reload docker. Pass --yes to do it without a terminal to ask on");
    }

    let staging = Staging::new_in(&std::env::temp_dir())?;
    let files = if pinned { Vec::new() } else { fetch(release, &staging)? };
    let src = staging.path().to_str().context("the temporary directory isn't UTF-8")?;
    let script = install_script((!pinned).then_some((src, files.as_slice())));
    let question = match &replaces {
        Some(_) => "Set up gVisor for docker, replacing its `runsc` registration?",
        None => "Set up gVisor for docker?",
    };
    agreed(&root_plan(&what, &script), question, yes)?;

    let replaced = if replaces.is_some() || (!pinned && dir.join("runsc").exists()) { running(rt)? } else { Vec::new() };
    run_as_root(&script)?;
    if !reloaded(rt, |found| found.runsc.as_ref().is_some_and(|r| is_ours(r) && r.keeps_files())) {
        bail!(
            "gVisor is in {DIR} and in /etc/docker/daemon.json, but docker doesn't list it: reload docker \
             (`sudo systemctl reload docker`), then run this again to check"
        );
    }
    println!("gVisor {VERSION} is set up for docker");
    if let Some(note) = restart_note(&replaced) {
        println!("{note}");
    }
    Ok(())
}

pub fn remove(yes: bool) -> Result<()> {
    let rt = of(Runtime::Docker);
    check_docker(rt)?;
    let found = runtimes(rt)?;
    let registered = found.runsc.as_ref().is_some_and(is_ours);
    if !registered && !Path::new(DIR).exists() {
        println!("devsandbox has no gVisor set up for docker: nothing to remove");
        return Ok(());
    }
    if registered {
        still_used(Runtime::Docker, &rt.gvisor_containers()?)?;
        if found.runsc_is_default {
            bail!("nothing removed: `runsc` is docker's default runtime; take `default-runtime` out of /etc/docker/daemon.json first");
        }
    }
    let script = remove_script(registered);
    agreed(&root_plan("remove gVisor for docker", &script), "Remove gVisor for docker?", yes)?;
    run_as_root(&script)?;
    if registered && !reloaded(rt, |found| !found.runsc.as_ref().is_some_and(is_ours)) {
        bail!("gVisor is removed, but docker still lists it: reload docker (`sudo systemctl reload docker`)");
    }
    println!("gVisor is removed for docker");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, args: &[&str]) -> Registration {
        Registration { path: Some(path.into()), runtime_args: Some(args.iter().map(|a| a.to_string()).collect()) }
    }

    #[test]
    fn a_usable_runsc_is_left_alone_and_one_that_drops_files_is_replaced_by_name() {
        let (ours, keeps) = (format!("{DIR}/runsc"), ["--overlay2=none"]);
        let missing = || Found::Missing { replaces: None };
        assert_eq!(find(None, true), missing());
        assert_eq!(find(Some(&at(&ours, &keeps)), true), Found::Ready);
        assert_eq!(find(Some(&at(&ours, &keeps)), false), missing(), "another version of ours");
        assert_eq!(find(Some(&at(&ours, &[])), true), missing(), "registered again without the flag");
        assert_eq!(find(Some(&at("/usr/local/bin/runsc", &keeps)), true), Found::Theirs("/usr/local/bin/runsc".into()));
        let replaces = |what: &str| Found::Missing { replaces: Some(what.into()) };
        assert_eq!(find(Some(&at("/usr/local/bin/runsc", &[])), true), replaces("/usr/local/bin/runsc"));
        assert_eq!(find(Some(&Registration::default()), false), replaces("a containerd shim"));
        assert!(!is_ours(&at("/usr/local/lib/devsandbox/gvisor-other/runsc", &[])));
    }

    #[test]
    fn only_a_rootful_daemon_of_this_host_is_set_up() {
        let local = "unix:///var/run/docker.sock";
        assert_eq!(refusal(local, true, Some(Mode::Rootful)), None);
        assert!(refusal("ssh://me@box", true, Some(Mode::Rootful)).unwrap().contains("`ssh://me@box`"));
        assert!(refusal(local, false, Some(Mode::VmBacked)).unwrap().contains("Docker Desktop"));
        let rootless = refusal("unix:///run/user/1000/docker.sock", true, Some(Mode::RootlessDocker)).unwrap();
        assert!(rootless.contains("rootless docker") && rootless.contains(crate::NOT_SUPPORTED_YET), "{rootless}");
    }

    fn unpacked(name: &str, sha256: &str) -> Unpacked {
        Unpacked { name: name.into(), sha256: sha256.into() }
    }

    #[test]
    fn the_root_script_checks_its_copies_before_it_puts_them_in_place() {
        let files = [unpacked("runsc", "aa"), unpacked("gvisor-bin/gvisor_sentry", "bb")];
        let script = install_script(Some(("/tmp/it's here", &files)));
        assert!(script.starts_with("PATH=/usr/sbin:/usr/bin:/sbin:/bin; export PATH; set -eu\n"), "{script}");
        let steps = [
            "install -d -o 0 -g 0 -m 755 ",
            "for f in runsc gvisor-bin/gvisor_sentry; do cat '/tmp/it'\\''s here'/\"$f\" > \"$f\"; done\n",
            "sha256sum -c - >&2 <<'SUMS'\naa  runsc\nbb  gvisor-bin/gvisor_sentry\nSUMS\n",
            "mv -f runsc /usr/local/lib/devsandbox/gvisor/runsc\n",
            "/usr/local/lib/devsandbox/gvisor/runsc install -- --overlay2=none\n",
            "systemctl reload docker",
        ];
        let at: Vec<usize> = steps.iter().map(|s| script.find(s).unwrap_or_else(|| panic!("no {s:?} in\n{script}"))).collect();
        assert!(at.is_sorted(), "{at:?}\n{script}");

        let register_only = install_script(None);
        assert!(!register_only.contains("cat ") && !register_only.contains("rm -rf"), "{register_only}");
        assert!(register_only.contains("runsc install -- --overlay2=none"));
    }

    #[test]
    fn removing_unregisters_only_what_is_registered_here() {
        let script = remove_script(true);
        assert!(script.find("runsc uninstall").unwrap() < script.find("rm -rf /usr/local/lib/devsandbox/gvisor\n").unwrap());
        assert!(!remove_script(false).contains("uninstall") && !remove_script(false).contains("reload"));
    }

    #[test]
    fn the_root_scripts_are_valid_sh() {
        let files = [unpacked("runsc", "aa"), unpacked("gvisor-bin/gvisor_sentry", "bb")];
        for script in [install_script(Some(("/tmp/it's here", &files))), install_script(None), remove_script(true), remove_script(false)] {
            let out = Command::new("/bin/sh").args(["-n", "-c", &script]).output().unwrap();
            assert!(out.status.success(), "{}\n{script}", String::from_utf8_lossy(&out.stderr));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_file_changed_after_the_archive_was_checked_stops_the_script() {
        use sha2::{Digest, Sha256};
        let root = super::super::archive::tests::scratch("copy it's");
        let (src, new) = (root.join("src"), root.join("new"));
        let sum = |bytes: &[u8]| hex::encode(&Sha256::digest(bytes)[..]);
        let files = [unpacked("runsc", &sum(b"runsc")), unpacked("gvisor-bin/gvisor_sentry", &sum(b"sentry"))];
        let copy = |sentry: &str| {
            for dir in [&src, &new] {
                let _ = std::fs::remove_dir_all(dir);
                std::fs::create_dir_all(dir.join("gvisor-bin")).unwrap();
            }
            std::fs::write(src.join("runsc"), "runsc").unwrap();
            std::fs::write(src.join("gvisor-bin/gvisor_sentry"), sentry).unwrap();
            let script = format!("set -eu\n{}echo in place\n", copy_checked(src.to_str().unwrap(), &files));
            let out = Command::new("/bin/sh").args(["-c", &script]).current_dir(&new).output().unwrap();
            (out.status.success(), String::from_utf8(out.stdout).unwrap())
        };
        assert_eq!(copy("sentry"), (true, "in place\n".into()));
        assert_eq!(std::fs::read(new.join("runsc")).unwrap(), b"runsc");
        assert_eq!(copy("another program"), (false, String::new()));
        std::fs::remove_dir_all(&root).unwrap();
    }
}
