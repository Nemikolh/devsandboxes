//! The daemon's end of host-opened `channel::ENDPOINT` streams
//! (docs/architecture/helper/protocol.md, _Endpoints_): per stream, a thread
//! reads the request line (`endpoint.rs`), dials the socket or spawns the
//! command, answers, then connects the two until the stream ends.
//!
//! A socket's directions end apart, each EOF a half-close; a failed copy
//! shuts both, so neither waits on a gone peer. A refusal is answered and
//! the host's input drained to its `Eof` or `Close`, so the mux ends the
//! stream cleanly. The request line's read timeout only bounds a thread
//! held by a host that never sends it.
//!
//! A command runs in its own process group (its descendants die with it),
//! as the request's user (refused unless we're root or already that user:
//! we can't switch otherwise), over our env, then the request's, then the
//! user's `USER`/`LOGNAME` (and `HOME` unless the request set it), then
//! `DEVSANDBOX_CALLER`, last so nothing overrides it; stdin and stdout are
//! the stream, stderr null. It ends when the command exits, the host is
//! gone, or both directions are done (after [`GRACE`] for the command to
//! exit on its own): the group gets `SIGTERM`, then `SIGKILL` once
//! [`GRACE`] passes with a member alive, the command unreaped until then
//! (`WNOWAIT`) so its group's id can't be reused. Stdout still in the
//! pipe reaches the host for at most [`GRACE`] more, and neither direction
//! waits past the kill on a pipe a process outside the group still holds;
//! a host hang-up while stdin waits for room ends the host's input. The cwd
//! is entered after the user switch, so a dir that user can't enter refuses
//! the command as `docker exec -u` would.

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::boot::Account;
use crate::endpoint::{self, Request};
use crate::mux::Conn;
use crate::runs::{signal_group, SIGKILL};

const STACK: usize = 128 * 1024;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const GRACE: Duration = Duration::from_secs(3);

const TICK: Duration = Duration::from_millis(50);

const SIGTERM: i32 = 15;

pub fn accept() -> Option<Conn> {
    let (ours, theirs) = UnixStream::pair().ok()?;
    std::thread::Builder::new()
        .name("endpoint".into())
        .stack_size(STACK)
        .spawn(move || serve(theirs, |path| UnixStream::connect(path), GRACE))
        .ok()?;
    Some(ours.into())
}

enum Opened {
    Socket(UnixStream),
    Command(Child),
}

fn serve(stream: UnixStream, dial: impl Fn(&str) -> io::Result<UnixStream>, grace: Duration) {
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let opened = endpoint::read_line(&mut &stream, endpoint::MAX_REQUEST)
        .map_err(|e| format!("endpoint request: {e}"))
        .and_then(|line| Request::parse(&line))
        .and_then(|req| match req {
            Request::Socket(socket) => dial(&socket).map(Opened::Socket).map_err(|e| dial_error(&socket, &e)),
            Request::Command { command, cwd, user, env, caller } => {
                let how = How { cwd: &cwd, user: user.as_deref(), env: &env, caller: &caller };
                spawn(&command, &how, euid(), crate::rpc_runs::lookup).map(Opened::Command)
            }
        });
    let answer = opened.as_ref().map(|_| ()).map_err(String::clone);
    if io::Write::write_all(&mut &stream, &endpoint::encode_answer(&answer)).is_err() {
        if let Ok(Opened::Command(child)) = opened {
            end_command(child, grace);
        }
        return;
    }
    let _ = stream.set_read_timeout(None);
    match opened {
        Ok(Opened::Socket(target)) => splice(stream, target),
        Ok(Opened::Command(child)) => run_command(stream, child, grace),
        Err(_) => {
            let _ = stream.shutdown(Shutdown::Write);
            let _ = io::copy(&mut &stream, &mut io::sink());
        }
    }
}

fn dial_error(socket: &str, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => format!("no such socket ({socket})"),
        io::ErrorKind::ConnectionRefused => format!("connection refused ({socket})"),
        io::ErrorKind::PermissionDenied => format!("permission denied ({socket})"),
        _ => format!("{e} ({socket})"),
    }
}

fn splice(stream: UnixStream, target: UnixStream) {
    let (Ok(s2), Ok(t2)) = (stream.try_clone(), target.try_clone()) else { return };
    let up = std::thread::Builder::new().name("endpoint-up".into()).stack_size(STACK).spawn(move || pipe(&s2, &t2));
    pipe(&target, &stream);
    if let Ok(up) = up {
        let _ = up.join();
    }
}

fn pipe(from: &UnixStream, to: &UnixStream) {
    match io::copy(&mut &*from, &mut &*to) {
        Ok(_) => {
            let _ = to.shutdown(Shutdown::Write);
        }
        Err(_) => {
            let _ = from.shutdown(Shutdown::Both);
            let _ = to.shutdown(Shutdown::Both);
        }
    }
}

fn euid() -> u32 {
    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    unsafe { geteuid() }
}

type Identity = (Option<Account>, Option<(u32, u32, Vec<u32>)>);

fn identity(user: Option<&str>, euid: u32, lookup: impl Fn(&str) -> Option<(Account, Vec<u32>)>) -> Result<Identity, String> {
    let Some(user) = user else { return Ok((lookup(&euid.to_string()).map(|(a, _)| a), None)) };
    let Some((account, groups)) = lookup(user) else { return Err(format!("no user `{user}` in this container")) };
    if euid == 0 {
        let switch = (account.uid, account.gid, groups);
        return Ok((Some(account), Some(switch)));
    }
    if euid != account.uid {
        return Err(format!("the helper runs as uid {euid}, not as `{user}`"));
    }
    Ok((Some(account), None))
}

struct How<'a> {
    cwd: &'a str,
    user: Option<&'a str>,
    env: &'a [(String, String)],
    caller: &'a str,
}

fn spawn(
    command: &[String],
    how: &How,
    euid: u32,
    lookup: impl Fn(&str) -> Option<(Account, Vec<u32>)>,
) -> Result<Child, String> {
    let (account, switch) = identity(how.user, euid, lookup)?;
    let (program, args) = command.split_first().ok_or("`command` is empty")?;
    let cwd = std::ffi::CString::new(how.cwd).map_err(|_| format!("cannot run `{program}`: no such directory {}", how.cwd))?;
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    cmd.envs(how.env.iter().map(|(k, v)| (k, v)));
    if let Some(a) = &account {
        if !how.env.iter().any(|(k, _)| k == "HOME") {
            cmd.env("HOME", &a.home);
        }
        if let Some(name) = &a.name {
            cmd.env("USER", name).env("LOGNAME", name);
        }
    }
    cmd.env("DEVSANDBOX_CALLER", how.caller);
    if let Some((uid, gid, groups)) = switch {
        crate::rpc_runs::switch_user(&mut cmd, uid, gid, groups);
    }
    enter_after_switch(&mut cmd, cwd);
    cmd.spawn().map_err(|e| spawn_error(program, how.cwd, &e))
}

const CWD_MISSING: i32 = 118;

const CWD_DENIED: i32 = 117;

fn enter_after_switch(cmd: &mut Command, cwd: std::ffi::CString) {
    unsafe extern "C" {
        fn chdir(path: *const std::ffi::c_char) -> i32;
    }
    const ENOENT: i32 = 2;
    const ENOTDIR: i32 = 20;
    let hook = move || {
        if unsafe { chdir(cwd.as_ptr()) } == 0 {
            return Ok(());
        }
        let missing = matches!(io::Error::last_os_error().raw_os_error(), Some(ENOENT | ENOTDIR));
        Err(io::Error::from_raw_os_error(if missing { CWD_MISSING } else { CWD_DENIED }))
    };
    unsafe {
        cmd.pre_exec(hook);
    }
}

fn spawn_error(program: &str, cwd: &str, e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(CWD_MISSING) => return format!("cannot run `{program}`: no such directory {cwd}"),
        Some(CWD_DENIED) => return format!("cannot run `{program}`: permission denied entering {cwd}"),
        _ => {}
    }
    match e.kind() {
        io::ErrorKind::NotFound => format!("cannot run `{program}`: no such file or directory"),
        io::ErrorKind::PermissionDenied => format!("cannot run `{program}`: permission denied"),
        _ => format!("cannot run `{program}`: {e}"),
    }
}

#[derive(Default)]
struct Ends {
    state: Mutex<Flags>,
    changed: Condvar,
}

#[derive(Default)]
struct Flags {
    up: bool,
    down: bool,
    drained: bool,
    gone: bool,
    exited: bool,
    killed: bool,
}

impl Ends {
    fn set(&self, f: impl FnOnce(&mut Flags)) {
        f(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()));
        self.changed.notify_all();
    }

    fn get<T>(&self, f: impl FnOnce(&Flags) -> T) -> T {
        f(&self.state.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn wait(&self, done: impl Fn(&Flags) -> bool, deadline: Option<Instant>) {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !done(&g) && deadline.is_none_or(|d| Instant::now() < d) {
            g = self.changed.wait_timeout(g, TICK).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

fn run_command(stream: UnixStream, mut child: Child, grace: Duration) {
    let (Some(mut stdin), Some(stdout), Ok(from_host), Ok(to_host)) =
        (child.stdin.take(), child.stdout.take(), stream.try_clone(), stream.try_clone())
    else {
        return end_command(child, grace);
    };
    let pid = child.id();
    let ends = Arc::new(Ends::default());
    let thread = |name: &str, stack: usize, body: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new().name(name.into()).stack_size(stack).spawn(body).ok()
    };
    let e = Arc::clone(&ends);
    let up = thread(
        "endpoint-up",
        STACK,
        Box::new(move || {
            let fed = feed(&from_host, &mut stdin, &e);
            drop(stdin);
            e.set(|f| if fed == Fed::HostGone { f.gone = true } else { f.up = true });
            if fed == Fed::StdinClosed {
                let _ = io::copy(&mut &from_host, &mut io::sink());
            }
        }),
    );
    let e = Arc::clone(&ends);
    let down = thread(
        "endpoint-down",
        STACK,
        Box::new(move || {
            let drained = drain(stdout, &to_host, &e);
            e.set(|f| {
                f.drained = true;
                if drained.is_ok() {
                    f.down = true;
                    let _ = to_host.shutdown(Shutdown::Write);
                } else {
                    f.gone = true;
                }
            });
        }),
    );
    let e = Arc::clone(&ends);
    let waiter = thread(
        "endpoint-wait",
        32 * 1024,
        Box::new(move || {
            wait_exit(pid);
            e.set(|f| f.exited = true);
        }),
    );
    if up.is_none() || down.is_none() || waiter.is_none() {
        ends.set(|f| f.gone = true);
    }
    ends.wait(|f| f.gone || f.exited || (f.up && f.down) || (!f.drained && crate::rpc_server::hung_up(&stream)), None);
    if ends.get(|f| f.up && f.down && !f.gone) {
        ends.wait(|f| f.exited, Some(Instant::now() + grace));
    }
    kill_group(pid, grace);
    ends.set(|f| f.killed = true);
    ends.wait(|f| f.drained, Some(Instant::now() + grace));
    let _ = stream.shutdown(Shutdown::Both);
    for t in [down, up].into_iter().flatten() {
        let _ = t.join();
    }
    let _ = child.wait();
    if let Some(t) = waiter {
        let _ = t.join();
    }
}

fn end_command(mut child: Child, grace: Duration) {
    kill_group(child.id(), grace);
    let _ = child.wait();
}

fn kill_group(pgid: u32, grace: Duration) {
    let _ = signal_group(pgid, SIGTERM);
    let deadline = Instant::now() + grace;
    while group_alive(pgid) && Instant::now() < deadline {
        std::thread::sleep(TICK);
    }
    let _ = signal_group(pgid, SIGKILL);
}

#[derive(Debug, PartialEq, Eq)]
enum Fed {
    HostEof,
    HostGone,
    StdinClosed,
}

fn feed(from: &UnixStream, stdin: &mut std::process::ChildStdin, ends: &Ends) -> Fed {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match (&*from).read(&mut buf) {
            Ok(0) => return Fed::HostEof,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Fed::HostGone,
        };
        for chunk in buf[..n].chunks(PIPE_BUF) {
            while !ready(stdin.as_raw_fd(), POLLOUT, TICK) {
                if ends.get(|f| f.killed) {
                    return Fed::StdinClosed;
                }
                if crate::rpc_server::hung_up(from) {
                    return Fed::HostEof;
                }
            }
            if stdin.write_all(chunk).is_err() {
                return Fed::StdinClosed;
            }
        }
    }
}

fn drain(mut stdout: ChildStdout, to: &UnixStream, ends: &Ends) -> io::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        if !ready(stdout.as_raw_fd(), POLLIN, TICK) {
            if ends.get(|f| f.killed) {
                return Ok(());
            }
            continue;
        }
        match stdout.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => (&*to).write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

const POLLIN: i16 = 0x1;

const POLLOUT: i16 = 0x4;

const PIPE_BUF: usize = 4096;

fn ready(fd: RawFd, events: i16, timeout: Duration) -> bool {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    #[cfg(target_os = "linux")]
    type Nfds = std::ffi::c_ulong;
    #[cfg(not(target_os = "linux"))]
    type Nfds = std::ffi::c_uint;
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: Nfds, timeout: i32) -> i32;
    }
    let mut fd = PollFd { fd, events, revents: 0 };
    let n = unsafe { poll(&mut fd, 1, timeout.as_millis() as i32) };
    n > 0 && fd.revents != 0
}

fn wait_exit(pid: u32) {
    unsafe extern "C" {
        fn waitid(idtype: i32, id: u32, info: *mut u64, options: i32) -> i32;
    }
    #[cfg(target_os = "linux")]
    const P_PID_EXITED_NOWAIT: (i32, i32) = (1, 4 | 0x0100_0000);
    #[cfg(not(target_os = "linux"))]
    const P_PID_EXITED_NOWAIT: (i32, i32) = (0, 4 | 0x20);
    let (p_pid, options) = P_PID_EXITED_NOWAIT;
    let mut info = [0u64; 16];
    while unsafe { waitid(p_pid, pid, info.as_mut_ptr(), options) } != 0 {
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    }
}

fn group_alive(pgid: u32) -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .any(|e| std::fs::read_to_string(e.path().join("stat")).is_ok_and(|stat| live_in_group(&stat, pgid)))
}

fn live_in_group(stat: &str, pgid: u32) -> bool {
    let Some(at) = stat.rfind(')') else { return false };
    let mut fields = stat[at + 1..].split_whitespace();
    let (Some(state), Some(_ppid), Some(pgrp)) = (fields.next(), fields.next(), fields.next()) else { return false };
    !matches!(state, "Z" | "X") && pgrp.parse() == Ok(pgid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsbd-endpoint-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn open_with(dial: impl Fn(&str) -> io::Result<UnixStream> + Send + 'static, grace: Duration) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (host, theirs) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let served = std::thread::spawn(move || serve(theirs, dial, grace));
        (host, served)
    }

    fn open(dial: impl Fn(&str) -> io::Result<UnixStream> + Send + 'static) -> UnixStream {
        open_with(dial, GRACE).0
    }

    fn answer(host: &mut UnixStream) -> Result<(), String> {
        endpoint::parse_answer(&endpoint::read_line(host, endpoint::MAX_LINE).unwrap()).unwrap()
    }

    fn run(command: &[&str], cwd: &str, user: Option<&str>) -> Request {
        Request::Command {
            command: command.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.into(),
            user: user.map(str::to_string),
            env: Vec::new(),
            caller: "instance:web-1".into(),
        }
    }

    fn sh(script: &str, cwd: &str) -> Request {
        run(&["/bin/sh", "-c", script], cwd, None)
    }

    fn command(script: &str, grace: Duration) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (mut host, served) = open_with(|_| panic!("dialed"), grace);
        host.write_all(&sh(script, "/tmp").encode()).unwrap();
        assert_eq!(answer(&mut host), Ok(()));
        (host, served)
    }

    fn pid_of(text: &str) -> u32 {
        text.trim().parse().unwrap_or_else(|_| panic!("not a pid: {text:?}"))
    }

    fn gone(pid: u32) -> bool {
        !std::path::Path::new(&format!("/proc/{pid}")).exists()
    }

    #[test]
    fn dials_the_socket_and_splices_with_half_closes() {
        let dir = dir("splice");
        let sock = dir.join("echo.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let echo = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut got = Vec::new();
            c.read_to_end(&mut got).unwrap();
            c.write_all(&got).unwrap();
        });
        let mut host = open(|path| UnixStream::connect(path));
        host.write_all(&Request::Socket(sock.to_str().unwrap().into()).encode()).unwrap();
        assert_eq!(answer(&mut host), Ok(()));
        host.write_all(b"ping").unwrap();
        host.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        host.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"ping");
        echo.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_socket_is_refused_and_the_stream_ends() {
        let dir = dir("missing");
        let sock = dir.join("nobody.sock");
        let mut host = open(|path| UnixStream::connect(path));
        host.write_all(&Request::Socket(sock.to_str().unwrap().into()).encode()).unwrap();
        assert_eq!(answer(&mut host), Err(format!("no such socket ({})", sock.display())));
        host.shutdown(Shutdown::Write).unwrap();
        let mut rest = Vec::new();
        host.read_to_end(&mut rest).unwrap();
        assert!(rest.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_request_is_refused_without_dialing() {
        let mut host = open(|_| panic!("dialed"));
        host.write_all(b"{\"socket\":\"../x.sock\"}\n").unwrap();
        assert!(answer(&mut host).unwrap_err().contains("absolute path"));
        let mut host = open(|_| panic!("dialed"));
        host.write_all(b"not json\n").unwrap();
        assert!(answer(&mut host).unwrap_err().starts_with("endpoint request"));
    }

    #[test]
    fn dial_errors_name_the_socket() {
        let e = |kind| dial_error("/run/a.sock", &io::Error::from(kind));
        assert_eq!(e(io::ErrorKind::ConnectionRefused), "connection refused (/run/a.sock)");
        assert_eq!(e(io::ErrorKind::NotFound), "no such socket (/run/a.sock)");
    }

    #[test]
    fn a_command_gets_the_caller_and_echoes_with_half_closes_both_ways() {
        let (mut host, served) = command("printf '%s %s\\n' \"$DEVSANDBOX_CALLER\" \"$(pwd -P)\"; cat; echo after-eof", GRACE);
        host.write_all(b"ping\n").unwrap();
        host.shutdown(Shutdown::Write).unwrap();
        let mut back = String::new();
        host.read_to_string(&mut back).unwrap();
        assert_eq!(back, "instance:web-1 /tmp\nping\nafter-eof\n", "stdin's EOF reached the command, its stdout's EOF us");
        served.join().unwrap();
    }

    fn output(req: Request) -> String {
        let (mut host, served) = open_with(|_| panic!("dialed"), GRACE);
        host.write_all(&req.encode()).unwrap();
        assert_eq!(answer(&mut host), Ok(()));
        host.shutdown(Shutdown::Write).unwrap();
        let mut back = String::new();
        host.read_to_string(&mut back).unwrap();
        served.join().unwrap();
        back
    }

    #[test]
    fn the_requests_env_goes_over_ours_but_never_over_the_caller() {
        let script = "printf '%s|%s|%s\\n' \"$FOO\" \"$DEVSANDBOX_CALLER\" \"$HOME\"";
        let env = vec![("FOO".to_string(), "bar".to_string()), ("DEVSANDBOX_CALLER".into(), "spoof".into()), ("HOME".into(), "/h".into())];
        let Request::Command { command, cwd, user, caller, .. } = sh(script, "/tmp") else { unreachable!() };
        let req = Request::Command { command: command.clone(), cwd: cwd.clone(), user: user.clone(), env, caller: caller.clone() };
        assert_eq!(output(req), "bar|instance:web-1|/h\n", "the instance's HOME wins over passwd's");
        if let Some((me, _)) = crate::rpc_runs::lookup(&euid().to_string()) {
            let req = Request::Command { command, cwd, user, env: Vec::new(), caller };
            assert_eq!(output(req), format!("|instance:web-1|{}\n", me.home), "without one, passwd's");
        }
    }

    #[test]
    fn a_closed_stdout_still_gets_the_stdin_sent_after_it() {
        let dir = dir("late-stdin");
        let file = dir.join("got");
        let script = format!("exec 1>&-; while read -r l; do /bin/true; echo \"$l\" >> {}; done", file.display());
        let (mut host, served) = command(&script, GRACE);
        let mut back = Vec::new();
        host.read_to_end(&mut back).unwrap();
        assert!(back.is_empty());
        let sent: String = (0..300).map(|i| format!("line {i}\n")).collect();
        host.write_all(sent.as_bytes()).unwrap();
        host.shutdown(Shutdown::Write).unwrap();
        served.join().unwrap();
        assert!(std::fs::read_to_string(&file).unwrap() == sent, "every line reached the command before it ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_that_ignores_term_is_killed_after_the_grace_and_reaped() {
        let grace = Duration::from_millis(600);
        let script = "trap '' TERM; echo $$; sleep 30 > /dev/null & echo $!; exec 1>&-; while :; do sleep 1; done";
        let (mut host, served) = command(script, grace);
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        let mut pids = out.lines().map(pid_of);
        let (leader, descendant) = (pids.next().unwrap(), pids.next().unwrap());
        let started = Instant::now();
        drop(host);
        served.join().unwrap();
        assert!(started.elapsed() >= grace, "TERM was ignored, KILL waited for the grace");
        assert!(gone(leader), "the command was killed and reaped, not left a zombie");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gone(descendant) && Instant::now() < deadline {
            std::thread::sleep(TICK);
        }
        assert!(gone(descendant), "its group died with it");
    }

    #[test]
    fn stdin_is_fed_without_splice_so_a_command_exits_while_the_host_is_idle() {
        let (mut host, served) = command("echo $$; head -c 200000 /dev/zero | tr '\\0' x; echo; exit 3", GRACE);
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        let pid = pid_of(out.lines().next().unwrap());
        assert_eq!(out.lines().nth(1).unwrap().len(), 200_000, "nothing lost when it exits first");
        served.join().unwrap();
        assert!(gone(pid), "reaped");
        assert!(host.write_all(b"late").is_err(), "the stream is closed");
    }

    fn small_send_buffer(s: &UnixStream) {
        unsafe extern "C" {
            fn setsockopt(fd: i32, level: i32, name: i32, value: *const i32, len: u32) -> i32;
        }
        #[cfg(target_os = "linux")]
        const SOL_SOCKET_SO_SNDBUF: (i32, i32) = (1, 7);
        #[cfg(not(target_os = "linux"))]
        const SOL_SOCKET_SO_SNDBUF: (i32, i32) = (0xffff, 0x1001);
        let (level, name) = SOL_SOCKET_SO_SNDBUF;
        let size = 4096i32;
        assert_eq!(unsafe { setsockopt(s.as_raw_fd(), level, name, &size, 4) }, 0);
    }

    #[test]
    fn all_output_arrives_from_a_command_that_closes_stdin_while_the_host_keeps_writing() {
        let (mut host, theirs) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        small_send_buffer(&theirs);
        let served = std::thread::spawn(move || serve(theirs, |_| panic!("dialed"), GRACE));
        host.write_all(&sh("echo $$; head -c 40000 /dev/zero | tr '\\0' x; exec 0<&-; sleep 0.3; exit 0", "/tmp").encode()).unwrap();
        assert_eq!(answer(&mut host), Ok(()));
        let writer = host.try_clone().unwrap();
        let writing = std::thread::spawn(move || while (&writer).write_all(&[b'y'; 4096]).is_ok() {});
        let pid = pid_of(&String::from_utf8(endpoint::read_line(&mut host, 32).unwrap()).unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        let exited = || std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| !live_in_group(&s, pid));
        while !exited() {
            assert!(Instant::now() < deadline, "the command never exited");
            std::thread::sleep(TICK);
        }
        let mut out = Vec::new();
        host.read_to_end(&mut out).unwrap();
        assert_eq!(out.len(), 40_000, "what its pipe held when it exited (and its stdin broke) still came");
        served.join().unwrap();
        drop(host);
        writing.join().unwrap();
    }

    #[test]
    fn a_process_outside_the_group_holding_stdin_doesnt_hold_the_stream() {
        let script = "exec 3<&0; setsid sleep 30 <&3 3<&- > /dev/null 2>&1 & p=$!; \
            until [ \"$(cut -d' ' -f6 /proc/$p/stat)\" = $p ]; do sleep 0.05; done; echo $p";
        let (mut host, served) = command(script, Duration::from_millis(200));
        let writer = host.try_clone().unwrap();
        let writing = std::thread::spawn(move || while (&writer).write_all(&[b'y'; 4096]).is_ok() {});
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        let escaped = pid_of(&out);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(served.join().is_ok()));
        let ended = ended.recv_timeout(Duration::from_secs(5));
        let _ = Command::new("kill").args(["-9", &escaped.to_string()]).status();
        assert_eq!(ended, Ok(true), "the stream ended though its stdin is held");
        drop(host);
        writing.join().unwrap();
    }

    #[test]
    fn a_host_that_hangs_up_on_a_full_stdin_ends_a_command_that_never_reads() {
        let (mut host, served) = command("echo $$; exec 1>&-; exec sleep 30", Duration::from_millis(200));
        let mut out = String::new();
        host.read_to_string(&mut out).unwrap();
        let pid = pid_of(&out);
        let writer = host.try_clone().unwrap();
        let writing = std::thread::spawn(move || while (&writer).write_all(&[b'y'; 4096]).is_ok() {});
        std::thread::sleep(Duration::from_millis(300));
        host.shutdown(Shutdown::Both).unwrap();
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(served.join().is_ok()));
        let ended = ended.recv_timeout(Duration::from_secs(5));
        if ended.is_err() {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
        }
        assert_eq!(ended, Ok(true), "the stream ended once the host was gone");
        assert!(gone(pid), "the command was killed and reaped");
        writing.join().unwrap();
    }

    #[test]
    fn spawn_errors_tell_the_cwd_from_the_program() {
        let e = |err: io::Error| spawn_error("/bin/agent", "/w", &err);
        assert_eq!(e(io::Error::from_raw_os_error(CWD_MISSING)), "cannot run `/bin/agent`: no such directory /w");
        assert_eq!(e(io::Error::from_raw_os_error(CWD_DENIED)), "cannot run `/bin/agent`: permission denied entering /w");
        assert_eq!(e(io::Error::from(io::ErrorKind::NotFound)), "cannot run `/bin/agent`: no such file or directory");
        assert_eq!(e(io::Error::from(io::ErrorKind::PermissionDenied)), "cannot run `/bin/agent`: permission denied");
    }

    #[test]
    fn the_cwd_is_entered_as_the_commands_user() {
        let Some((nobody, _)) = crate::rpc_runs::lookup("nobody") else { return };
        if euid() != 0 || nobody.uid == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let dir = dir("private-cwd");
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let cwd = dir.to_str().unwrap();
        let mut host = open(|_| panic!("dialed"));
        host.write_all(&run(&["/bin/true"], cwd, Some("nobody")).encode()).unwrap();
        assert_eq!(answer(&mut host), Err(format!("cannot run `/bin/true`: permission denied entering {cwd}")));
        assert_eq!(output(run(&["/bin/pwd"], cwd, None)), format!("{cwd}\n"), "root enters it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_spawn_failure_is_refused_naming_why() {
        let refused = |req: Request| {
            let mut host = open(|_| panic!("dialed"));
            host.write_all(&req.encode()).unwrap();
            let why = answer(&mut host).unwrap_err();
            host.shutdown(Shutdown::Write).unwrap();
            let mut rest = Vec::new();
            host.read_to_end(&mut rest).unwrap();
            assert!(rest.is_empty());
            why
        };
        assert_eq!(refused(run(&["/nonexistent/agent"], "/tmp", None)), "cannot run `/nonexistent/agent`: no such file or directory");
        let dir = dir("noexec");
        let plain = dir.join("agent");
        std::fs::write(&plain, "#!/bin/sh\n").unwrap();
        assert!(refused(run(&[plain.to_str().unwrap()], "/tmp", None)).ends_with("permission denied"), "even root needs an x bit");
        assert_eq!(refused(run(&["/bin/true"], "/tmp", Some("no-such-user-here"))), "no user `no-such-user-here` in this container");
        assert_eq!(refused(sh("true", "/nonexistent/dir")), "cannot run `/bin/sh`: no such directory /nonexistent/dir");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn account(name: &str, uid: u32) -> Account {
        Account { name: Some(name.into()), uid, gid: uid, home: format!("/home/{name}") }
    }

    #[test]
    fn a_command_runs_as_its_user_only_from_root_or_that_user() {
        let lookup = |u: &str| match u {
            "vscode" | "1000" => Some((account("vscode", 1000), vec![1000, 999])),
            "0" => Some((account("root", 0), vec![0])),
            _ => None,
        };
        assert_eq!(identity(Some("vscode"), 0, lookup), Ok((Some(account("vscode", 1000)), Some((1000, 1000, vec![1000, 999])))));
        assert_eq!(identity(Some("vscode"), 1000, lookup), Ok((Some(account("vscode", 1000)), None)), "already them");
        assert_eq!(identity(Some("vscode"), 1001, lookup), Err("the helper runs as uid 1001, not as `vscode`".into()));
        assert_eq!(identity(Some("ghost"), 0, lookup), Err("no user `ghost` in this container".into()));
        assert_eq!(identity(None, 1000, lookup), Ok((Some(account("vscode", 1000)), None)), "our own user's env");
        assert_eq!(identity(None, 4242, lookup), Ok((None, None)), "a uid without a passwd entry runs as is");
    }

    #[test]
    fn group_members_are_read_from_stat_after_the_last_paren() {
        assert!(live_in_group("12 (sh) S 1 12 12 0 -1", 12));
        assert!(live_in_group("13 (a) b) (c) R 12 12 12 0", 12));
        assert!(!live_in_group("12 (sh) Z 1 12 12 0", 12), "a zombie isn't alive");
        assert!(!live_in_group("14 (sh) S 1 14 14 0", 12));
        assert!(!live_in_group("garbage", 12));
    }
}
