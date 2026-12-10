//! A push's `git-receive-pack` request read up to its pack, and the
//! `report-status` answer that refuses it
//! (docs/architecture/credentials/broker.md, *Presence*), pure over `Read`
//! and bytes.
//!
//! [`parse`] reads a request body, already de-chunked and decoded, as
//! `gitprotocol-pack(5)` gives it: `*shallow (command-list | push-cert)`
//! through its flush. Each pkt-line is read exactly, never past that flush,
//! into one buffer of at most [`MAX_PKT`] bytes, so what follows (the push
//! options, the pack) is left in the reader to stream on unread;
//! [`Push::consumed`] counts the bytes read. A body of one flush is git's
//! probe before a chunked push ([`Request::Probe`]). A push-cert is read
//! through `push-cert-end` only to name its commands ([`Push::push_cert`]).
//!
//! Stricter than receive-pack wherever the two could read a request
//! differently, so a request is either read as the upstream reads it or
//! refused: capabilities only on the first command or the push-cert line,
//! shallow lines only before them, no empty pkt-line (`0004`), object ids
//! of the negotiated `object-format` (sha1, 40 hex digits, by default),
//! full ref names (`refs/…`) of at most [`MAX_REF`] bytes with no space or
//! control character, at most [`MAX_COMMANDS`] commands and
//! [`MAX_COMMAND_LIST`] bytes in all. Errors from the reader pass through
//! as [`Error::Io`]; a body that ends early is [`Error::Malformed`].
//!
//! [`report`] answers every command `ng`, as one refused ref refuses the
//! push: `unpack ok`, an `ng <ref> <reason>` per command, a flush; inside
//! side-band channel 1 when negotiated, after the reason on channel 2,
//! which git prints as `remote: …`. An `ng` reason is one line of at most
//! [`MAX_REASON`] bytes, the reason cut before its `do`; channel 2 carries
//! both uncut. `ng` lines read the same under
//! `report-status-v2`, which only adds options to `ok` lines.

use std::fmt;
use std::io::{self, Read};

use crate::credentials::claim::RefOp;

pub const MAX_PKT: usize = 65520;
pub const MAX_COMMANDS: usize = 10_000;
pub const MAX_COMMAND_LIST: u64 = 4 * 1024 * 1024;
pub const MAX_REF: usize = 4096;
pub const MAX_REASON: usize = 400;
pub const RESULT_TYPE: &str = "application/x-git-receive-pack-result";
pub const OTHER_REFUSED: &str = "another ref of this push was refused";

const SIDE_BAND_MAX: usize = 1000;
const FLUSH: &[u8] = b"0000";
const PUSH_CERT: &[u8] = b"push-cert";
const PUSH_CERT_END: &[u8] = b"push-cert-end";
const SIGNATURE: &[u8] = b"-----BEGIN ";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    fn hex_len(self) -> usize {
        match self {
            ObjectFormat::Sha1 => 40,
            ObjectFormat::Sha256 => 64,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    pub report_status: bool,
    pub report_status_v2: bool,
    pub side_band_64k: bool,
    pub side_band: bool,
    pub atomic: bool,
    pub push_options: bool,
    pub quiet: bool,
    pub object_format: Option<ObjectFormat>,
}

impl Capabilities {
    fn parse(list: &[u8]) -> Result<Capabilities, String> {
        let list = std::str::from_utf8(list).map_err(|_| "capabilities that aren't UTF-8".to_string())?;
        let mut caps = Capabilities::default();
        for cap in list.split(' ').filter(|c| !c.is_empty()) {
            match cap {
                "report-status" => caps.report_status = true,
                "report-status-v2" => caps.report_status_v2 = true,
                "side-band-64k" => caps.side_band_64k = true,
                "side-band" => caps.side_band = true,
                "atomic" => caps.atomic = true,
                "push-options" => caps.push_options = true,
                "quiet" => caps.quiet = true,
                "object-format=sha1" => caps.object_format = Some(ObjectFormat::Sha1),
                "object-format=sha256" => caps.object_format = Some(ObjectFormat::Sha256),
                _ if cap.starts_with("object-format=") => {
                    return Err(format!("`{}`: only sha1 or sha256", printable(cap.as_bytes())));
                }
                _ => {}
            }
        }
        Ok(caps)
    }

    fn band_max(&self) -> Option<usize> {
        match (self.side_band_64k, self.side_band) {
            (true, _) => Some(MAX_PKT),
            (false, true) => Some(SIDE_BAND_MAX),
            (false, false) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub old: String,
    pub new: String,
    pub name: String,
}

impl Command {
    pub fn op(&self) -> RefOp {
        if is_zero(&self.new) {
            RefOp::Delete
        } else if is_zero(&self.old) {
            RefOp::Create
        } else {
            RefOp::Update
        }
    }
}

fn is_zero(oid: &str) -> bool {
    oid.bytes().all(|b| b == b'0')
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Push {
    pub shallow: Vec<String>,
    pub commands: Vec<Command>,
    pub caps: Capabilities,
    pub push_cert: bool,
    pub consumed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Probe,
    Push(Push),
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Malformed { why: String, seen: Push },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => e.fmt(f),
            Error::Malformed { why, .. } => f.write_str(why),
        }
    }
}

enum Fail {
    Io(io::Error),
    Bad(String),
}

impl From<String> for Fail {
    fn from(why: String) -> Fail {
        Fail::Bad(why)
    }
}

pub fn parse<R: Read>(r: &mut R) -> Result<Request, Error> {
    let mut push = Push::default();
    match read_request(r, &mut push) {
        Ok(true) => Ok(Request::Probe),
        Ok(false) => Ok(Request::Push(push)),
        Err(Fail::Io(e)) => Err(Error::Io(e)),
        Err(Fail::Bad(why)) => Err(Error::Malformed { why, seen: push }),
    }
}

struct Lines<'a, R> {
    r: &'a mut R,
    buf: Vec<u8>,
}

impl<R: Read> Lines<'_, R> {
    fn fill(&mut self, consumed: &mut u64) -> Result<(), Fail> {
        let mut at = 0;
        while at < self.buf.len() {
            match self.r.read(&mut self.buf[at..]) {
                Ok(0) => return Err(Fail::Bad("the body ends inside the command list".into())),
                Ok(n) => {
                    at += n;
                    *consumed += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Fail::Io(e)),
            }
        }
        Ok(())
    }

    fn next(&mut self, consumed: &mut u64) -> Result<Option<&[u8]>, Fail> {
        self.buf.resize(4, 0);
        self.fill(consumed)?;
        let len = std::str::from_utf8(&self.buf)
            .ok()
            .filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .and_then(|s| usize::from_str_radix(s, 16).ok())
            .ok_or_else(|| format!("a pkt-line length `{}` that isn't 4 hex digits", printable(&self.buf)))?;
        match len {
            0 => return Ok(None),
            1..=4 => return Err(format!("a pkt-line of length {len}").into()),
            _ if len > MAX_PKT => return Err(format!("a pkt-line over {MAX_PKT} bytes").into()),
            _ => {}
        }
        if *consumed + (len - 4) as u64 > MAX_COMMAND_LIST {
            return Err(format!("a command list over {MAX_COMMAND_LIST} bytes").into());
        }
        self.buf.resize(len - 4, 0);
        self.fill(consumed)?;
        if self.buf.last() == Some(&b'\n') {
            self.buf.pop();
        }
        Ok(Some(&self.buf))
    }
}

fn read_request<R: Read>(r: &mut R, push: &mut Push) -> Result<bool, Fail> {
    let mut lines = Lines { r, buf: Vec::with_capacity(MAX_PKT) };
    let mut hex_len = None;
    let mut started = false;
    while let Some(line) = lines.next(&mut push.consumed)? {
        if !started && let Some(oid) = line.strip_prefix(b"shallow ") {
            push.shallow.push(object_id(oid, &mut hex_len)?);
            continue;
        }
        let (command, caps) = match line.iter().position(|&b| b == 0) {
            Some(nul) => (&line[..nul], Some(&line[nul + 1..])),
            None => (line, None),
        };
        if started && caps.is_some() {
            return Err(format!("capabilities past the first command (`{}`)", printable(command)).into());
        }
        if !started {
            started = true;
            push.caps = caps.map(Capabilities::parse).transpose()?.unwrap_or_default();
            let want = push.caps.object_format.unwrap_or(ObjectFormat::Sha1).hex_len();
            if hex_len.is_some_and(|n| n != want) {
                return Err(format!("shallow object ids that aren't {want} hex digits").into());
            }
            hex_len = Some(want);
            if command == PUSH_CERT {
                push.push_cert = true;
                read_cert(&mut lines, push, &mut hex_len)?;
                continue;
            }
        }
        add_command(push, command, &mut hex_len)?;
    }
    if started || !push.shallow.is_empty() {
        return Ok(false);
    }
    let mut past = [0u8; 1];
    loop {
        match lines.r.read(&mut past) {
            Ok(0) => return Ok(true),
            Ok(_) => return Err(Fail::Bad("bytes past a command list with no command".into())),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Fail::Io(e)),
        }
    }
}

fn read_cert<R: Read>(lines: &mut Lines<'_, R>, push: &mut Push, hex_len: &mut Option<usize>) -> Result<(), Fail> {
    #[derive(PartialEq)]
    enum At {
        Header,
        Commands,
        Signature,
    }
    let mut at = At::Header;
    loop {
        let Some(line) = lines.next(&mut push.consumed)? else {
            return Err(Fail::Bad("a flush inside the push-cert".into()));
        };
        if line == PUSH_CERT_END {
            return Ok(());
        }
        match at {
            At::Header if line.is_empty() => at = At::Commands,
            At::Commands if line.starts_with(SIGNATURE) => at = At::Signature,
            At::Commands => add_command(push, line, hex_len)?,
            At::Header | At::Signature => {}
        }
    }
}

fn add_command(push: &mut Push, line: &[u8], hex_len: &mut Option<usize>) -> Result<(), Fail> {
    if push.commands.len() == MAX_COMMANDS {
        return Err(format!("more than {MAX_COMMANDS} commands").into());
    }
    let not_command = || format!("`{}` isn't `<old-id> <new-id> <ref>`", printable(line));
    let mut parts = line.splitn(3, |&b| b == b' ');
    let (Some(old), Some(new), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
        return Err(not_command().into());
    };
    let old = object_id(old, hex_len).map_err(|_| not_command())?;
    let new = object_id(new, hex_len).map_err(|_| not_command())?;
    let name = ref_name(name)?;
    push.commands.push(Command { old, new, name });
    Ok(())
}

fn object_id(hex: &[u8], hex_len: &mut Option<usize>) -> Result<String, String> {
    let bad = || format!("`{}` isn't an object id", printable(hex));
    if !matches!(hex.len(), 40 | 64) || !hex.iter().all(u8::is_ascii_hexdigit) {
        return Err(bad());
    }
    match *hex_len {
        Some(n) if n != hex.len() => return Err(format!("object ids of {n} and {} hex digits", hex.len())),
        _ => *hex_len = Some(hex.len()),
    }
    String::from_utf8(hex.to_vec()).map_err(|_| bad())
}

fn ref_name(name: &[u8]) -> Result<String, String> {
    if name.len() > MAX_REF {
        return Err(format!("a ref name over {MAX_REF} bytes"));
    }
    let name = std::str::from_utf8(name).map_err(|_| format!("ref `{}` isn't UTF-8", printable(name)))?;
    if name.chars().any(|c| c == ' ' || c.is_control()) {
        return Err(format!("ref `{}` holds a space or a control character", printable(name.as_bytes())));
    }
    if !name.starts_with("refs/") {
        return Err(format!("`{name}` isn't a full ref (`refs/…`)"));
    }
    Ok(name.to_string())
}

fn printable(bytes: &[u8]) -> String {
    const SHOWN: usize = 80;
    let s: String = String::from_utf8_lossy(&bytes[..bytes.len().min(SHOWN)])
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if bytes.len() > SHOWN { format!("{s}…") } else { s }
}

pub fn report(
    caps: &Capabilities,
    commands: &[Command],
    refused: Option<&str>,
    reason: &str,
    todo: Option<&str>,
) -> Option<Vec<u8>> {
    if !(caps.report_status || caps.report_status_v2) || commands.is_empty() {
        return None;
    }
    let (full, reason) = ng_reason(reason, todo);
    let mut status = Vec::new();
    pkt_line(&mut status, b"unpack ok\n");
    for c in commands {
        let why = match refused {
            Some(r) if r != c.name => OTHER_REFUSED,
            _ => &reason,
        };
        pkt_line(&mut status, format!("ng {} {why}\n", c.name).as_bytes());
    }
    status.extend_from_slice(FLUSH);
    let Some(max) = caps.band_max() else { return Some(status) };
    let mut out = Vec::new();
    band(&mut out, 2, format!("devsandbox: {full}\n").as_bytes(), max);
    band(&mut out, 1, &status, max);
    out.extend_from_slice(FLUSH);
    Some(out)
}

pub fn response(report: &[u8], close: bool) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {RESULT_TYPE}\r\nCache-Control: no-cache\r\nContent-Length: {}\r\n",
        report.len()
    )
    .into_bytes();
    if close {
        out.extend_from_slice(b"Connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(report);
    out
}

const CUT: &str = "…";

fn ng_reason(reason: &str, todo: Option<&str>) -> (String, String) {
    let reason = match flat(reason) {
        r if r.is_empty() => "refused".to_string(),
        r => r,
    };
    let tail = todo.map(flat).filter(|t| !t.is_empty()).map(|t| format!(" ({t})")).unwrap_or_default();
    let full = format!("{reason}{tail}");
    let short = match full.len() <= MAX_REASON {
        true => full.clone(),
        false if !tail.is_empty() && tail.len() + CUT.len() < MAX_REASON => {
            format!("{}{CUT}{tail}", cut(&reason, MAX_REASON - tail.len() - CUT.len()))
        }
        false => cut(&full, MAX_REASON).to_string(),
    };
    (full, short)
}

fn flat(s: &str) -> String {
    let flat: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    flat.trim().to_string()
}

fn cut(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].trim_end()
}

fn band(out: &mut Vec<u8>, channel: u8, data: &[u8], max: usize) {
    for chunk in data.chunks(max - 5) {
        let mut line = Vec::with_capacity(chunk.len() + 1);
        line.push(channel);
        line.extend_from_slice(chunk);
        pkt_line(out, &line);
    }
}

fn pkt_line(out: &mut Vec<u8>, data: &[u8]) {
    debug_assert!(data.len() + 4 <= MAX_PKT, "a pkt-line over {MAX_PKT} bytes");
    out.extend_from_slice(format!("{:04x}", data.len() + 4).as_bytes());
    out.extend_from_slice(data);
}

#[cfg(test)]
pub(crate) mod tests;
