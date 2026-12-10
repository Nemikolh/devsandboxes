//! A placed instance's calls that need its credential or its logins
//! (docs/architecture/credentials/broker.md, *Placed instances*): its
//! worker's broker sends every request to a claim's auth upstream but its
//! `pass` probes, under a `granted` claim every call carrying its
//! phantom (`policy::Action::Relay`), and every request on its LFS
//! listener, to the member that placed it ([`Relay`] to a [`To`], over
//! `CRED`'s `call` or `lfs`), which serves it as its own instance's
//! against records built from its placements ([`Placement`]), so the
//! credential, the fences, the asks, the LFS handles and a brokered
//! login's flow and store all live there.
//!
//! The relayed request is the head as the worker read it ([`head`]), with
//! its framing (`Content-Length`, or `Transfer-Encoding: chunked` for a
//! body [`send_body`] streams chunked again), its `Expect: 100-continue`
//! when it has a body, and `Connection: close`: the placer serves one
//! request per stream, then closes it, and the worker's connection ends
//! with it. A WebSocket handshake keeps its `Upgrade` and asks `Connection:
//! Upgrade` instead; after the placer's `101` the stream carries the session
//! both ways (`websocket::pump`). The body streams as the tool sends it,
//! never held whole, after the placer's `100 Continue` when the tool asked for one. A worker that
//! can't reach the placer answers `503` with [`RETRY_AFTER_SECS`].
//!
//! A sandbox can't hold the link's streams: the worker relays at most
//! [`MAX_RELAYS_PER_INSTANCE`] of an instance's calls at once ([`Slots`]),
//! and each end gives a call's body [`BODY_DEADLINE`] of reading time in
//! all ([`Budget`]; the time it waits on the other end, an ask's hold
//! included, doesn't count), beside its per-read wait; an LFS transfer's
//! body, an object of any size, gets [`LFS_BODY_DEADLINE`] and
//! [`PLACER_WAIT`] per read on both ends. A relayed head that
//! wouldn't fit the placer's parser is never sent ([`fits`]).

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;

use super::body::ChunkedWriter;
use super::graphql;
use super::head::{self, Framing, RequestHead, Target, Version};
use super::upstream;
use crate::devsbd::bridge::Caller;
use crate::state::Instance;

pub const RETRY_AFTER_SECS: u16 = 30;

pub const PLACER_WAIT: Duration = Duration::from_secs(30);

pub const ANSWER_WAIT: Duration = Duration::from_secs(crate::credentials::claim::MAX_HOLD_SECS as u64 + upstream::IDLE.as_secs());

pub const BODY_DEADLINE: Duration = Duration::from_secs(10 * 60);

pub const LFS_BODY_DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);

pub const MAX_RELAYS_PER_INSTANCE: usize = 16;

pub const DRAIN_LIMIT: u64 = head::MAX_HEAD as u64 + graphql::MAX_BODY;

pub const LOGIN: &str = "a login";

pub const CREDENTIALED: &str = "a credentialed call";

pub const LFS: &str = "an LFS transfer";

const DROPPED: [&str; 6] = ["content-length", "transfer-encoding", "expect", "connection", "keep-alive", "proxy-connection"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unrelayed {
    Unreachable(String),
    Refused(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To<'a> {
    Call(&'a str),
    Lfs(u16),
}

pub type Relay = Arc<dyn Fn(&Instance, To<'_>) -> Result<UnixStream, Unrelayed> + Send + Sync>;

pub trait Placement: Send + Sync {
    fn caller(&self) -> &Caller;
    fn records(&self) -> Result<Vec<(String, Instance)>>;
    fn mint(&self, kind: &str, phantom: &str, minted: &[(&str, &str)]) -> Result<()>;
}

pub fn head(head: &RequestHead) -> Vec<u8> {
    let version = match head.version {
        Version::Http10 => "HTTP/1.0",
        Version::Http11 => "HTTP/1.1",
    };
    let target = match &head.target {
        Target::Origin(path) => path.clone(),
        Target::Absolute { https, authority, path } => format!("{}://{authority}{path}", if *https { "https" } else { "http" }),
    };
    let mut out = format!("{} {target} {version}\r\n", head.method).into_bytes();
    for h in head.headers.iter().filter(|h| !DROPPED.iter().any(|d| h.name.eq_ignore_ascii_case(d))) {
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(&h.value);
        out.extend_from_slice(b"\r\n");
    }
    match head.framing {
        Framing::Empty => {}
        Framing::Length(n) => out.extend_from_slice(format!("Content-Length: {n}\r\n").as_bytes()),
        Framing::Chunked => out.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
    }
    if head.expect_continue && has_body(head.framing) {
        out.extend_from_slice(b"Expect: 100-continue\r\n");
    }
    out.extend_from_slice(match head.websocket {
        true => b"Connection: Upgrade\r\n\r\n",
        false => b"Connection: close\r\n\r\n",
    });
    out
}

pub fn fits(relayed: &[u8]) -> Result<(), String> {
    if relayed.len() > head::MAX_HEAD {
        return Err(format!("the request's head is over {} bytes once relayed", head::MAX_HEAD));
    }
    head::parse_upgradable_head(relayed).map(drop).map_err(|e| format!("the request's head, once relayed: {e}"))
}

#[derive(Default)]
pub struct Slots(Mutex<HashMap<String, usize>>);

pub struct Slot<'a> {
    slots: &'a Slots,
    id: String,
}

impl Slots {
    pub fn take(&self, instance_id: &str, max: usize) -> Option<Slot<'_>> {
        let mut held = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let n = held.entry(instance_id.to_string()).or_default();
        if *n >= max {
            return None;
        }
        *n += 1;
        Some(Slot { slots: self, id: instance_id.to_string() })
    }

    #[cfg(test)]
    fn held(&self, instance_id: &str) -> usize {
        self.0.lock().unwrap().get(instance_id).copied().unwrap_or_default()
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut held = self.slots.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = held.get_mut(&self.id) {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.id);
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Budget {
    left: Duration,
    wait: Option<Duration>,
}

const SPENT: &str = "the request's body took too long to arrive";

pub fn spent(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::TimedOut && e.to_string() == SPENT
}

impl Budget {
    pub fn new(left: Duration, wait: Option<Duration>) -> Budget {
        Budget { left, wait }
    }

    pub fn read(&mut self, socket: &UnixStream, read: impl FnOnce() -> io::Result<usize>) -> io::Result<usize> {
        let spent = || io::Error::new(io::ErrorKind::TimedOut, SPENT);
        if self.left.is_zero() {
            return Err(spent());
        }
        socket.set_read_timeout(Some(self.wait.map_or(self.left, |w| w.min(self.left))))?;
        let start = Instant::now();
        let got = read();
        self.left = self.left.saturating_sub(start.elapsed());
        match got {
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) && self.left.is_zero() => Err(spent()),
            got => got,
        }
    }
}

pub struct Bounded<'a> {
    inner: &'a mut dyn Read,
    socket: UnixStream,
    budget: Budget,
}

impl<'a> Bounded<'a> {
    pub fn new(inner: &'a mut dyn Read, socket: UnixStream, budget: Budget) -> Bounded<'a> {
        Bounded { inner, socket, budget }
    }
}

impl Read for Bounded<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let inner = &mut self.inner;
        self.budget.read(&self.socket, || inner.read(buf))
    }
}

pub fn has_body(framing: Framing) -> bool {
    !matches!(framing, Framing::Empty | Framing::Length(0))
}

#[derive(Debug)]
pub enum Cut {
    Body(io::Error),
    Placer(io::Error),
}

pub fn send_body(body: &mut dyn Read, framing: Framing, to: &mut dyn Write) -> Result<(), Cut> {
    match framing {
        Framing::Chunked => {
            let mut chunked = ChunkedWriter::new(to);
            copy(body, &mut chunked)?;
            chunked.finish().map(drop).map_err(Cut::Placer)
        }
        Framing::Empty | Framing::Length(_) => {
            copy(body, to)?;
            to.flush().map_err(Cut::Placer)
        }
    }
}

fn copy(from: &mut dyn Read, to: &mut dyn Write) -> Result<(), Cut> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Cut::Body(e)),
        };
        to.write_all(&buf[..n]).map_err(Cut::Placer)?;
    }
}

pub fn status_of(answer: &[u8]) -> Option<u16> {
    let rest = answer.strip_prefix(b"HTTP/1.1 ").or_else(|| answer.strip_prefix(b"HTTP/1.0 "))?;
    let code = rest.get(..3).filter(|c| c.iter().all(u8::is_ascii_digit))?;
    std::str::from_utf8(code).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::body::BodyReader;
    use crate::broker::head::parse_head;

    #[test]
    fn the_relayed_head_is_the_head_as_read_with_its_framing_its_expect_and_its_close() {
        let raw = b"POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\n\
                    Transfer-Encoding: chunked\r\nExpect: 100-continue\r\nConnection: keep-alive\r\nX-Odd: \xff\r\n\r\n";
        let parsed = parse_head(raw).unwrap();
        let out = head(&parsed);
        let text = String::from_utf8_lossy(&out).to_string();
        assert_eq!(
            text,
            "POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\nX-Odd: \u{fffd}\r\n\
             Transfer-Encoding: chunked\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
        );
        let relayed = parse_head(&out).unwrap();
        assert_eq!((relayed.framing, relayed.expect_continue, relayed.keep_alive()), (Framing::Chunked, true, false));
        assert!(relayed.headers.iter().any(|h| h.name == "X-Odd" && h.value == b"\xff"), "header bytes kept as sent");

        let bare = parse_head(b"GET /authorize HTTP/1.0\r\nHost: h\r\n\r\n").unwrap();
        assert_eq!(head(&bare), b"GET /authorize HTTP/1.0\r\nHost: h\r\nConnection: close\r\n\r\n", "no body, no length");
        let empty = parse_head(b"POST /t HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\nExpect: 100-continue\r\n\r\n").unwrap();
        assert_eq!(head(&empty), b"POST /t HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", "nothing to continue");
        let sized = parse_head(b"PUT /t HTTP/1.1\r\nHost: h\r\nContent-Length: 7\r\n\r\n").unwrap();
        assert!(String::from_utf8(head(&sized)).unwrap().contains("\r\nContent-Length: 7\r\n"));
    }

    #[test]
    fn a_relayed_websocket_handshake_keeps_its_upgrade_and_asks_for_it_instead_of_a_close() {
        let raw = b"GET /ws HTTP/1.1\r\nHost: h\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\
                    Sec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n";
        let parsed = head::parse_upgradable_head(raw).unwrap();
        let out = head(&parsed);
        assert_eq!(
            String::from_utf8_lossy(&out),
            "GET /ws HTTP/1.1\r\nHost: h\r\nUpgrade: websocket\r\nSec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Extensions: permessage-deflate\r\nConnection: Upgrade\r\n\r\n"
        );
        assert_eq!(fits(&out), Ok(()));
        assert!(head::parse_upgradable_head(&out).unwrap().websocket, "the placer reads it as a handshake");
    }

    #[test]
    fn a_body_streams_under_its_framing_and_a_cut_says_which_side() {
        let chunked = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\nNEXT";
        let mut conn = &chunked[..];
        let mut out = Vec::new();
        send_body(&mut BodyReader::new(&mut conn, Framing::Chunked), Framing::Chunked, &mut out).unwrap();
        let mut back = Vec::new();
        BodyReader::new(&out[..], Framing::Chunked).read_to_end(&mut back).unwrap();
        assert_eq!((back.as_slice(), conn), (&b"hello world"[..], &b"NEXT"[..]), "decoded and framed again, the next request left");

        let mut conn = &b"0123456789NEXT"[..];
        let mut out = Vec::new();
        send_body(&mut BodyReader::new(&mut conn, Framing::Length(10)), Framing::Length(10), &mut out).unwrap();
        assert_eq!((out.as_slice(), conn), (&b"0123456789"[..], &b"NEXT"[..]));

        let mut short = &b"0123"[..];
        let cut = send_body(&mut BodyReader::new(&mut short, Framing::Length(10)), Framing::Length(10), &mut Vec::new());
        assert!(matches!(&cut, Err(Cut::Body(e)) if e.kind() == io::ErrorKind::UnexpectedEof), "{cut:?}");
        let mut full = &b"0123456789"[..];
        let mut closed: &mut [u8] = &mut [0u8; 4];
        let cut = send_body(&mut BodyReader::new(&mut full, Framing::Length(10)), Framing::Length(10), &mut closed);
        assert!(matches!(cut, Err(Cut::Placer(_))), "{cut:?}");
    }

    #[test]
    fn a_head_that_wouldnt_fit_the_placers_parser_is_never_sent() {
        let parsed = parse_head(b"GET / HTTP/1.1\r\nHost: h\r\n\r\n").unwrap();
        assert_eq!(fits(&head(&parsed)), Ok(()));
        let big = format!("POST / HTTP/1.1\r\nHost: h\r\nX: {}\r\nTransfer-Encoding: chunked\r\n\r\n", "x".repeat(head::MAX_HEAD - 70));
        let parsed = parse_head(big.as_bytes()).unwrap();
        let why = fits(&head(&parsed)).unwrap_err();
        assert!(why.contains("over"), "the added fields push it past the cap: {why}");
        let many: String = (0..head::MAX_HEADERS - 1).map(|i| format!("X-{i}: v\r\n")).collect();
        let parsed = parse_head(format!("PUT / HTTP/1.1\r\nHost: h\r\n{many}\r\n").as_bytes()).unwrap();
        assert!(fits(&head(&parsed)).is_err(), "`Connection: close` is one field too many");
    }

    #[test]
    fn an_instances_relays_are_capped_and_a_slot_is_given_back_when_dropped() {
        let slots = Slots::default();
        let a = slots.take("i1", 2).unwrap();
        let b = slots.take("i1", 2).unwrap();
        assert!(slots.take("i1", 2).is_none());
        assert!(slots.take("i2", 2).is_some(), "per instance");
        drop(a);
        let c = slots.take("i1", 2).unwrap();
        drop((b, c));
        assert_eq!(slots.held("i1"), 0);
    }

    #[test]
    fn a_body_budget_counts_only_reading_time_and_ends_a_stalled_read() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let mut budget = Budget::new(Duration::from_millis(200), None);
        (&theirs).write_all(b"ab").unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(budget.read(&ours, || (&ours).read(&mut buf)).unwrap(), 2);
        std::thread::sleep(Duration::from_millis(250));
        (&theirs).write_all(b"c").unwrap();
        assert_eq!(budget.read(&ours, || (&ours).read(&mut buf)).unwrap(), 1, "the wait between reads isn't counted");
        let start = Instant::now();
        let e = budget.read(&ours, || (&ours).read(&mut buf)).unwrap_err();
        assert!(spent(&e), "{e:?}");
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(spent(&budget.read(&ours, || Ok(0)).unwrap_err()), "spent stays spent");
        let mut waited = Budget::new(Duration::from_secs(60), Some(Duration::from_millis(50)));
        let e = waited.read(&ours, || (&ours).read(&mut buf)).unwrap_err();
        assert!(!spent(&e) && e.kind() == io::ErrorKind::WouldBlock, "the per-read wait, with budget left: {e:?}");
    }

    #[test]
    fn the_status_is_read_off_the_answers_first_line() {
        assert_eq!(status_of(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(status_of(b"HTTP/1.0 503 Service Unavailable"), Some(503));
        for not in [&b"HTTP/1.1 20"[..], b"HTTP/2 200 OK", b"", b"HTTP/1.1 2x0 OK"] {
            assert_eq!(status_of(not), None, "{}", String::from_utf8_lossy(not));
        }
    }
}
