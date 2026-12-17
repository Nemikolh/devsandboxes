//! A connection switched to WebSocket (RFC 6455), server side, with no
//! extensions or subprotocols (docs/architecture/web/server.md,
//! *WebSocket*): [`accept`] checks the handshake and answers 101, then a
//! [`Reader`] yields whole messages on one thread while [`Writer`]s
//! (cloneable, one mutex over the socket) send from any other. It checks
//! nothing about who is asking: the caller checks `Host`, `Origin` and the
//! device before calling [`accept`].
//!
//! The reader enforces the protocol, closing with its code and ending in an
//! error on a violation, then shuts the connection so a [`Writer`] still
//! held elsewhere can't keep it open. Each frame sent has the connection's
//! write deadline in total, so a peer that stops reading can't hold the
//! writer's lock, and with it the reader's checks, for longer. Every time
//! limit is in [`Timeouts`], and none needs a thread of its own.

use std::io::{self, BufRead, BufReader, Read};
use std::net::Shutdown;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sha1::{Digest, Sha1};

use super::http::{Conn, Request, Response, Stream, Timed, write_within};
use crate::broker::redact::{base64, base64_decode};

pub const MAX_MESSAGE: usize = 1024 * 1024;
const MAX_REASON: usize = 123;
const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

pub const NORMAL: u16 = 1000;
pub const PROTOCOL_ERROR: u16 = 1002;
pub const INVALID_DATA: u16 = 1007;
pub const POLICY: u16 = 1008;
pub const TOO_BIG: u16 = 1009;
pub const INTERNAL: u16 = 1011;

const CONTINUATION: u8 = 0x0;
const TEXT: u8 = 0x1;
const BINARY: u8 = 0x2;
const CLOSE: u8 = 0x8;
const PING: u8 = 0x9;
const PONG: u8 = 0xa;

#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub ping: Duration,
    pub idle: Duration,
    pub frame: Duration,
    pub close: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            ping: Duration::from_secs(30),
            idle: Duration::from_secs(90),
            frame: Duration::from_secs(30),
            close: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Text(String),
    Binary(Vec<u8>),
}

pub fn accept(request: &Request, conn: Conn) -> io::Result<WebSocket> {
    accept_with(request, conn, Timeouts::default())
}

pub fn accept_with(request: &Request, conn: Conn, timeouts: Timeouts) -> io::Result<WebSocket> {
    if !request.websocket {
        Response::text(400, "expected a WebSocket handshake").send(conn)?;
        return Err(refused("not a WebSocket handshake"));
    }
    if request.header("sec-websocket-version").map(str::trim) != Some("13") {
        Response::text(426, "WebSocket version 13 only")
            .header("Sec-WebSocket-Version", "13")
            .send(conn)?;
        return Err(refused("a WebSocket version other than 13"));
    }
    let key = request.header("sec-websocket-key").map(str::trim).unwrap_or_default();
    if base64_decode(key.as_bytes()).is_none_or(|nonce| nonce.len() != 16) {
        Response::text(400, "Sec-WebSocket-Key is not a base64 16-byte nonce").send(conn)?;
        return Err(refused("a malformed Sec-WebSocket-Key"));
    }
    let write_timeout = conn.write_timeout();
    let reader = conn.into_reader();
    let stream = &reader.get_ref().stream;
    write_within(
        stream,
        format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
            accept_key(key)
        )
        .as_bytes(),
        write_timeout,
    )?;
    let writer = Writer {
        half: Arc::new(Mutex::new(WriteHalf {
            stream: stream.try_clone()?,
            closed_at: None,
            write_timeout,
        })),
    };
    let now = Instant::now();
    Ok(WebSocket {
        reader: Reader {
            conn: reader,
            writer: writer.clone(),
            partial: None,
            timeouts,
            heard: now,
            next_ping: now + timeouts.ping,
        },
        writer,
    })
}

fn refused(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why)
}

pub fn accept_key(key: &str) -> String {
    String::from_utf8_lossy(&base64(&Sha1::digest(format!("{key}{GUID}")))).into_owned()
}

pub struct WebSocket {
    reader: Reader,
    writer: Writer,
}

impl WebSocket {
    pub fn split(self) -> (Reader, Writer) {
        (self.reader, self.writer)
    }
}

#[cfg(test)]
impl WebSocket {
    pub fn recv(&mut self) -> io::Result<Option<Message>> {
        self.reader.recv()
    }

    pub fn send_text(&self, text: &str) -> io::Result<()> {
        self.writer.send_text(text)
    }

    pub fn close(&self, code: u16, reason: &str) -> io::Result<()> {
        self.writer.close(code, reason)
    }
}

pub struct Reader {
    conn: BufReader<Timed>,
    writer: Writer,
    partial: Option<(u8, Vec<u8>)>,
    timeouts: Timeouts,
    heard: Instant,
    next_ping: Instant,
}

struct Frame {
    fin: bool,
    opcode: u8,
    payload: Vec<u8>,
}

enum Fail {
    Io(io::Error),
    Close(u16, &'static str),
}

impl From<io::Error> for Fail {
    fn from(e: io::Error) -> Fail {
        Fail::Io(e)
    }
}

impl Reader {
    pub fn recv(&mut self) -> io::Result<Option<Message>> {
        match self.next() {
            Ok(message) => Ok(message),
            Err(Fail::Io(e)) => Err(e),
            Err(Fail::Close(code, why)) => {
                let _ = self.writer.close(code, why);
                let _ = self.conn.get_ref().stream.shutdown(Shutdown::Both);
                Err(io::Error::new(io::ErrorKind::InvalidData, format!("websocket: {why}")))
            }
        }
    }

    fn next(&mut self) -> Result<Option<Message>, Fail> {
        loop {
            if !self.wait()? {
                return Ok(None);
            }
            self.conn.get_mut().deadline = Instant::now() + self.timeouts.frame;
            let frame = self.frame().map_err(|fail| match fail {
                Fail::Io(e) if e.kind() == io::ErrorKind::TimedOut => Fail::Close(POLICY, "a frame took too long"),
                fail => fail,
            })?;
            self.heard = Instant::now();
            match frame.opcode {
                PING => {
                    let _ = self.writer.send(PONG, &frame.payload);
                }
                PONG => {}
                CLOSE => {
                    self.peer_closed(&frame.payload)?;
                    return Ok(None);
                }
                _ => {
                    if let Some(message) = self.data(frame)? {
                        return Ok(Some(message));
                    }
                }
            }
        }
    }

    fn wait(&mut self) -> Result<bool, Fail> {
        loop {
            let now = Instant::now();
            if let Some(closed) = self.writer.closed_at()
                && now >= closed + self.timeouts.close
            {
                let _ = self.conn.get_ref().stream.shutdown(Shutdown::Both);
                return Err(Fail::Io(io::Error::new(io::ErrorKind::TimedOut, "the peer never answered the close")));
            }
            if now >= self.heard + self.timeouts.idle {
                return Err(Fail::Close(POLICY, "no answer to pings"));
            }
            if now >= self.next_ping {
                let _ = self.writer.send(PING, b"");
                self.next_ping = now + self.timeouts.ping;
            }
            let wake = self.next_ping.min(self.heard + self.timeouts.idle).min(now + self.timeouts.close);
            self.conn.get_mut().deadline = wake;
            match self.conn.fill_buf() {
                Ok(buf) => return Ok(!buf.is_empty()),
                Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn frame(&mut self) -> Result<Frame, Fail> {
        let mut head = [0u8; 2];
        self.conn.read_exact(&mut head)?;
        let fin = head[0] & 0x80 != 0;
        let opcode = head[0] & 0x0f;
        if head[0] & 0x70 != 0 {
            return Err(Fail::Close(PROTOCOL_ERROR, "reserved bits set"));
        }
        if !matches!(opcode, CONTINUATION | TEXT | BINARY | CLOSE | PING | PONG) {
            return Err(Fail::Close(PROTOCOL_ERROR, "an unknown opcode"));
        }
        if head[1] & 0x80 == 0 {
            return Err(Fail::Close(PROTOCOL_ERROR, "an unmasked client frame"));
        }
        let len = match head[1] & 0x7f {
            126 => {
                let mut n = [0u8; 2];
                self.conn.read_exact(&mut n)?;
                u64::from(u16::from_be_bytes(n))
            }
            127 => {
                let mut n = [0u8; 8];
                self.conn.read_exact(&mut n)?;
                u64::from_be_bytes(n)
            }
            n => u64::from(n),
        };
        if opcode >= CLOSE && (!fin || len > 125) {
            return Err(Fail::Close(PROTOCOL_ERROR, "a fragmented or long control frame"));
        }
        let partial = self.partial.as_ref().map_or(0, |(_, buf)| buf.len());
        if opcode < CLOSE && len > (MAX_MESSAGE - partial) as u64 {
            return Err(Fail::Close(TOO_BIG, "a message over 1 MiB"));
        }
        let mut mask = [0u8; 4];
        self.conn.read_exact(&mut mask)?;
        let mut payload = vec![0u8; len as usize];
        self.conn.read_exact(&mut payload)?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        Ok(Frame { fin, opcode, payload })
    }

    fn data(&mut self, frame: Frame) -> Result<Option<Message>, Fail> {
        let (opcode, payload) = match (frame.opcode, self.partial.take()) {
            (CONTINUATION, Some((opcode, mut buf))) => {
                buf.extend_from_slice(&frame.payload);
                (opcode, buf)
            }
            (CONTINUATION, None) => return Err(Fail::Close(PROTOCOL_ERROR, "a continuation with no message started")),
            (_, Some(_)) => return Err(Fail::Close(PROTOCOL_ERROR, "a new message inside a fragmented one")),
            (opcode, None) => (opcode, frame.payload),
        };
        if !frame.fin {
            self.partial = Some((opcode, payload));
            return Ok(None);
        }
        if opcode == TEXT {
            return String::from_utf8(payload)
                .map(|text| Some(Message::Text(text)))
                .map_err(|_| Fail::Close(INVALID_DATA, "a text message that is not UTF-8"));
        }
        Ok(Some(Message::Binary(payload)))
    }

    fn peer_closed(&mut self, payload: &[u8]) -> Result<(), Fail> {
        let code = match payload {
            [] => NORMAL,
            [_] => return Err(Fail::Close(PROTOCOL_ERROR, "a close frame with a 1-byte payload")),
            [hi, lo, reason @ ..] => {
                let code = u16::from_be_bytes([*hi, *lo]);
                if !matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999) {
                    return Err(Fail::Close(PROTOCOL_ERROR, "an invalid close code"));
                }
                if std::str::from_utf8(reason).is_err() {
                    return Err(Fail::Close(INVALID_DATA, "a close reason that is not UTF-8"));
                }
                code
            }
        };
        let _ = self.writer.close(code, "");
        let _ = self.conn.get_ref().stream.shutdown(Shutdown::Both);
        Ok(())
    }
}

#[derive(Clone)]
pub struct Writer {
    half: Arc<Mutex<WriteHalf>>,
}

struct WriteHalf {
    stream: Stream,
    closed_at: Option<Instant>,
    write_timeout: Duration,
}

impl Writer {
    pub fn send_text(&self, text: &str) -> io::Result<()> {
        self.send(TEXT, text.as_bytes())
    }

    #[cfg(test)]
    pub fn send_binary(&self, data: &[u8]) -> io::Result<()> {
        self.send(BINARY, data)
    }

    pub fn close(&self, code: u16, reason: &str) -> io::Result<()> {
        let mut half = self.lock();
        if half.closed_at.is_some() {
            return Ok(());
        }
        half.closed_at = Some(Instant::now());
        let mut end = reason.len().min(MAX_REASON);
        while !reason.is_char_boundary(end) {
            end -= 1;
        }
        let mut payload = code.to_be_bytes().to_vec();
        payload.extend_from_slice(&reason.as_bytes()[..end]);
        write_within(&half.stream, &encode(CLOSE, &payload), half.write_timeout)
    }

    fn send(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let half = self.lock();
        if half.closed_at.is_some() {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the websocket is closed"));
        }
        write_within(&half.stream, &encode(opcode, payload), half.write_timeout)
    }

    pub fn is_closed(&self) -> bool {
        self.closed_at().is_some()
    }

    fn closed_at(&self) -> Option<Instant> {
        self.lock().closed_at
    }

    fn lock(&self) -> MutexGuard<'_, WriteHalf> {
        self.half.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn encode(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 10);
    out.push(0x80 | opcode);
    match payload.len() {
        n if n < 126 => out.push(n as u8),
        n if n <= 0xffff => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web_server::http::tests::start_tailnet;
    use crate::web_server::http::{Limits, serve_with};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::unix::net::UnixStream;
    use std::io::Write;
    use std::sync::mpsc;
    use std::thread;

    const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
    const QUICK: Timeouts = Timeouts {
        ping: Duration::from_millis(200),
        idle: Duration::from_millis(600),
        frame: Duration::from_millis(300),
        close: Duration::from_millis(300),
    };

    fn start(handler: impl Fn(Request, Conn) + Send + Sync + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, Arc::new(handler), Limits::default()));
        addr
    }

    fn echo(request: Request, conn: Conn) {
        echo_within(Timeouts::default())(request, conn)
    }

    fn echo_within(timeouts: Timeouts) -> impl Fn(Request, Conn) + Send + Sync + 'static {
        move |request, conn| {
            let Ok(mut ws) = accept_with(&request, conn, timeouts) else { return };
            while let Ok(Some(message)) = ws.recv() {
                let _ = match message {
                    Message::Text(text) => ws.send_text(&text),
                    Message::Binary(data) => ws.writer.send_binary(&data),
                };
            }
        }
    }

    #[test]
    fn a_silent_peer_is_pinged_then_closed_once_idle() {
        let mut conn = handshake(start(echo_within(QUICK)));
        let started = Instant::now();
        let mut pings = 0;
        let code = loop {
            match read(&mut conn) {
                (PING, _) => pings += 1,
                (CLOSE, payload) => break u16::from_be_bytes([payload[0], payload[1]]),
                other => panic!("{other:?}"),
            }
        };
        let after = started.elapsed();
        assert_eq!(code, POLICY);
        assert!(pings >= 2, "{pings}");
        assert!(after >= Duration::from_millis(550) && after < Duration::from_millis(1500), "{after:?}");
    }

    #[test]
    fn answering_pings_keeps_a_quiet_peer_open() {
        let mut conn = handshake(start(echo_within(QUICK)));
        for _ in 0..6 {
            let (opcode, payload) = read(&mut conn);
            assert_eq!(opcode, PING, "open past the idle limit");
            send(&conn, true, PONG, &payload);
        }
        send(&conn, true, TEXT, b"still here");
        loop {
            match read(&mut conn) {
                (PING, _) => {}
                frame => break assert_eq!(frame, (TEXT, b"still here".to_vec())),
            }
        }
    }

    fn start_limited(limits: Limits, handler: impl Fn(Request, Conn) + Send + Sync + 'static) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || serve_with(listener, Arc::new(handler), limits));
        addr
    }

    #[test]
    fn a_close_from_recv_shuts_the_socket_while_a_writer_lives() {
        let (tx, rx) = mpsc::channel();
        let addr = start(move |request, conn| {
            let (mut reader, writer) = accept_with(&request, conn, QUICK).unwrap().split();
            tx.send(reader.recv().is_err()).unwrap();
            thread::sleep(Duration::from_secs(3));
            drop(writer);
        });
        let mut conn = handshake(addr);
        conn.get_ref().write_all(&[0x80 | TEXT, 0x80 | 5, 1, 2]).unwrap();
        let started = Instant::now();
        assert_eq!(read_close(&mut conn).0, POLICY);
        assert!(closed_by_server(conn));
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(rx.recv_timeout(Duration::from_secs(5)).unwrap());
    }

    #[test]
    fn a_peer_that_stops_reading_fails_a_send_at_the_write_deadline() {
        let (tx, rx) = mpsc::channel();
        let limits = Limits {
            write_timeout: Duration::from_millis(300),
            ..Limits::default()
        };
        let addr = start_limited(limits, move |request, conn| {
            let ws = accept(&request, conn).unwrap();
            let frame = vec![0; MAX_MESSAGE];
            let failed = loop {
                let started = Instant::now();
                if let Err(e) = ws.writer.send_binary(&frame) {
                    break (e.kind(), started.elapsed());
                }
            };
            tx.send(failed).unwrap();
        });
        let conn = handshake(addr);
        let (kind, after) = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(kind, io::ErrorKind::TimedOut);
        assert!(after < Duration::from_millis(1000), "{after:?}");
        drop(conn);
    }

    #[test]
    fn a_frame_stalled_halfway_is_closed() {
        let mut conn = handshake(start(echo_within(QUICK)));
        conn.get_ref().write_all(&[0x80 | TEXT, 0x80 | 5, 1, 2]).unwrap();
        let started = Instant::now();
        assert_eq!(read_close(&mut conn), (POLICY, "a frame took too long".into()));
        assert!(started.elapsed() < Duration::from_millis(1000), "{:?}", started.elapsed());
    }

    #[test]
    fn a_close_the_peer_never_answers_shuts_the_socket_within_two_waits() {
        let (tx, rx) = mpsc::channel();
        let addr = start(move |request, conn| {
            let mut ws = accept_with(&request, conn, QUICK).unwrap();
            ws.close(NORMAL, "bye").unwrap();
            tx.send(ws.recv().map_err(|e| e.kind())).unwrap();
        });
        let mut conn = handshake(addr);
        let started = Instant::now();
        assert_eq!(read_close(&mut conn), (NORMAL, "bye".into()));
        assert!(closed_by_server(conn));
        assert!(started.elapsed() < 2 * QUICK.close + Duration::from_millis(300), "{:?}", started.elapsed());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Err(io::ErrorKind::TimedOut));
    }

    fn handshake_raw(addr: SocketAddr, headers: &str) -> (BufReader<TcpStream>, String) {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        (&stream)
            .write_all(format!("GET /api/terminal HTTP/1.1\r\nHost: h\r\n{headers}\r\n").as_bytes())
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(reader.read_line(&mut head).unwrap() > 0, "closed inside the head: {head}");
        }
        (reader, head)
    }

    fn handshake(addr: SocketAddr) -> BufReader<TcpStream> {
        let headers = format!("Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {RFC_KEY}\r\nSec-WebSocket-Version: 13\r\n");
        let (reader, head) = handshake_raw(addr, &headers);
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"), "{head}");
        reader
    }

    fn send(conn: &BufReader<TcpStream>, fin: bool, opcode: u8, payload: &[u8]) {
        let mut frame = encode(opcode, payload);
        let at = frame.len() - payload.len();
        frame[0] = if fin { 0x80 | opcode } else { opcode };
        frame[1] |= 0x80;
        let mask = [0x12, 0x34, 0x56, 0x78];
        let masked: Vec<u8> = payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]).collect();
        frame.truncate(at);
        frame.extend_from_slice(&mask);
        frame.extend_from_slice(&masked);
        conn.get_ref().write_all(&frame).unwrap();
    }

    fn read(conn: &mut BufReader<TcpStream>) -> (u8, Vec<u8>) {
        let mut head = [0u8; 2];
        conn.read_exact(&mut head).unwrap();
        assert_eq!(head[0] & 0x80, 0x80, "the server sends whole frames");
        assert_eq!(head[1] & 0x80, 0, "the server never masks");
        let len = match head[1] & 0x7f {
            126 => {
                let mut n = [0u8; 2];
                conn.read_exact(&mut n).unwrap();
                usize::from(u16::from_be_bytes(n))
            }
            127 => {
                let mut n = [0u8; 8];
                conn.read_exact(&mut n).unwrap();
                u64::from_be_bytes(n) as usize
            }
            n => usize::from(n),
        };
        let mut payload = vec![0u8; len];
        conn.read_exact(&mut payload).unwrap();
        (head[0] & 0x0f, payload)
    }

    fn read_close(conn: &mut BufReader<TcpStream>) -> (u16, String) {
        let (opcode, payload) = read(conn);
        assert_eq!(opcode, CLOSE);
        (u16::from_be_bytes([payload[0], payload[1]]), String::from_utf8(payload[2..].to_vec()).unwrap())
    }

    fn closed_by_server(mut conn: BufReader<TcpStream>) -> bool {
        let mut rest = Vec::new();
        conn.read_to_end(&mut rest).is_ok() && rest.is_empty()
    }

    #[test]
    fn the_handshake_answers_the_rfc_example() {
        assert_eq!(accept_key(RFC_KEY), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
        let addr = start(echo);
        let headers = format!("Upgrade: websocket\r\nConnection: keep-alive, Upgrade\r\nSec-WebSocket-Key: {RFC_KEY}\r\nSec-WebSocket-Version: 13\r\n");
        let (_conn, head) = handshake_raw(addr, &headers);
        assert_eq!(
            head,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n"
        );
    }

    #[test]
    fn a_bad_handshake_is_refused() {
        let addr = start(echo);
        let handshake = |version: &str, key: &str| {
            format!("Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: {version}\r\n")
        };
        let (_, head) = handshake_raw(addr, &handshake("8", RFC_KEY));
        assert!(head.starts_with("HTTP/1.1 426 ") && head.contains("\r\nSec-WebSocket-Version: 13\r\n"), "{head}");
        let (_, head) = handshake_raw(addr, &handshake("13", "a2V5"));
        assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
        let (_, head) = handshake_raw(addr, "");
        assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    }

    #[test]
    fn masked_messages_echo_at_every_length_encoding() {
        let mut conn = handshake(start(echo));
        send(&conn, true, TEXT, "héllo".as_bytes());
        assert_eq!(read(&mut conn), (TEXT, "héllo".as_bytes().to_vec()));
        for len in [125, 126, 65535, 70000] {
            let data: Vec<u8> = (0..len).map(|i| i as u8).collect();
            send(&conn, true, BINARY, &data);
            assert_eq!(read(&mut conn), (BINARY, data), "{len}");
        }
    }

    #[test]
    fn fragments_reassemble_around_a_ping() {
        let mut conn = handshake(start(echo));
        send(&conn, false, TEXT, b"hel");
        send(&conn, true, PING, b"are you there");
        send(&conn, false, CONTINUATION, b"l");
        send(&conn, true, CONTINUATION, b"o");
        assert_eq!(read(&mut conn), (PONG, b"are you there".to_vec()));
        assert_eq!(read(&mut conn), (TEXT, b"hello".to_vec()));
    }

    #[test]
    fn violations_close_with_their_code() {
        let addr = start(echo);
        let mut unmasked = handshake(addr);
        unmasked.get_ref().write_all(&encode(TEXT, b"hi")).unwrap();
        assert_eq!(read_close(&mut unmasked), (PROTOCOL_ERROR, "an unmasked client frame".into()));

        let mut oversize = handshake(addr);
        let mut head = vec![0x80 | BINARY, 0x80 | 127];
        head.extend_from_slice(&(MAX_MESSAGE as u64 + 1).to_be_bytes());
        oversize.get_ref().write_all(&head).unwrap();
        assert_eq!(read_close(&mut oversize).0, TOO_BIG);

        let mut summed = handshake(addr);
        send(&summed, false, BINARY, &vec![0; MAX_MESSAGE]);
        send(&summed, true, CONTINUATION, b"x");
        assert_eq!(read_close(&mut summed).0, TOO_BIG);

        let mut not_utf8 = handshake(addr);
        send(&not_utf8, true, TEXT, &[0xff, 0xfe]);
        assert_eq!(read_close(&mut not_utf8).0, INVALID_DATA);

        for (fin, opcode, payload) in [
            (true, CONTINUATION, &b"x"[..]),
            (false, PING, b""),
            (true, PING, &[0; 126]),
            (true, 0x3, b""),
            (true, CLOSE, &[0x03]),
            (true, CLOSE, &1005u16.to_be_bytes()),
        ] {
            let mut conn = handshake(addr);
            send(&conn, fin, opcode, payload);
            assert_eq!(read_close(&mut conn).0, PROTOCOL_ERROR, "{fin} {opcode} {payload:?}");
        }
        let mut interleaved = handshake(addr);
        send(&interleaved, false, TEXT, b"a");
        send(&interleaved, true, TEXT, b"b");
        assert_eq!(read_close(&mut interleaved).0, PROTOCOL_ERROR);
    }

    #[test]
    fn a_client_close_is_echoed_and_ends_the_reader() {
        let (tx, rx) = mpsc::channel();
        let addr = start(move |request, conn| {
            let mut ws = accept(&request, conn).unwrap();
            tx.send(ws.recv().map_err(|e| e.to_string())).unwrap();
        });
        let mut conn = handshake(addr);
        let mut payload = 4001u16.to_be_bytes().to_vec();
        payload.extend_from_slice(b"bye");
        send(&conn, true, CLOSE, &payload);
        assert_eq!(read_close(&mut conn), (4001, String::new()));
        assert!(closed_by_server(conn));
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(None));
    }

    #[test]
    fn a_server_close_truncates_its_reason_and_waits_for_the_peer() {
        let (tx, rx) = mpsc::channel();
        let addr = start(move |request, conn| {
            let mut ws = accept(&request, conn).unwrap();
            ws.close(NORMAL, &format!("exit 0 {}", "é".repeat(100))).unwrap();
            assert_eq!(ws.send_text("late").unwrap_err().kind(), io::ErrorKind::BrokenPipe);
            tx.send(ws.recv().map_err(|e| e.to_string())).unwrap();
        });
        let mut conn = handshake(addr);
        let (code, reason) = read_close(&mut conn);
        assert_eq!(code, NORMAL);
        assert!(reason.starts_with("exit 0 é") && reason.len() <= MAX_REASON && reason.len() >= MAX_REASON - 1, "{reason}");
        send(&conn, true, CLOSE, &NORMAL.to_be_bytes());
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), Ok(None));
        assert!(closed_by_server(conn));
    }

    #[test]
    fn a_tailnet_connection_upgrades_and_echoes() {
        let socket = start_tailnet(Limits::default(), |_| true, echo);
        let stream = UnixStream::connect(&socket.0).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let handshake = format!(
            "devsbts1 100.64.0.1 n l\nGET /api/terminal HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {RFC_KEY}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        (&stream).write_all(handshake.as_bytes()).unwrap();
        let mut conn = BufReader::new(stream);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(conn.read_line(&mut head).unwrap() > 0, "closed inside the head: {head}");
        }
        assert!(head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"), "{head}");
        let mask = [1, 2, 3, 4];
        let mut frame = vec![0x80 | TEXT, 0x80 | 2];
        frame.extend_from_slice(&mask);
        frame.extend(b"hi".iter().zip(mask).map(|(b, m)| b ^ m));
        conn.get_ref().write_all(&frame).unwrap();
        let mut echoed = [0u8; 4];
        conn.read_exact(&mut echoed).unwrap();
        assert_eq!(echoed, [0x80 | TEXT, 2, b'h', b'i']);
    }

    #[test]
    fn one_thread_reads_while_another_writes() {
        const N: usize = 200;
        let (tx, rx) = mpsc::channel();
        let addr = start(move |request, conn| {
            let (mut reader, writer) = accept(&request, conn).unwrap().split();
            let pump = thread::spawn(move || {
                for i in 0..N {
                    writer.send_text(&format!("out {i}")).unwrap();
                }
            });
            let mut got = Vec::new();
            while let Ok(Some(Message::Text(text))) = reader.recv() {
                got.push(text);
            }
            pump.join().unwrap();
            tx.send(got).unwrap();
        });
        let mut conn = handshake(addr);
        let sender = conn.get_ref().try_clone().unwrap();
        let typing = thread::spawn(move || {
            let sender = BufReader::new(sender);
            for i in 0..N {
                send(&sender, true, TEXT, format!("in {i}").as_bytes());
            }
        });
        for i in 0..N {
            assert_eq!(read(&mut conn), (TEXT, format!("out {i}").into_bytes()));
        }
        typing.join().unwrap();
        send(&conn, true, CLOSE, &NORMAL.to_be_bytes());
        let got = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(got, (0..N).map(|i| format!("in {i}")).collect::<Vec<_>>());
    }
}
