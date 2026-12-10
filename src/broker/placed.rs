//! A placed instance's logins (docs/architecture/credentials/broker.md,
//! *Placed instances*): its worker's broker sends every request to a
//! claim's auth upstream but its `pass` probes to the member that placed it
//! ([`Relay`], over `CRED`'s `call`), which serves it as its own instance's
//! against records built from its placements ([`Placement`]), so a brokered
//! login's flow, its exchange and the store all live there.
//!
//! The relayed request ([`request`]) is the head as the worker read it, its
//! body whole under `Content-Length` (at most `exchange::MAX_BODY`, the
//! worker answering any `100 Continue` itself) and `Connection: close`: the
//! placer serves one request per stream, then closes it, and the worker's
//! connection ends with it. A worker that can't reach the placer answers
//! `503` with [`RETRY_AFTER_SECS`].

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use super::exchange;
use super::head::{self, Framing, RequestHead, Target, Version};
use crate::devsbd::bridge::Caller;
use crate::state::Instance;

pub const RETRY_AFTER_SECS: u16 = 30;

pub const PLACER_WAIT: Duration = Duration::from_secs(30);

pub const ANSWER_WAIT: Duration = Duration::from_secs(crate::credentials::claim::MAX_HOLD_SECS as u64 + 120);

pub const DRAIN_LIMIT: u64 = head::MAX_HEAD as u64 + exchange::MAX_BODY;

const DROPPED: [&str; 6] = ["content-length", "transfer-encoding", "expect", "connection", "keep-alive", "proxy-connection"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unrelayed {
    Unreachable(String),
    Refused(String),
}

pub type Relay = Arc<dyn Fn(&Instance, &str, &[u8]) -> Result<UnixStream, Unrelayed> + Send + Sync>;

pub trait Placement: Send + Sync {
    fn caller(&self) -> &Caller;
    fn records(&self) -> Result<Vec<(String, Instance)>>;
    fn mint(&self, kind: &str, phantom: &str, minted: &[(&str, &str)]) -> Result<()>;
}

pub fn request(head: &RequestHead, body: &[u8]) -> Vec<u8> {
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
    if !body.is_empty() || head.framing != Framing::Empty {
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    out.extend_from_slice(body);
    out
}

pub fn status_of(answer: &[u8]) -> Option<u16> {
    let rest = answer.strip_prefix(b"HTTP/1.1 ").or_else(|| answer.strip_prefix(b"HTTP/1.0 "))?;
    let code = rest.get(..3).filter(|c| c.iter().all(u8::is_ascii_digit))?;
    std::str::from_utf8(code).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::head::parse_head;

    #[test]
    fn the_relayed_request_is_the_head_as_read_its_body_whole_and_its_close() {
        let raw = b"POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\n\
                    Transfer-Encoding: chunked\r\nExpect: 100-continue\r\nConnection: keep-alive\r\nX-Odd: \xff\r\n\r\n";
        let head = parse_head(raw).unwrap();
        let out = request(&head, b"{\"code\":\"c\"}");
        let text = String::from_utf8_lossy(&out).to_string();
        assert_eq!(
            text,
            "POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\nX-Odd: \u{fffd}\r\n\
             Content-Length: 12\r\nConnection: close\r\n\r\n{\"code\":\"c\"}"
        );
        let at = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let relayed = parse_head(&out[..at]).unwrap();
        assert_eq!((relayed.framing, relayed.expect_continue, relayed.keep_alive()), (Framing::Length(12), false, false));
        assert!(relayed.headers.iter().any(|h| h.name == "X-Odd" && h.value == b"\xff"), "header bytes kept as sent");

        let bare = parse_head(b"GET /authorize HTTP/1.0\r\nHost: h\r\n\r\n").unwrap();
        assert_eq!(request(&bare, b""), b"GET /authorize HTTP/1.0\r\nHost: h\r\nConnection: close\r\n\r\n", "no body, no length");
        let empty = parse_head(b"POST /t HTTP/1.1\r\nHost: h\r\nContent-Length: 0\r\n\r\n").unwrap();
        assert!(String::from_utf8(request(&empty, b"")).unwrap().contains("\r\nContent-Length: 0\r\n"), "an empty body stays one");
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
