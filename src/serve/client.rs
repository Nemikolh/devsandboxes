//! The client side: connect to the daemon, starting it when nothing answers
//! (the lazy start), and handle a version handoff. Commands that need live
//! features call [`connect`] ([`ensure_bridge`] for the ssh-agent relay).
//!
//! A [`Conn`] is sync and single-threaded: `call` sets aside any notification
//! that arrives before its response and `next_notification` hands them out,
//! oldest first. A `call_within` that timed out leaves its response coming
//! out of turn for the next call, so the caller drops the connection.
//!
//! [`set_in_process`] marks a verb run by the daemon (or the dispatcher, or a
//! client's fallback): it never lazy-starts a daemon, as a subprocess of a
//! draining daemon would race the successor for `serve.lock`, and in the
//! fallback nothing answers anyway, at 5 s per start. It is a process-wide
//! flag, as the bridge waits sit deep in `run`/`start` and the mode is fixed
//! for the process's life. [`ensure_bridge_running`] is the in-daemon variant:
//! a lazy start from a draining daemon would spawn this binary (maybe
//! outdated) to race the successor, or undo a `shutdown`.
//!
//! [`attach_hold`] never starts a daemon and says hello as the lowest version,
//! so it never triggers a handoff either: an attach record isn't worth a
//! daemon's restart. Its connection is attach-only, so it doesn't hold the
//! daemon up, and a drain ending it ends only the record.
//!
//! [`ensure_running`] is best effort: a failure is one warning line on stderr
//! (stdout stays clean for `run --json`), never an error. `log_line` never
//! prints either, as the TUI calls it.
//!
//! `spawn_detached` makes the daemon a session of its own (the terminal's
//! hangup and Ctrl-C don't reach it) with every fd above stdio close-on-exec:
//! an fd the CLI inherited without CLOEXEC (a shell's `exec 7>&1`) would hold
//! its caller's pipe open and the pipeline never ends. Between fork and exec
//! the child only runs `setsid` and `cloexec_above_stdio` (async-signal-safe,
//! no allocation), so `sysconf` is called before the fork; fds are marked
//! CLOEXEC rather than closed, as std's exec-error pipe must stay open up to
//! the exec. A hello reply is read
//! byte by byte, so nothing past its newline is consumed before [`Conn`]
//! buffers, and an `EINTR` is read again, not taken for the connection's end.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::endpoint::{self, Stream};
use super::proto::{self, HelloParams, HelloResult, Notification, Request, Response, Version};

pub const START_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

pub struct Conn {
    reader: BufReader<Stream>,
    writer: Stream,
    next_id: u64,
    #[allow(dead_code, reason = "read by tests, and by clients that check `protocol`")]
    pub daemon: HelloResult,
    notes: VecDeque<Notification>,
    partial: Vec<u8>,
}

enum Incoming {
    Response(Response),
    Notification(Notification),
    Closed,
}

#[derive(Debug)]
pub enum Streamed {
    Answer(Response),
    HungUp,
    Lost,
}

impl Conn {
    pub(crate) fn new(stream: Stream, daemon: HelloResult) -> Result<Self> {
        let reader = BufReader::new(stream.try_clone().context("cannot clone the daemon connection")?);
        Ok(Self { reader, writer: stream, next_id: 1, daemon, notes: VecDeque::new(), partial: Vec::new() })
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<Response> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id: Some(id), method: method.into(), params })?;
        line.push(b'\n');
        self.writer.write_all(&line).context("cannot write to devsandbox serve")?;
        self.reader.get_ref().set_read_timeout(None).context("cannot clear the read timeout")?;
        loop {
            match self.read()? {
                Some(Incoming::Notification(n)) => self.notes.push_back(n),
                Some(Incoming::Response(r)) if r.id == Some(id) => return Ok(r),
                Some(Incoming::Response(r)) => bail!("devsandbox serve answered request {:?}, expected {id}", r.id),
                Some(Incoming::Closed) => bail!("devsandbox serve closed the connection"),
                None => bail!("timed out reading from devsandbox serve"),
            }
        }
    }

    pub fn call_within(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Option<Response>> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id: Some(id), method: method.into(), params })?;
        line.push(b'\n');
        self.writer.write_all(&line).context("cannot write to devsandbox serve")?;
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.reader.get_ref().set_read_timeout(Some(left)).context("cannot set a read timeout")?;
            match self.read()? {
                Some(Incoming::Notification(n)) => self.notes.push_back(n),
                Some(Incoming::Response(r)) if r.id == Some(id) => return Ok(Some(r)),
                Some(Incoming::Response(r)) => bail!("devsandbox serve answered request {:?}, expected {id}", r.id),
                Some(Incoming::Closed) => bail!("devsandbox serve closed the connection"),
                None => {}
            }
        }
    }

    pub fn call_streaming(
        &mut self,
        method: &str,
        params: Value,
        tick: Duration,
        on: &mut dyn FnMut(Option<&Notification>) -> bool,
    ) -> Result<Streamed> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request { id: Some(id), method: method.into(), params })?;
        line.push(b'\n');
        self.writer.write_all(&line).context("cannot write to devsandbox serve")?;
        self.reader.get_ref().set_read_timeout(Some(tick)).context("cannot set a read timeout")?;
        while let Some(n) = self.notes.pop_front() {
            if !on(Some(&n)) {
                return Ok(Streamed::HungUp);
            }
        }
        loop {
            let incoming = match self.read() {
                Ok(incoming) => incoming,
                Err(_) => return Ok(Streamed::Lost),
            };
            let go_on = match incoming {
                Some(Incoming::Response(r)) if r.id == Some(id) => return Ok(Streamed::Answer(r)),
                Some(Incoming::Response(r)) => bail!("devsandbox serve answered request {:?}, expected {id}", r.id),
                Some(Incoming::Closed) => return Ok(Streamed::Lost),
                Some(Incoming::Notification(n)) => on(Some(&n)),
                None => on(None),
            };
            if !go_on {
                return Ok(Streamed::HungUp);
            }
        }
    }

    pub fn next_notification(&mut self, timeout: Duration) -> Result<Option<Notification>> {
        if let Some(n) = self.notes.pop_front() {
            return Ok(Some(n));
        }
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.reader.get_ref().set_read_timeout(Some(left)).context("cannot set a read timeout")?;
            match self.read()? {
                Some(Incoming::Notification(n)) => return Ok(Some(n)),
                Some(Incoming::Response(r)) => bail!("devsandbox serve sent a response {:?} nobody asked for", r.id),
                Some(Incoming::Closed) => bail!("devsandbox serve closed the connection"),
                None => {}
            }
        }
    }

    pub fn into_stream(self) -> (Stream, Vec<u8>) {
        let mut early = self.partial;
        early.extend_from_slice(self.reader.buffer());
        (self.writer, early)
    }

    fn read(&mut self) -> Result<Option<Incoming>> {
        let limit = proto::MAX_LINE.saturating_sub(self.partial.len() as u64);
        match (&mut self.reader).take(limit).read_until(b'\n', &mut self.partial) {
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => return Ok(None),
            Err(e) => return Err(e).context("cannot read from devsandbox serve"),
        }
        if !self.partial.ends_with(b"\n") {
            if self.partial.len() as u64 >= proto::MAX_LINE {
                bail!("devsandbox serve sent a line over {} bytes", proto::MAX_LINE);
            }
            return Ok(Some(Incoming::Closed));
        }
        let line = std::mem::take(&mut self.partial);
        let value: Value = serde_json::from_slice(&line).context("bad message from devsandbox serve")?;
        Ok(Some(if value.get("method").is_some() {
            Incoming::Notification(serde_json::from_value(value).context("bad notification from devsandbox serve")?)
        } else {
            Incoming::Response(serde_json::from_value(value).context("bad response from devsandbox serve")?)
        }))
    }
}

#[derive(Debug)]
pub enum Hello {
    Ready(HelloResult),
    Handoff,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartReason {
    NothingAnswering,
    Handoff,
}

pub fn connect(dir: &Path, client: &str) -> Result<Conn> {
    connect_with(dir, client, &Version::current(), START_TIMEOUT, &super::install::lazy_start)
}

pub fn ensure_running(client: &str) {
    if let Err(e) = endpoint::socket_dir().and_then(|dir| connect(&dir, client)) {
        eprintln!("warning: devsandbox serve: {e:#}");
    }
}

pub fn ensure_bridge(
    instance: &str,
    agent: Option<&Path>,
    wait: Option<Duration>,
) -> Result<(Conn, Option<crate::devsbd::bridge::Readiness>)> {
    let dir = endpoint::socket_dir()?;
    let mut conn = if IN_PROCESS.load(std::sync::atomic::Ordering::Relaxed) {
        connect_running(&dir, "cli", &Version::current(), START_TIMEOUT)?
            .context("devsandbox serve isn't running (not starting it from an --in-process verb)")?
    } else {
        connect(&dir, "cli")?
    };
    let ready = request_bridge(&mut conn, instance, agent, wait)?;
    Ok((conn, ready))
}

static IN_PROCESS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_in_process() {
    IN_PROCESS.store(true, std::sync::atomic::Ordering::Relaxed);
}

pub fn in_process() -> bool {
    IN_PROCESS.load(std::sync::atomic::Ordering::Relaxed)
}

const ATTACH_WAIT: Duration = Duration::from_millis(500);

pub fn attach_hold(instance: &str, machine: Option<&str>) -> Option<Conn> {
    if IN_PROCESS.load(std::sync::atomic::Ordering::Relaxed) {
        return None;
    }
    let dir = endpoint::socket_dir().ok()?;
    let mut conn = connect_running(&dir, "cli", &lowest_version(), ATTACH_WAIT).ok()??;
    let mut params = serde_json::json!({ "instance": instance });
    if let Some(machine) = machine {
        params["machine"] = machine.into();
    }
    attach_on(&mut conn, params).then_some(conn)
}

fn lowest_version() -> Version {
    Version { semver: "0.0.0".into(), build: 0 }
}

fn attach_on(conn: &mut Conn, params: Value) -> bool {
    matches!(conn.call_within("instances.attach", params, ATTACH_WAIT), Ok(Some(r)) if r.error.is_none())
}

pub(crate) fn ensure_bridge_running(
    dir: &Path,
    instance: &str,
    agent: Option<&Path>,
    wait: Option<Duration>,
) -> Result<Option<(Conn, Option<crate::devsbd::bridge::Readiness>)>> {
    let Some(mut conn) = connect_running(dir, "cli", &Version::current(), START_TIMEOUT)? else { return Ok(None) };
    let ready = request_bridge(&mut conn, instance, agent, wait)?;
    Ok(Some((conn, ready)))
}

fn request_bridge(
    conn: &mut Conn,
    instance: &str,
    agent: Option<&Path>,
    wait: Option<Duration>,
) -> Result<Option<crate::devsbd::bridge::Readiness>> {
    let agent = agent.and_then(Path::to_str);
    let mut params = serde_json::json!({ "instance": instance, "agent": agent });
    if let Some(wait) = wait {
        params["wait"] = wait.as_secs_f64().into();
    }
    let r = conn.call("bridges.ensure", params)?;
    if let Some(e) = r.error {
        bail!("devsandbox serve: {} ({})", e.message, e.code);
    }
    Ok(readiness(&r.result.unwrap_or(Value::Null)))
}

fn readiness(result: &Value) -> Option<crate::devsbd::bridge::Readiness> {
    let ready = result.get("ready")?.as_bool()?;
    let error = result.get("error").and_then(Value::as_str).map(str::to_string);
    Some(crate::devsbd::bridge::Readiness { ready, error })
}

pub(crate) fn connect_running(dir: &Path, client: &str, version: &Version, timeout: Duration) -> Result<Option<Conn>> {
    let Ok(mut stream) = endpoint::connect(dir) else { return Ok(None) };
    stream.set_read_timeout(Some(timeout)).context("cannot set a read timeout")?;
    match hello(&mut stream, version, client)? {
        Hello::Ready(daemon) => {
            stream.set_read_timeout(None).context("cannot clear the read timeout")?;
            Ok(Some(Conn::new(stream, daemon)?))
        }
        Hello::Handoff | Hello::Closed => Ok(None),
    }
}

pub(crate) fn connect_with(
    dir: &Path,
    client: &str,
    version: &Version,
    timeout: Duration,
    spawn: &dyn Fn(&Path, StartReason) -> Result<()>,
) -> Result<Conn> {
    let deadline = Instant::now() + timeout;
    let mut spawned = false;
    loop {
        let start = match endpoint::connect(dir) {
            Ok(mut stream) => {
                let left = deadline.saturating_duration_since(Instant::now()).max(POLL);
                stream.set_read_timeout(Some(left)).context("cannot set a read timeout")?;
                match hello(&mut stream, version, client)? {
                    Hello::Ready(daemon) => {
                        stream.set_read_timeout(None).context("cannot clear the read timeout")?;
                        return Conn::new(stream, daemon);
                    }
                    Hello::Handoff => Some(StartReason::Handoff),
                    Hello::Closed => None,
                }
            }
            Err(_) => Some(StartReason::NothingAnswering),
        };
        if let Some(reason) = start
            && !spawned
        {
            spawn(dir, reason)?;
            spawned = true;
        }
        if Instant::now() >= deadline {
            let log = endpoint::log_path().map(|p| format!("; see {}", p.display())).unwrap_or_default();
            bail!("devsandbox serve did not answer on {} within {timeout:?}{log}", endpoint::socket_path(dir).display());
        }
        std::thread::sleep(POLL);
    }
}

pub(crate) fn hello(stream: &mut Stream, version: &Version, client: &str) -> Result<Hello> {
    hello_with(stream, version, client, false)
}

pub(crate) fn hello_with(stream: &mut Stream, version: &Version, client: &str, force: bool) -> Result<Hello> {
    let params = HelloParams { version: version.semver.clone(), build: version.build, client: client.into(), force };
    let request = Request { id: Some(0), method: "hello".into(), params: serde_json::to_value(params)? };
    let mut line = serde_json::to_vec(&request)?;
    line.push(b'\n');
    if stream.write_all(&line).is_err() {
        return Ok(Hello::Closed);
    }
    let Some(reply) = reply_line(stream) else { return Ok(Hello::Closed) };
    let response: Response = serde_json::from_slice(&reply).context("bad hello reply from devsandbox serve")?;
    if let Some(e) = response.error {
        bail!("devsandbox serve refused hello: {} ({})", e.message, e.code);
    }
    let result: HelloResult = serde_json::from_value(response.result.unwrap_or(Value::Null))
        .context("bad hello result from devsandbox serve")?;
    Ok(if result.handoff { Hello::Handoff } else { Hello::Ready(result) })
}

fn reply_line(r: &mut impl Read) -> Option<Vec<u8>> {
    let mut reply = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(1) if byte[0] == b'\n' => return Some(reply),
            Ok(1) if (reply.len() as u64) < proto::MAX_LINE => reply.push(byte[0]),
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}

pub(super) fn spawn_detached(dir: &Path) -> Result<()> {
    let exe = crate::exe::devsandbox().context("cannot locate the devsandbox binary")?;
    let log_path = endpoint::log_path()?;
    if let Some(parent) = log_path.parent() {
        endpoint::ensure_private_dir(parent)?;
    }
    let log = std::fs::File::options()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    let mut cmd = Command::new(exe);
    cmd.arg("serve")
        .arg("--socket-dir")
        .arg(dir)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(log.try_clone().context("cannot clone the log handle")?)
        .stderr(log);
    let max_fd = match unsafe { libc::sysconf(libc::_SC_OPEN_MAX) } {
        n if n > 0 => n.min(1 << 20) as libc::c_int,
        _ => 1024,
    };
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            cloexec_above_stdio(max_fd);
            Ok(())
        });
    }
    let mut child = cmd.spawn().context("cannot start devsandbox serve")?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn cloexec_above_stdio(max_fd: libc::c_int) {
    #[cfg(target_os = "linux")]
    if unsafe { libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) } == 0 {
        return;
    }
    for fd in 3..max_fd {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
}

pub(super) fn log_line(msg: &str) {
    let Ok(path) = endpoint::log_path() else { return };
    if let Some(parent) = path.parent()
        && endpoint::ensure_private_dir(parent).is_err()
    {
        return;
    }
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if let Ok(mut f) = std::fs::File::options().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{secs}] devsandbox serve: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::serve::daemon::Exit;
    use crate::serve::daemon::tests::{opts, scratch, spawn_daemon};

    type Daemons = Mutex<Vec<std::thread::JoinHandle<Result<Exit>>>>;

    fn v(build: u64) -> Version {
        Version { semver: "0.6.0".into(), build }
    }

    fn fake_spawn<'a>(
        build: u64,
        count: &'a AtomicUsize,
        daemons: &'a Daemons,
    ) -> impl Fn(&Path, StartReason) -> Result<()> + 'a {
        move |dir, _| {
            count.fetch_add(1, Ordering::SeqCst);
            daemons.lock().unwrap().push(spawn_daemon(dir, opts(build, 200)));
            Ok(())
        }
    }

    fn join_all(daemons: Daemons) -> Vec<Exit> {
        daemons.into_inner().unwrap().into_iter().map(|d| d.join().unwrap().unwrap()).collect()
    }

    #[test]
    fn a_detached_child_inherits_no_fd_above_stdio() {
        let file = std::fs::File::open("/dev/null").unwrap();
        let fd = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(&file)) };
        assert!(fd > 2);
        let probe = |cloexec: bool| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(format!("[ -e /dev/fd/{fd} ]"));
            if cloexec {
                unsafe {
                    cmd.pre_exec(|| {
                        cloexec_above_stdio(1024);
                        Ok(())
                    });
                }
            }
            cmd.status().unwrap().success()
        };
        assert!(probe(false), "the plain child sees fd {fd}");
        assert!(!probe(true), "fd {fd} leaked");
        unsafe { libc::close(fd) };
    }

    struct Interrupting(std::collections::VecDeque<u8>, bool);

    impl Read for Interrupting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.1 = !self.1;
            if self.1 {
                return Err(ErrorKind::Interrupted.into());
            }
            Ok(self.0.pop_front().map(|b| buf[0] = b).map_or(0, |()| 1))
        }
    }

    #[test]
    fn a_hello_reply_read_is_retried_after_eintr() {
        let mut r = Interrupting(b"{\"id\":0}\nrest".iter().copied().collect(), false);
        assert_eq!(reply_line(&mut r).as_deref(), Some(&b"{\"id\":0}"[..]));
        assert_eq!(r.0, b"rest", "nothing past the newline read");
        assert_eq!(reply_line(&mut Interrupting(b"{".iter().copied().collect(), false)), None, "EOF first");
    }

    #[test]
    fn lazy_start_spawns_once_and_connects() {
        let dir = scratch("lazy");
        let (count, daemons) = (AtomicUsize::new(0), Daemons::default());
        let mut conn = connect_with(&dir, "test", &v(1), START_TIMEOUT, &fake_spawn(1, &count, &daemons)).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(conn.daemon, HelloResult { version: "0.6.0".into(), build: 1, protocol: proto::PROTOCOL, handoff: false });
        let r = conn.call("nope", Value::Null).unwrap();
        assert_eq!(r.error.unwrap().code, "unknown-method");

        let second = connect_with(&dir, "test", &v(1), START_TIMEOUT, &fake_spawn(1, &count, &daemons)).unwrap();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        drop((conn, second));
        assert_eq!(join_all(daemons), [Exit::Idle]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_start_gives_up_when_the_daemon_never_answers() {
        let dir = scratch("never");
        let count = AtomicUsize::new(0);
        let spawn = |_: &Path, reason| {
            assert_eq!(reason, StartReason::NothingAnswering);
            count.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        let started = Instant::now();
        let err = connect_with(&dir, "test", &v(1), Duration::from_millis(300), &spawn).err().unwrap();
        assert!(format!("{err:#}").contains("did not answer"), "{err:#}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        assert_eq!(count.load(Ordering::SeqCst), 1, "spawned more than once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn waited_ensure_results_parse() {
        use crate::devsbd::bridge::Readiness;
        assert_eq!(readiness(&serde_json::json!({"ok": true})), None, "older daemon");
        assert_eq!(
            readiness(&serde_json::json!({"ok": true, "ready": true, "error": null})),
            Some(Readiness { ready: true, error: None })
        );
        assert_eq!(
            readiness(&serde_json::json!({"ok": true, "ready": false, "error": "outdated"})),
            Some(Readiness { ready: false, error: Some("outdated".into()) })
        );
    }

    #[test]
    fn in_daemon_bridge_request_never_starts_a_daemon() {
        let dir = scratch("bridge-running");
        let r = ensure_bridge_running(&dir, "web", None, Some(Duration::from_secs(1))).unwrap();
        assert!(r.is_none());
        assert!(endpoint::connect(&dir).is_err(), "a daemon was started");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn call_within_gives_up_and_keeps_notifications() {
        use std::os::unix::net::UnixStream;
        let (ours, theirs) = UnixStream::pair().unwrap();
        let daemon = HelloResult { version: "0.6.0".into(), build: 1, protocol: proto::PROTOCOL, handoff: false };
        let mut conn = Conn::new(ours, daemon).unwrap();
        let peer = std::thread::spawn(move || {
            let mut r = BufReader::new(theirs.try_clone().unwrap());
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            (&theirs).write_all(b"{\"method\":\"instances.changed\",\"params\":{}}\n{\"id\":1,").unwrap();
            line.clear();
            r.read_line(&mut line).unwrap();
            (&theirs).write_all(b"\"result\":1}\n{\"id\":2,\"result\":2}\n").unwrap();
            theirs
        });
        let started = Instant::now();
        assert!(conn.call_within("a", Value::Null, Duration::from_millis(200)).unwrap().is_none());
        assert!(started.elapsed() >= Duration::from_millis(200));
        assert_eq!(conn.next_notification(Duration::ZERO).unwrap().unwrap().method, "instances.changed");
        let err = conn.call_within("b", Value::Null, Duration::from_secs(3)).unwrap_err();
        assert!(format!("{err:#}").contains("answered request Some(1), expected 2"), "{err:#}");
        drop(peer.join().unwrap());
    }

    #[test]
    fn spawn_failure_is_reported() {
        let dir = scratch("spawnfail");
        let err = connect_with(&dir, "test", &v(1), START_TIMEOUT, &|_, _| bail!("no exe")).err().unwrap();
        assert_eq!(format!("{err:#}"), "no exe");
    }

    #[test]
    fn newer_client_hands_off_and_reaches_its_own_daemon() {
        let dir = scratch("cl-handoff");
        let old = spawn_daemon(&dir, opts(1, 60_000));
        while endpoint::connect(&dir).is_err() {
            std::thread::sleep(POLL);
        }
        let (count, daemons) = (AtomicUsize::new(0), Daemons::default());
        let equal = connect_with(&dir, "old", &v(1), START_TIMEOUT, &fake_spawn(1, &count, &daemons)).unwrap();
        assert_eq!((equal.daemon.build, count.load(Ordering::SeqCst)), (1, 0));
        drop(equal);

        let reasons = Mutex::new(Vec::new());
        let spawn = |d: &Path, reason| {
            reasons.lock().unwrap().push(reason);
            fake_spawn(2, &count, &daemons)(d, reason)
        };
        let conn = connect_with(&dir, "new", &v(2), START_TIMEOUT, &spawn).unwrap();
        assert_eq!(*reasons.lock().unwrap(), [StartReason::Handoff]);
        assert_eq!(conn.daemon.build, 2);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(old.join().unwrap().unwrap(), Exit::Handoff);
        drop(conn);
        assert_eq!(join_all(daemons), [Exit::Idle]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lowest_version_never_hands_a_daemon_off() {
        let dir = scratch("cl-lowest");
        let old = spawn_daemon(&dir, opts(1, 60_000));
        while endpoint::connect(&dir).is_err() {
            std::thread::sleep(POLL);
        }
        let mut conn = connect_running(&dir, "cli", &lowest_version(), START_TIMEOUT).unwrap().expect("the daemon answers");
        assert_eq!(conn.daemon.build, 1);
        conn.call("shutdown", serde_json::json!({})).unwrap();
        drop(conn);
        assert_eq!(old.join().unwrap().unwrap(), Exit::Shutdown);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
