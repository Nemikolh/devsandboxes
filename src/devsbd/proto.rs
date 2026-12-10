//! Frame protocol between the host (`devsandbox`) and the in-container helper
//! (`devsbd bridge`), over `exec -i` stdio (docs/architecture/helper/protocol.md). One file
//! shared by both crates (devsbd includes it via `#[path]`) so the two sides
//! can't drift; std-only because devsbd has no dependencies.
//!
//! Wire format, little-endian, one byte stream per direction:
//! `u32 stream | u8 kind | u32 len | payload[len]`. Control frames (`Hello`,
//! `Ping`, `Pong`, `Caps`, `PortQuery`, `PortInfo`) use stream 0; the daemon
//! allocates stream ids from 1 for the connections it accepts.
//!
//! Kinds: 0 `Hello` · 1 `Open` · 2 `Data` · 3 `Close` · 4 `Ping` · 5 `Pong` ·
//! 6 `Quit` · 7 `Connect` · 8 `Window` · 9 `Eof` · 10 `Caps` · 11 `PortQuery` ·
//! 12 `PortInfo` · 13 `Accept` · 14 `Handoff`. 7–12 are the additive port-forwarding frames
//! (see docs/architecture/daemon/forwards.md); older peers skip them as unknown
//! kinds.
//!
//! **Frozen across versions:** the header layout, `Hello`'s leading `u32`
//! version, and `Quit`. An outdated daemon must still understand the `Quit` a
//! newer one sends to replace it, and a `Hello` from either side must still
//! decode its `version` far enough to report a mismatch — even if the rest of
//! the payload has a shape this build doesn't recognize. Unknown frame kinds
//! are skipped, so a later build can add frames without a `VERSION` bump.

use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};

/// Bumped on any incompatible wire change. Host and helper ship together, so
/// a mismatch means a stale helper left in a still-running container.
pub const VERSION: u32 = 1;

/// Process exit code `devsbd bridge` uses when its handshake with the daemon
/// fails on a protocol version mismatch (as opposed to any other error, which
/// exits 1). The host reads this after the bridge's stdout hits EOF to classify
/// the failure as a mismatch without string-matching stderr, so it can stop
/// retrying that container until it leaves the running set (a restart rewrites
/// the helper). Distinct from the argv-usage code (2).
pub const MISMATCH_EXIT: i32 = 3;

/// Upper bound on one frame's payload. Agent messages are small; the cap
/// turns stray bytes on the stream (e.g. a shell banner on stdout) into an
/// error rather than a multi-GiB allocation.
pub const MAX_PAYLOAD: u32 = 1 << 20;

/// `Open` channel ids. Reserved up front so API proxying later adds a
/// channel, not a protocol change.
pub mod channel {
    pub const SSH_AGENT: u8 = 1;
    /// One connection to a credential-broker listener in the container
    /// (`devsbd/src/broker.rs`), its [`ProxyHeader`](super::ProxyHeader) in
    /// the stream's first bytes, then the client's bytes both ways. Only
    /// opened toward a host that advertised `caps::HTTP_PROXY`.
    pub const HTTP_PROXY: u8 = 2;
    /// A notification record from the outbox (`notify.rs`): the daemon sends
    /// the record then `Eof`; the host replies `notify::REPLY_OK`. Only opened
    /// toward a host that advertised `caps::NOTIFY`.
    pub const NOTIFY: u8 = 3;
    /// A dispatcher's control request (`control.rs`): the daemon sends the
    /// encoded request then `Eof`; the host replies with the encoded response
    /// and closes. Only opened toward a host that advertised `caps::CONTROL`.
    pub const CONTROL: u8 = 4;
    /// One host → daemon request (`rpc.rs`): opened by the host (high-bit
    /// id) toward a daemon that advertised `caps::RPC`; records both ways,
    /// the caller half-closes with `Eof` when it has no more input.
    pub const RPC: u8 = 5;
    /// A connection to a host daemon's API (JSON lines,
    /// docs/reference/api.md), between two hosts' `serve::fleet::link` ends:
    /// the opener sends one `Open` per connection to its socket, the
    /// answerer connects it to a daemon. Only opened toward a peer that
    /// advertised `caps::API`; never used with a container.
    pub const API: u8 = 6;
    /// One bulk transfer between two hosts' `serve::fleet::link` ends (a
    /// header line, the body, a one-line answer: `serve::fleet::transfer`),
    /// opened by either end toward a peer that advertised `caps::TRANSFER`;
    /// never used with a container.
    pub const TRANSFER: u8 = 7;
    /// An interactive terminal between two hosts' `serve::fleet::link`
    /// ends, its attach header in the stream's first bytes; opened toward a
    /// peer that advertised `caps::PTY`; never used with a container.
    pub const PTY: u8 = 8;
    /// A forward's bridge between two hosts' `serve::fleet::link` ends (its
    /// `Connect` streams inside), its target in the stream's first bytes;
    /// opened toward a peer that advertised `caps::TUNNEL`; never used with a
    /// container.
    pub const TUNNEL: u8 = 9;
    /// One ssh-agent connection between two hosts' `serve::fleet::link`
    /// ends: the flowing sibling of the containers' legacy `SSH_AGENT`,
    /// opened toward a peer that advertised `caps::AGENT`; never used with a
    /// container.
    pub const AGENT: u8 = 10;
    /// A routed stream between two hosts' `serve::fleet::link` ends: a
    /// header naming its origin, destination, inner channel and path, then
    /// the origin's proof (`serve::fleet::route`), spliced on by each relay;
    /// opened toward a peer that advertised `caps::ROUTE`; never used with a
    /// container.
    pub const ROUTE: u8 = 11;
    /// One connection to an instance endpoint's in-container unix socket
    /// (or, with `caps::ENDPOINT_COMMAND`, one spawned command's stdio),
    /// opened by the host (high-bit id) toward a daemon that advertised
    /// `caps::ENDPOINT`: the `endpoint.rs` handshake lines, then the
    /// endpoint's bytes both ways. Also between two hosts'
    /// `serve::fleet::link` ends: one endpoint of an instance the answering
    /// host runs, its request and answer lines (`serve::fleet::endpoint`)
    /// in the stream's first bytes, opened toward a peer that advertised
    /// `caps::ENDPOINT`.
    pub const ENDPOINT: u8 = 12;
    /// A placed instance's credential request between two hosts'
    /// `serve::fleet::link` ends: one request line, one answer line, then
    /// the op's bytes (`serve::fleet::cred`); opened toward a peer that
    /// advertised `caps::CRED`; never used with a container.
    pub const CRED: u8 = 13;

    /// Whether `Open` on `channel` makes a flow-controlled stream (window
    /// credit, `Eof` half-close, its own writer thread, like `Connect`) rather
    /// than a legacy one. A property of the channel, so both ends agree
    /// without a flag on the wire.
    pub const fn flows(channel: u8) -> bool {
        matches!(channel, HTTP_PROXY | RPC | API | TRANSFER | PTY | TUNNEL | AGENT | ROUTE | ENDPOINT | CRED)
    }
}

const KIND_HELLO: u8 = 0;
const KIND_OPEN: u8 = 1;
const KIND_DATA: u8 = 2;
const KIND_CLOSE: u8 = 3;
const KIND_PING: u8 = 4;
const KIND_PONG: u8 = 5;
const KIND_QUIT: u8 = 6;
const KIND_CONNECT: u8 = 7;
const KIND_WINDOW: u8 = 8;
const KIND_EOF: u8 = 9;
const KIND_CAPS: u8 = 10;
const KIND_PORT_QUERY: u8 = 11;
const KIND_PORT_INFO: u8 = 12;
const KIND_ACCEPT: u8 = 13;
const KIND_HANDOFF: u8 = 14;

const HEADER_LEN: usize = 9;

/// Optional capability bits carried in `Caps` (and, later, `Hello`). A missing
/// bit means the peer won't handle the matching frames; unknown bits are
/// ignored, so the set can grow without a `VERSION` bump.
pub mod caps {
    /// Daemon serves `Connect` streams with flow control + half-close.
    pub const TCP_FORWARD: u32 = 1 << 0;
    /// Host serves ssh-agent streams for this bridge.
    pub const SSH_AGENT: u32 = 1 << 1;
    /// Host serves notify streams (`channel::NOTIFY`) for this bridge.
    pub const NOTIFY: u32 = 1 << 2;
    /// Host serves control streams (`channel::CONTROL`) for this bridge.
    pub const CONTROL: u32 = 1 << 3;
    /// Daemon answers `PortQuery` with `PortInfo` (who listens on a port).
    pub const PORT_INFO: u32 = 1 << 4;
    /// Daemon accepts host-opened `channel::RPC` streams.
    pub const RPC: u32 = 1 << 5;
    /// The peer answers `channel::API` streams (a fleet link's answerer).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const API: u32 = 1 << 6;
    /// The peer receives `channel::TRANSFER` streams (both ends of a fleet
    /// link).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const TRANSFER: u32 = 1 << 7;
    /// The peer answers `channel::PTY` streams (a fleet link's end).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const PTY: u32 = 1 << 8;
    /// The peer answers `channel::TUNNEL` streams (a fleet link's end).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const TUNNEL: u32 = 1 << 9;
    /// The peer answers `channel::AGENT` streams (a fleet link's end).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const AGENT: u32 = 1 << 10;
    /// The peer relays or answers `channel::ROUTE` streams (a fleet link's
    /// end).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const ROUTE: u32 = 1 << 11;
    /// Host serves `channel::HTTP_PROXY` streams for this bridge (a daemon
    /// bridge with a broker).
    pub const HTTP_PROXY: u32 = 1 << 12;
    /// Daemon accepts host-opened `channel::ENDPOINT` streams; on a fleet
    /// link, the peer answers them.
    pub const ENDPOINT: u32 = 1 << 13;
    /// Daemon accepts a command (not only a socket) in an `ENDPOINT`
    /// stream's request and spawns it per stream.
    pub const ENDPOINT_COMMAND: u32 = 1 << 14;
    /// The peer answers `channel::CRED` streams (a fleet link's end).
    #[allow(dead_code, reason = "host-only: devsbd never sends it")]
    pub const CRED: u32 = 1 << 15;
}

/// Upper bound on an encoded [`ProxyHeader`], newline included.
pub const MAX_PROXY_HEADER: usize = 300;

/// What an `HTTP_PROXY` stream's first line says it carries: a hint the
/// broker checks against the instance's bound claims, never trusted alone.
/// Wire: `base-url <upstream> <listener port>\n`, `intercept <host>
/// <port>\n` or `lfs <listener port>\n`, single spaces, ports decimal
/// without leading zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyHeader {
    /// Plain HTTP to a base-URL listener: the upstream it stands for, and
    /// its port, the authority a request's `Host` must name.
    BaseUrl { upstream: String, listener: u16 },
    /// A `CONNECT` target on a proxy port (intercept mode).
    Intercept { host: String, port: u16 },
    /// Plain HTTP to the LFS transfers' listener: its port, the authority a
    /// request's `Host` must name.
    Lfs { listener: u16 },
}

impl ProxyHeader {
    pub fn encode(&self) -> Vec<u8> {
        let (mode, host, port) = match self {
            ProxyHeader::BaseUrl { upstream, listener } => ("base-url", upstream, listener),
            ProxyHeader::Intercept { host, port } => ("intercept", host, port),
            ProxyHeader::Lfs { listener } => return format!("lfs {listener}\n").into_bytes(),
        };
        format!("{mode} {host} {port}\n").into_bytes()
    }

    /// One line, its `\n` included.
    pub fn parse(line: &[u8]) -> Result<ProxyHeader, String> {
        if line.len() > MAX_PROXY_HEADER {
            return Err(format!("proxy header longer than {MAX_PROXY_HEADER} bytes"));
        }
        let text = std::str::from_utf8(line).map_err(|_| "proxy header is not utf-8".to_string())?;
        let text = text.strip_suffix('\n').ok_or("proxy header without its newline")?;
        let fields: Vec<&str> = text.split(' ').collect();
        if let ["lfs", port] = fields[..] {
            return parse_port(port).map(|listener| ProxyHeader::Lfs { listener });
        }
        let [mode, host, port] = fields[..] else {
            return Err(format!("proxy header `{text}`: want `<mode> <host> <port>`"));
        };
        let host_ok = !host.is_empty() && host.len() <= 255 && host.bytes().all(|b| b.is_ascii_graphic());
        if !host_ok {
            return Err(format!("proxy header host `{host}`"));
        }
        let port = parse_port(port)?;
        let host = host.to_string();
        match mode {
            "base-url" => Ok(ProxyHeader::BaseUrl { upstream: host, listener: port }),
            "intercept" => Ok(ProxyHeader::Intercept { host, port }),
            _ => Err(format!("proxy header mode `{mode}`")),
        }
    }

    /// Read the header off `r` one byte at a time, so nothing past its
    /// newline is taken (the client's bytes follow), and parse it.
    pub fn read(r: &mut impl Read) -> io::Result<ProxyHeader> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while line.last() != Some(&b'\n') {
            if line.len() == MAX_PROXY_HEADER {
                return Err(invalid(&format!("no proxy header in the first {MAX_PROXY_HEADER} bytes")));
            }
            match r.read(&mut byte) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended inside its proxy header")),
                Ok(_) => line.push(byte[0]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        ProxyHeader::parse(&line).map_err(|e| invalid(&e))
    }
}

fn parse_port(port: &str) -> Result<u16, String> {
    match port.parse::<u16>() {
        Ok(p) if p != 0 && port.bytes().all(|b| b.is_ascii_digit()) && !port.starts_with('0') => Ok(p),
        _ => Err(format!("proxy header port `{port}`")),
    }
}

/// Upper bound on the processes one `PortInfo` lists; the helper stops
/// collecting there, the decoder rejects more.
pub const MAX_PORT_PROCS: usize = 64;

/// Starting per-direction credit for a flow-controlled stream: a sender may
/// have this many bytes outstanding before a `Window` grants more. Sized so a
/// single stalled reader can't starve the mux yet bulk transfers stay full.
pub const INITIAL_WINDOW: u32 = 256 * 1024;

/// The `Close` reason for an `Open` refused by a capacity cap (the mux's
/// stream caps, or a receiver out of handler slots): the opener may retry
/// the same `Open` shortly, unlike any other refusal.
pub const REFUSED_BUSY: &str = "busy";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Frame {
    /// First frame each way. `hash` is the sender's build hash (informational;
    /// only `version` must match). `caps` is a bitset of optional capabilities
    /// (0 today; unknown bits ignored). Wire layout:
    /// `u32 version | u8 hash_len | hash | u32 caps`, trailing bytes ignored,
    /// so later builds can append fields. Only the leading `version` is frozen.
    Hello { version: u32, hash: String, caps: u32 },
    /// A new stream on `channel`, e.g. an ssh client connected to the agent socket.
    Open { stream: u32, channel: u8 },
    /// The receiver of a flowing `Open` (`channel::flows`) attached `stream`,
    /// ahead of any `Data` on it; a refused one gets `Close` instead. Never
    /// sent for legacy channels. No payload.
    Accept { stream: u32 },
    Data { stream: u32, bytes: Vec<u8> },
    /// Either side is done with `stream`; the peer drops its end. `reason` is an
    /// optional UTF-8 diagnostic (empty = none) the host surfaces, e.g.
    /// `connection refused`; an empty reason encodes to no payload, so it stays
    /// byte-identical to the original `Close` and old peers are unaffected.
    Close { stream: u32, reason: String },
    /// Host asks the daemon to open a TCP stream to `host:port` from inside the
    /// container. `stream` carries the host id (high bit set). Flow-controlled
    /// end to end; see docs/architecture/daemon/forwards.md.
    Connect { stream: u32, host: String, port: u16 },
    /// Flow control: the receiver grants `credit` more bytes it's ready to
    /// accept on `stream`. Batched (one per half-window), not one per chunk.
    Window { stream: u32, credit: u32 },
    /// Half-close: the sender's local side hit EOF on `stream`; the peer
    /// `shutdown(Write)`s its local socket but keeps the other direction open.
    /// `reason` is an optional UTF-8 note on why the sender's side ended
    /// (empty = none, encoded as no payload like the original `Eof`), e.g. a
    /// command endpoint's failure; on a flowing stream the receiver hands it
    /// to the stream's `on_close`. Unlike a `Close` reason it trails all the
    /// sender's data, none of it dropped.
    Eof { stream: u32, reason: String },
    /// Host capabilities, sent once on stream 0 right after the handshake. Lets
    /// the daemon route by what this host supports; passes through the bridge
    /// verbatim. An old daemon skips this unknown kind.
    Caps(u32),
    /// Host asks the daemon which processes listen on TCP `port` in the
    /// container; `id` (host-chosen) pairs it with the answer. Only sent to a
    /// daemon that advertised `caps::PORT_INFO`. Wire: `u32 id | u16 port`.
    PortQuery { id: u32, port: u16 },
    /// The daemon's answer to `PortQuery { id }`: `(pid, comm)` per listening
    /// process, deduped, in pid order, at most `MAX_PORT_PROCS`. Wire: `u32 id`
    /// then per process `u32 pid | u8 comm_len | comm`.
    PortInfo { id: u32, procs: Vec<(u32, String)> },
    /// Liveness check; the peer answers `Pong` with the same payload.
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    /// Sent as the first frame on the daemon's control socket by a daemon of a
    /// different build taking over: the running daemon exits. Frozen (see the
    /// module doc).
    Quit,
    /// The first frame on the daemon's control socket from a daemon of a
    /// different build taking over, with an empty manifest: the running
    /// daemon answers `Handoff` with its listening sockets attached
    /// (`SCM_RIGHTS`) and the manifest naming them, one line per fd
    /// (`devsbd/src/handoff.rs`); the newcomer confirms with an empty
    /// `Handoff` once it adopted them, or sends `Quit`. A daemon from before
    /// it skips the unknown kind and gets the `Quit` that follows.
    Handoff(String),
}

impl Frame {
    /// Serialized frame (header + payload), built in one buffer so a writer
    /// shared behind a mutex emits each frame with a single `write_all`.
    pub fn encode(&self) -> Vec<u8> {
        let (stream, kind, payload): (u32, u8, Vec<u8>) = match self {
            Frame::Hello { version, hash, caps } => {
                let mut p = version.to_le_bytes().to_vec();
                p.push(hash.len() as u8);
                p.extend_from_slice(hash.as_bytes());
                p.extend_from_slice(&caps.to_le_bytes());
                (0, KIND_HELLO, p)
            }
            Frame::Open { stream, channel } => (*stream, KIND_OPEN, vec![*channel]),
            Frame::Accept { stream } => (*stream, KIND_ACCEPT, Vec::new()),
            Frame::Data { stream, bytes } => (*stream, KIND_DATA, bytes.clone()),
            Frame::Close { stream, reason } => (*stream, KIND_CLOSE, reason.clone().into_bytes()),
            Frame::Connect { stream, host, port } => {
                let mut p = port.to_le_bytes().to_vec();
                p.push(host.len() as u8);
                p.extend_from_slice(host.as_bytes());
                (*stream, KIND_CONNECT, p)
            }
            Frame::Window { stream, credit } => (*stream, KIND_WINDOW, credit.to_le_bytes().to_vec()),
            Frame::Eof { stream, reason } => (*stream, KIND_EOF, reason.clone().into_bytes()),
            Frame::Caps(c) => (0, KIND_CAPS, c.to_le_bytes().to_vec()),
            Frame::PortQuery { id, port } => {
                let mut p = id.to_le_bytes().to_vec();
                p.extend_from_slice(&port.to_le_bytes());
                (0, KIND_PORT_QUERY, p)
            }
            Frame::PortInfo { id, procs } => {
                let mut p = id.to_le_bytes().to_vec();
                for (pid, comm) in procs.iter().take(MAX_PORT_PROCS) {
                    let comm = truncate_utf8(comm, u8::MAX as usize);
                    p.extend_from_slice(&pid.to_le_bytes());
                    p.push(comm.len() as u8);
                    p.extend_from_slice(comm.as_bytes());
                }
                (0, KIND_PORT_INFO, p)
            }
            Frame::Ping(p) => (0, KIND_PING, p.clone()),
            Frame::Pong(p) => (0, KIND_PONG, p.clone()),
            Frame::Quit => (0, KIND_QUIT, Vec::new()),
            Frame::Handoff(manifest) => (0, KIND_HANDOFF, manifest.clone().into_bytes()),
        };
        let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
        out.extend_from_slice(&stream.to_le_bytes());
        out.push(kind);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }

    fn decode(stream: u32, kind: u8, payload: Vec<u8>) -> io::Result<Option<Frame>> {
        Ok(Some(match kind {
            KIND_HELLO => {
                if payload.len() < 4 {
                    return Err(invalid("short Hello"));
                }
                let version = u32::from_le_bytes(payload[..4].try_into().unwrap());
                if version != VERSION {
                    return Ok(Some(Frame::Hello { version, hash: String::new(), caps: 0 }));
                }
                let Some((&hash_len, rest)) = payload[4..].split_first() else {
                    return Err(invalid("truncated Hello"));
                };
                let hash_len = hash_len as usize;
                if rest.len() < hash_len + 4 {
                    return Err(invalid("truncated Hello"));
                }
                let hash = String::from_utf8(rest[..hash_len].to_vec())
                    .map_err(|_| invalid("Hello hash is not utf-8"))?;
                let caps = u32::from_le_bytes(rest[hash_len..hash_len + 4].try_into().unwrap());
                Frame::Hello { version, hash, caps }
            }
            KIND_OPEN => match payload[..] {
                [channel] => Frame::Open { stream, channel },
                _ => return Err(invalid("Open payload must be one channel byte")),
            },
            KIND_ACCEPT => Frame::Accept { stream },
            KIND_DATA => Frame::Data { stream, bytes: payload },
            KIND_CLOSE => Frame::Close {
                stream,
                reason: String::from_utf8_lossy(&payload).into_owned(),
            },
            KIND_CONNECT => {
                if payload.len() < 3 {
                    return Err(invalid("short Connect"));
                }
                let port = u16::from_le_bytes(payload[..2].try_into().unwrap());
                let host_len = payload[2] as usize;
                if payload.len() != 3 + host_len {
                    return Err(invalid("Connect host length mismatch"));
                }
                let host = String::from_utf8(payload[3..].to_vec())
                    .map_err(|_| invalid("Connect host is not utf-8"))?;
                if host.is_empty() {
                    return Err(invalid("Connect host is empty"));
                }
                if port == 0 {
                    return Err(invalid("Connect port is 0"));
                }
                Frame::Connect { stream, host, port }
            }
            KIND_WINDOW => match payload[..].try_into() {
                Ok(b) => Frame::Window { stream, credit: u32::from_le_bytes(b) },
                Err(_) => return Err(invalid("Window payload must be four bytes")),
            },
            KIND_EOF => Frame::Eof { stream, reason: String::from_utf8_lossy(&payload).into_owned() },
            KIND_CAPS => match payload[..].try_into() {
                Ok(b) => Frame::Caps(u32::from_le_bytes(b)),
                Err(_) => return Err(invalid("Caps payload must be four bytes")),
            },
            KIND_PORT_QUERY => match payload[..] {
                [a, b, c, d, p0, p1] => Frame::PortQuery {
                    id: u32::from_le_bytes([a, b, c, d]),
                    port: u16::from_le_bytes([p0, p1]),
                },
                _ => return Err(invalid("PortQuery payload must be six bytes")),
            },
            KIND_PORT_INFO => {
                let Some((id, mut rest)) = payload.split_first_chunk::<4>() else {
                    return Err(invalid("short PortInfo"));
                };
                let mut procs = Vec::new();
                while !rest.is_empty() {
                    let Some((pid, after)) = rest.split_first_chunk::<4>() else {
                        return Err(invalid("truncated PortInfo"));
                    };
                    let Some((&len, after)) = after.split_first() else {
                        return Err(invalid("truncated PortInfo"));
                    };
                    let Some((comm, after)) = after.split_at_checked(len as usize) else {
                        return Err(invalid("truncated PortInfo"));
                    };
                    if procs.len() == MAX_PORT_PROCS {
                        return Err(invalid("PortInfo lists too many processes"));
                    }
                    procs.push((u32::from_le_bytes(*pid), String::from_utf8_lossy(comm).into_owned()));
                    rest = after;
                }
                Frame::PortInfo { id: u32::from_le_bytes(*id), procs }
            }
            KIND_PING => Frame::Ping(payload),
            KIND_PONG => Frame::Pong(payload),
            KIND_QUIT => Frame::Quit,
            KIND_HANDOFF => {
                Frame::Handoff(String::from_utf8(payload).map_err(|_| invalid("Handoff manifest is not utf-8"))?)
            }
            _ => return Ok(None),
        }))
    }
}

fn truncate_utf8(s: &str, max: usize) -> &str {
    let mut end = s.len().min(max);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// A peer spoke a different protocol `VERSION` than ours. Carried inside an
/// `InvalidData` `io::Error` so callers can recover the two versions
/// (`version_mismatch`) and phrase a message with the right direction, rather
/// than string-matching. `Display` is generic; the host and bridge format
/// their own container/direction-aware text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionMismatch {
    pub peer: u32,
    pub ours: u32,
}

impl fmt::Display for VersionMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "protocol version {} (peer) != {} (ours)", self.peer, self.ours)
    }
}

impl Error for VersionMismatch {}

pub fn version_mismatch(e: &io::Error) -> Option<&VersionMismatch> {
    e.get_ref()?.downcast_ref::<VersionMismatch>()
}

pub fn write_frame(w: &mut impl Write, frame: &Frame) -> io::Result<()> {
    w.write_all(&frame.encode())?;
    w.flush()
}

/// Read one frame. `Ok(None)` on EOF at a frame boundary (peer went away
/// cleanly); EOF inside a frame is `UnexpectedEof`.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Frame>> {
    loop {
        let mut header = [0u8; HEADER_LEN];
        let mut filled = 0;
        while filled < HEADER_LEN {
            match r.read(&mut header[filled..]) {
                Ok(0) if filled == 0 => return Ok(None),
                Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => filled += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        let stream = u32::from_le_bytes(header[0..4].try_into().unwrap());
        let kind = header[4];
        let len = u32::from_le_bytes(header[5..9].try_into().unwrap());
        if len > MAX_PAYLOAD {
            return Err(invalid(&format!("frame payload {len} exceeds {MAX_PAYLOAD} bytes")));
        }
        let mut payload = vec![0u8; len as usize];
        r.read_exact(&mut payload)?;
        if let Some(frame) = Frame::decode(stream, kind, payload)? {
            return Ok(Some(frame));
        }
    }
}

/// What the peer told us in its `Hello`: its build hash (informational) and its
/// capability bitset (0 from a peer that doesn't advertise any).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Peer {
    pub hash: String,
    pub caps: u32,
}

/// Exchange `Hello`s: send ours (advertising `caps`), then require the peer's
/// first frame to be a `Hello` with our `VERSION`. Returns the peer's hash and
/// advertised caps.
pub fn handshake(r: &mut impl Read, w: &mut impl Write, hash: &str, caps: u32) -> io::Result<Peer> {
    write_frame(w, &Frame::Hello { version: VERSION, hash: hash.to_string(), caps })?;
    match read_frame(r)? {
        Some(Frame::Hello { version: VERSION, hash, caps }) => Ok(Peer { hash, caps }),
        Some(Frame::Hello { version, .. }) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            VersionMismatch { peer: version, ours: VERSION },
        )),
        Some(other) => Err(invalid(&format!("expected Hello, got {other:?}"))),
        None => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed before Hello")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    const UNKNOWN_KIND: u8 = 99;

    fn all_kinds() -> Vec<Frame> {
        vec![
            Frame::Hello { version: VERSION, hash: "ab".repeat(32), caps: 0 },
            Frame::Open { stream: 7, channel: channel::SSH_AGENT },
            Frame::Open { stream: 9, channel: channel::NOTIFY },
            Frame::Open { stream: 11, channel: channel::CONTROL },
            Frame::Data { stream: 7, bytes: b"\x00\x00\x00\x01\x0b".to_vec() },
            Frame::Data { stream: u32::MAX, bytes: Vec::new() },
            Frame::Close { stream: 7, reason: String::new() },
            Frame::Close { stream: 8, reason: "connection refused".into() },
            Frame::Connect { stream: 0x8000_0001, host: "postgres".into(), port: 5432 },
            Frame::Window { stream: 7, credit: INITIAL_WINDOW },
            Frame::Eof { stream: 7, reason: String::new() },
            Frame::Eof { stream: 7, reason: "exited 1: no".into() },
            Frame::Accept { stream: 7 },
            Frame::Caps(caps::TCP_FORWARD | caps::SSH_AGENT | caps::NOTIFY | caps::CONTROL | caps::PORT_INFO),
            Frame::PortQuery { id: 1, port: 8080 },
            Frame::PortInfo { id: 1, procs: Vec::new() },
            Frame::PortInfo { id: u32::MAX, procs: vec![(412, "node".into()), (7, "nginx: worker".into())] },
            Frame::Ping(b"t".to_vec()),
            Frame::Pong(Vec::new()),
            Frame::Quit,
            Frame::Handoff(String::new()),
            Frame::Handoff("ctl\ntcp 41001\n".into()),
        ]
    }

    #[test]
    fn frames_roundtrip_back_to_back() {
        let mut wire = Vec::new();
        for f in all_kinds() {
            write_frame(&mut wire, &f).unwrap();
        }
        let mut r = Cursor::new(wire);
        for f in all_kinds() {
            assert_eq!(read_frame(&mut r).unwrap(), Some(f));
        }
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn header_layout_is_little_endian() {
        let wire = Frame::Data { stream: 0x0102_0304, bytes: b"hi".to_vec() }.encode();
        assert_eq!(wire, [4, 3, 2, 1, KIND_DATA, 2, 0, 0, 0, b'h', b'i']);
    }

    #[test]
    fn frozen_frames_keep_their_bytes() {
        assert_eq!(Frame::Quit.encode(), [0, 0, 0, 0, 6, 0, 0, 0, 0]);
        let hello = Frame::Hello { version: 1, hash: "h".into(), caps: 0 }.encode();
        assert_eq!(hello[..HEADER_LEN + 4], [0, 0, 0, 0, 0, 10, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(hello[HEADER_LEN + 4..], [1, b'h', 0, 0, 0, 0]);
    }

    #[test]
    fn handoff_byte_layout_and_an_old_reader_skips_it_for_the_quit_that_follows() {
        let wire = Frame::Handoff("ctl\n".into()).encode();
        assert_eq!(wire, [0, 0, 0, 0, KIND_HANDOFF, 4, 0, 0, 0, b'c', b't', b'l', b'\n']);
        let mut stream = Frame::Handoff(String::new()).encode();
        stream[4] = UNKNOWN_KIND;
        stream.extend(Frame::Quit.encode());
        assert_eq!(read_frame(&mut Cursor::new(stream)).unwrap(), Some(Frame::Quit));
        let bad = vec![0, 0, 0, 0, KIND_HANDOFF, 1, 0, 0, 0, 0xff];
        assert_eq!(read_frame(&mut Cursor::new(bad)).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn connect_byte_layout() {
        let wire = Frame::Connect { stream: 0x8000_0002, host: "db".into(), port: 5432 }.encode();
        let stream_with_high_bit = [0x02, 0x00, 0x00, 0x80];
        let payload_len = [5, 0, 0, 0];
        let port_5432_le = [0x38, 0x15];
        let host_len = [2];
        let host = *b"db";
        assert_eq!(
            wire,
            [&stream_with_high_bit[..], &[KIND_CONNECT], &payload_len, &port_5432_le, &host_len, &host].concat()
        );
    }

    #[test]
    fn port_query_and_info_byte_layout() {
        let q = Frame::PortQuery { id: 2, port: 8080 }.encode();
        assert_eq!(q, [0, 0, 0, 0, KIND_PORT_QUERY, 6, 0, 0, 0, 2, 0, 0, 0, 0x90, 0x1f]);
        let info = Frame::PortInfo { id: 2, procs: vec![(412, "nc".into())] }.encode();
        let (header, payload_len, id, pid_412_le, comm) =
            ([0, 0, 0, 0, KIND_PORT_INFO], [11, 0, 0, 0], [2, 0, 0, 0], [0x9c, 0x01, 0, 0], [2, b'n', b'c']);
        assert_eq!(info, [&header[..], &payload_len, &id, &pid_412_le, &comm].concat());
    }

    #[test]
    fn port_info_comm_is_cut_at_a_char_boundary_not_wrapped_and_decodes_lossily() {
        let long_comm = "é".repeat(200);
        let wire = Frame::PortInfo { id: 1, procs: vec![(1, long_comm)] }.encode();
        let Some(Frame::PortInfo { procs, .. }) = read_frame(&mut Cursor::new(wire)).unwrap() else {
            panic!("want PortInfo")
        };
        assert_eq!(procs[0].1, "é".repeat(127));

        let wire = vec![0, 0, 0, 0, KIND_PORT_INFO, 10, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0, 1, 0xff];
        assert_eq!(
            read_frame(&mut Cursor::new(wire)).unwrap(),
            Some(Frame::PortInfo { id: 1, procs: vec![(5, "\u{fffd}".into())] })
        );
    }

    #[test]
    fn malformed_port_frames_rejected() {
        let mut short_query = Frame::PortQuery { id: 1, port: 1 }.encode();
        short_query[5] = 5;
        short_query.truncate(HEADER_LEN + 5);
        let short_info = vec![0, 0, 0, 0, KIND_PORT_INFO, 3, 0, 0, 0, 1, 0, 0];
        let comm_len_past_the_payload_end = vec![0, 0, 0, 0, KIND_PORT_INFO, 9, 0, 0, 0, 1, 0, 0, 0, 5, 0, 0, 0, 9];
        let too_many = {
            let procs = vec![(1u32, String::new()); MAX_PORT_PROCS + 1];
            let mut p = 1u32.to_le_bytes().to_vec();
            for (pid, _) in &procs {
                p.extend_from_slice(&pid.to_le_bytes());
                p.push(0);
            }
            let mut w = vec![0, 0, 0, 0, KIND_PORT_INFO];
            w.extend_from_slice(&(p.len() as u32).to_le_bytes());
            w.extend_from_slice(&p);
            w
        };
        for wire in [short_query, short_info, comm_len_past_the_payload_end, too_many] {
            let err = read_frame(&mut Cursor::new(wire)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn window_byte_layout() {
        let wire = Frame::Window { stream: 7, credit: INITIAL_WINDOW }.encode();
        let (stream, payload_len, credit_262144_le) = ([7, 0, 0, 0], [4, 0, 0, 0], [0x00, 0x00, 0x04, 0x00]);
        assert_eq!(wire, [&stream[..], &[KIND_WINDOW], &payload_len, &credit_262144_le].concat());
    }

    #[test]
    fn an_empty_reason_close_is_byte_identical_to_the_original_close() {
        let bare = Frame::Close { stream: 4, reason: String::new() }.encode();
        assert_eq!(bare, [4, 0, 0, 0, KIND_CLOSE, 0, 0, 0, 0]);

        let with_reason = Frame::Close { stream: 4, reason: "refused".into() }.encode();
        assert_eq!(
            read_frame(&mut Cursor::new(with_reason)).unwrap(),
            Some(Frame::Close { stream: 4, reason: "refused".into() })
        );

        assert_eq!(
            read_frame(&mut Cursor::new(bare)).unwrap(),
            Some(Frame::Close { stream: 4, reason: String::new() })
        );
        assert_eq!(Frame::Eof { stream: 4, reason: String::new() }.encode(), [4, 0, 0, 0, KIND_EOF, 0, 0, 0, 0], "Eof too");
    }

    #[test]
    fn a_garbled_close_reason_decodes_lossily_instead_of_failing_the_teardown() {
        let mut wire = vec![4, 0, 0, 0, KIND_CLOSE, 2, 0, 0, 0];
        wire.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(
            read_frame(&mut Cursor::new(wire)).unwrap(),
            Some(Frame::Close { stream: 4, reason: "\u{fffd}\u{fffd}".into() })
        );
    }

    #[test]
    fn malformed_connect_and_window_rejected() {
        let base = Frame::Connect { stream: 0x8000_0001, host: "db".into(), port: 80 }.encode();
        let mut missing_host_len = base.clone();
        missing_host_len[5..9].copy_from_slice(&2u32.to_le_bytes());
        missing_host_len.truncate(HEADER_LEN + 2);
        let empty_host = {
            let mut w = vec![0x01, 0x00, 0x00, 0x80, KIND_CONNECT, 3, 0, 0, 0];
            w.extend_from_slice(&80u16.to_le_bytes());
            w.push(0);
            w
        };
        let bad_utf8 = {
            let mut w = vec![0x01, 0x00, 0x00, 0x80, KIND_CONNECT, 4, 0, 0, 0];
            w.extend_from_slice(&80u16.to_le_bytes());
            w.push(1);
            w.push(0xff);
            w
        };
        let mut port_zero = base.clone();
        port_zero[HEADER_LEN..HEADER_LEN + 2].copy_from_slice(&0u16.to_le_bytes());
        let mut three_byte_window = Frame::Window { stream: 1, credit: 1 }.encode();
        three_byte_window[5..9].copy_from_slice(&3u32.to_le_bytes());
        three_byte_window.truncate(HEADER_LEN + 3);

        for wire in [missing_host_len, empty_host, bad_utf8, port_zero, three_byte_window] {
            let err = read_frame(&mut Cursor::new(wire)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    struct Trickle(Cursor<Vec<u8>>);
    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(1);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn short_reads_reassemble() {
        let f = Frame::Data { stream: 3, bytes: vec![9; 100] };
        let mut r = Trickle(Cursor::new(f.encode()));
        assert_eq!(read_frame(&mut r).unwrap(), Some(f));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn truncated_frames_are_unexpected_eof() {
        let wire = Frame::Data { stream: 1, bytes: b"abc".to_vec() }.encode();
        for cut in [1, HEADER_LEN - 1, HEADER_LEN, wire.len() - 1] {
            let err = read_frame(&mut Cursor::new(&wire[..cut])).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof, "cut at {cut}");
        }
    }

    #[test]
    fn rejects_oversized_and_malformed() {
        let mut big = Frame::Data { stream: 1, bytes: Vec::new() }.encode();
        big[5..9].copy_from_slice(&(MAX_PAYLOAD + 1).to_le_bytes());
        let mut open = Frame::Open { stream: 1, channel: 1 }.encode();
        open[5] = 2;
        open.push(0);
        let shell_banner = b"Welcome to Ubuntu 24.04 LTS\n".to_vec();
        let mut hello_with_only_the_version = vec![0, 0, 0, 0, KIND_HELLO, 4, 0, 0, 0];
        hello_with_only_the_version.extend_from_slice(&VERSION.to_le_bytes());
        for wire in [big, open, shell_banner, hello_with_only_the_version] {
            let err = read_frame(&mut Cursor::new(wire)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn unknown_kinds_are_skipped_mid_stream() {
        let mut unknown = Frame::Data { stream: 9, bytes: b"future".to_vec() }.encode();
        unknown[4] = UNKNOWN_KIND;
        let mut wire = Frame::Ping(b"a".to_vec()).encode();
        wire.extend_from_slice(&unknown);
        wire.extend_from_slice(&Frame::Pong(b"b".to_vec()).encode());
        let mut r = Cursor::new(wire);
        assert_eq!(read_frame(&mut r).unwrap(), Some(Frame::Ping(b"a".to_vec())));
        assert_eq!(read_frame(&mut r).unwrap(), Some(Frame::Pong(b"b".to_vec())));
        assert_eq!(read_frame(&mut r).unwrap(), None);
    }

    #[test]
    fn a_trailing_unknown_kind_reads_as_a_clean_end() {
        let mut unknown = Frame::Data { stream: 9, bytes: b"future".to_vec() }.encode();
        unknown[4] = UNKNOWN_KIND;
        assert_eq!(read_frame(&mut Cursor::new(unknown)).unwrap(), None);
    }

    #[test]
    fn hello_ignores_trailing_bytes() {
        let mut wire = Frame::Hello { version: VERSION, hash: "h".into(), caps: 3 }.encode();
        let extra = b"future-field";
        let new_len = (wire.len() - HEADER_LEN + extra.len()) as u32;
        wire[5..9].copy_from_slice(&new_len.to_le_bytes());
        wire.extend_from_slice(extra);
        assert_eq!(
            read_frame(&mut Cursor::new(wire)).unwrap(),
            Some(Frame::Hello { version: VERSION, hash: "h".into(), caps: 3 })
        );
    }

    #[test]
    fn mismatch_hello_decodes_version_over_garbage() {
        let mut payload = (VERSION + 7).to_le_bytes().to_vec();
        let not_our_hello_shape = [0xff, 0xfe, 0x00];
        payload.extend_from_slice(&not_our_hello_shape);
        let mut wire = Vec::new();
        wire.extend_from_slice(&0u32.to_le_bytes());
        wire.push(KIND_HELLO);
        wire.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        wire.extend_from_slice(&payload);
        assert_eq!(
            read_frame(&mut Cursor::new(wire)).unwrap(),
            Some(Frame::Hello { version: VERSION + 7, hash: String::new(), caps: 0 })
        );
    }

    #[test]
    fn version_mismatch_is_a_downcastable_typed_error() {
        let mut stale = Vec::new();
        write_frame(&mut stale, &Frame::Hello { version: VERSION + 1, hash: String::new(), caps: 0 }).unwrap();
        let err = handshake(&mut Cursor::new(stale), &mut Vec::new(), "", 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let vm = version_mismatch(&err).expect("typed VersionMismatch");
        assert_eq!(*vm, VersionMismatch { peer: VERSION + 1, ours: VERSION });
        assert!(version_mismatch(&invalid("nope")).is_none());
    }

    #[test]
    fn handshake_advertises_our_caps_and_returns_the_peer_hash_and_caps() {
        let mut peer = Vec::new();
        write_frame(
            &mut peer,
            &Frame::Hello { version: VERSION, hash: "peer".into(), caps: caps::TCP_FORWARD },
        )
        .unwrap();
        let mut sent = Vec::new();
        let got = handshake(&mut Cursor::new(peer), &mut sent, "mine", caps::SSH_AGENT).unwrap();
        assert_eq!(got, Peer { hash: "peer".into(), caps: caps::TCP_FORWARD });
        assert_eq!(
            read_frame(&mut Cursor::new(sent)).unwrap(),
            Some(Frame::Hello { version: VERSION, hash: "mine".into(), caps: caps::SSH_AGENT })
        );
    }

    #[test]
    fn handshake_rejects_version_mismatch_and_non_hello() {
        let mut stale = Vec::new();
        write_frame(&mut stale, &Frame::Hello { version: VERSION + 1, hash: String::new(), caps: 0 }).unwrap();
        let err = handshake(&mut Cursor::new(stale), &mut Vec::new(), "", 0).unwrap_err();
        assert!(version_mismatch(&err).is_some(), "{err}");

        let mut ping = Vec::new();
        write_frame(&mut ping, &Frame::Ping(Vec::new())).unwrap();
        assert!(handshake(&mut Cursor::new(ping), &mut Vec::new(), "", 0).is_err());

        let err = handshake(&mut Cursor::new(Vec::new()), &mut Vec::new(), "", 0).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[cfg(unix)]
    #[test]
    fn handshake_and_stream_over_pipes() {
        let (mut a_r, mut b_w) = std::io::pipe().unwrap();
        let (mut b_r, mut a_w) = std::io::pipe().unwrap();
        let helper = std::thread::spawn(move || {
            handshake(&mut b_r, &mut b_w, "helper", 0).unwrap();
            let Some(Frame::Ping(p)) = read_frame(&mut b_r).unwrap() else { panic!("want Ping") };
            write_frame(&mut b_w, &Frame::Pong(p)).unwrap();
            write_frame(&mut b_w, &Frame::Open { stream: 1, channel: channel::SSH_AGENT }).unwrap();
            write_frame(&mut b_w, &Frame::Data { stream: 1, bytes: b"req".to_vec() }).unwrap();
            write_frame(&mut b_w, &Frame::Close { stream: 1, reason: String::new() }).unwrap();
        });
        assert_eq!(handshake(&mut a_r, &mut a_w, "host", 0).unwrap().hash, "helper");
        write_frame(&mut a_w, &Frame::Ping(b"1".to_vec())).unwrap();
        assert_eq!(read_frame(&mut a_r).unwrap(), Some(Frame::Pong(b"1".to_vec())));
        assert_eq!(read_frame(&mut a_r).unwrap(), Some(Frame::Open { stream: 1, channel: 1 }));
        assert_eq!(read_frame(&mut a_r).unwrap(), Some(Frame::Data { stream: 1, bytes: b"req".to_vec() }));
        assert_eq!(read_frame(&mut a_r).unwrap(), Some(Frame::Close { stream: 1, reason: String::new() }));
        helper.join().unwrap();
        assert_eq!(read_frame(&mut a_r).unwrap(), None);
    }

    #[test]
    fn proxy_header_round_trips() {
        let base = ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 };
        assert_eq!(base.encode(), b"base-url sentry.io 41001\n");
        let intercept = ProxyHeader::Intercept { host: "[::1]".into(), port: 443 };
        assert_eq!(intercept.encode(), b"intercept [::1] 443\n");
        let lfs = ProxyHeader::Lfs { listener: 29005 };
        assert_eq!(lfs.encode(), b"lfs 29005\n");
        for h in [base, intercept, lfs] {
            assert_eq!(ProxyHeader::parse(&h.encode()), Ok(h.clone()));
        }
    }

    #[test]
    fn proxy_header_read_stops_at_the_newline_so_the_clients_bytes_stay_unread() {
        for header in [
            ProxyHeader::BaseUrl { upstream: "sentry.io".into(), listener: 41001 },
            ProxyHeader::Intercept { host: "[::1]".into(), port: 443 },
            ProxyHeader::Lfs { listener: 29005 },
        ] {
            let mut wire = Cursor::new([header.encode(), b"GET / HTTP/1.1\r\n".to_vec()].concat());
            assert_eq!(ProxyHeader::read(&mut wire).unwrap(), header);
            assert_eq!(&wire.get_ref()[wire.position() as usize..], b"GET / HTTP/1.1\r\n");
        }
    }

    #[test]
    fn proxy_header_parse_is_strict() {
        for bad in [
            &b"base-url sentry.io 41001"[..],
            b"base-url sentry.io 41001\r\n",
            b"base-url  sentry.io 41001\n",
            b"base-url sentry.io\n",
            b"base-url sentry.io 41001 x\n",
            b"socks sentry.io 41001\n",
            b"base-url sentry.io 0\n",
            b"base-url sentry.io 041001\n",
            b"base-url sentry.io +4100\n",
            b"base-url sentry.io 70000\n",
            b"base-url sentr\x01y.io 1\n",
            b"base-url \xff 1\n",
            b"base-url sentry.io 1\nextra",
            b"lfs\n",
            b"lfs 0\n",
            b"lfs 029005\n",
            b"lfs 29005 x\n",
            b"lfs  29005\n",
            b"lfs x 29005\n",
            b"LFS 29005\n",
        ] {
            assert!(ProxyHeader::parse(bad).is_err(), "{:?}", String::from_utf8_lossy(bad));
        }
        let long = format!("base-url {} 1\n", "a".repeat(MAX_PROXY_HEADER));
        assert!(ProxyHeader::parse(long.as_bytes()).is_err());
        assert!(ProxyHeader::read(&mut Cursor::new(long.into_bytes())).unwrap_err().to_string().contains("first"));
        let cut = ProxyHeader::read(&mut Cursor::new(b"base-url sentry.io".to_vec())).unwrap_err();
        assert_eq!(cut.kind(), io::ErrorKind::UnexpectedEof);
    }
}
