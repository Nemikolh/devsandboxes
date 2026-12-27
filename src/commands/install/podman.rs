//! gVisor for this user's rootless podman, without root: `runsc`, its
//! programs and a wrapper in devsandbox's data dir, and one drop-in naming
//! the wrapper, the only file of podman's config this writes or removes.
//!
//! The wrapper exists because podman passes `--tty` to `runsc exec`, which
//! has no such flag. It also carries the flags a rootless sandbox needs:
//! its files kept across a stop, and no cgroup of its own, which a user
//! can't make for `runsc`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::runtime::gvisor::{podman_refusal, GvisorSupport, PODMAN_RUNTIME};
use crate::runtime::{of, Backend, Runtime};
use crate::serve::machines::ssh::quote;

use super::archive::{fetch, Release, Staging, SIDECARS, VERSION};
use super::{agreed, installed_version, is_pinned, restart_note, running, still_used};

struct Paths {
    dir: PathBuf,
    conf: PathBuf,
}

impl Paths {
    fn here() -> Result<Paths> {
        let var = |key| std::env::var_os(key).filter(|v| !v.is_empty());
        Paths::from(crate::daemon_config::data_dir_from(var("XDG_DATA_HOME"), var("HOME"))?, var("XDG_CONFIG_HOME"), var("HOME"))
    }

    fn from(data: PathBuf, xdg_config_home: Option<OsString>, home: Option<OsString>) -> Result<Paths> {
        let config = xdg_config_home
            .map(PathBuf::from)
            .or_else(|| home.map(|h| PathBuf::from(h).join(".config")))
            .context("cannot determine config dir ($XDG_CONFIG_HOME or $HOME)")?;
        Ok(Paths {
            dir: std::path::absolute(data.join("gvisor"))?,
            conf: std::path::absolute(config.join("containers/containers.conf.d/devsandbox.conf"))?,
        })
    }

    fn wrapper(&self) -> PathBuf {
        self.dir.join(PODMAN_RUNTIME)
    }

    fn files(&self) -> Result<[(PathBuf, String, u32); 2]> {
        let utf8 = |p: PathBuf| p.into_os_string().into_string().map_err(|p| anyhow::anyhow!("{} isn't UTF-8", p.display()));
        let (runsc, wrapper) = (utf8(self.dir.join("runsc"))?, utf8(self.wrapper())?);
        Ok([(self.wrapper(), wrapper_text(&runsc), 0o755), (self.conf.clone(), conf_text(&wrapper), 0o644)])
    }
}

fn wrapper_text(runsc: &str) -> String {
    format!(
        "#!/bin/sh\n\
         for a do shift; [ \"$a\" = --tty ] || set -- \"$@\" \"$a\"; done\n\
         exec {} --overlay2=none --network=sandbox --ignore-cgroups \"$@\"\n",
        quote(runsc)
    )
}

fn conf_text(wrapper: &str) -> String {
    format!("[engine.runtimes]\n{PODMAN_RUNTIME} = [{}]\n", toml::Value::from(wrapper))
}

fn write_beside(path: &Path, text: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let parent = path.parent().context("a file without a directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("cannot create {}", parent.display()))?;
    let tmp = path.with_file_name(format!(".{PODMAN_RUNTIME}.{}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, text)
        .and_then(|()| std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode)))
        .and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.with_context(|| format!("cannot write {}", path.display()))
}

fn place(staging: &Staging, dir: &Path) -> Result<()> {
    let sidecars = dir.join(SIDECARS);
    match std::fs::rename(&sidecars, staging.path().join("replaced")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).with_context(|| format!("cannot replace {}", sidecars.display()));
        }
        _ => {}
    }
    for name in [SIDECARS, "runsc"] {
        std::fs::rename(staging.path().join(name), dir.join(name)).with_context(|| format!("cannot write {}", dir.join(name).display()))?;
    }
    Ok(())
}

fn check_podman(rt: &dyn Backend) -> Result<()> {
    match podman_refusal(&rt.output_quiet(&["info", "--format", "json"])?)? {
        Some(why) => bail!("gVisor can't be set up here: {why}"),
        None => Ok(()),
    }
}

fn unseen(why: &str, conf: &Path, containers_conf: Option<&OsString>) -> String {
    match containers_conf {
        Some(file) => format!(
            "CONTAINERS_CONF is set, so podman reads {} and ignores {}: unset it, or add that file's lines to yours",
            Path::new(file).display(),
            conf.display()
        ),
        None => format!("podman doesn't take the runtime {} registers: {why}", conf.display()),
    }
}

fn containers_conf() -> Option<OsString> {
    std::env::var_os("CONTAINERS_CONF").filter(|v| !v.is_empty())
}

fn is_written(files: &[(PathBuf, String, u32)]) -> bool {
    files.iter().all(|(path, text, _)| std::fs::read_to_string(path).is_ok_and(|t| t == *text))
}

pub fn installable() -> bool {
    let in_place = |paths: &Paths| Ok::<_, anyhow::Error>(is_written(&paths.files()?) && is_pinned(installed_version(&paths.dir).as_deref()));
    containers_conf().is_none()
        && check_podman(of(Runtime::Podman)).is_ok()
        && Paths::here().and_then(|paths| in_place(&paths)).is_ok_and(|in_place| !in_place)
}

pub fn install(release: &Release, yes: bool) -> Result<()> {
    let rt = of(Runtime::Podman);
    check_podman(rt)?;
    let paths = Paths::here()?;
    let files = paths.files()?;
    let containers_conf = containers_conf();
    let pinned = is_pinned(installed_version(&paths.dir).as_deref());
    let written = is_written(&files);
    match rt.gvisor_support()? {
        GvisorSupport::None(why) if containers_conf.is_some() || (pinned && written) => {
            bail!("{}", unseen(&why, &paths.conf, containers_conf.as_ref()))
        }
        GvisorSupport::None(_) => {}
        _ if pinned && written => {
            println!("gVisor {VERSION} is already set up for podman");
            return Ok(());
        }
        _ => {}
    }

    let mut plan = format!("gVisor {VERSION} for podman, as you, without root:\n");
    if !pinned {
        plan.push_str(&format!("  {}\n", release.describe()));
    }
    plan.push_str(&format!(
        "  put it and a wrapper podman runs it through in {}\n  register the wrapper as `{PODMAN_RUNTIME}` in {}",
        paths.dir.display(),
        paths.conf.display()
    ));
    agreed(&plan, "Set up gVisor for podman?", yes)?;

    let replaced = if !pinned && paths.dir.join("runsc").exists() { running(rt)? } else { Vec::new() };
    if !pinned {
        std::fs::create_dir_all(&paths.dir).with_context(|| format!("cannot create {}", paths.dir.display()))?;
        let staging = Staging::new_in(&paths.dir)?;
        fetch(release, &staging)?;
        place(&staging, &paths.dir)?;
    }
    for (path, text, mode) in &files {
        write_beside(path, text, *mode)?;
    }
    if let GvisorSupport::None(why) = rt.gvisor_support()? {
        bail!("{}", unseen(&why, &paths.conf, containers_conf.as_ref()));
    }
    println!("gVisor {VERSION} is set up for podman");
    if let Some(note) = restart_note(&replaced) {
        println!("{note}");
    }
    Ok(())
}

pub fn remove(yes: bool) -> Result<()> {
    let paths = Paths::here()?;
    if !paths.conf.exists() && !paths.dir.exists() {
        println!("devsandbox has no gVisor set up for podman: nothing to remove");
        return Ok(());
    }
    let rt = of(Runtime::Podman);
    still_used(Runtime::Podman, &rt.gvisor_containers()?)?;
    let plan = format!("remove gVisor for podman:\n  {}\n  {}", paths.conf.display(), paths.dir.display());
    agreed(&plan, "Remove gVisor for podman?", yes)?;
    clear(&paths)?;
    println!("gVisor is removed for podman");
    Ok(())
}

fn clear(paths: &Paths) -> Result<()> {
    let gone = |result: std::io::Result<()>, path: &Path| match result {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(|| format!("cannot remove {}", path.display())),
        _ => Ok(()),
    };
    gone(std::fs::remove_file(&paths.conf), &paths.conf)?;
    gone(std::fs::remove_dir_all(&paths.dir), &paths.dir)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::super::archive::tests::scratch;
    use super::*;

    #[test]
    fn the_drop_in_names_the_wrapper_whatever_its_path_holds() {
        assert_eq!(
            conf_text("/home/u/.local/share/devsandbox/gvisor/devsandbox-gvisor"),
            "[engine.runtimes]\ndevsandbox-gvisor = [\"/home/u/.local/share/devsandbox/gvisor/devsandbox-gvisor\"]\n"
        );
        for path in ["/home/a b/w", "/home/it's/w", "/home/\"q\"\\x/w", "/home/'\"/w", "/home/é/w"] {
            let conf: toml::Table = conf_text(path).parse().unwrap();
            assert_eq!(conf["engine"]["runtimes"]["devsandbox-gvisor"][0].as_str(), Some(path));
        }
    }

    #[test]
    fn the_wrapper_drops_tty_and_keeps_every_other_argument_as_given() {
        for name in ["plain", "with space", "it's \"$HOME\""] {
            let dir = scratch("wrapper").join(name);
            let (runsc, wrapper) = (dir.join("runsc"), dir.join(PODMAN_RUNTIME));
            write_beside(&runsc, "#!/bin/sh\nfor a do printf '<%s>' \"$a\"; done\nexit 7\n", 0o755).unwrap();
            write_beside(&wrapper, &wrapper_text(runsc.to_str().unwrap()), 0o755).unwrap();
            assert_eq!(std::fs::metadata(&wrapper).unwrap().permissions().mode() & 0o777, 0o755);
            let run = |args: &[&str]| {
                const TEXT_FILE_BUSY: Option<i32> = Some(126);
                let mut runs = std::iter::repeat_with(|| std::process::Command::new("/bin/sh").arg(&wrapper).args(args).output().unwrap());
                let out = runs.by_ref().take(100).find(|out| out.status.code() != TEXT_FILE_BUSY).expect("never executable");
                assert_eq!(out.status.code(), Some(7), "runsc's own exit code: {}", String::from_utf8_lossy(&out.stderr));
                String::from_utf8(out.stdout).unwrap()
            };
            let flags = "<--overlay2=none><--network=sandbox><--ignore-cgroups>";
            assert_eq!(
                run(&["--root", "/r", "exec", "--tty", "--process", "a b", "", "*", "--tty=x", "$x", "id"]),
                format!("{flags}<--root></r><exec><--process><a b><><*><--tty=x><$x><id>")
            );
            assert_eq!(run(&[]), flags);
            assert_eq!(run(&["--tty"]), flags);
            assert_eq!(run(&["--version"]), format!("{flags}<--version>"));
            std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn files_go_where_podman_and_devsandbox_look() {
        let at = |xdg: Option<&str>| Paths::from("/h/data/devsandbox".into(), xdg.map(Into::into), Some("/h".into())).unwrap();
        assert_eq!(at(None).conf, Path::new("/h/.config/containers/containers.conf.d/devsandbox.conf"));
        assert_eq!(at(Some("/c")).conf, Path::new("/c/containers/containers.conf.d/devsandbox.conf"));
        assert_eq!(at(None).wrapper(), Path::new("/h/data/devsandbox/gvisor/devsandbox-gvisor"));
        assert!(Paths::from("/d".into(), None, None).is_err());
    }

    #[test]
    fn a_new_gvisor_replaces_the_old_one_whole() {
        let dir = scratch("place");
        std::fs::create_dir(dir.join(SIDECARS)).unwrap();
        std::fs::write(dir.join("gvisor-bin/gone-in-the-new-one"), "old").unwrap();
        std::fs::write(dir.join("runsc"), "old").unwrap();
        for new in ["new", "newer"] {
            let staging = Staging::new_in(&dir).unwrap();
            std::fs::create_dir(staging.path().join(SIDECARS)).unwrap();
            std::fs::write(staging.path().join("gvisor-bin/gvisor_sentry"), new).unwrap();
            std::fs::write(staging.path().join("runsc"), new).unwrap();
            place(&staging, &dir).unwrap();
            assert_eq!(std::fs::read_to_string(dir.join("runsc")).unwrap(), new);
            assert_eq!(std::fs::read_to_string(dir.join("gvisor-bin/gvisor_sentry")).unwrap(), new);
        }
        assert!(!dir.join("gvisor-bin/gone-in-the-new-one").exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2, "no staging dir left");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_leaves_the_rest_of_podmans_config_alone() {
        let root = scratch("clear");
        let paths = Paths::from(root.join("data"), Some(root.join("config").into()), None).unwrap();
        for (path, text, mode) in paths.files().unwrap() {
            write_beside(&path, &text, mode).unwrap();
        }
        let theirs = paths.conf.with_file_name("theirs.conf");
        std::fs::write(&theirs, "[engine]\n").unwrap();
        clear(&paths).unwrap();
        assert!(!paths.conf.exists() && !paths.dir.exists() && theirs.exists());
        clear(&paths).unwrap();
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_podman_told_to_read_one_file_only_is_named_as_the_cause() {
        let conf = Path::new("/c/devsandbox.conf");
        let why = unseen("not found", conf, Some(&"/etc/mine.conf".into()));
        assert!(why.contains("CONTAINERS_CONF") && why.contains("/etc/mine.conf") && why.contains("/c/devsandbox.conf"), "{why}");
        assert!(unseen("not found", conf, None).contains("not found"));
    }
}
