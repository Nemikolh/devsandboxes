//! The `channel::ENDPOINT` stream's handshake (docs/architecture/helper/protocol.md,
//! _Endpoints_), shared by the host and the helper (devsbd includes it via
//! `#[path]`; std only, its JSON through `rpc.rs`'s codec). The host writes
//! one [`Request`] line naming the in-container socket; the helper dials it
//! and answers one line, `{"ok":true}` or `{"error":"<why>"}`. After `ok` the
//! stream is the socket's bytes both ways; after an error the helper closes.

use std::io::{self, Read};

use super::rpc::{decode_json, encode_json, Json, Obj};

/// Upper bound on either handshake line, newline included.
pub const MAX_LINE: usize = 4096;

/// The host's line: the in-container socket to dial.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub socket: String,
}

impl Request {
    pub fn encode(&self) -> Vec<u8> {
        line(Obj::new().with("socket", self.socket.as_str()))
    }

    /// One line, its `\n` included; the socket path is checked
    /// ([`check_socket`]) since the helper dials whatever it names.
    pub fn parse(line: &[u8]) -> Result<Request, String> {
        let obj = parse_obj(line, "endpoint request")?;
        let socket = obj.str("socket").ok_or("endpoint request without a `socket` string")?;
        check_socket(socket)?;
        Ok(Request { socket: socket.to_string() })
    }
}

/// The helper's line: `Ok` once the socket is dialed, else why not.
pub fn encode_answer(answer: &Result<(), String>) -> Vec<u8> {
    match answer {
        Ok(()) => line(Obj::new().with("ok", true)),
        Err(why) => line(Obj::new().with("error", why.as_str())),
    }
}

/// `Ok(Err(why))` is the helper's refusal; `Err` a line that isn't an answer.
pub fn parse_answer(line: &[u8]) -> Result<Result<(), String>, String> {
    let obj = parse_obj(line, "endpoint answer")?;
    if let Some(why) = obj.str("error") {
        return Ok(Err(why.to_string()));
    }
    match obj.bool("ok") {
        Some(true) => Ok(Ok(())),
        _ => Err("endpoint answer is neither `ok` nor `error`".into()),
    }
}

/// Absolute, no `..` segment, no NUL: the same rule `src/endpoints.rs`
/// applies to a feature's declaration, checked again where the path is
/// dialed.
pub fn check_socket(socket: &str) -> Result<(), String> {
    if !socket.starts_with('/') || socket.contains('\0') || socket.split('/').any(|seg| seg == "..") {
        return Err(format!("endpoint socket `{}` must be an absolute path without `..`", socket.escape_debug()));
    }
    Ok(())
}

/// Read one handshake line off `r` a byte at a time, so nothing past its
/// newline is taken (the socket's bytes follow the answer).
pub fn read_line(r: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while line.last() != Some(&b'\n') {
        if line.len() == MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("no endpoint line in the first {MAX_LINE} bytes")));
        }
        match r.read(&mut byte) {
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside its endpoint line")),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(line)
}

fn line(obj: Obj) -> Vec<u8> {
    let mut out = encode_json(&Json::Obj(obj)).into_bytes();
    out.push(b'\n');
    out
}

fn parse_obj(line: &[u8], what: &str) -> Result<Obj, String> {
    if line.len() > MAX_LINE {
        return Err(format!("{what} longer than {MAX_LINE} bytes"));
    }
    let text = std::str::from_utf8(line).map_err(|_| format!("{what} is not utf-8"))?;
    let text = text.strip_suffix('\n').ok_or_else(|| format!("{what} without its newline"))?;
    match decode_json(text).map_err(|e| format!("{what}: {e}"))? {
        Json::Obj(obj) => Ok(obj),
        _ => Err(format!("{what} is not a JSON object")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn request_round_trips_and_has_its_wire_shape() {
        let req = Request { socket: "/run/zidane/agent.sock".into() };
        assert_eq!(req.encode(), b"{\"socket\":\"/run/zidane/agent.sock\"}\n");
        assert_eq!(Request::parse(&req.encode()).unwrap(), req);
    }

    #[test]
    fn request_rejects_bad_sockets_and_bad_lines() {
        for socket in ["relative.sock", "/run/../etc/x", "/run/a\0b", ""] {
            let line = Request { socket: socket.into() }.encode();
            assert!(Request::parse(&line).is_err(), "{socket:?}");
        }
        for line in [&b"{\"socket\":\"/a\"}"[..], b"[]\n", b"{}\n", b"{\"socket\":1}\n", b"\xff\n"] {
            assert!(Request::parse(line).is_err(), "{line:?}");
        }
        let long = Request { socket: format!("/{}", "a".repeat(MAX_LINE)) }.encode();
        assert!(Request::parse(&long).unwrap_err().contains("longer than"));
    }

    #[test]
    fn answers_round_trip() {
        assert_eq!(encode_answer(&Ok(())), b"{\"ok\":true}\n");
        assert_eq!(parse_answer(&encode_answer(&Ok(()))).unwrap(), Ok(()));
        let refused = Err("connection refused".to_string());
        assert_eq!(encode_answer(&refused), b"{\"error\":\"connection refused\"}\n");
        assert_eq!(parse_answer(&encode_answer(&refused)).unwrap(), refused);
        for line in [&b"{}\n"[..], b"{\"ok\":false}\n", b"ok\n"] {
            assert!(parse_answer(line).is_err(), "{line:?}");
        }
    }

    #[test]
    fn read_line_stops_at_the_newline_and_is_bounded() {
        let mut r = Cursor::new(b"{\"ok\":true}\nraw bytes".to_vec());
        assert_eq!(read_line(&mut r).unwrap(), b"{\"ok\":true}\n");
        let mut rest = String::new();
        r.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "raw bytes");

        let err = read_line(&mut Cursor::new(vec![b'a'; MAX_LINE + 1])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let err = read_line(&mut Cursor::new(b"{\"ok\"".to_vec())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
