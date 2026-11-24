//! The daemon's end of host-opened `channel::ENDPOINT` streams
//! (docs/architecture/helper/protocol.md, _Endpoints_): each one gets a
//! socket pair from [`accept`] (the mux's `on_host_open` hook) and a thread
//! here that reads the host's request line, dials the named unix socket,
//! answers (`endpoint.rs`), then splices the two until both directions end.

use std::io;
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::endpoint::{self, Request};
use crate::mux::Conn;

/// Stack for a stream's threads: buffers live in `io::copy`'s 8 KiB stack
/// array, well inside this.
const STACK: usize = 128 * 1024;

/// How long the host has to send its request line: it writes it right after
/// the `Open`, so this only bounds a thread held by a host that never does.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The mux's `on_host_open` hook for `channel::ENDPOINT`.
pub fn accept() -> Option<Conn> {
    let (ours, theirs) = UnixStream::pair().ok()?;
    std::thread::Builder::new()
        .name("endpoint".into())
        .stack_size(STACK)
        .spawn(move || serve(theirs, |path| UnixStream::connect(path)))
        .ok()?;
    Some(ours.into())
}

/// One stream. A refusal is answered, then our side half-closed and the
/// host's input drained until its `Eof` (or `Close`), as `rpc_server` does,
/// so the mux ends the stream cleanly.
fn serve(stream: UnixStream, dial: impl Fn(&str) -> io::Result<UnixStream>) {
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let dialed = endpoint::read_line(&mut &stream)
        .map_err(|e| format!("endpoint request: {e}"))
        .and_then(|line| Request::parse(&line))
        .and_then(|req| dial(&req.socket).map_err(|e| dial_error(&req.socket, &e)));
    let answer = dialed.as_ref().map(|_| ()).map_err(String::clone);
    if io::Write::write_all(&mut &stream, &endpoint::encode_answer(&answer)).is_err() {
        return;
    }
    let target = match dialed {
        Ok(target) => target,
        Err(_) => {
            let _ = stream.shutdown(Shutdown::Write);
            let _ = stream.set_read_timeout(None);
            let _ = io::copy(&mut &stream, &mut io::sink());
            return;
        }
    };
    let _ = stream.set_read_timeout(None);
    splice(stream, target);
}

/// A short reason the host surfaces, naming the socket.
fn dial_error(socket: &str, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => format!("no such socket ({socket})"),
        io::ErrorKind::ConnectionRefused => format!("connection refused ({socket})"),
        io::ErrorKind::PermissionDenied => format!("permission denied ({socket})"),
        _ => format!("{e} ({socket})"),
    }
}

/// Copy both ways until both end, each direction's EOF passed on as a
/// half-close. A failed copy (the host's `Close`, the endpoint dying) shuts
/// both sockets so the other direction ends too instead of waiting on a
/// peer that's gone.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;

    fn dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devsbd-endpoint-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The host's end of a served stream, the server on its own thread.
    fn open(dial: impl Fn(&str) -> io::Result<UnixStream> + Send + 'static) -> UnixStream {
        let (host, theirs) = UnixStream::pair().unwrap();
        host.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        std::thread::spawn(move || serve(theirs, dial));
        host
    }

    fn answer(host: &mut UnixStream) -> Result<(), String> {
        endpoint::parse_answer(&endpoint::read_line(host).unwrap()).unwrap()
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
        host.write_all(&Request { socket: sock.to_str().unwrap().into() }.encode()).unwrap();
        assert_eq!(answer(&mut host), Ok(()));
        host.write_all(b"ping").unwrap();
        // Our EOF reaches the endpoint, which only answers after it.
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
        host.write_all(&Request { socket: sock.to_str().unwrap().into() }.encode()).unwrap();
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
}
