//! Sessions of an instance with no container: the helper's own
//! (`devsbd::pty_session`), with this host's processes where a container has
//! its `/proc`, and one `devsandbox` process per session where it has the
//! helper (docs/architecture/instances/lifecycle.md, *Sessions on the host*).
//! [`create`], [`join`], [`ls`] and [`Kept::end_session`] are what a terminal
//! needs, whoever asks for it; the program is started by
//! `commands::run::host_session`.
//!
//! A socket is reached through its directory where its path is longer than
//! the system lets a socket's be, so it can stay with its record, in the dir
//! that the sandbox hides, whatever `$HOME` is.

use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, Command};

use super::*;
use crate::devsbd::pty_session::{self, End, SizeFn};
use crate::devsbd::records::{Place, State};

pub(crate) use crate::devsbd::pty_session::{Done, terminal};

const LONGEST_SOCKET_PATH: usize = 100;

pub(crate) struct OnHost;

impl Place for OnHost {
    fn make_root(&self, root: &Path) -> io::Result<()> {
        private_dir(root)
    }

    fn supervises(&self, pid: u32, _: &str, meta: &Meta) -> bool {
        is_still(meta, Some(pid))
    }

    fn stamp(&self, pid: u32) -> String {
        born(pid)
    }

    fn bind(&self, socket: &Path) -> io::Result<UnixListener> {
        within_reach(socket, |path| UnixListener::bind(path))
    }

    fn connect(&self, socket: &Path) -> io::Result<UnixStream> {
        within_reach(socket, |path| UnixStream::connect(path))
    }
}

fn within_reach<T: Send>(socket: &Path, reach: impl FnOnce(&Path) -> io::Result<T> + Send) -> io::Result<T> {
    if socket.as_os_str().len() <= LONGEST_SOCKET_PATH {
        return reach(socket);
    }
    let (dir, name) = socket.parent().zip(socket.file_name()).ok_or(io::ErrorKind::InvalidInput)?;
    through_dir(dir, Path::new(name), reach)
}

#[cfg(target_os = "macos")]
fn through_dir<T: Send>(dir: &Path, name: &Path, reach: impl FnOnce(&Path) -> io::Result<T> + Send) -> io::Result<T> {
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn pthread_chdir_np(path: *const libc::c_char) -> libc::c_int;
    }
    let dir = std::ffi::CString::new(dir.as_os_str().as_bytes())?;
    let from_there = move || match unsafe { pthread_chdir_np(dir.as_ptr()) } {
        0 => reach(name),
        _ => Err(io::Error::last_os_error()),
    };
    std::thread::scope(|scope| scope.spawn(from_there).join()).unwrap_or_else(|_| Err(io::Error::other("the thread that reaches the socket failed")))
}

#[cfg(not(target_os = "macos"))]
fn through_dir<T: Send>(dir: &Path, name: &Path, reach: impl FnOnce(&Path) -> io::Result<T> + Send) -> io::Result<T> {
    use std::os::fd::AsRawFd;
    let dir = fs::File::open(dir)?;
    reach(&Path::new("/proc/self/fd").join(dir.as_raw_fd().to_string()).join(name))
}

impl Kept {
    pub(crate) fn create_session(&self, id: &str, argv: &[String], supervisor: impl FnOnce() -> io::Result<Command>) -> Result<Option<Child>> {
        self.settle(&Table::default())?;
        let created = pty_session::create_with(&OnHost, &self.sessions(), id, argv, Some("/"), |_| supervisor());
        created.context("cannot keep a session")
    }
    pub(crate) fn join_session(
        &self,
        id: &str,
        child: Option<&mut Child>,
        input: impl io::Read + Send + 'static,
        out: Box<dyn io::Write + Send>,
        size: Option<SizeFn>,
    ) -> Done {
        match pty_session::join_end(&OnHost, &self.sessions(), id, child, input, out, size, |_| {}) {
            End::Version(_) => Done {
                code: pty_session::VERSION_EXIT,
                note: Some(format!("session `{id}` was started by another version of devsandbox: end it with `--end {id}`")),
            },
            end => end.done(id),
        }
    }

    pub(crate) fn sessions_listed(&self) -> Result<String> {
        self.settle(&Table::default())?;
        Ok(pty_session::ls(&OnHost, &self.sessions())?)
    }
    pub(crate) fn end_session(&self, id: &str) -> Result<bool> {
        let Ok(dir) = pty_session::session_dir(&self.sessions(), id) else { return Ok(false) };
        let running = || Ok::<_, anyhow::Error>(matches!(records::load_state(&OnHost, &dir, id)?, (_, State::Running)));
        let stopped_within = |wait: Duration| -> Result<bool> {
            let deadline = Instant::now() + wait;
            while running()? {
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::sleep(STEP);
            }
            Ok(true)
        };
        let on_its_terminal = || -> Result<Vec<Process>> {
            let meta = meta_in(&dir)?;
            let found = found(&meta, id, &Table::default());
            Ok(found.inside.into_iter().filter(|p| Some(p.sid) == meta.pid).collect())
        };
        if running()? {
            ask_to_end(&on_its_terminal()?, libc::SIGHUP);
            if !stopped_within(HANGUP_WAIT)? {
                kill(&Found { first: None, inside: on_its_terminal()? });
                if !stopped_within(KILL_WAIT)? {
                    let meta = meta_in(&dir)?;
                    if meta.pid.is_some() {
                        bail!("session `{id}` is still running after the kill");
                    }
                    end_supervisor(&meta);
                }
            }
        }
        fs::remove_dir_all(&dir).with_context(|| format!("cannot remove {}", dir.display()))?;
        Ok(true)
    }

    pub(crate) fn session_exists(&self, id: &str) -> bool {
        pty_session::session_dir(&self.sessions(), id).is_ok()
    }
    pub(crate) fn supervise_session(
        &self,
        id: &str,
        start: impl FnOnce(&Path, &fs::File, &[String]) -> Result<Started, pty_session::NotStarted>,
        after: impl FnOnce(&Path) -> String,
    ) -> io::Result<()> {
        let dir = self.sessions().join(id);
        let begin = |slave: &fs::File, argv: &[String]| {
            let Started { child, init, said } = start(&dir, slave, argv)?;
            if let Some(init) = init {
                let _ = records::append(&dir, &format!("{}init {init}\n", born(init)));
            }
            Ok((child, said))
        };
        let finish = |dir: &Path| {
            let kept = self.leave_behind(id).err().map(|e| format!("devsandbox: what it left running isn't known: {e:#}\n"));
            kept.unwrap_or_default() + &after(dir)
        };
        pty_session::supervise(&OnHost, &self.sessions(), id, begin, finish)
    }
}

pub(crate) struct Started {
    pub child: Child,
    pub init: Option<u32>,
    pub said: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn a_socket_is_reached_however_long_its_path_is() {
        let root = std::env::temp_dir().join(format!("dsv-long-socket-{}", std::process::id()));
        let dir = root.join("d".repeat(90)).join("e".repeat(90));
        fs::create_dir_all(&dir).unwrap();
        let cwd = std::env::current_dir().unwrap();
        let socket = dir.join("sock");
        assert!(UnixListener::bind(&socket).is_err(), "too long for the system");
        let listener = OnHost.bind(&socket).unwrap();
        let mut client = OnHost.connect(&socket).unwrap();
        client.write_all(b"hi").unwrap();
        drop(client);
        let mut said = String::new();
        listener.accept().unwrap().0.read_to_string(&mut said).unwrap();
        assert_eq!((said.as_str(), socket.exists(), std::env::current_dir().unwrap()), ("hi", true, cwd));
        fs::remove_dir_all(&root).unwrap();
    }
}
