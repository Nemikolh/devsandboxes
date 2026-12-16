//! A request head with strict framing
//! (docs/architecture/credentials/broker.md, *Per connection*): what the
//! broker reads at the start of every request on a connection, base URL and
//! intercept alike; origin-form targets, and absolute-form too, since RFC
//! 9112 requires it.
//!
//! Refused, never guessed: any line ending but CRLF (a bare LF, which
//! httparse would accept, or a lone CR), obs-fold, whitespace before a
//! colon, a head past [`MAX_HEAD`] (empty lines before the request line
//! are skipped, and counted). The body length is decided here, once
//! ([`Framing`]), so nothing downstream can read a different one:
//! `Content-Length` with `Transfer-Encoding`, `Content-Length`s that
//! differ, a `Transfer-Encoding` other than exactly one `chunked` (any on
//! HTTP/1.0) are refused, and so is every upgrade but the WebSocket
//! handshake [`read_upgradable_head`] takes ([`RequestHead::websocket`]),
//! whose connection is switched or closed, never kept alive.
//!
//! `read_head` is `None` when a keep-alive connection ends cleanly before a
//! request starts; `read_raw_head` has the same bounds and CRLF rule and
//! also reads upstream response heads.

use std::io::{self, BufRead};

use super::HttpError;

pub const MAX_HEAD: usize = 64 * 1024;
pub const MAX_HEADERS: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    Http10,
    Http11,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Origin(String),
    Absolute {
        https: bool,
        authority: String,
        path: String,
    },
}

impl Target {
    fn parse(raw: &str) -> Result<Target, HttpError> {
        if raw.contains('#') {
            return Err(HttpError::BadTarget);
        }
        if raw.starts_with('/') {
            return Ok(Target::Origin(raw.to_string()));
        }
        let (https, rest) = match raw.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (false, rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (true, rest),
            _ => return Err(HttpError::BadTarget),
        };
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(end);
        if authority.is_empty() || authority.contains('@') {
            return Err(HttpError::BadTarget);
        }
        let path = match path {
            "" => "/".to_string(),
            p if p.starts_with('?') => format!("/{p}"),
            p => p.to_string(),
        };
        Ok(Target::Absolute {
            https,
            authority: authority.to_string(),
            path,
        })
    }

    pub fn path(&self) -> &str {
        match self {
            Target::Origin(p) | Target::Absolute { path: p, .. } => p,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub name: String,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    pub target: Target,
    pub version: Version,
    pub headers: Vec<Header>,
    pub framing: Framing,
    pub expect_continue: bool,
    pub websocket: bool,
}

impl RequestHead {
    pub fn keep_alive(&self) -> bool {
        if self.websocket {
            return false;
        }
        let mut tokens = list_elements(&self.headers, "connection");
        match self.version {
            Version::Http11 => !tokens.any(|t| t.eq_ignore_ascii_case(b"close")),
            Version::Http10 => {
                let tokens: Vec<_> = tokens.collect();
                !tokens.iter().any(|t| t.eq_ignore_ascii_case(b"close"))
                    && tokens.iter().any(|t| t.eq_ignore_ascii_case(b"keep-alive"))
            }
        }
    }
}

pub fn read_head<R: BufRead>(r: &mut R) -> io::Result<Option<RequestHead>> {
    match read_raw_head(r)? {
        Some(head) => Ok(Some(parse_head(&head)?)),
        None => Ok(None),
    }
}

pub fn read_upgradable_head<R: BufRead>(r: &mut R) -> io::Result<Option<RequestHead>> {
    match read_raw_head(r)? {
        Some(head) => Ok(Some(parse(&head, true)?)),
        None => Ok(None),
    }
}

pub fn read_raw_head<R: BufRead>(r: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    let mut seen = 0usize;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return if head.is_empty() {
                Ok(None)
            } else {
                Err(HttpError::Truncated.into())
            };
        }
        let mut used = 0;
        let mut done = false;
        for &b in buf {
            used += 1;
            seen += 1;
            if seen > MAX_HEAD {
                return Err(HttpError::HeadTooLarge.into());
            }
            match (head.last(), b) {
                (Some(b'\r'), b'\n') => {}
                (Some(b'\r'), _) | (_, b'\n') => return Err(HttpError::BareLineEnding.into()),
                _ => {}
            }
            head.push(b);
            if head == b"\r\n" {
                head.clear();
            } else if head.ends_with(b"\r\n\r\n") {
                done = true;
                break;
            }
        }
        r.consume(used);
        if done {
            return Ok(Some(head));
        }
    }
}

pub fn parse_head(buf: &[u8]) -> Result<RequestHead, HttpError> {
    parse(buf, false)
}

pub fn parse_upgradable_head(buf: &[u8]) -> Result<RequestHead, HttpError> {
    parse(buf, true)
}

fn parse(buf: &[u8], upgradable: bool) -> Result<RequestHead, HttpError> {
    let mut slots = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut slots);
    match req.parse(buf) {
        Ok(httparse::Status::Complete(n)) if n == buf.len() => {}
        Ok(_) => return Err(HttpError::Malformed),
        Err(httparse::Error::TooManyHeaders) => return Err(HttpError::TooManyHeaders),
        Err(httparse::Error::Version) => return Err(HttpError::UnsupportedVersion),
        Err(_) => return Err(HttpError::Malformed),
    }
    let version = match req.version {
        Some(1) => Version::Http11,
        Some(0) => Version::Http10,
        _ => return Err(HttpError::UnsupportedVersion),
    };
    let method = req.method.ok_or(HttpError::Malformed)?.to_string();
    if method.eq_ignore_ascii_case("CONNECT") {
        return Err(HttpError::Connect);
    }
    let target = Target::parse(req.path.ok_or(HttpError::Malformed)?)?;
    let headers: Vec<Header> = req
        .headers
        .iter()
        .map(|h| Header {
            name: h.name.to_string(),
            value: h.value.to_vec(),
        })
        .collect();

    let upgrade = header_count(&headers, "upgrade") > 0
        || list_elements(&headers, "connection").any(|t| t.eq_ignore_ascii_case(b"upgrade"));
    let websocket = upgrade && upgradable && websocket_handshake(version, &method, &headers);
    if upgrade && !websocket {
        return Err(HttpError::Upgrade);
    }
    let framing = framing(version, &headers)?;
    let expect_continue = match (version, header_count(&headers, "expect")) {
        (Version::Http10, _) | (_, 0) => false,
        (_, 1) if trim_ows(header(&headers, "expect").unwrap_or_default())
            .eq_ignore_ascii_case(b"100-continue") =>
        {
            true
        }
        _ => return Err(HttpError::Expectation),
    };
    Ok(RequestHead {
        method,
        target,
        version,
        headers,
        framing,
        expect_continue,
        websocket,
    })
}

fn websocket_handshake(version: Version, method: &str, headers: &[Header]) -> bool {
    let upgrade: Vec<&[u8]> = list_elements(headers, "upgrade").collect();
    version == Version::Http11
        && method == "GET"
        && header_count(headers, "upgrade") == 1
        && matches!(upgrade[..], [u] if u.eq_ignore_ascii_case(b"websocket"))
        && list_elements(headers, "connection").any(|t| t.eq_ignore_ascii_case(b"upgrade"))
        && ["content-length", "transfer-encoding", "expect"].iter().all(|h| header_count(headers, h) == 0)
        && ["sec-websocket-key", "sec-websocket-version"].iter().all(|h| header_count(headers, h) == 1)
}

fn framing(version: Version, headers: &[Header]) -> Result<Framing, HttpError> {
    let has_te = header_count(headers, "transfer-encoding") > 0;
    let has_cl = header_count(headers, "content-length") > 0;
    match (has_te, has_cl) {
        (true, true) => Err(HttpError::LengthAndChunked),
        (true, false) => {
            let codings: Vec<&[u8]> = list_elements(headers, "transfer-encoding").collect();
            if version == Version::Http11
                && codings.len() == 1
                && codings[0].eq_ignore_ascii_case(b"chunked")
            {
                Ok(Framing::Chunked)
            } else {
                Err(HttpError::BadTransferEncoding)
            }
        }
        (false, true) => {
            let mut length = None;
            for v in list_elements(headers, "content-length") {
                let n = parse_decimal(v).ok_or(HttpError::BadContentLength)?;
                if length.is_some_and(|l| l != n) {
                    return Err(HttpError::BadContentLength);
                }
                length = Some(n);
            }
            length.map(Framing::Length).ok_or(HttpError::BadContentLength)
        }
        (false, false) => Ok(Framing::Empty),
    }
}

pub(super) fn parse_decimal(v: &[u8]) -> Option<u64> {
    if v.is_empty() || !v.iter().all(u8::is_ascii_digit) {
        return None;
    }
    v.iter()
        .try_fold(0u64, |n, d| n.checked_mul(10)?.checked_add(u64::from(d - b'0')))
}

pub fn header_indices<'a>(headers: &'a [Header], name: &'a str) -> impl Iterator<Item = usize> + 'a {
    headers
        .iter()
        .enumerate()
        .filter(move |(_, h)| h.name.eq_ignore_ascii_case(name))
        .map(|(i, _)| i)
}

pub fn header_count(headers: &[Header], name: &str) -> usize {
    header_indices(headers, name).count()
}

pub fn header<'a>(headers: &'a [Header], name: &str) -> Option<&'a [u8]> {
    headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case(name))
        .map(|h| h.value.as_slice())
}

pub(super) fn list_elements<'a>(headers: &'a [Header], name: &'a str) -> impl Iterator<Item = &'a [u8]> + 'a {
    header_indices(headers, name)
        .flat_map(move |i| headers[i].value.split(|&b| b == b','))
        .map(trim_ows)
}

pub fn insufficient_scope(headers: &[Header]) -> Option<Option<String>> {
    header_indices(headers, "www-authenticate").find_map(|i| {
        let value = String::from_utf8_lossy(&headers[i].value);
        challenges(&value)
            .into_iter()
            .find(|c| c.scheme.eq_ignore_ascii_case("bearer") && c.param("error") == Some("insufficient_scope"))
            .map(|c| c.param("scope").map(str::to_string))
    })
}

struct Challenge<'a> {
    scheme: &'a str,
    params: Vec<(&'a str, String)>,
}

impl Challenge<'_> {
    fn param(&self, name: &str) -> Option<&str> {
        self.params.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn challenges(v: &str) -> Vec<Challenge<'_>> {
    let mut out: Vec<Challenge> = Vec::new();
    for element in unquoted_commas(v) {
        let element = element.trim_matches(is_ows);
        let (lead, rest) = split_token(element);
        let after = rest.trim_start_matches(is_ows);
        if lead.is_empty() {
            continue;
        }
        if after.starts_with('=') {
            if let (Some(c), Some(p)) = (out.last_mut(), param(element)) {
                c.params.push(p);
            }
        } else if after.is_empty() || after.len() < rest.len() {
            out.push(Challenge { scheme: lead, params: param(after).into_iter().collect() });
        }
    }
    out
}

fn unquoted_commas(v: &str) -> Vec<&str> {
    let (mut out, mut start, mut quoted, mut escaped) = (Vec::new(), 0, false, false);
    for (i, c) in v.char_indices() {
        match (quoted, escaped, c) {
            (true, true, _) => escaped = false,
            (true, false, '\\') => escaped = true,
            (_, _, '"') => quoted = !quoted,
            (false, _, ',') => {
                out.push(&v[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&v[start..]);
    out
}

fn is_ows(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn is_tchar(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

fn split_token(s: &str) -> (&str, &str) {
    s.split_at(s.find(|c| !is_tchar(c)).unwrap_or(s.len()))
}

fn param(s: &str) -> Option<(&str, String)> {
    let (name, rest) = split_token(s);
    let v = rest.trim_start_matches(is_ows).strip_prefix('=')?.trim_start_matches(is_ows);
    if name.is_empty() {
        return None;
    }
    let Some(quoted) = v.strip_prefix('"') else {
        let run = &v[..v.find(is_ows).unwrap_or(v.len())];
        return (!run.is_empty()).then(|| (name, run.to_string()));
    };
    let (mut out, mut chars) = (String::new(), quoted.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push(chars.next()?),
            '"' => return Some((name, out)),
            c => out.push(c),
        }
    }
    None
}

pub(super) fn trim_ows(v: &[u8]) -> &[u8] {
    let ows = |b: &u8| *b == b' ' || *b == b'\t';
    let start = v.iter().position(|b| !ows(b)).unwrap_or(v.len());
    let end = v.iter().rposition(|b| !ows(b)).map_or(start, |e| e + 1);
    &v[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broker::refusal;

    fn parse(s: &str) -> Result<RequestHead, HttpError> {
        parse_head(s.as_bytes())
    }

    fn read(s: &[u8]) -> Result<Option<RequestHead>, HttpError> {
        let mut r = s;
        read_head(&mut r).map_err(|e| refusal(&e).cloned().expect("a refusal"))
    }

    #[test]
    fn origin_form_get() {
        let h = parse("GET /api/0/projects/?a=b HTTP/1.1\r\nHost: 127.0.0.1:41000\r\n\r\n").unwrap();
        assert_eq!(h.method, "GET");
        assert_eq!(h.target, Target::Origin("/api/0/projects/?a=b".into()));
        assert_eq!(h.version, Version::Http11);
        assert_eq!(h.framing, Framing::Empty);
        assert!(!h.expect_continue);
        assert!(h.keep_alive());
        assert_eq!(header(&h.headers, "HOST"), Some(&b"127.0.0.1:41000"[..]));
    }

    #[test]
    fn absolute_form() {
        let h = parse("GET HTTPS://api.github.com?x=1 HTTP/1.1\r\nHost: api.github.com\r\n\r\n").unwrap();
        assert_eq!(
            h.target,
            Target::Absolute {
                https: true,
                authority: "api.github.com".into(),
                path: "/?x=1".into()
            }
        );
        assert_eq!(h.target.path(), "/?x=1");
        let h = parse("GET http://h:8080 HTTP/1.1\r\nHost: h:8080\r\n\r\n").unwrap();
        assert_eq!(h.target.path(), "/");
    }

    #[test]
    fn other_targets_refused() {
        for t in ["*", "api.github.com:443", "ftp://h/", "http:///x", "http://u@h/", "/a#frag"] {
            assert_eq!(
                parse(&format!("OPTIONS {t} HTTP/1.1\r\nHost: h\r\n\r\n")),
                Err(HttpError::BadTarget),
                "{t}"
            );
        }
    }

    #[test]
    fn connect_refused() {
        assert_eq!(
            parse("CONNECT api.github.com:443 HTTP/1.1\r\nHost: api.github.com:443\r\n\r\n"),
            Err(HttpError::Connect)
        );
    }

    #[test]
    fn versions() {
        let h = parse("GET / HTTP/1.0\r\n\r\n").unwrap();
        assert_eq!(h.version, Version::Http10);
        assert!(!h.keep_alive());
        let h = parse("GET / HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n").unwrap();
        assert!(h.keep_alive());
        for v in ["HTTP/2.0", "HTTP/1.2", "HTTP/0.9"] {
            assert_eq!(
                parse(&format!("GET / {v}\r\n\r\n")),
                Err(HttpError::UnsupportedVersion),
                "{v}"
            );
        }
        let h = parse("GET / HTTP/1.1\r\nConnection: keep-alive, Close\r\n\r\n").unwrap();
        assert!(!h.keep_alive());
    }

    #[test]
    fn content_length_repeats_of_one_value_are_one_length() {
        let h = parse("POST / HTTP/1.1\r\nContent-Length: 5\r\ncontent-length: 5, 5\r\n\r\n").unwrap();
        assert_eq!(h.framing, Framing::Length(5));
    }

    #[test]
    fn content_length() {
        let h = parse("POST / HTTP/1.1\r\nContent-Length: 12\r\n\r\n").unwrap();
        assert_eq!(h.framing, Framing::Length(12));
        for cl in [
            "Content-Length: 5\r\nContent-Length: 6",
            "Content-Length: 5, 6",
            "Content-Length: +5",
            "Content-Length: -1",
            "Content-Length: 0x10",
            "Content-Length: 5 5",
            "Content-Length: 5,",
            "Content-Length:",
            "Content-Length: 99999999999999999999",
        ] {
            assert_eq!(
                parse(&format!("POST / HTTP/1.1\r\n{cl}\r\n\r\n")),
                Err(HttpError::BadContentLength),
                "{cl}"
            );
        }
    }

    #[test]
    fn transfer_encoding() {
        let h = parse("POST / HTTP/1.1\r\nTransfer-Encoding: Chunked\r\n\r\n").unwrap();
        assert_eq!(h.framing, Framing::Chunked);
        for te in [
            "Transfer-Encoding: gzip, chunked",
            "Transfer-Encoding: gzip",
            "Transfer-Encoding: chunked, chunked",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
            "Transfer-Encoding: chunked,",
            "Transfer-Encoding: identity",
            "Transfer-Encoding: xchunked",
            "Transfer-Encoding: \"chunked\"",
        ] {
            assert_eq!(
                parse(&format!("POST / HTTP/1.1\r\n{te}\r\n\r\n")),
                Err(HttpError::BadTransferEncoding),
                "{te}"
            );
        }
        assert_eq!(
            parse("POST / HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n"),
            Err(HttpError::BadTransferEncoding)
        );
    }

    #[test]
    fn length_and_chunked_refused() {
        for head in [
            "POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 4\r\n\r\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\nContent-Length: 4\r\n\r\n",
        ] {
            assert_eq!(parse(head), Err(HttpError::LengthAndChunked), "{head}");
        }
    }

    #[test]
    fn smuggling_header_shapes_refused() {
        let whitespace_before_colon = [
            "POST / HTTP/1.1\r\nTransfer-Encoding : chunked\r\n\r\n",
            "POST / HTTP/1.1\r\nContent-Length\t: 4\r\n\r\n",
        ];
        let obs_fold = [
            "GET / HTTP/1.1\r\nX-A: a\r\n  folded\r\n\r\n",
            "GET / HTTP/1.1\r\nX-A: a\r\n\tfolded\r\n\r\n",
        ];
        let no_colon_or_leading_space_before_first_header = [
            "GET / HTTP/1.1\r\nTransfer-Encoding chunked\r\n\r\n",
            "GET / HTTP/1.1\r\n Host: h\r\n\r\n",
        ];
        let two_spaces_in_request_line = ["GET  / HTTP/1.1\r\n\r\n"];
        let shapes = [
            whitespace_before_colon.as_slice(),
            &obs_fold,
            &no_colon_or_leading_space_before_first_header,
            &two_spaces_in_request_line,
        ];
        for head in shapes.concat() {
            assert_eq!(parse(head), Err(HttpError::Malformed), "{head:?}");
        }
    }

    #[test]
    fn upgrade_refused() {
        for h in [
            "Upgrade: websocket",
            "Connection: Upgrade",
            "Connection: keep-alive, upgrade",
            "upgrade: h2c",
        ] {
            assert_eq!(
                parse(&format!("GET / HTTP/1.1\r\n{h}\r\n\r\n")),
                Err(HttpError::Upgrade),
                "{h}"
            );
        }
    }

    const HANDSHAKE: &str = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n";

    fn upgradable(s: &str) -> Result<Option<RequestHead>, HttpError> {
        read_upgradable_head(&mut s.as_bytes()).map_err(|e| refusal(&e).cloned().expect("a refusal"))
    }

    #[test]
    fn only_an_upgradable_read_takes_a_websocket_handshake_and_never_keeps_it_alive() {
        let raw = format!("GET /ws HTTP/1.1\r\nHost: h\r\n{HANDSHAKE}Sec-WebSocket-Extensions: permessage-deflate\r\n\r\n");
        assert_eq!(parse(&raw), Err(HttpError::Upgrade), "a plain read refuses it as before");
        assert_eq!(read(raw.as_bytes()), Err(HttpError::Upgrade));
        let h = upgradable(&raw).unwrap().unwrap();
        assert!(h.websocket && !h.keep_alive());
        assert_eq!((h.framing, h.expect_continue), (Framing::Empty, false));
        assert_eq!(header(&h.headers, "sec-websocket-extensions"), Some(&b"permessage-deflate"[..]), "every field kept");
        let h = upgradable("GET /x HTTP/1.1\r\nHost: h\r\n\r\n").unwrap().unwrap();
        assert!(!h.websocket && h.keep_alive());
        let h = upgradable(&format!("GET /ws HTTP/1.1\r\n{}\r\n", HANDSHAKE.replace("Upgrade\r\n", "keep-alive, UPGRADE\r\n").replace("websocket", "WebSocket")))
            .unwrap()
            .unwrap();
        assert!(h.websocket, "tokens compare case-insensitively");
    }

    #[test]
    fn any_other_upgrade_is_refused_by_an_upgradable_read_too() {
        let swap = |from: &str, to: &str| format!("GET /ws HTTP/1.1\r\n{}\r\n", HANDSHAKE.replace(from, to));
        for raw in [
            format!("POST /ws HTTP/1.1\r\n{HANDSHAKE}\r\n"),
            format!("get /ws HTTP/1.1\r\n{HANDSHAKE}\r\n"),
            format!("GET /ws HTTP/1.0\r\n{HANDSHAKE}\r\n"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Content-Length: 2\r\n\r\nhi"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Content-Length: 0\r\n\r\n"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Transfer-Encoding: chunked\r\n\r\n"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Expect: 100-continue\r\n\r\n"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Upgrade: websocket\r\n\r\n"),
            format!("GET /ws HTTP/1.1\r\n{HANDSHAKE}Sec-WebSocket-Key: b3RoZXI=\r\n\r\n"),
            swap("websocket", "h2c"),
            swap("websocket", "websocket, h2c"),
            swap("Connection: Upgrade", "Connection: keep-alive"),
            swap("Sec-WebSocket-Key: a2V5\r\n", ""),
            swap("Sec-WebSocket-Version: 13\r\n", ""),
            "GET /ws HTTP/1.1\r\nConnection: Upgrade\r\nSec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n\r\n".into(),
        ] {
            assert_eq!(upgradable(&raw), Err(HttpError::Upgrade), "{raw:?}");
        }
    }

    #[test]
    fn expect() {
        let h = parse("POST / HTTP/1.1\r\nContent-Length: 1\r\nExpect: 100-Continue\r\n\r\n").unwrap();
        assert!(h.expect_continue);
        let h = parse("POST / HTTP/1.0\r\nContent-Length: 1\r\nExpect: whatever\r\n\r\n").unwrap();
        assert!(!h.expect_continue);
        for e in ["Expect: 102-processing", "Expect: 100-continue\r\nExpect: 100-continue"] {
            assert_eq!(
                parse(&format!("POST / HTTP/1.1\r\n{e}\r\n\r\n")),
                Err(HttpError::Expectation),
                "{e}"
            );
        }
    }

    #[test]
    fn header_lookup_counts_case_insensitively() {
        let h = parse("GET / HTTP/1.1\r\nAuthorization: a\r\nX: y\r\nauthorization: b\r\n\r\n").unwrap();
        assert_eq!(header_count(&h.headers, "AUTHORIZATION"), 2);
        assert_eq!(header_indices(&h.headers, "authorization").collect::<Vec<_>>(), vec![0, 2]);
        assert_eq!(header(&h.headers, "Authorization"), Some(&b"a"[..]));
        assert_eq!(header_count(&h.headers, "x-api-key"), 0);
    }

    fn challenged(values: &[&str]) -> Option<Option<String>> {
        let headers: Vec<Header> = values.iter().map(|v| Header { name: "WWW-Authenticate".into(), value: v.as_bytes().to_vec() }).collect();
        insufficient_scope(&headers)
    }

    #[test]
    fn an_insufficient_scope_challenge_is_read_with_its_scope() {
        let scope = |s: &str| Some(Some(s.to_string()));
        assert_eq!(challenged(&[r#"Bearer realm="x", error="insufficient_scope", scope="a b""#]), scope("a b"));
        assert_eq!(challenged(&["Bearer error=insufficient_scope, scope=read"]), scope("read"), "unquoted");
        assert_eq!(challenged(&[r#"bEARER ERROR = "insufficient_scope" , Scope="a\"b""#]), scope("a\"b"), "any case, spaces, escapes");
        assert_eq!(challenged(&[r#"Bearer error="insufficient_scope""#]), Some(None), "no scope");
        assert_eq!(
            challenged(&[r#"Bearer error="insufficient_scope", scope="a", resource_metadata="https://h/.well-known/oauth-protected-resource""#]),
            scope("a")
        );
        assert_eq!(challenged(&["Bearer error=insufficient_scope, scope=read:org"]), scope("read:org"), "unquoted, past a colon");
    }

    #[test]
    fn params_come_in_any_order_and_a_bad_one_is_skipped() {
        let scope = |s: &str| Some(Some(s.to_string()));
        let metadata = "resource_metadata=https://h/.well-known/oauth-protected-resource";
        assert_eq!(challenged(&[&format!("Bearer error=insufficient_scope, {metadata}, scope=a")]), scope("a"));
        assert_eq!(challenged(&[&format!("Bearer {metadata}, error=\"insufficient_scope\", scope=\"a\"")]), scope("a"), "an unquoted URL first");
        assert_eq!(challenged(&[r#"Bearer realm="x, error=insufficient_scope"#]), None, "an unclosed quote holds the rest");
        assert_eq!(challenged(&["Bearer realm=, error=insufficient_scope, scope==a"]), scope("=a"), "an empty value is skipped");
        assert_eq!(challenged(&[r#"Bearer realm="\", error=insufficient_scope"#]), None, "an escaped quote leaves it open");
        assert_eq!(challenged(&["Bearer realm=x, =y, error=insufficient_scope"]), Some(None), "a nameless param is skipped");
        assert_eq!(challenged(&["Bearer realm=x y, error=insufficient_scope"]), Some(None), "trailing junk after a value");
        assert_eq!(challenged(&[r#"Bearer error="insufficient_scope"x"#]), Some(None), "trailing junk after a quoted value");
        assert_eq!(challenged(&[", Bearer error=insufficient_scope"]), Some(None), "an empty first element");
        assert_eq!(challenged(&["Bearer realm=x, , error=insufficient_scope"]), Some(None), "an empty element between params");
        assert_eq!(challenged(&["Bearer realm=x, \"junk\", error=insufficient_scope"]), Some(None), "a junk element");
        let bytes = [Header { name: "www-authenticate".into(), value: b"Bearer error=insufficient_scope, scope=\xff".to_vec() }];
        assert_eq!(insufficient_scope(&bytes), scope("\u{fffd}"), "read lossily");
    }

    #[test]
    fn the_challenge_may_be_any_of_several_in_one_header_or_several_headers() {
        let scope = Some(Some("s,t".to_string()));
        assert_eq!(challenged(&[r#"Basic realm="a, b", Bearer error="insufficient_scope", scope="s,t""#]), scope);
        assert_eq!(challenged(&[r#"Negotiate abc==, Bearer realm="r", error="insufficient_scope", scope="s,t""#]), scope, "after a token68");
        assert_eq!(challenged(&["Basic realm=a", r#"Bearer error="insufficient_scope", scope="s,t""#]), scope);
        assert_eq!(challenged(&["garbage \"", r#"Bearer error="insufficient_scope", scope="s,t""#]), scope, "a bad header spoils only itself");
    }

    #[test]
    fn any_other_challenge_is_none() {
        for values in [
            &[r#"Bearer error="invalid_token", scope="a""#][..],
            &[r#"Bearer error="INSUFFICIENT_SCOPE""#],
            &[r#"Basic error="insufficient_scope""#],
            &[r#"Bearer realm="x", Basic error="insufficient_scope""#],
            &[r#"Bearer realm="x""#],
            &["Bearer"],
            &[r#"error="insufficient_scope""#],
            &[r#"Bearer error="insufficient_scope"#],
            &["Bearer error=insufficient scope"],
            &["\"Bearer\" error=insufficient_scope"],
            &[""],
            &[],
        ] {
            assert_eq!(challenged(values), None, "{values:?}");
        }
        let other = [Header { name: "X-Authenticate".into(), value: br#"Bearer error="insufficient_scope""#.to_vec() }];
        assert_eq!(insufficient_scope(&other), None);
    }

    #[test]
    fn too_many_headers() {
        let mut s = String::from("GET / HTTP/1.1\r\n");
        for i in 0..=MAX_HEADERS {
            s.push_str(&format!("X-{i}: v\r\n"));
        }
        s.push_str("\r\n");
        assert_eq!(parse(&s), Err(HttpError::TooManyHeaders));
    }

    #[test]
    fn read_leaves_the_body() {
        let mut r: &[u8] = b"\r\n\r\nPOST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET";
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.framing, Framing::Length(3));
        assert_eq!(r, b"abcGET");
    }

    #[test]
    fn read_across_small_buffers() {
        let raw = b"GET /x HTTP/1.1\r\nHost: h\r\n\r\nrest";
        let mut r = io::BufReader::with_capacity(3, &raw[..]);
        let h = read_head(&mut r).unwrap().unwrap();
        assert_eq!(h.target.path(), "/x");
        let mut rest = String::new();
        io::Read::read_to_string(&mut r, &mut rest).unwrap();
        assert_eq!(rest, "rest");
    }

    #[test]
    fn read_end_of_connection() {
        assert_eq!(read(b""), Ok(None));
        assert_eq!(read(b"\r\n"), Ok(None));
        assert_eq!(read(b"GET / HTTP/1.1\r\nHost: h\r\n"), Err(HttpError::Truncated));
    }

    #[test]
    fn read_refuses_bare_line_endings() {
        for raw in [
            &b"GET / HTTP/1.1\nHost: h\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nHost: h\n\r\n",
            b"GET / HTTP/1.1\r\nHost: h\r\n\n",
            b"GET / HTTP/1.1\r\nX: a\rb\r\n\r\n",
            b"\nGET / HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(read(raw), Err(HttpError::BareLineEnding), "{raw:?}");
        }
    }

    #[test]
    fn read_bounds_the_head() {
        let mut raw = b"GET / HTTP/1.1\r\nX: ".to_vec();
        raw.resize(MAX_HEAD + 10, b'a');
        assert_eq!(read(&raw), Err(HttpError::HeadTooLarge));
        assert_eq!(read(&b"\r\n".repeat(MAX_HEAD)), Err(HttpError::HeadTooLarge));
    }
}
