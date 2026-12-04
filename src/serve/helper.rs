//! Host → container requests (docs/architecture/helper/bridges.md, *Host →
//! container requests*): every call into a container's `devsbd daemon` goes
//! through a [`HelperClient`], one per serve daemon. It finds the container's
//! live bridge link on the [`BridgeBoard`] (looked up again after the queue
//! wait: the bridge may have gone or been replaced meanwhile), checks the
//! helper serves `RPC`, queues the call behind that container's [`MAX_CALLS`], opens one `RPC`
//! stream per call (`Mux::open_host`), stamps `meta.caller`, and logs one line
//! per call. [`Call`] reads the reply records; cancelling is closing the
//! stream. A call that carries input ([`HelperClient::call_with_input`], e.g.
//! `session.attach`) also gets an [`Input`] writing `stdin` / `resize` /
//! `stdin-eof` records into the same stream. What a container's daemon offers
//! (`rpc.methods`) is cached per bridge attach ([`HelperClient::offers`]).
//!
//! [`MAX_CALLS`] is 16 because each call is a host-opened stream, and those
//! share the bridge's `MAX_HOST_STREAMS` (256, `src/devsbd/mux.rs`) with the
//! port forwards' `Connect`s, of which one browser tab can open dozens; it
//! also bounds the in-container daemon's threads (one per stream). Held
//! streams (a `run.wait`) count, so a caller that holds many queues the rest.
//! Only a lane's queue head may start, and the next in line may fit too, so
//! every lane change wakes all its waiters (`notify_all`): waking one could
//! wake a caller that isn't next and leave the head to its `TICK` timeout.
//!
//! Endpoint streams ([`HelperClient::open_endpoint`]) take the same link but
//! no lane: each is one connection to an in-container socket (or one spawned
//! command, on a helper with `caps::ENDPOINT_COMMAND`), held as long as its
//! client, not a call, logged only for the reason the helper's `Eof` carries
//! after the answer (a failed command's), cut to `endpoint::MAX_REASON`. Each endpoint stream and each call with input (a
//! terminal session) holds its link (`Link::hold`) while open, so a draining
//! daemon keeps that bridge for it.
//!
//! Also the internal `helper.call` API method ([`parse`], [`serve`]): a held
//! request like a verb, the call's records relayed as `helper.record`
//! notifications, its last one the answer; a hang-up cancels the call. The
//! call, and its log line, are done before the answer goes.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::Shutdown;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::api::{self, ApiError};
use super::verbs::{Failure, Outcome, Peer};
use crate::devsbd::bridge::{BridgeBoard, Link};
use crate::devsbd::endpoint;
use crate::devsbd::mux::{Conn, Mux};
use crate::devsbd::proto::{caps, channel};
use crate::devsbd::rpc::{self, Exit, Json, MAX_DEPTH, Obj, Record};

pub const MAX_CALLS: usize = 16;

const TICK: Duration = Duration::from_millis(50);

const REASON_WAIT: Duration = Duration::from_secs(1);

const ENDPOINT_ANSWER: Duration = Duration::from_secs(10);

const PARAMS_DEPTH_IN_CALL_RECORD: usize = 2;

static SHARED: Mutex<Option<HelperClient>> = Mutex::new(None);

pub fn install(client: HelperClient) {
    *SHARED.lock().unwrap() = Some(client);
}

pub fn shared() -> Option<HelperClient> {
    SHARED.lock().unwrap().clone()
}

pub trait Links: Send + Sync {
    fn link(&self, container: &str) -> Option<Link>;
}

impl Links for BridgeBoard {
    fn link(&self, container: &str) -> Option<Link> {
        BridgeBoard::link(self, container)
    }
}

#[derive(Debug)]
pub enum CallError {
    NoBridge(String),
    Unsupported(String),
    Abandoned,
    Io(io::Error),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            CallError::NoBridge(c) => {
                write!(f, "no live bridge to {c} (not running, no helper, or its handshake isn't done)")
            }
            CallError::Unsupported(c) => write!(f, "the helper in {c} has no RPC: restart the instance"),
            CallError::Abandoned => write!(f, "abandoned in the queue"),
            CallError::Io(e) => write!(f, "{e}"),
        }
    }
}

impl CallError {
    fn failure(&self) -> Failure {
        let code = match self {
            CallError::NoBridge(_) => "not-found",
            CallError::Unsupported(_) => "unsupported",
            CallError::Abandoned | CallError::Io(_) => "failed",
        };
        Failure { code, message: self.to_string(), data: None }
    }
}

#[derive(Debug)]
pub enum EndpointError {
    NoBridge(String),
    Unsupported(String, &'static str),
    Refused(String),
    Io(io::Error),
}

impl fmt::Display for EndpointError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            EndpointError::NoBridge(c) => fmt::Display::fmt(&CallError::NoBridge(c.clone()), f),
            EndpointError::Unsupported(c, what) => write!(f, "the helper in {c} has no {what}: restart the instance"),
            EndpointError::Refused(why) => write!(f, "{why}"),
            EndpointError::Io(e) => write!(f, "{e}"),
        }
    }
}

#[derive(Default)]
struct Lane {
    active: usize,
    queue: VecDeque<u64>,
}

fn may_start(lane: &Lane, me: u64, limit: usize) -> bool {
    lane.queue.front() == Some(&me) && lane.active < limit
}

struct Inner {
    links: Box<dyn Links>,
    limit: usize,
    lanes: Mutex<HashMap<String, Lane>>,
    cv: Condvar,
    next_waiter: AtomicU64,
    methods: Mutex<HashMap<String, (u64, Arc<Vec<String>>)>>,
    log: fn(&str),
}

#[derive(Clone)]
pub struct HelperClient {
    inner: Arc<Inner>,
}

impl HelperClient {
    pub fn new(links: impl Links + 'static, log: fn(&str)) -> HelperClient {
        HelperClient::with_limit(links, MAX_CALLS, log)
    }

    fn with_limit(links: impl Links + 'static, limit: usize, log: fn(&str)) -> HelperClient {
        HelperClient {
            inner: Arc::new(Inner {
                links: Box::new(links),
                limit,
                lanes: Mutex::default(),
                cv: Condvar::new(),
                next_waiter: AtomicU64::new(1),
                methods: Mutex::default(),
                log,
            }),
        }
    }

    pub fn call(
        &self,
        container: &str,
        method: &str,
        params: Obj,
        meta: Obj,
        caller: &str,
        abandoned: &dyn Fn() -> bool,
    ) -> Result<Call, CallError> {
        self.open(container, method, params, meta, caller, abandoned, false).map(|(call, _)| call)
    }

    pub fn call_with_input(
        &self,
        container: &str,
        method: &str,
        params: Obj,
        meta: Obj,
        caller: &str,
        abandoned: &dyn Fn() -> bool,
    ) -> Result<(Call, Input), CallError> {
        let (call, input) = self.open(container, method, params, meta, caller, abandoned, true)?;
        Ok((call, input.expect("asked for input")))
    }

    #[allow(clippy::too_many_arguments, reason = "one helper call: target, method, params, meta, caller, cancel probe and stdin flag")]
    fn open(
        &self,
        container: &str,
        method: &str,
        params: Obj,
        meta: Obj,
        caller: &str,
        abandoned: &dyn Fn() -> bool,
        input: bool,
    ) -> Result<(Call, Option<Input>), CallError> {
        let started = Instant::now();
        let logged = |e: CallError| {
            log_call(self.inner.log, container, method, caller, &e.to_string(), started);
            e
        };
        self.usable(container).map_err(logged)?;
        let slot = self.acquire(container, abandoned).map_err(logged)?;
        let link = self.usable(container).map_err(logged)?;
        let (tx, closed) = mpsc::channel();
        let held = input.then(|| link.hold());
        let (stream, mut conn) = link
            .open_rpc(move |reason| {
                drop(held);
                let _ = tx.send(reason);
            })
            .map_err(|e| logged(CallError::Io(e)))?;
        let cancel = Cancel { mux: Arc::clone(&link.mux), stream, cancelled: Arc::default() };
        let record = Record::Call(rpc::Call { method: method.to_string(), params, meta: meta.with("caller", caller) });
        let sent = rpc::write_record(&mut conn, &record).and_then(|()| match input {
            true => conn.try_clone().map(|conn| Some(Input { conn })),
            false => conn.shutdown(Shutdown::Write).map(|()| None),
        });
        let input = match sent {
            Ok(input) => input,
            Err(e) => {
                link.mux.close_stream(stream, "call not sent");
                return Err(logged(CallError::Io(e)));
            }
        };
        let call = Call {
            conn,
            cancel,
            closed,
            attach: link.attach,
            outcome: None,
            done: false,
            started,
            container: container.to_string(),
            method: method.to_string(),
            caller: caller.to_string(),
            log: self.inner.log,
            _slot: slot,
        };
        Ok((call, input))
    }

    pub fn offers(&self, container: &str, method: &str, caller: &str) -> Result<bool, CallError> {
        let link = match self.usable(container) {
            Ok(link) => link,
            Err(CallError::Unsupported(_)) => return Ok(false),
            Err(e) => return Err(e),
        };
        let cached = self.inner.methods.lock().unwrap().get(container).filter(|(at, _)| *at == link.attach).map(|(_, m)| Arc::clone(m));
        let list = match cached {
            Some(list) => list,
            None => {
                let (attach, list) = self.methods_now(container, caller)?;
                let list = Arc::new(list);
                self.inner.methods.lock().unwrap().insert(container.to_string(), (attach, Arc::clone(&list)));
                list
            }
        };
        Ok(offered(&list, method))
    }

    fn methods_now(&self, container: &str, caller: &str) -> Result<(u64, Vec<String>), CallError> {
        let mut call = self.call(container, "rpc.methods", Obj::new(), Obj::new(), caller, &|| false)?;
        let attach = call.attach;
        let bad = |what: String| CallError::Io(io::Error::new(io::ErrorKind::InvalidData, format!("rpc.methods: {what}")));
        match call.next() {
            Ok(Some(Record::Result(o))) => Ok((attach, o.strs("methods").unwrap_or_default().to_vec())),
            Ok(Some(Record::Error { code, message })) => Err(bad(format!("{code}: {message}"))),
            Ok(Some(other)) => Err(bad(format!("unexpected {other:?}"))),
            Ok(None) => Err(bad("no reply".into())),
            Err(e) => Err(CallError::Io(e)),
        }
    }

    pub fn open_endpoint(&self, container: &str, what: &str, request: &endpoint::Request) -> Result<Conn, EndpointError> {
        let link = self.inner.links.link(container).ok_or_else(|| EndpointError::NoBridge(container.to_string()))?;
        if link.caps & caps::ENDPOINT == 0 {
            return Err(EndpointError::Unsupported(container.to_string(), "endpoints"));
        }
        if matches!(request, endpoint::Request::Command { .. }) && link.caps & caps::ENDPOINT_COMMAND == 0 {
            return Err(EndpointError::Unsupported(container.to_string(), "command endpoints"));
        }
        let line = request.encode();
        if line.len() > endpoint::MAX_REQUEST {
            let why = format!("endpoint request longer than {} bytes", endpoint::MAX_REQUEST);
            return Err(EndpointError::Io(io::Error::new(io::ErrorKind::InvalidInput, why)));
        }
        let (tx, closed) = mpsc::channel();
        let held = link.hold();
        let log = self.inner.log;
        let opened: Arc<Mutex<Option<String>>> = Arc::default();
        let o = Arc::clone(&opened);
        let (stream, conn) = link
            .mux
            .open_host_told(channel::ENDPOINT, move |reason, told| {
                drop(held);
                match o.lock().unwrap().as_deref() {
                    Some(said) => log_endpoint_end(log, said, &told),
                    None => {
                        let _ = tx.send((reason, told));
                    }
                }
            })
            .map_err(EndpointError::Io)?;
        let Conn::Unix(s) = &conn else { unreachable!("open_host hands out a socket pair") };
        let answered = s
            .set_read_timeout(Some(ENDPOINT_ANSWER))
            .map_err(EndpointError::Io)
            .and_then(|()| endpoint_handshake(&mut &conn, &line))
            .and_then(|()| s.set_read_timeout(None).map_err(EndpointError::Io));
        match answered {
            Ok(()) => {
                let from = match request {
                    endpoint::Request::Command { caller, .. } => format!(" from {caller}"),
                    endpoint::Request::Socket(_) => String::new(),
                };
                let said = format!("helper {container}: endpoint {what}{from}");
                let mut opened = opened.lock().unwrap();
                if let Ok((_, told)) = closed.try_recv() {
                    log_endpoint_end(log, &said, &told);
                }
                *opened = Some(said);
                Ok(conn)
            }
            Err(e @ EndpointError::Refused(_)) => Err(e),
            Err(EndpointError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                let why = match closed.recv_timeout(REASON_WAIT) {
                    Ok((reason, _)) if !reason.is_empty() => format!("endpoint stream ended: {reason}"),
                    _ => "endpoint stream ended without an answer".to_string(),
                };
                Err(EndpointError::Io(io::Error::new(io::ErrorKind::UnexpectedEof, why)))
            }
            Err(e) => {
                link.mux.close_stream(stream, "bad endpoint answer");
                Err(e)
            }
        }
    }

    fn usable(&self, container: &str) -> Result<Link, CallError> {
        let link = self.inner.links.link(container).ok_or_else(|| CallError::NoBridge(container.to_string()))?;
        if link.caps & caps::RPC == 0 {
            return Err(CallError::Unsupported(container.to_string()));
        }
        Ok(link)
    }

    fn acquire(&self, container: &str, abandoned: &dyn Fn() -> bool) -> Result<Slot, CallError> {
        let me = self.inner.next_waiter.fetch_add(1, Ordering::Relaxed);
        let mut lanes = self.inner.lanes.lock().unwrap();
        lanes.entry(container.to_string()).or_default().queue.push_back(me);
        loop {
            let lane = lanes.get_mut(container).expect("our lane");
            if may_start(lane, me, self.inner.limit) {
                lane.queue.pop_front();
                lane.active += 1;
                drop(lanes);
                self.inner.cv.notify_all();
                return Ok(Slot { inner: Arc::clone(&self.inner), container: container.to_string() });
            }
            lanes = self.inner.cv.wait_timeout(lanes, TICK).unwrap().0;
            drop(lanes);
            let gone = abandoned();
            lanes = self.inner.lanes.lock().unwrap();
            if gone {
                let lane = lanes.get_mut(container).expect("our lane");
                lane.queue.retain(|&id| id != me);
                if lane.active == 0 && lane.queue.is_empty() {
                    lanes.remove(container);
                }
                drop(lanes);
                self.inner.cv.notify_all();
                return Err(CallError::Abandoned);
            }
        }
    }
}

fn endpoint_handshake(conn: &mut (impl io::Read + io::Write), request: &[u8]) -> Result<(), EndpointError> {
    conn.write_all(request).map_err(EndpointError::Io)?;
    let line = endpoint::read_line(conn, endpoint::MAX_LINE).map_err(EndpointError::Io)?;
    match endpoint::parse_answer(&line) {
        Ok(answer) => answer.map_err(EndpointError::Refused),
        Err(e) => Err(EndpointError::Io(io::Error::new(io::ErrorKind::InvalidData, e))),
    }
}

fn offered(list: &[String], method: &str) -> bool {
    if method.contains('@') {
        list.iter().any(|m| m == method)
    } else {
        list.iter().any(|m| m.split_once('@').map_or(m.as_str(), |(name, _)| name) == method)
    }
}

struct Slot {
    inner: Arc<Inner>,
    container: String,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut lanes = self.inner.lanes.lock().unwrap();
        if let Some(lane) = lanes.get_mut(&self.container) {
            lane.active -= 1;
            if lane.active == 0 && lane.queue.is_empty() {
                lanes.remove(&self.container);
            }
        }
        drop(lanes);
        self.inner.cv.notify_all();
    }
}

#[derive(Clone)]
pub struct Cancel {
    mux: Arc<Mux>,
    stream: u32,
    cancelled: Arc<AtomicBool>,
}

impl Cancel {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.mux.close_stream(self.stream, "cancelled");
    }
}

pub struct Input {
    conn: Conn,
}

impl Input {
    pub fn stdin(&mut self, bytes: &[u8]) -> io::Result<()> {
        for chunk in bytes.chunks(rpc::MAX_RECORD as usize) {
            rpc::write_record(&mut self.conn, &Record::Stdin(chunk.to_vec()))?;
        }
        Ok(())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> io::Result<()> {
        rpc::write_record(&mut self.conn, &Record::Resize { cols, rows })
    }

    pub fn stdin_eof(&mut self) -> io::Result<()> {
        rpc::write_record(&mut self.conn, &Record::StdinEof)
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = self.conn.shutdown(Shutdown::Write);
    }
}

pub struct Call {
    conn: Conn,
    cancel: Cancel,
    closed: mpsc::Receiver<String>,
    attach: u64,
    outcome: Option<String>,
    done: bool,
    started: Instant,
    container: String,
    method: String,
    caller: String,
    log: fn(&str),
    _slot: Slot,
}

impl Call {
    pub fn next(&mut self) -> io::Result<Option<Record>> {
        if self.done {
            return Ok(None);
        }
        let ended = match rpc::read_record(&mut self.conn) {
            Ok(Some(rec)) => {
                if let Some(outcome) = last_outcome(&rec) {
                    self.done = true;
                    self.outcome = Some(outcome);
                }
                return Ok(Some(rec));
            }
            Ok(None) => None,
            Err(e) => Some(e),
        };
        self.done = true;
        let why = if self.cancel.cancelled.load(Ordering::SeqCst) {
            "cancelled".to_string()
        } else {
            match (ended, self.closed.recv_timeout(REASON_WAIT)) {
                (Some(e), _) => {
                    self.cancel.mux.close_stream(self.cancel.stream, "bad reply");
                    format!("bad reply: {e}")
                }
                (None, Ok(reason)) if !reason.is_empty() => format!("ended: {reason}"),
                (None, _) => "ended without a reply".to_string(),
            }
        };
        self.outcome = Some(why.clone());
        Err(io::Error::new(io::ErrorKind::UnexpectedEof, why))
    }

    pub fn canceller(&self) -> Cancel {
        self.cancel.clone()
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        if !self.done {
            self.cancel.cancel();
        }
        let outcome = self.outcome.clone().unwrap_or_else(|| "cancelled".into());
        log_call(self.log, &self.container, &self.method, &self.caller, &outcome, self.started);
    }
}

fn last_outcome(rec: &Record) -> Option<String> {
    match rec {
        Record::Result(_) => Some("ok".into()),
        Record::Error { code, message } => Some(format!("error {code}: {message}")),
        Record::Exit(Exit::Code(n)) => Some(format!("exit {n}")),
        Record::Exit(Exit::Signal(n)) => Some(format!("signal {n}")),
        _ => None,
    }
}

fn log_endpoint_end(log: fn(&str), said: &str, told: &str) {
    if told.is_empty() {
        return;
    }
    let mut end = told.len().min(endpoint::MAX_REASON);
    while !told.is_char_boundary(end) {
        end -= 1;
    }
    log(&format!("{said}: {}", crate::devsbd::escape::escape_controls(&told[..end])));
}

fn log_call(log: fn(&str), container: &str, method: &str, caller: &str, outcome: &str, started: Instant) {
    log(&format!("helper {container}: {method} from {caller}: {outcome} ({} ms)", started.elapsed().as_millis()));
}

#[derive(Deserialize)]
struct RawParams {
    instance: String,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug)]
pub struct CallParams {
    pub instance: String,
    pub method: String,
    pub params: Obj,
}

pub fn parse(params: Value) -> Result<CallParams, ApiError> {
    let p: RawParams = api::parse(params)?;
    if p.instance.is_empty() || p.method.is_empty() {
        return Err(ApiError::invalid("`instance` and `method` must be non-empty"));
    }
    let params = to_obj(&p.params).map_err(|e| ApiError::invalid(format!("`params`: {e}")))?;
    Ok(CallParams { instance: p.instance, method: p.method, params })
}

pub fn to_obj(v: &Value) -> Result<Obj, String> {
    match v {
        Value::Null => Ok(Obj::new()),
        Value::Object(_) => match to_json(v, PARAMS_DEPTH_IN_CALL_RECORD)? {
            Json::Obj(o) => Ok(o),
            _ => unreachable!("an object"),
        },
        _ => Err("not an object".into()),
    }
}

fn to_json(v: &Value, depth: usize) -> Result<Json, String> {
    Ok(match v {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Number(n) => Json::Int(n.as_i64().ok_or_else(|| format!("{n}: only integers in i64 range"))?),
        Value::String(s) => Json::Str(s.clone()),
        Value::Array(items) => Json::Strs(
            items
                .iter()
                .map(|i| i.as_str().map(str::to_string).ok_or_else(|| "arrays hold strings only".to_string()))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(m) => {
            if depth > MAX_DEPTH {
                return Err(format!("objects nest at most {} deep", MAX_DEPTH - 1));
            }
            let mut o = Obj::new();
            for (k, v) in m {
                o = o.with(k, to_json(v, depth + 1)?);
            }
            Json::Obj(o)
        }
    })
}

pub fn from_json(v: &Json) -> Value {
    match v {
        Json::Null => Value::Null,
        Json::Bool(b) => Value::Bool(*b),
        Json::Int(n) => json!(n),
        Json::Str(s) => Value::String(s.clone()),
        Json::Strs(items) => json!(items),
        Json::Obj(o) => Value::Object(o.0.iter().map(|(k, v)| (k.clone(), from_json(v))).collect::<Map<_, _>>()),
    }
}

#[derive(Debug, PartialEq)]
enum Relay {
    Note(Value),
    Answer(Value),
}

fn relay(request: Option<u64>, rec: &Record) -> Result<Relay, String> {
    let note = |record: &str, data: Value| Relay::Note(json!({"request": request, "record": record, "data": data}));
    Ok(match rec {
        Record::Stdout(b) => note("stdout", Value::String(String::from_utf8_lossy(b).into_owned())),
        Record::Stderr(b) => note("stderr", Value::String(String::from_utf8_lossy(b).into_owned())),
        Record::Event(o) => note("event", from_json(&Json::Obj(o.clone()))),
        Record::Result(o) => Relay::Answer(json!({"result": from_json(&Json::Obj(o.clone()))})),
        Record::Error { code, message } => Relay::Answer(json!({"error": {"code": code, "message": message}})),
        Record::Exit(Exit::Code(n)) => Relay::Answer(json!({"exit": n})),
        Record::Exit(Exit::Signal(n)) => Relay::Answer(json!({"signal": n})),
        other => return Err(format!("the helper sent a caller's record: {other:?}")),
    })
}

pub fn serve(client: &HelperClient, container: &str, p: CallParams, request: Option<u64>, caller: &str, peer: &dyn Peer) -> Outcome {
    let abandoned = || peer.hung_up(Duration::ZERO);
    let mut call = match client.call(container, &p.method, p.params, Obj::new(), caller, &abandoned) {
        Ok(call) => call,
        Err(CallError::Abandoned) => return Outcome::Gone,
        Err(e) => return Outcome::Answer(Err(e.failure())),
    };
    let cancel = call.canceller();
    let failed = |message: String| Outcome::Answer(Err(Failure { code: "failed", message, data: None }));
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(move || {
            loop {
                let next = call.next();
                let more = matches!(next, Ok(Some(_)));
                if tx.send(next).is_err() || !more {
                    return;
                }
            }
        });
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Ok(Some(rec))) => match relay(request, &rec) {
                    Ok(Relay::Answer(answer)) => return Outcome::Answer(Ok(answer)),
                    Ok(Relay::Note(params)) => {
                        if peer.notify("helper.record", params).is_err() {
                            cancel.cancel();
                            return Outcome::Gone;
                        }
                    }
                    Err(e) => {
                        cancel.cancel();
                        return failed(e);
                    }
                },
                Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => return failed("the call ended without a reply".into()),
                Ok(Err(e)) => return failed(e.to_string()),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if peer.hung_up(Duration::ZERO) {
                        cancel.cancel();
                        return Outcome::Gone;
                    }
                }
            }
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::devsbd::proto::channel;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;

    #[derive(Default, Clone)]
    pub(crate) struct Fake(Arc<Mutex<HashMap<String, Link>>>);

    impl Links for Fake {
        fn link(&self, container: &str) -> Option<Link> {
            self.0.lock().unwrap().get(container).cloned()
        }
    }

    impl Fake {
        pub(crate) fn add(&self, container: &str, caps: u32, attach: u64, respond: fn(UnixStream)) {
            let (d_r, h_w) = std::io::pipe().unwrap();
            let (h_r, d_w) = std::io::pipe().unwrap();
            let daemon = Mux::new(d_w);
            let host = Mux::new(h_w);
            let weak = Arc::downgrade(&daemon);
            daemon.on_host_open(Arc::new(move |stream, ch| {
                let (ours, theirs) = UnixStream::pair().unwrap();
                match ch {
                    channel::RPC => {
                        std::thread::spawn(move || respond(theirs));
                    }
                    channel::ENDPOINT => {
                        let (mux, mux2) = (weak.clone(), weak.clone());
                        let tell = move |why: &str| {
                            if let Some(m) = mux.upgrade() {
                                m.set_eof_reason(stream, why);
                            }
                        };
                        let close = move |why: &str| {
                            if let Some(m) = mux2.upgrade() {
                                m.close_stream(stream, why);
                            }
                        };
                        std::thread::spawn(move || fake_endpoint(theirs, tell, close));
                    }
                    _ => return None,
                }
                Some(ours.into())
            }));
            std::thread::spawn(move || daemon.serve(d_r, |_, _| Err("")));
            let h = Arc::clone(&host);
            std::thread::spawn(move || h.serve(h_r, |_, _| Err("")));
            self.0.lock().unwrap().insert(container.to_string(), Link { mux: host, caps, attach, held: Arc::default() });
        }
    }

    static ASKED: AtomicUsize = AtomicUsize::new(0);

    pub(crate) fn respond(s: UnixStream) {
        let mut r = &s;
        let Ok(Some(Record::Call(call))) = rpc::read_record(&mut r) else { return };
        let mut w = &s;
        let mut send = |rec: Record| rpc::write_record(&mut w, &rec);
        match call.method.as_str() {
            "rpc.methods" => {
                ASKED.fetch_add(1, Ordering::SeqCst);
                let _ = send(Record::Result(Obj::new().with("methods", vec!["rpc.methods@1".to_string(), "run.start@2".to_string()])));
            }
            "echo" => {
                let _ = send(Record::Result(Obj::new().with("params", call.params).with("meta", call.meta)));
            }
            "chatty" => {
                let _ = send(Record::Stdout(b"hi\n".to_vec()));
                let _ = send(Record::Event(Obj::new().with("state", "running")));
                let _ = send(Record::Exit(Exit::Code(3)));
            }
            "cat" => loop {
                let rec = match rpc::read_record(&mut r) {
                    Ok(Some(Record::Stdin(b))) => Record::Stdout(b),
                    Ok(Some(Record::Resize { cols, rows })) => {
                        Record::Event(Obj::new().with("cols", i64::from(cols)).with("rows", i64::from(rows)))
                    }
                    Ok(Some(Record::StdinEof)) => Record::Exit(Exit::Code(0)),
                    _ => Record::Exit(Exit::Code(1)),
                };
                let last = matches!(rec, Record::Exit(_));
                let _ = send(rec);
                if last {
                    break;
                }
            },
            "hang" => {
                let _ = send(Record::Stdout(b"working".to_vec()));
                let _ = std::io::copy(&mut r, &mut std::io::sink());
                std::thread::sleep(Duration::from_secs(3));
                return;
            }
            m => {
                let _ = send(Record::error(rpc::code::UNKNOWN_METHOD, format!("no method `{m}`")));
            }
        }
        let _ = s.shutdown(Shutdown::Write);
        let _ = std::io::copy(&mut r, &mut std::io::sink());
    }

    fn fake_endpoint(s: UnixStream, tell: impl FnOnce(&str), close: impl FnOnce(&str)) {
        let Ok(line) = endpoint::read_line(&mut &s, endpoint::MAX_REQUEST) else { return };
        let answer = match endpoint::Request::parse(&line) {
            Ok(endpoint::Request::Command { command, .. }) if command == ["/bin/fail"] || command == ["/bin/long"] => {
                let _ = std::io::Write::write_all(&mut &s, &endpoint::encode_answer(&Ok(())));
                let _ = std::io::Write::write_all(&mut &s, b"partial");
                match command[0].as_str() {
                    "/bin/fail" => tell("exited 1: no \u{1b}[31m--verbose"),
                    _ => tell(&format!("x{}", "é".repeat(endpoint::MAX_REASON))),
                }
                let _ = s.shutdown(Shutdown::Write);
                let _ = std::io::copy(&mut &s, &mut std::io::sink());
                return;
            }
            Ok(endpoint::Request::Command { command, .. }) if command == ["/bin/abort"] => {
                let _ = std::io::Write::write_all(&mut &s, &endpoint::encode_answer(&Ok(())));
                std::thread::sleep(Duration::from_millis(100));
                close("write: Broken pipe");
                return;
            }
            Ok(endpoint::Request::Socket(socket)) if socket == "/run/echo.sock" => Ok(()),
            Ok(endpoint::Request::Socket(socket)) => Err(format!("no such socket ({socket})")),
            Ok(endpoint::Request::Command { command, cwd, user, env, caller }) if command == ["/bin/cat"] => {
                let env: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                let said = format!("{cwd} {} [{}] {caller}\n", user.as_deref().unwrap_or("-"), env.join(","));
                let _ = std::io::Write::write_all(&mut &s, &endpoint::encode_answer(&Ok(())));
                let _ = std::io::Write::write_all(&mut &s, said.as_bytes());
                let _ = std::io::copy(&mut &s, &mut &s);
                let _ = s.shutdown(Shutdown::Write);
                return;
            }
            Ok(endpoint::Request::Command { command, .. }) => {
                Err(format!("cannot run `{}`: no such file or directory", command[0]))
            }
            Err(e) => Err(e),
        };
        let _ = std::io::Write::write_all(&mut &s, &endpoint::encode_answer(&answer));
        if answer.is_ok() {
            let _ = std::io::copy(&mut &s, &mut &s);
            let _ = s.shutdown(Shutdown::Write);
        } else {
            let _ = s.shutdown(Shutdown::Write);
            let _ = std::io::copy(&mut &s, &mut std::io::sink());
        }
    }

    static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

    pub(crate) fn log(line: &str) {
        LINES.lock().unwrap().push(line.to_string());
    }

    pub(crate) fn logged(needle: &str) -> bool {
        LINES.lock().unwrap().iter().any(|l| l.contains(needle))
    }

    fn client(limit: usize) -> (HelperClient, Fake) {
        let fake = Fake::default();
        (HelperClient::with_limit(fake.clone(), limit, log), fake)
    }

    fn no() -> Obj {
        Obj::new()
    }

    #[test]
    fn a_call_stamps_the_caller_and_reads_to_its_last_record() {
        let (c, fake) = client(4);
        fake.add("c1", caps::RPC, 1, respond);
        let params = Obj::new().with("argv", vec!["ls".to_string()]);
        let meta = Obj::new().with("caller", "spoofed").with("deadline", 5i64);
        let mut call = c.call("c1", "echo", params.clone(), meta, "disp-1", &|| false).unwrap();
        let Some(Record::Result(o)) = call.next().unwrap() else { panic!() };
        assert_eq!(o.obj("params"), Some(&params));
        assert_eq!(o.obj("meta").unwrap().str("caller"), Some("disp-1"), "stamped over");
        assert_eq!(o.obj("meta").unwrap().int("deadline"), Some(5));
        assert_eq!(call.next().unwrap(), None, "done after the last record");
        drop(call);
        assert!(logged("helper c1: echo from disp-1: ok ("), "{:?}", LINES.lock().unwrap());

        let mut call = c.call("c1", "chatty", no(), no(), "cli", &|| false).unwrap();
        let mut recs = Vec::new();
        while let Some(rec) = call.next().unwrap() {
            recs.push(rec);
        }
        assert_eq!(recs.len(), 3);
        assert_eq!(recs[2], Record::Exit(Exit::Code(3)));
        drop(call);
        assert!(logged("helper c1: chatty from cli: exit 3 ("));
    }

    #[test]
    fn a_call_with_input_sends_stdin_resize_and_eof() {
        let (c, fake) = client(4);
        fake.add("c5", caps::RPC, 1, respond);
        let (mut call, mut input) = c.call_with_input("c5", "cat", no(), no(), "control_plane", &|| false).unwrap();
        let big = vec![b'x'; rpc::MAX_RECORD as usize + 10];
        let writer = std::thread::spawn(move || {
            input.stdin(b"hi").unwrap();
            input.resize(120, 40).unwrap();
            input.stdin(&big).unwrap();
            input.stdin_eof().unwrap();
            input
        });
        let mut recs = Vec::new();
        while let Some(rec) = call.next().unwrap() {
            recs.push(rec);
        }
        let input = writer.join().unwrap();
        assert_eq!(recs[0], Record::Stdout(b"hi".to_vec()));
        assert_eq!(recs[1], Record::Event(Obj::new().with("cols", 120i64).with("rows", 40i64)));
        let sizes: Vec<usize> = recs[2..4].iter().map(|r| if let Record::Stdout(b) = r { b.len() } else { 0 }).collect();
        assert_eq!(sizes, [rpc::MAX_RECORD as usize, 10], "chunked at MAX_RECORD");
        assert_eq!(recs[4..], [Record::Exit(Exit::Code(0))]);
        drop((input, call));
        assert!(logged("helper c5: cat from control_plane: exit 0 ("));

        let (mut call, input) = c.call_with_input("c5", "cat", no(), no(), "control_plane", &|| false).unwrap();
        drop(input);
        assert_eq!(call.next().unwrap(), Some(Record::Exit(Exit::Code(1))), "dropped: Eof");
        let mut call = c.call("c5", "cat", no(), no(), "control_plane", &|| false).unwrap();
        assert_eq!(call.next().unwrap(), Some(Record::Exit(Exit::Code(1))));
    }

    #[test]
    fn no_bridge_and_no_rpc_cap_fail_before_any_stream() {
        let (c, fake) = client(4);
        fake.add("old", caps::TCP_FORWARD, 1, respond);
        assert!(matches!(c.call("none", "echo", no(), no(), "cli", &|| false), Err(CallError::NoBridge(_))));
        let Err(e) = c.call("old", "echo", no(), no(), "cli", &|| false) else { panic!() };
        assert!(matches!(e, CallError::Unsupported(_)));
        assert_eq!(e.failure().code, "unsupported");
        assert_eq!(c.offers("old", "run.start", "cli").unwrap(), false, "falls back like an unoffered method");
        assert!(logged("helper old: echo from cli: the helper in old has no RPC"));
    }

    #[test]
    fn an_endpoint_opens_to_the_socket_or_says_why_not() {
        use std::io::{Read, Write};
        let (c, fake) = client(4);
        fake.add("old", caps::RPC, 1, respond);
        fake.add("c1", caps::RPC | caps::ENDPOINT, 1, respond);
        let echo = socket("/run/echo.sock");
        assert!(matches!(c.open_endpoint("none", "e of i", &echo), Err(EndpointError::NoBridge(_))));
        assert!(matches!(c.open_endpoint("old", "e of i", &echo), Err(EndpointError::Unsupported(_, "endpoints"))));

        let mut conn = c.open_endpoint("c1", "e of i", &echo).unwrap();
        conn.write_all(b"ping").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        conn.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"ping", "only the socket's bytes after the answer");

        let Err(EndpointError::Refused(why)) = c.open_endpoint("c1", "e of i", &socket("/run/nope.sock")) else { panic!("not refused") };
        assert_eq!(why, "no such socket (/run/nope.sock)");
    }

    #[test]
    fn endpoint_streams_and_calls_with_input_hold_their_link_while_open() {
        use std::io::{Read, Write};
        let (c, fake) = client(4);
        fake.add("c1", caps::RPC | caps::ENDPOINT, 1, respond);
        let held = fake.link("c1").unwrap().held;
        let count = || held.load(Ordering::SeqCst);
        let settled = |n: usize| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while count() != n {
                assert!(Instant::now() < deadline, "held {} streams, not {n}", count());
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        let mut conn = c.open_endpoint("c1", "e of i", &socket("/run/echo.sock")).unwrap();
        assert_eq!(count(), 1);
        assert!(matches!(c.open_endpoint("c1", "e of i", &socket("/run/nope.sock")), Err(EndpointError::Refused(_))));
        settled(1);
        let (call, input) = c.call_with_input("c1", "cat", no(), no(), "control_plane", &|| false).unwrap();
        assert_eq!(count(), 2);
        let mut plain = c.call("c1", "echo", no(), no(), "cli", &|| false).unwrap();
        assert_eq!(count(), 2, "a call without input isn't held");
        while plain.next().unwrap().is_some() {}
        drop((input, call));
        settled(1);
        conn.write_all(b"ping").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        conn.read_to_end(&mut Vec::new()).unwrap();
        settled(0);
    }

    fn socket(path: &str) -> endpoint::Request {
        endpoint::Request::Socket(path.into())
    }

    fn command(program: &str, user: Option<&str>) -> endpoint::Request {
        endpoint::Request::Command {
            command: vec![program.into()],
            cwd: "/w".into(),
            user: user.map(str::to_string),
            env: vec![("EDITOR".into(), "vi".into())],
            caller: "user".into(),
        }
    }

    #[test]
    fn a_command_endpoint_opens_on_a_helper_with_the_cap_or_says_why_not() {
        use std::io::{Read, Write};
        let (c, fake) = client(4);
        fake.add("sockets-only", caps::RPC | caps::ENDPOINT, 1, respond);
        fake.add("c1", caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND, 1, respond);
        let Err(e) = c.open_endpoint("sockets-only", "e of i", &command("/bin/cat", None)) else { panic!("opened") };
        assert!(matches!(e, EndpointError::Unsupported(_, _)));
        assert_eq!(e.to_string(), "the helper in sockets-only has no command endpoints: restart the instance");
        assert!(c.open_endpoint("sockets-only", "e of i", &socket("/run/echo.sock")).is_ok(), "its sockets still open");

        let mut conn = c.open_endpoint("c1", "e of i", &command("/bin/cat", Some("vscode"))).unwrap();
        conn.write_all(b"ping").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        let mut back = String::new();
        conn.read_to_string(&mut back).unwrap();
        assert_eq!(back, "/w vscode [EDITOR=vi] user\nping", "the request carried cwd, user, env and caller; no caller line");

        let Err(EndpointError::Refused(why)) = c.open_endpoint("c1", "e of i", &command("/bin/nope", None)) else { panic!("not refused") };
        assert_eq!(why, "cannot run `/bin/nope`: no such file or directory");

        let huge = endpoint::Request::Command {
            command: vec!["/bin/cat".into()],
            cwd: "/w".into(),
            user: None,
            env: vec![("BIG".into(), "x".repeat(endpoint::MAX_REQUEST))],
            caller: "user".into(),
        };
        let Err(EndpointError::Io(e)) = c.open_endpoint("c1", "e of i", &huge) else { panic!("sent") };
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn a_failed_command_endpoint_is_logged_once_its_stream_ends() {
        use std::io::{Read, Write};
        let (c, fake) = client(4);
        fake.add("c7", caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND, 1, respond);
        let mut conn = c.open_endpoint("c7", "claude of web-1", &command("/bin/fail", None)).unwrap();
        let mut back = String::new();
        conn.read_to_string(&mut back).unwrap();
        assert_eq!(back, "partial", "stdout untouched, the reason out of band");
        conn.shutdown(Shutdown::Write).unwrap();
        let line = "helper c7: endpoint claude of web-1 from user: exited 1: no \\u{1b}[31m--verbose";
        let deadline = Instant::now() + Duration::from_secs(10);
        while !logged(line) {
            assert!(Instant::now() < deadline, "{:?}", LINES.lock().unwrap());
            std::thread::sleep(TICK);
        }
        let mut conn = c.open_endpoint("c7", "cat of web-1", &command("/bin/cat", None)).unwrap();
        conn.write_all(b"x").unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        conn.read_to_end(&mut Vec::new()).unwrap();
        drop(conn);
        let mut conn = c.open_endpoint("c7", "abort of web-1", &command("/bin/abort", None)).unwrap();
        conn.read_to_end(&mut Vec::new()).unwrap();
        drop(conn);
        let mut conn = c.open_endpoint("c7", "long of web-1", &command("/bin/long", None)).unwrap();
        conn.read_to_end(&mut Vec::new()).unwrap();
        conn.shutdown(Shutdown::Write).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let long = || LINES.lock().unwrap().iter().find(|l| l.starts_with("helper c7: endpoint long of web-1")).cloned();
        while long().is_none() {
            assert!(Instant::now() < deadline, "{:?}", LINES.lock().unwrap());
            std::thread::sleep(TICK);
        }
        let told = long().unwrap().split_once("from user: ").unwrap().1.to_string();
        assert_eq!(told.len(), endpoint::MAX_REASON - 1, "cut to MAX_REASON at a char boundary: {told}");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!logged("helper c7: endpoint cat of web-1"), "a clean end logs nothing");
        assert!(!logged("helper c7: endpoint abort of web-1"), "nor a stream ended by a Close");
    }

    #[test]
    fn the_endpoint_handshake_rejects_a_bad_or_missing_answer() {
        let answer = |reply: &'static [u8]| {
            let (mut host, helper) = UnixStream::pair().unwrap();
            std::thread::spawn(move || {
                let _ = endpoint::read_line(&mut &helper, endpoint::MAX_REQUEST);
                let _ = std::io::Write::write_all(&mut &helper, reply);
            });
            endpoint_handshake(&mut host, &socket("/run/a.sock").encode())
        };
        assert!(matches!(answer(b"{\"ok\":true}\n"), Ok(())));
        let Err(EndpointError::Refused(why)) = answer(b"{\"error\":\"connection refused (/run/a.sock)\"}\n") else { panic!() };
        assert_eq!(why, "connection refused (/run/a.sock)");
        let Err(EndpointError::Io(e)) = answer(b"{\"ok\":false}\n") else { panic!() };
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        let Err(EndpointError::Io(e)) = answer(b"") else { panic!() };
        assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn dropping_or_cancelling_a_call_closes_its_stream() {
        let (c, fake) = client(4);
        fake.add("c2", caps::RPC, 1, respond);
        let mut call = c.call("c2", "hang", no(), no(), "cli", &|| false).unwrap();
        assert_eq!(call.next().unwrap(), Some(Record::Stdout(b"working".to_vec())));
        let cancel = call.canceller();
        let reader = std::thread::spawn(move || {
            let e = call.next().unwrap_err();
            (e.to_string(), call)
        });
        std::thread::sleep(Duration::from_millis(50));
        cancel.cancel();
        let (why, call) = reader.join().unwrap();
        assert_eq!(why, "cancelled");
        drop(call);
        assert!(logged("helper c2: hang from cli: cancelled ("));
        let call = c.call("c2", "hang", no(), no(), "drop", &|| false).unwrap();
        drop(call);
        assert!(logged("helper c2: hang from drop: cancelled ("));
        assert!(c.inner.lanes.lock().unwrap().is_empty(), "slots freed");
    }

    #[test]
    fn calls_past_the_limit_queue_in_order_and_an_abandoned_one_leaves() {
        let (c, fake) = client(2);
        fake.add("c3", caps::RPC, 1, respond);
        let a = c.call("c3", "hang", no(), no(), "a", &|| false).unwrap();
        let b = c.call("c3", "hang", no(), no(), "b", &|| false).unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (c, started) = (c.clone(), Arc::clone(&started));
            std::thread::spawn(move || {
                let call = c.call("c3", "echo", no(), no(), "third", &|| false);
                started.store(true, Ordering::SeqCst);
                call.map(|mut call| call.next().unwrap())
            })
        };
        std::thread::sleep(Duration::from_millis(200));
        assert!(!started.load(Ordering::SeqCst), "queued behind the limit");
        let t = Instant::now();
        let gone = c.call("c3", "echo", no(), no(), "fourth", &|| t.elapsed() > Duration::from_millis(100));
        assert!(matches!(gone, Err(CallError::Abandoned)));
        assert!(logged("helper c3: echo from fourth: abandoned in the queue"));
        assert!(!started.load(Ordering::SeqCst));
        drop(a);
        let answered = waiter.join().unwrap().unwrap();
        assert!(matches!(answered, Some(Record::Result(_))));
        assert_eq!(c.inner.lanes.lock().unwrap()["c3"].active, 1, "b still runs");
        drop(b);
        assert!(c.inner.lanes.lock().unwrap().is_empty());
    }

    #[test]
    fn queue_rule() {
        let lane = Lane { active: 1, queue: VecDeque::from([7, 8]) };
        assert!(may_start(&lane, 7, 2));
        assert!(!may_start(&lane, 8, 2), "not first in line");
        assert!(!may_start(&lane, 7, 1), "no slot");
    }

    #[test]
    fn offers_caches_rpc_methods_per_attach() {
        let (c, fake) = client(4);
        fake.add("c4", caps::RPC, 1, respond);
        let before = ASKED.load(Ordering::SeqCst);
        assert!(c.offers("c4", "run.start", "cli").unwrap());
        assert!(c.offers("c4", "run.start@2", "cli").unwrap());
        assert!(!c.offers("c4", "run.start@1", "cli").unwrap());
        assert!(!c.offers("c4", "run.wait", "cli").unwrap());
        assert_eq!(ASKED.load(Ordering::SeqCst) - before, 1, "asked once");
        fake.add("c4", caps::RPC, 2, respond);
        assert!(c.offers("c4", "rpc.methods", "cli").unwrap());
        assert_eq!(ASKED.load(Ordering::SeqCst) - before, 2);
        assert!(matches!(c.offers("gone", "x", "cli"), Err(CallError::NoBridge(_))));
    }

    #[test]
    fn offered_matches_names_and_versions() {
        let list = ["rpc.methods@1".to_string(), "run.start@2".to_string()];
        assert!(offered(&list, "run.start"));
        assert!(offered(&list, "run.start@2"));
        assert!(!offered(&list, "run.start@1"));
        assert!(!offered(&list, "run"));
    }

    #[test]
    fn params_convert_within_the_rpc_subset() {
        let v = json!({"argv": ["a", "b"], "cwd": "/w", "n": -3, "tty": true, "x": null, "env": {"A": "1"}});
        let o = to_obj(&v).unwrap();
        assert_eq!(from_json(&Json::Obj(o)), v);
        assert_eq!(to_obj(&Value::Null).unwrap(), Obj::new());
        assert!(to_obj(&json!([])).is_err());
        assert!(to_obj(&json!({"f": 1.5})).unwrap_err().contains("integers"));
        assert!(to_obj(&json!({"a": [1]})).unwrap_err().contains("strings only"));
        assert!(to_obj(&json!({"a": {"b": {}}})).is_ok(), "params at 2, then 3 and 4");
        assert!(to_obj(&json!({"a": {"b": {"c": {}}}})).unwrap_err().contains("nest"));
        let call = Record::Call(rpc::Call { method: "m".into(), params: to_obj(&json!({"a": {"b": {}}})).unwrap(), meta: Obj::new() });
        let bytes = call.encode();
        assert_eq!(rpc::read_record(&mut &bytes[..]).unwrap(), Some(call));
    }

    #[test]
    fn helper_call_params() {
        let p = parse(json!({"instance": "web", "method": "rpc.methods"})).unwrap();
        assert_eq!((p.instance.as_str(), p.method.as_str(), p.params), ("web", "rpc.methods", Obj::new()));
        assert_eq!(parse(json!({"instance": "web"})).unwrap_err().code, "invalid");
        assert_eq!(parse(json!({"instance": "", "method": "m"})).unwrap_err().code, "invalid");
        assert_eq!(parse(json!({"instance": "w", "method": "m", "params": [1]})).unwrap_err().code, "invalid");
    }

    #[test]
    fn helper_call_is_not_in_the_npm_typings() {
        use crate::serve::dts::prop_type;
        assert!(prop_type("ApiMethods", "helper.call").is_none());
        assert!(prop_type("ApiEvents", "helper.record").is_none());
    }

    #[test]
    fn records_relay_as_notes_then_one_answer() {
        let r = |rec: Record| relay(Some(4), &rec).unwrap();
        assert_eq!(r(Record::Stdout(b"hi".to_vec())), Relay::Note(json!({"request": 4, "record": "stdout", "data": "hi"})));
        assert_eq!(
            r(Record::Event(Obj::new().with("state", "done"))),
            Relay::Note(json!({"request": 4, "record": "event", "data": {"state": "done"}}))
        );
        assert_eq!(r(Record::Result(Obj::new().with("id", "r1"))), Relay::Answer(json!({"result": {"id": "r1"}})));
        assert_eq!(r(Record::error("bad-request", "x")), Relay::Answer(json!({"error": {"code": "bad-request", "message": "x"}})));
        assert_eq!(r(Record::Exit(Exit::Signal(9))), Relay::Answer(json!({"signal": 9})));
        assert!(relay(None, &Record::StdinEof).is_err());
    }

    #[derive(Default)]
    struct Conn1 {
        notes: Mutex<Vec<(String, Value)>>,
        hang_up: AtomicBool,
    }

    impl Peer for Conn1 {
        fn notify(&self, method: &str, params: Value) -> io::Result<()> {
            self.notes.lock().unwrap().push((method.to_string(), params));
            Ok(())
        }
        fn hung_up(&self, tick: Duration) -> bool {
            std::thread::sleep(tick);
            self.hang_up.load(Ordering::SeqCst)
        }
        fn draining(&self) -> bool {
            false
        }
    }

    fn call_params(method: &str) -> CallParams {
        CallParams { instance: "web".into(), method: method.into(), params: Obj::new() }
    }

    #[test]
    fn serve_relays_records_and_answers_the_last() {
        let (c, fake) = client(4);
        fake.add("c5", caps::RPC, 1, respond);
        let peer = Conn1::default();
        let Outcome::Answer(Ok(answer)) = serve(&c, "c5", call_params("chatty"), Some(9), "cli", &peer) else { panic!() };
        assert_eq!(answer, json!({"exit": 3}));
        let notes = peer.notes.lock().unwrap();
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().all(|(m, p)| m == "helper.record" && p["request"] == 9));
        assert_eq!(notes[1].1["data"], json!({"state": "running"}));
        drop(notes);

        let Outcome::Answer(Ok(answer)) = serve(&c, "c5", call_params("nope"), Some(1), "cli", &peer) else { panic!() };
        assert_eq!(answer["error"]["code"], "unknown-method");
        let Outcome::Answer(Err(f)) = serve(&c, "none", call_params("echo"), Some(1), "cli", &peer) else { panic!() };
        assert_eq!(f.code, "not-found");
    }

    #[test]
    fn serve_cancels_on_a_hang_up() {
        let (c, fake) = client(4);
        fake.add("c6", caps::RPC, 1, respond);
        let peer = Arc::new(Conn1::default());
        let hanger = Arc::clone(&peer);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            hanger.hang_up.store(true, Ordering::SeqCst);
        });
        assert!(matches!(serve(&c, "c6", call_params("hang"), Some(1), "cli", &*peer), Outcome::Gone));
        assert!(logged("helper c6: hang from cli: cancelled ("));
        assert!(c.inner.lanes.lock().unwrap().is_empty());
    }
}
