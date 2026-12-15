//! A blocking HTTP/1.1 server: [`serve`] accepts on a listener and runs a
//! [`Handler`] on a thread of its own per connection, at most
//! [`Limits::max_connections`] at once; one past it gets a 503 and is
//! closed. The head and the body each have a total deadline
//! ([`Limits::head_timeout`], [`Limits::body_timeout`], a 408 past it),
//! each read's timeout being what is left of it ([`Timed`]), so a client
//! dripping bytes can't pin a thread. A response, an event or a frame has
//! [`Limits::write_timeout`] in total to go out ([`write_within`]), else
//! the socket is shut, so a client that stops reading can't either.
//!
//! One request per connection: every answer says `Connection: close`
//! (event streams and WebSockets hold their connection anyway). Heads are
//! read by `broker::head::read_upgradable_head`, strict framing with a
//! WebSocket handshake allowed; a head it refuses is answered with the
//! refusal's status before the handler sees anything. A handler answers
//! with one [`Response`], an [`EventStream`] or `ws::accept`; a dropped
//! [`Conn`] closes unanswered. An [`EventStream`] can be shut from another
//! thread ([`EventStream::shutter`]: a revoked device's), and a peek tells
//! whether its client hung up ([`EventStream::hung_up`]). After an answer the server stops writing,
//! then reads what the client still sends, at most [`LINGER_BYTES`] for at
//! most [`LINGER`], before closing, so an unread body doesn't reset the
//! connection under the answer.

use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::broker::body::BodyReader;
use crate::broker::head::{self, Framing, Header};
use crate::broker::refusal;

pub type Handler = Arc<dyn Fn(Request, Conn) + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub max_connections: usize,
    pub head_timeout: Duration,
    pub body_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_connections: 256,
            head_timeout: Duration::from_secs(10),
            body_timeout: Duration::from_secs(30),
            write_timeout: Duration::from_secs(30),
        }
    }
}

const LINGER: Duration = Duration::from_secs(1);
const LINGER_BYTES: u64 = 8 * 1024;
const ACCEPT_RETRY: Duration = Duration::from_millis(50);

pub fn serve(listener: TcpListener, handler: Handler) {
    serve_with(listener, handler, Limits::default())
}

pub fn serve_with(listener: TcpListener, handler: Handler, limits: Limits) {
    let open = Arc::new(AtomicUsize::new(0));
    loop {
        let (stream, peer) = match listener.accept() {
            Ok(accepted) => accepted,
            Err(_) => {
                thread::sleep(ACCEPT_RETRY);
                continue;
            }
        };
        if open.load(Ordering::SeqCst) >= limits.max_connections {
            busy(&stream);
            continue;
        }
        open.fetch_add(1, Ordering::SeqCst);
        let slot = Slot(open.clone());
        let handler = handler.clone();
        let _ = thread::Builder::new().name("web-conn".into()).spawn(move || {
            let _slot = slot;
            connection(stream, peer, &handler, limits);
        });
    }
}

fn busy(mut stream: &TcpStream) {
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    if let Ok(bytes) = Response::text(503, "too many connections").encode() {
        let _ = stream.write(&bytes);
    }
    let _ = stream.shutdown(Shutdown::Write);
    let _ = io::copy(&mut stream.take(LINGER_BYTES), &mut io::sink());
}

struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(super) struct Timed {
    pub(super) stream: TcpStream,
    pub(super) deadline: Instant,
}

impl Timed {
    fn new(stream: TcpStream, within: Duration) -> Timed {
        Timed {
            stream,
            deadline: Instant::now() + within,
        }
    }
}

impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf).map_err(|e| match e.kind() {
            io::ErrorKind::WouldBlock => io::ErrorKind::TimedOut.into(),
            _ => e,
        })
    }
}

pub(super) fn write_within(mut stream: &TcpStream, mut bytes: &[u8], within: Duration) -> io::Result<()> {
    let deadline = Instant::now() + within;
    while !bytes.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            let _ = stream.shutdown(Shutdown::Both);
            return Err(io::Error::new(io::ErrorKind::TimedOut, "the client took too long to read"));
        }
        stream.set_write_timeout(Some(left))?;
        match stream.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn connection(stream: TcpStream, peer: SocketAddr, handler: &Handler, limits: Limits) {
    let _ = stream.set_nodelay(true);
    let mut reader = BufReader::new(Timed::new(stream, limits.head_timeout));
    let head = match head::read_upgradable_head(&mut reader) {
        Ok(Some(head)) => head,
        Ok(None) => return,
        Err(e) => {
            let refused = match refusal(&e) {
                Some(refused) => Response::text(refused.status(), &refused.to_string()),
                None if e.kind() == io::ErrorKind::TimedOut => timed_out("request head"),
                None => return,
            };
            let conn = Conn {
                reader,
                framing: Framing::Empty,
                expect_continue: false,
                body_timeout: limits.body_timeout,
                write_timeout: limits.write_timeout,
            };
            let _ = refused.send(conn);
            return;
        }
    };
    let (path, query) = match head.target.path().split_once('?') {
        Some((path, query)) => (path.to_string(), query.to_string()),
        None => (head.target.path().to_string(), String::new()),
    };
    let request = Request {
        method: head.method,
        path,
        query,
        headers: head.headers,
        peer,
        websocket: head.websocket,
    };
    let conn = Conn {
        reader,
        framing: head.framing,
        expect_continue: head.expect_continue,
        body_timeout: limits.body_timeout,
        write_timeout: limits.write_timeout,
    };
    handler(request, conn);
}

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: Vec<Header>,
    pub peer: SocketAddr,
    pub websocket: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        head::header(&self.headers, name).and_then(|v| std::str::from_utf8(v).ok())
    }

    pub fn param(&self, name: &str) -> Option<String> {
        self.query
            .split('&')
            .map(|pair| pair.split_once('=').unwrap_or((pair, "")))
            .find(|(key, _)| form_decode(key) == name)
            .map(|(_, value)| form_decode(value))
    }
}

fn form_decode(s: &str) -> String {
    let hex = |b: u8| (b as char).to_digit(16);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if let (Some(hi), Some(lo)) = (bytes.get(i + 1).and_then(|&b| hex(b)), bytes.get(i + 2).and_then(|&b| hex(b))) => {
                out.push((hi * 16 + lo) as u8);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Conn {
    reader: BufReader<Timed>,
    framing: Framing,
    expect_continue: bool,
    body_timeout: Duration,
    write_timeout: Duration,
}

impl Conn {
    pub fn read_body(&mut self, limit: usize) -> Result<Vec<u8>, Response> {
        if let Framing::Length(n) = self.framing
            && n > limit as u64
        {
            return Err(too_large(limit));
        }
        if std::mem::take(&mut self.expect_continue)
            && write_within(&self.reader.get_ref().stream, b"HTTP/1.1 100 Continue\r\n\r\n", self.write_timeout).is_err()
        {
            return Err(unreadable());
        }
        let framing = std::mem::replace(&mut self.framing, Framing::Empty);
        self.reader.get_mut().deadline = Instant::now() + self.body_timeout;
        let mut body = Vec::new();
        match BodyReader::new(&mut self.reader, framing).take(limit as u64 + 1).read_to_end(&mut body) {
            Ok(_) if body.len() > limit => Err(too_large(limit)),
            Ok(_) => Ok(body),
            Err(e) => Err(match refusal(&e) {
                Some(refused) => Response::text(refused.status(), &refused.to_string()),
                None if e.kind() == io::ErrorKind::TimedOut => timed_out("request body"),
                None => unreadable(),
            }),
        }
    }

    pub fn hung_up(&self) -> bool {
        peer_gone(&self.reader.get_ref().stream)
    }

    pub(super) fn into_reader(self) -> BufReader<Timed> {
        self.reader
    }

    pub(super) fn write_timeout(&self) -> Duration {
        self.write_timeout
    }
}

fn peer_gone(stream: &TcpStream) -> bool {
    if stream.set_nonblocking(true).is_err() {
        return true;
    }
    let gone = match stream.peek(&mut [0; 1]) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => !matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted),
    };
    stream.set_nonblocking(false).is_err() || gone
}

fn timed_out(what: &str) -> Response {
    Response::text(408, &format!("the {what} took too long"))
}

fn too_large(limit: usize) -> Response {
    Response::json(413, &serde_json::json!({ "error": format!("request body over {limit} bytes") }))
}

fn unreadable() -> Response {
    Response::text(400, "cannot read the request body")
}

#[derive(Debug, Clone)]
pub struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16) -> Self {
        Response {
            status,
            headers: vec![("Cache-Control".into(), "no-store".into())],
            body: Vec::new(),
        }
    }

    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Self {
        Response {
            body,
            ..Response::new(status).header("Content-Type", content_type)
        }
    }

    pub fn text(status: u16, body: &str) -> Self {
        Response::bytes(status, "text/plain; charset=utf-8", body.as_bytes().to_vec())
    }

    pub fn json(status: u16, value: &impl Serialize) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => Response::bytes(status, "application/json", body),
            Err(e) => Response::text(500, &format!("cannot encode the answer: {e}")),
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn cookie(mut self, value: &str) -> Self {
        self.headers.push(("Set-Cookie".into(), value.into()));
        self
    }

    pub fn send(self, conn: Conn) -> io::Result<()> {
        let bytes = self.encode()?;
        let stream = conn.reader.into_inner().stream;
        write_within(&stream, &bytes, conn.write_timeout)?;
        linger(stream);
        Ok(())
    }

    fn encode(&self) -> io::Result<Vec<u8>> {
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (name, value) in &self.headers {
            if !field_name(name) || !field_value(value) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("bad response header `{name}`")));
            }
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", self.body.len()));
        let mut out = head.into_bytes();
        out.extend_from_slice(&self.body);
        Ok(out)
    }
}

#[cfg(test)]
impl Response {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn body(&self) -> &[u8] {
        &self.body
    }

    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn field_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_graphic() && b != b':')
}

fn field_value(value: &str) -> bool {
    !value.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

fn linger(stream: TcpStream) {
    if stream.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let _ = io::copy(&mut Timed::new(stream, LINGER).take(LINGER_BYTES), &mut io::sink());
}

pub fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        417 => "Expectation Failed",
        421 => "Misdirected Request",
        426 => "Upgrade Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "",
    }
}

pub struct EventStream {
    stream: TcpStream,
    write_timeout: Duration,
}

impl EventStream {
    pub fn open(conn: Conn) -> io::Result<EventStream> {
        let mut events = EventStream {
            stream: conn.reader.into_inner().stream,
            write_timeout: conn.write_timeout,
        };
        events.write("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n")?;
        Ok(events)
    }

    pub fn event(&mut self, name: &str, data: &impl Serialize) -> io::Result<()> {
        let data = serde_json::to_string(data).map_err(io::Error::other)?;
        self.write(&format!("event: {}\ndata: {data}\n\n", one_line(name)?))
    }

    pub fn comment(&mut self, text: &str) -> io::Result<()> {
        self.write(&format!(": {}\n\n", one_line(text)?))
    }

    pub fn hung_up(&self) -> bool {
        peer_gone(&self.stream)
    }

    pub fn shutter(&self) -> io::Result<Shutter> {
        Ok(Shutter(self.stream.try_clone()?))
    }

    fn write(&mut self, chunk: &str) -> io::Result<()> {
        write_within(&self.stream, chunk.as_bytes(), self.write_timeout)
    }
}

pub struct Shutter(TcpStream);

impl Shutter {
    pub fn shut(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

fn one_line(s: &str) -> io::Result<&str> {
    if s.contains(['\r', '\n']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "an event field spans lines"));
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn start(limits: Limits, handler: impl Fn(Request, Conn) + Send + Sync + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, Arc::new(handler), limits));
        addr
    }

    fn try_exchange(addr: SocketAddr, raw: &[u8]) -> io::Result<String> {
        let mut stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(raw)?;
        let mut out = Vec::new();
        stream.read_to_end(&mut out)?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    fn exchange(addr: SocketAddr, raw: &[u8]) -> String {
        try_exchange(addr, raw).unwrap()
    }

    fn echo_body(_: Request, mut conn: Conn) {
        let _ = match conn.read_body(16) {
            Ok(body) => Response::bytes(200, "application/octet-stream", body).send(conn),
            Err(refused) => refused.send(conn),
        };
    }

    #[test]
    fn a_get_round_trips_its_request_and_a_json_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handler: Handler = Arc::new(|request, conn| {
            let seen = serde_json::json!({
                "method": request.method,
                "path": request.path,
                "query": request.query,
                "instance": request.param("instance"),
                "missing": request.param("nope"),
                "agent": request.header("USER-AGENT"),
                "loopback": request.peer.ip().is_loopback(),
                "websocket": request.websocket,
            });
            let _ = Response::json(200, &seen).cookie("a=1; HttpOnly").cookie("b=2").header("X-Extra", "x").send(conn);
        });
        thread::spawn(move || serve(listener, handler));
        let out = exchange(addr, b"GET /api/me?instance=my+app%2Fx&cols=80 HTTP/1.1\r\nHost: h\r\nuser-agent: tester\r\n\r\n");
        let (head, body) = out.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        for line in [
            "Content-Type: application/json",
            "Cache-Control: no-store",
            "Set-Cookie: a=1; HttpOnly",
            "Set-Cookie: b=2",
            "X-Extra: x",
            "Connection: close",
            &format!("Content-Length: {}", body.len()),
        ] {
            assert!(head.lines().any(|l| l == line), "{line} in {head}");
        }
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "method": "GET", "path": "/api/me", "query": "instance=my+app%2Fx&cols=80",
                "instance": "my app/x", "missing": null, "agent": "tester", "loopback": true, "websocket": false,
            })
        );
    }

    #[test]
    fn a_refused_head_gets_its_status_before_the_handler() {
        let addr = start(Limits::default(), |_, _| panic!("no handler for a refused head"));
        assert!(exchange(addr, b"GET / HTTP/1.1\nHost: h\r\n\r\n").starts_with("HTTP/1.1 400 Bad Request\r\n"));
        assert!(exchange(addr, b"GET / HTTP/2.0\r\n\r\n").starts_with("HTTP/1.1 505 "));
    }

    #[test]
    fn a_body_over_its_limit_is_413() {
        let addr = start(Limits::default(), echo_body);
        let out = exchange(addr, b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello");
        assert!(out.starts_with("HTTP/1.1 200 OK\r\n") && out.ends_with("\r\n\r\nhello"), "{out}");
        let out = exchange(addr, b"POST / HTTP/1.1\r\nContent-Length: 5\r\nExpect: 100-continue\r\n\r\nhello");
        assert!(out.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\n"), "{out}");

        let mut big = b"POST / HTTP/1.1\r\nContent-Length: 5000\r\n\r\n".to_vec();
        big.resize(big.len() + 5000, b'x');
        let out = exchange(addr, &big);
        assert!(out.starts_with("HTTP/1.1 413 Content Too Large\r\n"), "{out}");
        assert!(out.ends_with(r#"{"error":"request body over 16 bytes"}"#), "{out}");
        let out = exchange(addr, b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n11\r\n0123456789abcdefg\r\n0\r\n\r\n");
        assert!(out.starts_with("HTTP/1.1 413 "), "a chunked body is cut at the limit: {out}");
        let out = exchange(addr, b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n");
        assert!(out.starts_with("HTTP/1.1 400 "), "{out}");
    }

    fn drip(addr: SocketAddr, first: &[u8], bytes: &'static [u8]) -> (String, Duration) {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        stream.write_all(first).unwrap();
        let mut sender = stream.try_clone().unwrap();
        thread::spawn(move || {
            for b in bytes {
                thread::sleep(Duration::from_millis(300));
                if sender.write_all(&[*b]).is_err() {
                    return;
                }
            }
        });
        let started = Instant::now();
        let mut out = Vec::new();
        let mut answered = None;
        let mut buf = [0u8; 1024];
        while let Ok(n @ 1..) = stream.read(&mut buf) {
            answered.get_or_insert_with(|| started.elapsed());
            out.extend_from_slice(&buf[..n]);
        }
        (String::from_utf8_lossy(&out).into_owned(), answered.expect("an answer"))
    }

    fn assert_cut_off((out, after): (String, Duration)) {
        assert!(out.starts_with("HTTP/1.1 408 Request Timeout\r\n"), "{out}");
        assert!(after >= Duration::from_millis(900) && after < Duration::from_millis(2000), "{after:?}");
    }

    #[test]
    fn a_head_or_a_body_dripping_in_is_cut_off_at_its_total_deadline() {
        let limits = Limits {
            head_timeout: Duration::from_secs(1),
            body_timeout: Duration::from_secs(1),
            ..Limits::default()
        };
        let addr = start(limits, echo_body);
        assert_cut_off(drip(addr, b"", b"GET / HTTP/1.1\r\nHost: h\r\n\r\n"));
        assert_cut_off(drip(addr, b"POST / HTTP/1.1\r\nContent-Length: 10\r\n\r\n", b"0123456789"));
        let (out, _) = drip(addr, b"GET / HTTP/1.1\r\nHost: h", b"");
        assert!(out.starts_with("HTTP/1.1 408 "), "a stalled head too: {out}");
    }

    fn lingering(client: impl FnOnce(TcpStream) + Send + 'static) -> Duration {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        thread::spawn(move || client(stream));
        let started = Instant::now();
        linger(server);
        started.elapsed()
    }

    #[test]
    fn the_drain_after_an_answer_has_a_total_deadline_and_a_byte_cap() {
        let dripping = lingering(|mut stream| {
            for _ in 0..100 {
                thread::sleep(Duration::from_millis(50));
                if stream.write_all(b"x").is_err() {
                    return;
                }
            }
        });
        assert!(dripping >= Duration::from_millis(900) && dripping < Duration::from_millis(1500), "{dripping:?}");
        let flooding = lingering(|mut stream| {
            let _ = stream.write_all(&[0; 100 * 1024]);
            thread::sleep(Duration::from_secs(3));
        });
        assert!(flooding < Duration::from_millis(500), "{flooding:?}");
    }

    #[test]
    fn connections_past_the_cap_get_503() {
        let limits = Limits {
            max_connections: 1,
            ..Limits::default()
        };
        let addr = start(limits, |_, conn| {
            let _ = Response::text(200, "ok").send(conn);
        });
        let holder = TcpStream::connect(addr).unwrap();
        let out = exchange(addr, b"");
        assert!(out.starts_with("HTTP/1.1 503 Service Unavailable\r\n"), "{out}");
        drop(holder);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = try_exchange(addr, b"GET / HTTP/1.1\r\n\r\n");
            if out.as_ref().is_ok_and(|out| out.starts_with("HTTP/1.1 200 ")) {
                break;
            }
            assert!(Instant::now() < deadline, "the slot never freed: {out:?}");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn events_arrive_and_a_gone_client_is_an_error() {
        let (tx, rx) = mpsc::channel();
        let addr = start(Limits::default(), move |_, conn| {
            let mut events = EventStream::open(conn).unwrap();
            events.event("state", &serde_json::json!({ "n": 1 })).unwrap();
            assert!(events.event("two\nlines", &1).is_err());
            let deadline = Instant::now() + Duration::from_secs(5);
            let gone = loop {
                if let Err(e) = events.comment("ping") {
                    break Some(e.kind());
                }
                if Instant::now() > deadline {
                    break None;
                }
                thread::sleep(Duration::from_millis(10));
            };
            tx.send(gone).unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(b"GET /api/events HTTP/1.1\r\n\r\n").unwrap();
        let mut seen = Vec::new();
        while !String::from_utf8_lossy(&seen).contains("data: {\"n\":1}\n\n") {
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "closed early");
            seen.extend_from_slice(&buf[..n]);
        }
        let seen = String::from_utf8_lossy(&seen);
        assert!(seen.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"), "{seen}");
        assert!(seen.contains("\r\n\r\nevent: state\ndata: {\"n\":1}\n\n"), "{seen}");
        assert!(!seen.contains("Content-Length"), "{seen}");
        drop(stream);
        let gone = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(gone.is_some(), "writing to a closed client never failed");
    }

    #[test]
    fn a_stream_shut_from_another_thread_ends_for_both_sides_and_a_hang_up_is_seen() {
        let (tx, rx) = mpsc::channel();
        let addr = start(Limits::default(), move |_, conn| {
            let mut events = EventStream::open(conn).unwrap();
            assert!(!events.hung_up());
            let shutter = events.shutter().unwrap();
            thread::spawn(move || shutter.shut()).join().unwrap();
            tx.send(events.comment("ping").is_err()).unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(b"GET /api/events HTTP/1.1\r\n\r\n").unwrap();
        let mut seen = Vec::new();
        stream.read_to_end(&mut seen).unwrap();
        assert!(!String::from_utf8_lossy(&seen).contains("ping"));
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), "a write after the shut failed");

        let (tx, rx) = mpsc::channel();
        let addr = start(Limits::default(), move |_, conn| {
            let events = EventStream::open(conn).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !events.hung_up() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            tx.send(events.hung_up()).unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(b"GET /api/events HTTP/1.1\r\n\r\n").unwrap();
        thread::sleep(Duration::from_millis(50));
        drop(stream);
        assert!(rx.recv_timeout(Duration::from_secs(10)).unwrap());
    }

    #[test]
    fn a_header_that_would_split_the_head_is_refused() {
        let e = Response::text(200, "x").header("X", "a\r\nInjected: 1").encode().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(Response::new(200).header("X: y", "v").encode().is_err());
    }

    #[test]
    fn a_client_that_stops_reading_is_cut_off_at_the_write_deadline() {
        let (tx, rx) = mpsc::channel();
        let limits = Limits {
            write_timeout: Duration::from_millis(300),
            ..Limits::default()
        };
        let addr = start(limits, move |_, conn| {
            let started = Instant::now();
            let sent = Response::bytes(200, "application/octet-stream", vec![0; 64 * 1024 * 1024]).send(conn);
            tx.send((sent.map_err(|e| e.kind()), started.elapsed())).unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.write_all(b"GET /big HTTP/1.1\r\n\r\n").unwrap();
        let (sent, after) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(sent, Err(io::ErrorKind::TimedOut));
        assert!(after < Duration::from_millis(1500), "{after:?}");
        drop(stream);
    }
}
