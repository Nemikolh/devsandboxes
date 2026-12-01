//! `AGENT` in the fleet (docs/architecture/daemon/fleet.md, *AGENT*): a
//! member's ssh agent reaching every instance on another member that grants
//! it by member key, over a link or a routed stream instead of an ssh of
//! its own.
//!
//! Every `AGENT` stream starts with one status byte from the granting end:
//! [`SERVING`], then the relay to its agent, or [`NOT_SERVING`], then the
//! close.
//!
//! - The relaying end, [`serve`] over an [`Opener`]: it probes the granting
//!   end every [`PROBE`] and binds its `agent-*.sock` (one of the sockets
//!   `bridge::host_agent` tries, so only while it leads somewhere) while
//!   that end serves ([`decide`]); any other answer closes the client and
//!   unbinds. The file is unlinked unless a newer one replaced it when
//!   `serve` returns.
//! - The granting end, [`answer`]: a probe sends no bytes and closes, so
//!   only a stream whose far end sends some reaches this host's agent.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::link::{Outlet, Socket, splice};
use crate::devsbd::mux::Conn;
use crate::devsbd::proto::channel;
use crate::serve::endpoint;

pub const SERVING: u8 = 1;
pub const NOT_SERVING: u8 = 0;

pub const PROBE: Duration = Duration::from_secs(2);

const STATUS_WAIT: Duration = Duration::from_secs(5);

const POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Serving,
    NotServing,
    Failed,
}

pub fn status_of(byte: Option<u8>) -> Status {
    match byte {
        Some(SERVING) => Status::Serving,
        Some(NOT_SERVING) => Status::NotServing,
        _ => Status::Failed,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Bind,
    Unbind,
    Keep,
}

pub fn decide(bound: bool, status: Status) -> Action {
    match (bound, status) {
        (false, Status::Serving) => Action::Bind,
        (true, Status::NotServing | Status::Failed) => Action::Unbind,
        _ => Action::Keep,
    }
}

pub trait Opener {
    fn open(&self) -> Result<Conn>;
    fn is_up(&self) -> bool;
}

impl Opener for Outlet {
    fn open(&self) -> Result<Conn> {
        Outlet::open(self, channel::AGENT)
    }

    fn is_up(&self) -> bool {
        Outlet::is_up(self)
    }
}

pub struct ToMember {
    pub dir: PathBuf,
    pub member: String,
}

impl Opener for ToMember {
    fn open(&self) -> Result<Conn> {
        let stream = super::route::connect(&self.dir, &self.member, channel::AGENT)?;
        Ok(stream.into())
    }

    fn is_up(&self) -> bool {
        true
    }
}

pub fn serve(path: &Path, opener: &impl Opener, over: &AtomicBool, every: Duration) -> Result<()> {
    while !opener.is_up() {
        if over.load(Ordering::Relaxed) {
            return Ok(());
        }
        std::thread::sleep(POLL / 10);
    }
    let refused = Arc::new(AtomicBool::new(false));
    let mut bound: Option<Socket> = None;
    let mut next_probe = Instant::now();
    while !over.load(Ordering::Relaxed) && opener.is_up() {
        let answer = if refused.swap(false, Ordering::Relaxed) {
            Some(Status::NotServing)
        } else if Instant::now() >= next_probe {
            next_probe = Instant::now() + every;
            Some(probe(opener))
        } else {
            None
        };
        if let Some(status) = answer {
            match decide(bound.is_some(), status) {
                Action::Bind => bound = Some(Socket::bind(path)?),
                Action::Unbind => bound = None,
                Action::Keep => {}
            }
        }
        let wait = POLL.min(next_probe.saturating_duration_since(Instant::now()));
        let Some(socket) = &bound else {
            std::thread::sleep(wait);
            continue;
        };
        match endpoint::accept_any(&[&socket.listener], wait) {
            Ok(Some((_, client))) => {
                if let Ok(stream) = opener.open() {
                    relay(client, stream, Arc::clone(&refused));
                }
            }
            Ok(None) => {}
            Err(e) => return Err(e).with_context(|| format!("agent socket {}", path.display())),
        }
    }
    Ok(())
}

fn probe(opener: &impl Opener) -> Status {
    match opener.open() {
        Ok(stream) => read_status(&stream, STATUS_WAIT),
        Err(_) => Status::Failed,
    }
}

fn read_status(stream: &Conn, wait: Duration) -> Status {
    let timeout = |t| match stream {
        Conn::Unix(s) => s.set_read_timeout(t),
        Conn::Tcp(s) => s.set_read_timeout(t),
    };
    if timeout(Some(wait)).is_err() {
        return Status::Failed;
    }
    let mut byte = [0u8; 1];
    let mut r = stream;
    let status = status_of(r.read_exact(&mut byte).ok().map(|()| byte[0]));
    if timeout(None).is_err() {
        return Status::Failed;
    }
    status
}

fn relay(client: UnixStream, stream: Conn, refused: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new().name("fleet-link-agent-conn".into()).spawn(move || {
        match read_status(&stream, STATUS_WAIT) {
            Status::Serving => splice(client, stream),
            _ => refused.store(true, Ordering::Relaxed),
        }
    });
}

pub fn answer(ours: UnixStream, agent: Option<PathBuf>) {
    let Some(agent) = agent else {
        let _ = (&ours).write_all(&[NOT_SERVING]);
        return;
    };
    if (&ours).write_all(&[SERVING]).is_err() {
        return;
    }
    let mut first = [0u8; 8192];
    let n = match (&ours).read(&mut first) {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let Ok(to) = UnixStream::connect(&agent) else { return };
    if (&to).write_all(&first[..n]).is_err() {
        return;
    }
    splice(ours, to.into());
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::net::Shutdown;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-fagent-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn status_bytes_and_the_bind_decision() {
        assert_eq!(status_of(Some(1)), Status::Serving);
        assert_eq!(status_of(Some(0)), Status::NotServing);
        assert_eq!(status_of(Some(7)), Status::Failed);
        assert_eq!(status_of(None), Status::Failed);
        use Action::*;
        for (bound, status, want) in [
            (false, Status::Serving, Bind),
            (true, Status::Serving, Keep),
            (true, Status::NotServing, Unbind),
            (true, Status::Failed, Unbind),
            (false, Status::NotServing, Keep),
            (false, Status::Failed, Keep),
        ] {
            assert_eq!(decide(bound, status), want, "{bound} {status:?}");
        }
    }

    fn echo_agent(dir: &Path) -> (PathBuf, Arc<AtomicUsize>) {
        let path = dir.join("agent");
        let listener = UnixListener::bind(&path).unwrap();
        let n = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&n);
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { return };
                counted.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = io::copy(&mut &conn, &mut &conn);
                });
            }
        });
        (path, n)
    }

    #[test]
    fn the_socket_follows_the_dialer_and_goes_with_the_link() {
        use super::super::LINK;
        use super::super::link::{self, Serves};
        let dir = scratch("w");
        let (agent, _) = echo_agent(&dir);
        let (worker_io, control_plane_io) = UnixStream::pair().unwrap();
        let cut = control_plane_io.try_clone().unwrap();
        let api = dir.join("fleet-w.sock");
        let on = Arc::new(AtomicBool::new(false));
        let control_plane = {
            let (on, agent) = (Arc::clone(&on), agent.clone());
            std::thread::spawn(move || {
                let open = move || {
                    let (ours, theirs) = UnixStream::pair().ok()?;
                    let agent = on.load(Ordering::SeqCst).then(|| agent.clone());
                    std::thread::spawn(move || answer(ours, agent));
                    Some(theirs.into())
                };
                let serves = Serves::default().with(channel::AGENT, open);
                let endpoint = link::Endpoint { socket: Some(&api), serves, outlet: None, auth: None };
                link::opener_with(&LINK, control_plane_io.try_clone().unwrap(), control_plane_io, endpoint, |_| Ok(()))
            })
        };
        let outlet = Arc::new(Outlet::default());
        let answering = Arc::clone(&outlet);
        let worker = std::thread::spawn(move || {
            let serves = Serves::default().with(channel::API, || None);
            let endpoint = link::Endpoint { serves, outlet: Some(&answering), ..link::Endpoint::default() };
            link::answerer_with(&LINK, worker_io.try_clone().unwrap(), worker_io, endpoint, |_| Ok(()), || {})
        });
        let path = endpoint::link_agent_socket(&dir, "control_plane");
        let over = Arc::new(AtomicBool::new(false));
        let serving = {
            let (path, outlet, over) = (path.clone(), Arc::clone(&outlet), Arc::clone(&over));
            std::thread::spawn(move || serve(&path, &*outlet, &over, Duration::from_millis(30)))
        };
        let wait = |want: bool, what: &str| {
            let start = Instant::now();
            while path.exists() != want {
                assert!(start.elapsed() < Duration::from_secs(5), "{what}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        std::thread::sleep(Duration::from_millis(150));
        assert!(!path.exists(), "not served: not bound");

        on.store(true, Ordering::SeqCst);
        wait(true, "served: bound");
        assert_eq!(endpoint::agent_sockets(&dir), [path.clone()]);
        for msg in [&b"one"[..], b"two"] {
            let mut c = UnixStream::connect(&path).unwrap();
            c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            c.write_all(msg).unwrap();
            c.shutdown(Shutdown::Write).unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            assert_eq!(got, msg, "the agent's answer, past the status byte");
        }

        on.store(false, Ordering::SeqCst);
        wait(false, "no longer served: unbound");
        on.store(true, Ordering::SeqCst);
        wait(true, "served again");

        cut.shutdown(Shutdown::Both).unwrap();
        serving.join().unwrap().unwrap();
        assert!(!path.exists(), "unlinked");
        assert!(endpoint::agent_sockets(&dir).is_empty(), "no stale socket for a bridge to pick");
        assert!(matches!(worker.join().unwrap(), link::End::Closed));
        control_plane.join().unwrap().unwrap();
        assert!(!over.load(Ordering::Relaxed), "it ended with the outlet, not the flag");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_probe_that_sends_nothing_never_connects_to_the_agent() {
        let dir = scratch("probe");
        let (agent_path, connections) = echo_agent(&dir);
        let (ours, theirs) = UnixStream::pair().unwrap();
        let agent = agent_path.clone();
        let answering = std::thread::spawn(move || answer(ours, Some(agent)));
        theirs.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut byte = [0u8; 1];
        (&theirs).read_exact(&mut byte).unwrap();
        assert_eq!(byte[0], SERVING);
        drop(theirs);
        answering.join().unwrap();
        let mut accepted_after_any_probe_connection = UnixStream::connect(&agent_path).unwrap();
        accepted_after_any_probe_connection.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        accepted_after_any_probe_connection.write_all(b"x").unwrap();
        (&accepted_after_any_probe_connection).read_exact(&mut byte).unwrap();
        assert_eq!(connections.load(Ordering::SeqCst), 1, "only our own connection reached the agent");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn serve_returns_unbound_when_the_link_ends_before_it_is_up() {
        let path = std::env::temp_dir().join(format!("dsv-fagent-never-{}.sock", std::process::id()));
        let over = AtomicBool::new(true);
        serve(&path, &Outlet::default(), &over, PROBE).unwrap();
        assert!(!path.exists());
    }
}
