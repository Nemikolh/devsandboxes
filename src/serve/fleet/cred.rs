//! `CRED` in the fleet (docs/architecture/daemon/fleet.md, *CRED*): a
//! placed instance's worker asking its placer, where the user and the
//! credentials are, over a link or a routed stream.
//!
//! Every stream is one [`Request`] line from the opener, one [`Answer`]
//! line back, then the op's own bytes; each line is JSON within
//! [`LINE_LIMIT`] bytes, newline included, read byte by byte so what
//! follows stays unread. The answering end ([`serve`]) trusts only the
//! member key the stream proved (`lent::Peer::key`: a link's proof, a
//! routed stream's origin's, never a relay's) and hands it to the op's
//! handler, which answers; a stream without one, an op that isn't an
//! [`Op`], or one without a handler in its [`Handlers`] gets
//! `{"ok":false,"why":…}`, then the close once the opener's bytes past it
//! are drained (up to [`DRAIN_LIMIT`]): a link stream closed with bytes
//! unread is reset, the answer with it; a handler refuses with
//! [`refused`]. [`refuse`] answers a stream nothing here can serve the
//! same way, its request read first. The opener's end is [`open`] then
//! [`request`], or [`request_with`] for an op whose bytes go before its
//! answer.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::identity::PublicKey;
use super::lent::Peer;
use crate::devsbd::proto::channel;
use crate::serve::endpoint::Stream;

pub const LINE_LIMIT: usize = 64 * 1024;

pub const WAIT: Duration = Duration::from_secs(30);

pub const DRAIN_LIMIT: u64 = 1 << 20;

/// A `CRED` stream's first line, from the opener.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// What the opener asks for: an [`Op`]'s name.
    pub op: String,
    /// The placement it is about: the id its placer minted
    /// (`placements::Entry`).
    pub placement: String,
    /// The op's own fields, beside these two.
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl Request {
    pub fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("a request serializes");
        format!("{json}\n")
    }

    pub fn parse(line: &[u8]) -> Result<Request, String> {
        serde_json::from_slice(line).map_err(|e| format!("bad CRED request: {e}"))
    }
}

/// The answering end's line, after the request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Answer {
    /// Whether the op goes on: its bytes follow, else the stream closes.
    pub ok: bool,
    /// Why not, with `ok: false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// With `ok: false`: refused for a passing state of this end (its broker not up yet); worth sending again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retry: bool,
}

impl Answer {
    pub fn ok() -> Answer {
        Answer { ok: true, why: None, retry: false }
    }

    pub fn refused(why: impl Into<String>) -> Answer {
        Answer { ok: false, why: Some(why.into()), retry: false }
    }

    pub fn retryable(why: impl Into<String>) -> Answer {
        Answer { retry: true, ..Answer::refused(why) }
    }

    pub fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("an answer serializes");
        format!("{json}\n")
    }

    pub fn parse(line: &[u8]) -> Result<Answer, String> {
        serde_json::from_slice(line).map_err(|e| format!("bad CRED answer: {e}"))
    }
}

/// A [`Request`]'s `op`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// A placed instance's claims at wiring.
    Wire,
    /// The placer's claim states and `access` table, sent to the worker.
    State,
    /// One relayed call, a WebSocket session after its `101`.
    Call,
    /// An `open` of a URL on a claim's authorize endpoint.
    Open,
    /// One stream on a placed instance's LFS listener.
    Lfs,
    /// A `devsbd access wait`.
    Wait,
}

impl Op {
    pub fn parse(s: &str) -> Option<Op> {
        Some(match s {
            "wire" => Op::Wire,
            "state" => Op::State,
            "call" => Op::Call,
            "open" => Op::Open,
            "lfs" => Op::Lfs,
            "wait" => Op::Wait,
            _ => return None,
        })
    }
}

pub type Handler<'a> = Box<dyn Fn(&Peer, PublicKey, Request, Stream) + Send + Sync + 'a>;

#[derive(Default)]
pub struct Handlers<'a> {
    table: Vec<(Op, Handler<'a>)>,
}

impl<'a> Handlers<'a> {
    pub fn with(mut self, op: Op, handler: impl Fn(&Peer, PublicKey, Request, Stream) + Send + Sync + 'a) -> Self {
        self.table.retain(|(o, _)| *o != op);
        self.table.push((op, Box::new(handler)));
        self
    }

    fn get(&self, op: Op) -> Option<&Handler<'a>> {
        self.table.iter().find(|(o, _)| *o == op).map(|(_, h)| h)
    }
}

pub fn dispatch<'h, 'a>(
    key: Option<PublicKey>,
    request: Result<Request, String>,
    handlers: &'h Handlers<'a>,
) -> Result<(PublicKey, Request, &'h Handler<'a>), String> {
    let key = key.ok_or_else(|| "no proven member key".to_string())?;
    let request = request?;
    let op = Op::parse(&request.op).ok_or_else(|| "unknown op".to_string())?;
    let handler = handlers.get(op).ok_or_else(|| "not served".to_string())?;
    Ok((key, request, handler))
}

pub fn read_line(r: &mut impl Read, what: &str) -> Result<Vec<u8>, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Err(format!("the stream ended before the {what}")),
            Ok(_) if byte[0] == b'\n' => return Ok(line),
            Ok(_) if line.len() + 1 >= LINE_LIMIT => return Err(format!("no {what} in the first {LINE_LIMIT} bytes")),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("reading the {what}: {e}")),
        }
    }
}

fn awaited_request(stream: &Stream) -> Result<Request, String> {
    let _ = stream.set_read_timeout(Some(WAIT));
    let request = read_line(&mut &*stream, "CRED request").and_then(|line| Request::parse(&line));
    let _ = stream.set_read_timeout(None);
    request
}

pub fn write_answer(stream: &Stream, answer: &Answer) -> std::io::Result<()> {
    (&*stream).write_all(answer.line().as_bytes())
}

pub fn refused(stream: Stream, why: &str) {
    refused_with(stream, &Answer::refused(why));
}

pub fn refused_with(stream: Stream, answer: &Answer) {
    let _ = write_answer(&stream, answer);
    let _ = stream.shutdown(Shutdown::Write);
    let _ = stream.set_read_timeout(Some(WAIT));
    let _ = std::io::copy(&mut (&stream).take(DRAIN_LIMIT), &mut std::io::sink());
}

pub fn refuse(stream: Stream, why: &str) {
    let _ = awaited_request(&stream);
    refused(stream, why);
}

pub fn serve(peer: &Peer, stream: Stream, handlers: &Handlers, log: fn(&str)) {
    let request = awaited_request(&stream);
    let op = request.as_ref().map_or_else(|_| "?".to_string(), |r| r.op.escape_debug().to_string());
    match dispatch(peer.key, request, handlers) {
        Ok((key, request, handler)) => handler(peer, key, request, stream),
        Err(why) => {
            log(&format!("fleet: refused a CRED {op} from {}: {why}", peer.name));
            refused(stream, &why);
        }
    }
}

pub fn open(dir: &Path, member: &str) -> Result<Stream> {
    super::route::connect(dir, member, channel::CRED).with_context(|| format!("cannot reach the member `{member}`"))
}

pub fn request(stream: &Stream, req: &Request) -> Result<Answer> {
    request_with(stream, req, &[])
}

pub fn request_with(stream: &Stream, req: &Request, bytes: &[u8]) -> Result<Answer> {
    let line = req.line();
    if line.len() > LINE_LIMIT {
        bail!("the CRED request is {} bytes (at most {LINE_LIMIT})", line.len());
    }
    stream.set_write_timeout(Some(WAIT)).context("cannot set a write timeout")?;
    stream.set_read_timeout(Some(WAIT)).context("cannot set a read timeout")?;
    (&*stream).write_all(line.as_bytes()).context("cannot send the CRED request")?;
    (&*stream).write_all(bytes).context("cannot send the CRED request's bytes")?;
    let answer = read_line(&mut &*stream, "CRED answer").and_then(|line| Answer::parse(&line)).map_err(anyhow::Error::msg)?;
    stream.set_read_timeout(None).context("cannot clear the read timeout")?;
    stream.set_write_timeout(None).context("cannot clear the write timeout")?;
    Ok(answer)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::serve::fleet::identity::{Signer, SigningKey};

    pub(crate) fn key(n: u8) -> PublicKey {
        SigningKey::from_seed([n; 32]).public_key()
    }

    pub(crate) fn peer(key: Option<PublicKey>) -> Peer {
        Peer { name: "lap".into(), fleet_root: None, env: None, agent: None, key, introduced_by: None }
    }

    pub(crate) fn req(op: &str) -> Request {
        Request { op: op.into(), placement: "p-1".into(), fields: Map::new() }
    }

    fn log(_: &str) {}

    #[test]
    fn the_request_carries_its_ops_fields_beside_op_and_placement() {
        let wire = br#"{"op":"wire","placement":"p-1","claims":[1],"port":9}"#;
        let r = Request::parse(wire).unwrap();
        assert_eq!((r.op.as_str(), r.placement.as_str()), ("wire", "p-1"));
        assert_eq!(Value::Object(r.fields.clone()), serde_json::json!({"claims": [1], "port": 9}));
        assert_eq!(Request::parse(r.line().trim_end().as_bytes()).unwrap(), r);
        assert!(Request::parse(br#"{"op":"wire"}"#).unwrap_err().contains("missing field `placement`"));
        assert!(Request::parse(b"nope").unwrap_err().starts_with("bad CRED request"));
    }

    #[test]
    fn the_answer_round_trips() {
        assert_eq!(Answer::ok().line(), "{\"ok\":true}\n");
        assert_eq!(Answer::refused("not served").line(), "{\"ok\":false,\"why\":\"not served\"}\n");
        assert_eq!(Answer::retryable("later").line(), "{\"ok\":false,\"why\":\"later\",\"retry\":true}\n");
        for a in [Answer::ok(), Answer::refused("why"), Answer::retryable("later")] {
            assert_eq!(Answer::parse(a.line().trim_end().as_bytes()).unwrap(), a);
        }
        assert!(Answer::parse(b"{\"why\":\"x\"}").unwrap_err().starts_with("bad CRED answer"));
    }

    #[test]
    fn every_op_has_its_name() {
        for (name, op) in [("wire", Op::Wire), ("state", Op::State), ("call", Op::Call), ("open", Op::Open), ("lfs", Op::Lfs), ("wait", Op::Wait)] {
            assert_eq!(Op::parse(name), Some(op));
        }
        assert_eq!(Op::parse("Wire"), None);
    }

    #[test]
    fn a_line_is_bounded_newline_included_and_nothing_past_it_is_read() {
        let mut r: &[u8] = b"{\"ok\":true}\nOP BYTES";
        assert_eq!(read_line(&mut r, "x").unwrap(), b"{\"ok\":true}");
        assert_eq!(r, b"OP BYTES");
        let fits = format!("{}\n", "x".repeat(LINE_LIMIT - 1));
        assert_eq!(read_line(&mut fits.as_bytes(), "x").unwrap().len(), LINE_LIMIT - 1);
        let over = format!("{}\n", "x".repeat(LINE_LIMIT));
        assert_eq!(read_line(&mut over.as_bytes(), "x").unwrap_err(), format!("no x in the first {LINE_LIMIT} bytes"));
        assert_eq!(read_line(&mut &b"{\"op\""[..], "CRED request").unwrap_err(), "the stream ended before the CRED request");
    }

    #[test]
    fn dispatch_wants_a_proven_key_a_known_op_and_its_handler() {
        let handlers = Handlers::default().with(Op::Wire, |_, _, _, _| {});
        let why = |key, request| dispatch(key, request, &handlers).err();
        assert_eq!(why(None, Ok(req("wire"))).as_deref(), Some("no proven member key"));
        assert_eq!(why(None, Err("bad".into())).as_deref(), Some("no proven member key"), "nothing more for a keyless peer");
        assert_eq!(why(Some(key(1)), Err("bad".into())).as_deref(), Some("bad"));
        assert_eq!(why(Some(key(1)), Ok(req("frob"))).as_deref(), Some("unknown op"));
        assert_eq!(why(Some(key(1)), Ok(req("call"))).as_deref(), Some("not served"));
        let (k, r, _) = dispatch(Some(key(1)), Ok(req("wire")), &handlers).unwrap();
        assert_eq!((k, r), (key(1), req("wire")));
    }

    fn served(peer: Peer, handlers: Handlers<'static>, wire: &[u8]) -> String {
        let (origin, ours) = Stream::pair().unwrap();
        let t = std::thread::spawn(move || serve(&peer, ours, &handlers, log));
        (&origin).write_all(wire).unwrap();
        origin.shutdown(Shutdown::Write).unwrap();
        origin.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut out = String::new();
        let _ = (&origin).read_to_string(&mut out);
        t.join().unwrap();
        out
    }

    #[test]
    fn every_op_is_refused_until_it_has_a_handler() {
        let keyed = || peer(Some(key(1)));
        for op in ["wire", "state", "call", "open", "lfs", "wait"] {
            assert_eq!(served(keyed(), Handlers::default(), req(op).line().as_bytes()), Answer::refused("not served").line(), "{op}");
        }
        assert_eq!(served(keyed(), Handlers::default(), req("frob").line().as_bytes()), Answer::refused("unknown op").line());
        let refused = served(peer(None), Handlers::default(), req("wire").line().as_bytes());
        assert_eq!(refused, Answer::refused("no proven member key").line());
        let over = format!("{}\n", "x".repeat(LINE_LIMIT));
        let refused = served(keyed(), Handlers::default(), over.as_bytes());
        assert_eq!(refused, Answer::refused(format!("no CRED request in the first {LINE_LIMIT} bytes")).line());
    }

    #[test]
    fn a_handler_gets_the_proven_key_the_request_and_the_stream_past_it() {
        let seen: Arc<Mutex<Option<(PublicKey, Request)>>> = Arc::default();
        let into = Arc::clone(&seen);
        let handlers = Handlers::default().with(Op::Wire, move |peer, key, request, stream| {
            assert_eq!(peer.name, "lap");
            *into.lock().unwrap() = Some((key, request));
            write_answer(&stream, &Answer::ok()).unwrap();
            let mut rest = Vec::new();
            (&stream).take(8).read_to_end(&mut rest).unwrap();
            (&stream).write_all(&rest).unwrap();
        });
        let out = served(peer(Some(key(2))), handlers, (req("wire").line() + "OP BYTES").as_bytes());
        assert_eq!(out, "{\"ok\":true}\nOP BYTES");
        assert_eq!(*seen.lock().unwrap(), Some((key(2), req("wire"))));
    }

    #[test]
    fn the_opener_reads_its_answer_and_leaves_the_ops_bytes() {
        let (ours, theirs) = Stream::pair().unwrap();
        let t = std::thread::spawn(move || {
            let line = read_line(&mut &theirs, "CRED request").unwrap();
            assert_eq!(Request::parse(&line).unwrap(), req("wire"));
            (&theirs).write_all(b"{\"ok\":true}\nOP").unwrap();
        });
        assert_eq!(request(&ours, &req("wire")).unwrap(), Answer::ok());
        assert_eq!(ours.read_timeout().unwrap(), None, "the op sets its own");
        let mut rest = String::new();
        (&ours).read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "OP");
        t.join().unwrap();

        let mut big = req("wire");
        big.fields.insert("x".into(), Value::String("x".repeat(LINE_LIMIT)));
        let e = format!("{:#}", request(&Stream::pair().unwrap().0, &big).unwrap_err());
        assert!(e.starts_with("the CRED request is ") && e.ends_with(&format!("(at most {LINE_LIMIT})")), "{e}");
    }

    #[test]
    fn a_refusal_reads_the_request_then_answers() {
        let (origin, ours) = Stream::pair().unwrap();
        let t = std::thread::spawn(move || refuse(ours, "no path to `b` in this host's link graph"));
        let answer = request(&origin, &req("wire")).unwrap();
        assert_eq!(answer, Answer::refused("no path to `b` in this host's link graph"));
        drop(origin);
        t.join().unwrap();
    }
}
