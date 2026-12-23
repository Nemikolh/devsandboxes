//! Open Inbox (docs/architecture/daemon/notifications.md, *Open Inbox*): the
//! terminal a click on a permission or login popup opens the dashboard in,
//! on that request. [`argv`] is the choice, pure over the env and a PATH
//! lookup: the first terminal of a fixed list that exists. The daemon probes
//! it once at start ([`Launcher::probe`]), so a popup offers Open Inbox only
//! where a click can open something. [`Launcher::open`] runs it with the
//! session's display env (`open::display_env`, as a daemon started outside
//! the session has none), detached and reaped on its own thread: nothing
//! waits on a dashboard the user closes when done.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

pub fn argv(env: impl Fn(&str) -> Option<String>, exists: impl Fn(&str) -> bool, cmd: &[OsString]) -> Option<Vec<OsString>> {
    let chosen = env("TERMINAL").filter(|t| !t.is_empty());
    let terminals: [(Option<&str>, &[&str]); 9] = [
        (Some("xdg-terminal-exec"), &[]),
        (chosen.as_deref(), &["-e"]),
        (Some("x-terminal-emulator"), &["-e"]),
        (Some("ptyxis"), &["--"]),
        (Some("gnome-terminal"), &["--"]),
        (Some("konsole"), &["-e"]),
        (Some("kitty"), &[]),
        (Some("alacritty"), &["-e"]),
        (Some("wezterm"), &["start", "--"]),
    ];
    let (bin, args) = terminals.into_iter().find_map(|(bin, args)| bin.filter(|b| exists(b)).map(|b| (b, args)))?;
    Some([bin].iter().chain(args).map(OsString::from).chain(cmd.iter().cloned()).collect())
}

pub fn command(exe: &Path, dir: &Path, request: &str) -> Vec<OsString> {
    vec![exe.into(), "-C".into(), dir.into(), "--open-request".into(), request.into()]
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn on_path(bin: &str) -> bool {
    crate::runtime::installed::on_path(bin, std::env::var_os("PATH").as_deref())
}

pub struct Launcher {
    log: fn(&str),
}

impl Launcher {
    pub fn probe(log: fn(&str)) -> Option<Launcher> {
        if argv(env, on_path, &[]).is_none() {
            log("broker: no terminal found (xdg-terminal-exec, $TERMINAL, x-terminal-emulator, ptyxis, gnome-terminal, konsole, kitty, alacritty, wezterm): popups offer no Open Inbox");
            return None;
        }
        Some(Launcher { log })
    }

    pub fn open(&self, dir: &Path, request: &str) {
        let log = self.log;
        let exe = match crate::exe::devsandbox() {
            Ok(exe) => exe,
            Err(e) => return log(&format!("broker: request {request}: cannot open the Inbox: no devsandbox executable: {e}")),
        };
        let Some(argv) = argv(env, on_path, &command(&exe, dir, request)) else {
            return log(&format!("broker: request {request}: no terminal found to open the Inbox in"));
        };
        let Some(display) = crate::open::display_env(std::env::consts::OS) else {
            return log(&format!("broker: request {request}: no display to open the Inbox on"));
        };
        let terminal = argv[0].to_string_lossy().into_owned();
        let spawned = Command::new(&argv[0])
            .args(&argv[1..])
            .envs(display)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                log(&format!("broker: request {request}: opening the Inbox in `{terminal}` on {}", dir.display()));
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
            }
            Err(e) => log(&format!("broker: request {request}: cannot run `{terminal}` to open the Inbox: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    fn cmd() -> Vec<OsString> {
        command(Path::new("/usr/bin/devsandbox"), Path::new("/home/u/cfg"), "R-1")
    }

    fn chosen(terminal: Option<&str>, present: &[&str]) -> Option<Vec<OsString>> {
        let env = |k: &str| (k == "TERMINAL").then(|| terminal.map(str::to_string)).flatten();
        argv(env, |b| present.contains(&b), &cmd())
    }

    const DASHBOARD: [&str; 5] = ["/usr/bin/devsandbox", "-C", "/home/u/cfg", "--open-request", "R-1"];

    fn with(prefix: &[&str]) -> Vec<OsString> {
        strs(&[prefix, &DASHBOARD[..]].concat())
    }

    #[test]
    fn the_command_opens_the_dashboard_on_the_request_in_its_dir() {
        assert_eq!(cmd(), strs(&DASHBOARD));
    }

    #[test]
    fn each_terminal_gets_its_own_argv_shape() {
        for (bin, prefix) in [
            ("xdg-terminal-exec", &["xdg-terminal-exec"][..]),
            ("x-terminal-emulator", &["x-terminal-emulator", "-e"]),
            ("ptyxis", &["ptyxis", "--"]),
            ("gnome-terminal", &["gnome-terminal", "--"]),
            ("konsole", &["konsole", "-e"]),
            ("kitty", &["kitty"]),
            ("alacritty", &["alacritty", "-e"]),
            ("wezterm", &["wezterm", "start", "--"]),
        ] {
            assert_eq!(chosen(None, &[bin]), Some(with(prefix)), "{bin}");
        }
        assert_eq!(chosen(Some("foot"), &["foot"]), Some(with(&["foot", "-e"])), "$TERMINAL");
    }

    #[test]
    fn the_first_that_exists_wins_in_order() {
        let all = ["xdg-terminal-exec", "foot", "x-terminal-emulator", "ptyxis", "gnome-terminal", "konsole", "kitty", "alacritty", "wezterm"];
        let mut expected = vec![
            &["xdg-terminal-exec"][..],
            &["foot", "-e"],
            &["x-terminal-emulator", "-e"],
            &["ptyxis", "--"],
            &["gnome-terminal", "--"],
            &["konsole", "-e"],
            &["kitty"],
            &["alacritty", "-e"],
            &["wezterm", "start", "--"],
        ]
        .into_iter();
        for skipped in 0..all.len() {
            assert_eq!(chosen(Some("foot"), &all[skipped..]), Some(with(expected.next().unwrap())), "{:?}", &all[skipped..]);
        }
    }

    #[test]
    fn an_unset_empty_or_missing_terminal_var_is_skipped() {
        let later = Some(with(&["ptyxis", "--"]));
        assert_eq!(chosen(None, &["ptyxis"]), later);
        assert_eq!(chosen(Some(""), &["", "ptyxis"]), later, "empty");
        assert_eq!(chosen(Some("foot"), &["ptyxis"]), later, "not installed");
    }

    #[test]
    fn no_terminal_found_is_none() {
        assert_eq!(chosen(None, &[]), None);
        assert_eq!(chosen(Some("foot"), &["xterm"]), None);
    }
}
