//! `devsbd daemon`'s credential-broker side (docs/architecture/helper/in-container.md,
//! *Broker listeners*): at start, the broker file's phantom files and its
//! loopback listeners (base-URL and LFS). Each accepted connection becomes an `HTTP_PROXY`
//! stream to the newest bridge whose host serves one, its `ProxyHeader`
//! first; the broker itself runs in the host's `serve`. The proxy ports
//! are `proxy.rs`.
//!
//! A phantom file is written by `devsbd phantom-write` run as the file's
//! owner from `/proc/self/exe` (the running binary even if an install replaced
//! the file), so a link in the user's home can't steer a root write; a
//! non-root daemon writes only its own user's files. A file not already
//! holding the phantom, and any link, dir or other non-file, is left alone.
//! Every failure skips only its own entry: the daemon's other sockets matter
//! more. Each client gets a thread, as routing may hold it. A port whose
//! listener a predecessor handed over (`handoff.rs`) is served on that
//! socket rather than bound again.
//!
//! A client's stream is relayed only once the host sends `Accept` ([`open`]);
//! a host refusing it for capacity (`proto::REFUSED_BUSY`, also a draining
//! host's answer) is retried with a new stream id on the bridge routed again,
//! backing off from [`BUSY_BACKOFF`] to [`MAX_BUSY_BACKOFF`], for up to
//! [`BUSY_WAIT`]. A client no host takes (no route, a refusal, no
//! answer within [`ACCEPT_TIMEOUT`], still busy) gets a 503 saying why (valid
//! for a request and a `CONNECT` alike), drained briefly before the close:
//! unread bytes would make the kernel reset the connection and discard the
//! answer.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::brokerfile::{self, BrokerSpec, Mode, PhantomFile};
use crate::handoff::{self, Role};
use crate::mux::{Conn, Mux, Refused};
use crate::proto::{self, channel, ProxyHeader};
use crate::proxy::{self, ProxyPort, Upstreams};

pub const WRITE_VERB: &str = "phantom-write";

const SKIPPED_EXIT: i32 = 3;

const MAX_CONTENT: u64 = 1 << 20;

const REFUSE_LINGER: Duration = Duration::from_millis(500);

pub type Route = Arc<dyn Fn() -> Option<Arc<Mux>> + Send + Sync>;

pub(crate) const NO_HOST_BODY: &str = "no devsandbox host connected\n";

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);

const BUSY_WAIT: Duration = Duration::from_secs(5);

const BUSY_BACKOFF: Duration = Duration::from_millis(25);

const MAX_BUSY_BACKOFF: Duration = Duration::from_millis(250);

fn adopt_or_bind(adopted: &mut HashMap<u16, TcpListener>, port: u16) -> io::Result<TcpListener> {
    let listener = match adopted.remove(&port) {
        Some(l) => l,
        None => TcpListener::bind((Ipv4Addr::LOCALHOST, port))?,
    };
    handoff::hold(Role::Tcp(port), &listener);
    Ok(listener)
}

pub fn start(path: &Path, route: Route, ids: Arc<AtomicU32>, adopted: &mut HashMap<u16, TcpListener>) {
    let spec = match fs::read_to_string(path).map(|t| brokerfile::parse(&t)) {
        Ok(Ok(spec)) => spec,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return,
        Ok(Err(e)) => return eprintln!("devsbd: broker file {}: {e}", path.display()),
        Err(e) => return eprintln!("devsbd: broker file {}: {e}", path.display()),
    };
    let BrokerSpec { listeners, proxy_listeners, files, proxy_env, credentials: _ } = spec;
    for file in &files {
        if let Err(e) = write_phantom(file) {
            eprintln!("devsbd: phantom file {}: {e}", file.path);
        }
    }
    for l in listeners {
        let listener = match adopt_or_bind(adopted, l.port) {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!("devsbd: broker listener 127.0.0.1:{}: {e}", l.port);
                continue;
            }
        };
        let header = match l.mode {
            Mode::BaseUrl { upstream } => ProxyHeader::BaseUrl { upstream, listener: l.port },
            Mode::Lfs => ProxyHeader::Lfs { listener: l.port },
        };
        let (route, ids) = (Arc::clone(&route), Arc::clone(&ids));
        std::thread::spawn(move || serve(listener, &header, &route, &ids));
    }
    let upstreams = Arc::new(Upstreams::from_env(&proxy_env));
    if !proxy_listeners.is_empty() {
        for why in upstreams.problems() {
            eprintln!("devsbd: proxy ports: {why}");
        }
    }
    for l in proxy_listeners {
        let listener = match adopt_or_bind(adopted, l.port) {
            Ok(listener) => listener,
            Err(e) => {
                eprintln!("devsbd: proxy port 127.0.0.1:{}: {e}", l.port);
                continue;
            }
        };
        let port = Arc::new(ProxyPort { hosts: l.hosts, fallback: l.fallback, upstreams: Arc::clone(&upstreams) });
        let (route, ids) = (Arc::clone(&route), Arc::clone(&ids));
        std::thread::spawn(move || proxy::serve(listener, &port, &route, &ids));
    }
}

pub(crate) fn serve(listener: TcpListener, header: &ProxyHeader, route: &Route, ids: &Arc<AtomicU32>) {
    let header = header.encode();
    for conn in handoff::incoming(&listener) {
        let (header, route, ids) = (header.clone(), Arc::clone(route), Arc::clone(ids));
        std::thread::spawn(move || {
            let _ = conn.set_nodelay(true);
            if let Err((conn, body)) = open(&route, &ids, conn, &header, b"") {
                respond(conn, "503 Service Unavailable", &body);
            }
        });
    }
}

pub(crate) fn open(
    route: &Route,
    ids: &AtomicU32,
    mut conn: TcpStream,
    header: &[u8],
    reply: &[u8],
) -> Result<(), (TcpStream, String)> {
    let start = Instant::now();
    let mut backoff = BUSY_BACKOFF;
    loop {
        let Some(mux) = route() else { return Err((conn, NO_HOST_BODY.to_string())) };
        let stream = crate::daemon::next_stream_id(ids);
        let Refused { conn: back, reason } =
            match mux.open_flow(stream, conn, channel::HTTP_PROXY, header, reply, ACCEPT_TIMEOUT) {
                Ok(()) => return Ok(()),
                Err(refused) => refused,
            };
        let Conn::Tcp(back) = back else { unreachable!("opened with a TCP socket") };
        if reason != proto::REFUSED_BUSY || start.elapsed() + backoff > BUSY_WAIT {
            return Err((back, refused_body(&reason)));
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(MAX_BUSY_BACKOFF);
        conn = back;
    }
}

fn refused_body(reason: &str) -> String {
    match reason {
        "" => "the devsandbox host refused the connection\n".into(),
        proto::REFUSED_BUSY => "the devsandbox host is busy, try again\n".into(),
        crate::mux::NO_ACCEPT => "no answer from the devsandbox host\n".into(),
        why => format!("the devsandbox host refused the connection: {why}\n"),
    }
}

pub(crate) fn respond(mut conn: TcpStream, status: &str, body: &str) {
    let answer = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    if conn.write_all(answer.as_bytes()).is_err() {
        return;
    }
    let _ = conn.shutdown(Shutdown::Write);
    let _ = conn.set_read_timeout(Some(REFUSE_LINGER));
    let _ = io::copy(&mut (&conn).take(64 * 1024), &mut io::sink());
}

fn write_phantom(file: &PhantomFile) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let Some((account, groups)) = crate::rpc_runs::lookup(&file.owner) else {
        return Err(io::Error::other(format!("no user `{}` in this container", file.owner)));
    };
    let euid = fs::metadata("/proc/self")?.uid();
    let mut cmd = Command::new("/proc/self/exe");
    cmd.args([WRITE_VERB, &file.path, &file.phantom])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if euid == 0 {
        crate::rpc_runs::switch_user(&mut cmd, account.uid, account.gid, groups);
    } else if euid != account.uid {
        return Err(io::Error::other(format!("the daemon runs as uid {euid}, not as `{}`", file.owner)));
    }
    let mut child = cmd.spawn()?;
    let fed = child.stdin.take().map(|mut stdin| stdin.write_all(file.content.as_bytes()));
    let status = child.wait()?;
    fed.transpose()?;
    match status.code() {
        Some(0) => Ok(()),
        Some(SKIPPED_EXIT) => Err(io::Error::other("left alone: something other than its phantom file is there")),
        _ => Err(io::Error::other(format!("writer {status}"))),
    }
}

pub fn write_main(args: &[String]) -> i32 {
    let [path, phantom] = args else {
        eprintln!("usage: devsbd {WRITE_VERB} <path> <phantom> < content");
        return 2;
    };
    let mut content = Vec::new();
    if let Err(e) = io::stdin().take(MAX_CONTENT + 1).read_to_end(&mut content) {
        eprintln!("devsbd: {path}: reading the content: {e}");
        return 1;
    }
    if content.len() as u64 > MAX_CONTENT {
        eprintln!("devsbd: {path}: content longer than {MAX_CONTENT} bytes");
        return 1;
    }
    match write_file(Path::new(path), phantom.as_bytes(), &content) {
        Ok(true) => 0,
        Ok(false) => SKIPPED_EXIT,
        Err(e) => {
            eprintln!("devsbd: {path}: {e}");
            1
        }
    }
}

fn replaceable(existing: Option<&[u8]>, phantom: &[u8]) -> bool {
    match existing {
        None => true,
        Some(bytes) => !phantom.is_empty() && bytes.windows(phantom.len()).any(|w| w == phantom),
    }
}

fn write_file(path: &Path, phantom: &[u8], content: &[u8]) -> io::Result<bool> {
    let existing = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
        Ok(meta) if meta.is_file() => Some(fs::read(path)?),
        Ok(_) => return Ok(false),
    };
    if !replaceable(existing.as_deref(), phantom) {
        return Ok(false);
    }
    if existing.as_deref() == Some(content) {
        return Ok(true);
    }
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a file path"));
    };
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".{}.devsbd-{}", name.to_string_lossy(), std::process::id()));
    let written = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(content).and_then(|()| f.sync_all()))
        .and_then(|()| fs::rename(&tmp, path));
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("devsbd-broker-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn replaceable_only_when_absent_or_holding_the_phantom() {
        assert!(replaceable(None, b"sntrys_x"));
        assert!(replaceable(Some(b"[auth]\ntoken=sntrys_x\n"), b"sntrys_x"));
        assert!(!replaceable(Some(b"[auth]\ntoken=real\n"), b"sntrys_x"));
        assert!(!replaceable(Some(b""), b"sntrys_x"));
        assert!(!replaceable(Some(b"x"), b""));
    }

    #[test]
    fn write_file_creates_missing_parents_with_mode_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = test_dir("create");
        let path = dir.join("a/b/.sentryclirc");
        assert!(write_file(&path, b"p1", b"token=p1\n").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"token=p1\n");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let left: Vec<_> = fs::read_dir(dir.join("a/b")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, [std::ffi::OsString::from(".sentryclirc")]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_replaces_its_own_earlier_content() {
        let dir = test_dir("replace");
        let path = dir.join(".sentryclirc");
        assert!(write_file(&path, b"p1", b"token=p1\n").unwrap());
        assert!(write_file(&path, b"p1", b"[auth]\ntoken=p1\n").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"[auth]\ntoken=p1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_keeps_a_file_holding_another_phantom_or_a_real_token() {
        let dir = test_dir("keep");
        let path = dir.join(".sentryclirc");
        assert!(write_file(&path, b"p1", b"[auth]\ntoken=p1\n").unwrap());
        assert!(!write_file(&path, b"p2", b"token=p2\n").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"[auth]\ntoken=p1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_never_writes_through_or_replaces_a_link_even_to_a_phantom_file() {
        let dir = test_dir("link");
        let path = dir.join(".sentryclirc");
        assert!(write_file(&path, b"p1", b"[auth]\ntoken=p1\n").unwrap());
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(!write_file(&link, b"p1", b"token=p1 via link\n").unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"[auth]\ntoken=p1\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_leaves_a_directory_alone() {
        let dir = test_dir("dir");
        fs::create_dir(dir.join("a")).unwrap();
        assert!(!write_file(&dir.join("a"), b"p1", b"p1").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_client_with_no_route_gets_a_503() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let route: Route = Arc::new(|| None);
        let header = ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: port };
        std::thread::spawn(move || serve(listener, &header, &route, &Arc::new(AtomicU32::new(1))));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(b"GET /api/0/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{answer}");
        assert!(answer.ends_with(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n{NO_HOST_BODY}", NO_HOST_BODY.len())));
    }

    #[test]
    fn a_client_the_host_refuses_gets_a_503_saying_why() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (route, _headers) = crate::proxy::tests::host_route(&["no claim"], false);
        let header = ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: port };
        std::thread::spawn(move || serve(listener, &header, &route, &Arc::new(AtomicU32::new(1))));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client.write_all(b"GET /api/0/ HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nthe devsandbox host refused the connection: no claim\n"), "{answer}");
    }

    #[test]
    fn refusal_bodies_say_why() {
        assert_eq!(refused_body(proto::REFUSED_BUSY), "the devsandbox host is busy, try again\n");
        assert_eq!(refused_body(crate::mux::NO_ACCEPT), "no answer from the devsandbox host\n");
    }
}
