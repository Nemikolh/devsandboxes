//! `devsandbox exec` with a terminal in an instance with no container: the
//! verb's side of `on_host::session`, and the process that keeps one
//! (docs/architecture/instances/lifecycle.md, *Sessions on the host*).
//!
//! [`supervise_if_asked`] is that process, this same binary started through
//! a hidden argument. It runs outside the OS's sandbox and starts the program
//! as any other `exec` ([`super::host::command`]), so it works out the logins
//! itself: nothing secret is on its command line or in the record. It has no
//! terminal, so what preparing the program says on stderr is shown to the
//! session's client. A session outlives whoever opened it, devsandbox's own
//! service included ([`supervisor`]), and one opened from elsewhere is
//! checked again here, from the record the program is started by.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

use super::os_sandbox::Begun;
use super::host::{cannot_run_code, command, enterable, logins, or_shell};
use crate::commands::exec::{Exec, checked_session_id, choose_session, command_flags, mint_session_id, shell_flags};
use crate::devsbd::pty_session::{NotStarted, put_on};
use crate::host_terminals::{self, Elsewhere};
use crate::on_host::session::{Started, terminal};
use crate::on_host::Kept;
use crate::state::{Instance, State};

const SUPERVISE_ARG: &str = "__host-session";

const WHO: &str = "devsandbox";

const OWN_SCOPE: [&str; 6] = ["--user", "--scope", "--collect", "--quiet", "--description=devsandbox session", "--"];

const ONLY_THE_SERVICES: [&str; 5] = ["INVOCATION_ID", "JOURNAL_STREAM", "SYSTEMD_EXEC_PID", "MANAGERPID", "NOTIFY_SOCKET"];

pub(crate) fn exec(key: &str, info: &Instance, what: Exec, from: Option<Elsewhere>, stdin_tty: bool, terminal: bool) -> Result<i32> {
    let kept = Kept::of(&info.instance_id)?;
    match what {
        Exec::Service { .. } => bail!("{}", crate::state::on_this_host(key, "it has no services")),
        Exec::Sessions => {
            let listing = kept.sessions_listed()?;
            if listing.is_empty() {
                eprintln!("{}", crate::style::Style::stderr().dim(&format!("no sessions in `{key}`")));
            } else {
                print!("{listing}");
            }
            Ok(0)
        }
        Exec::End(id) => {
            if !kept.end_session(checked_session_id(id)?)? {
                bail!("no session {id} in {key} (devsandbox exec {key} --sessions)");
            }
            println!("{}", crate::style::Style::stdout().ok(&format!("ended session {id} in {key}")));
            Ok(0)
        }
        Exec::Attach(id) => {
            let id = match id {
                Some(id) => checked_session_id(id)?.to_string(),
                None => choose_session(key, &kept.sessions_listed()?, stdin_tty, &mut |prompt, options| {
                    crate::commands::pick(prompt, options)
                })?,
            };
            Ok(attach(&kept, &id, None))
        }
        Exec::Run { interactive, tty, command, session } => {
            let (_, tty) = match command.is_empty() {
                true => shell_flags(interactive, tty, stdin_tty),
                false => command_flags(interactive, tty, terminal),
            };
            let id = match session {
                Some(id) => checked_session_id(id)?.to_string(),
                None if tty && stdin_tty => mint_session_id(Instance::now()),
                None => return super::host::exec(key, info, command),
            };
            create(key, info, &kept, &id, from, command)
        }
    }
}

fn create(key: &str, info: &Instance, kept: &Kept, id: &str, from: Option<Elsewhere>, argv: &[String]) -> Result<i32> {
    if kept.session_exists(id) {
        return Ok(attach(kept, id, None));
    }
    enterable(key, info)?;
    if !info.os_sandbox.off {
        super::os_sandbox::check().with_context(|| format!("nothing was started in `{key}`"))?;
    }
    let mut child = kept.create_session(id, &or_shell(argv), || {
        let own_scope = in_own_service(&std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default()) && scope_works();
        Ok(supervisor(&crate::exe::devsandbox()?, own_scope, &info.instance_id, id, from))
    })?;
    Ok(attach(kept, id, child.as_mut()))
}

fn supervisor(binary: &Path, own_scope: bool, instance_id: &str, id: &str, from: Option<Elsewhere>) -> Command {
    let mut cmd = match own_scope {
        true => {
            let mut cmd = Command::new("systemd-run");
            cmd.args(OWN_SCOPE).arg(binary);
            cmd
        }
        false => Command::new(binary),
    };
    cmd.args([SUPERVISE_ARG, instance_id, id]).args(from.map(Elsewhere::as_str));
    for name in ONLY_THE_SERVICES.iter().chain(&crate::daemon_config::AUTH_KEY_ENV) {
        cmd.env_remove(name);
    }
    cmd
}

fn in_own_service(cgroups: &str) -> bool {
    cgroups.lines().any(|line| line.split('/').any(|part| part == crate::serve::install::SYSTEMD_UNIT))
}

fn scope_works() -> bool {
    let null = std::process::Stdio::null;
    let tried = Command::new("systemd-run").args(OWN_SCOPE).arg("true").stdin(null()).stdout(null()).stderr(null()).status();
    let why = match tried {
        Ok(status) if status.success() => return true,
        Ok(status) => format!("systemd-run: {status}"),
        Err(e) => format!("systemd-run: {e}"),
    };
    if let Ok(mut log) = crate::serve::endpoint::log_path().and_then(|path| Ok(File::options().append(true).create(true).open(path)?)) {
        let _ = io::Write::write_all(&mut log, format!("a session can't leave the service's cgroup, so it ends with the service ({why})\n").as_bytes());
    }
    false
}

fn attach(kept: &Kept, id: &str, child: Option<&mut std::process::Child>) -> i32 {
    terminal(WHO, |input, out, size| kept.join_session(id, child, input, out, size))
}

pub(crate) fn supervise_if_asked() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(SUPERVISE_ARG) {
        return;
    }
    let (Some(instance_id), Some(id)) = (args.next(), args.next()) else { std::process::exit(2) };
    let from = args.next().map(|from| <Elsewhere as clap::ValueEnum>::from_str(&from, false));
    let Ok(from) = from.transpose() else { std::process::exit(2) };
    let done = supervise(&instance_id, &id, from);
    std::process::exit(if done.is_ok() { 0 } else { 1 });
}

fn supervise(instance_id: &str, id: &str, from: Option<Elsewhere>) -> Result<()> {
    let state = State::load()?;
    let (key, info) = state.instances.iter().find(|(_, i)| i.instance_id == instance_id).context("the instance is gone")?;
    let sandbox_said = std::cell::Cell::new(None);
    let start = |dir: &Path, terminal: &File, argv: &[String]| {
        let (started, said) = overheard(dir, || start(key, info, id, from, terminal, argv));
        match started {
            Ok(begun) => {
                sandbox_said.set(begun.said);
                Ok(Started { child: begun.child, init: begun.init, said })
            }
            Err(NotStarted { message, code }) => Err(NotStarted { message: said + &message, code }),
        }
    };
    let after = |dir: &Path| Begun::said_by_the_sandbox(sandbox_said.take()) + &overheard(dir, || super::os_sandbox::after(info)).1;
    Ok(Kept::of(instance_id)?.supervise_session(id, start, after)?)
}

fn start(key: &str, info: &Instance, id: &str, from: Option<Elsewhere>, terminal: &File, argv: &[String]) -> Result<Begun, NotStarted> {
    let refused = |e: anyhow::Error| NotStarted { message: format!("Error: {e:#}\n"), code: 1 };
    host_terminals::enter(key, info, from).map_err(refused)?;
    let program = argv.first().context("no command").map_err(refused)?;
    let cannot = |e: io::Error| NotStarted { message: format!("warning: cannot run `{program}` in `{key}`: {e}\n"), code: cannot_run_code(&e) };
    let ready = command(key, info, argv, &info.folder, id, |base| logins(key, info, base, program)).map_err(refused)?;
    let mut ready = ready.map_err(cannot)?;
    put_on(&mut ready.command, terminal).map_err(cannot)?;
    if cfg!(target_os = "linux") && !info.os_sandbox.off {
        deaf_to_the_keyboard(&mut ready.command);
    }
    ready.spawn().map_err(cannot)
}

fn deaf_to_the_keyboard(bwrap: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        bwrap.pre_exec(|| {
            for key in [libc::SIGINT, libc::SIGQUIT] {
                libc::signal(key, libc::SIG_IGN);
            }
            Ok(())
        })
    };
}

fn overheard<T>(dir: &Path, f: impl FnOnce() -> T) -> (T, String) {
    let path = dir.join("said");
    let opened = File::options().read(true).write(true).create_new(true).open(&path);
    let _ = std::fs::remove_file(&path);
    let Ok(mut said) = opened else { return (f(), String::new()) };
    let onto_stderr = |file: &File| unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) };
    onto_stderr(&said);
    let got = f();
    if let Ok(null) = File::options().write(true).open("/dev/null") {
        onto_stderr(&null);
    }
    let mut text = Vec::new();
    let _ = io::Seek::rewind(&mut said).and_then(|()| io::Read::read_to_end(&mut said, &mut text));
    (got, String::from_utf8_lossy(&text).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_leaves_devsandboxs_own_service_and_no_other() {
        let own = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/devsandbox.service\n";
        assert!(in_own_service(own));
        assert!(in_own_service("1:name=systemd:/x\n0::/app.slice/devsandbox.service/web\n"), "nor what is below it");
        for other in ["", "0::/\n", "0::/user.slice/session-2.scope\n", "0::/app.slice/my-devsandbox.service\n", "0::/app.slice/devsandbox.service.d\n"] {
            assert!(!in_own_service(other), "{other}");
        }
    }

    #[test]
    fn the_supervisor_carries_who_asked_and_neither_a_secret_nor_the_command() {
        let argv = |own_scope, from| {
            let cmd = supervisor(Path::new("/bin/devsandbox"), own_scope, "id-1", "1700000000-ab12", from);
            let gone: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_str().unwrap().to_string()).collect();
            assert!(["TS_AUTHKEY", "INVOCATION_ID"].iter().all(|n| gone.iter().any(|g| g == n)), "{gone:?}");
            std::iter::once(cmd.get_program()).chain(cmd.get_args()).map(|a| a.to_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        let plain = ["/bin/devsandbox", SUPERVISE_ARG, "id-1", "1700000000-ab12"];
        assert_eq!(argv(false, None), plain);
        assert_eq!(argv(false, Some(Elsewhere::Sandboxed)), [&plain[..], &["sandboxed"]].concat());
        assert_eq!(argv(true, None), [&["systemd-run"], &OWN_SCOPE[..], &plain].concat());
    }
}
