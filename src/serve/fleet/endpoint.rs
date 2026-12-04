//! The instance host's end of a fleet link's `ENDPOINT` stream
//! (docs/architecture/daemon/fleet.md, *ENDPOINT*): one endpoint of an
//! instance lent to the stream's peer, opened as `endpoint.open` opens a
//! local client's.
//!
//! The origin's first line is a [`Request`]: the instance by exact name or
//! id and no root, since [`gate`] looks it up among the peer's lent
//! instances only (`lent::lent_instances`), any other answering `not-found`.
//! This end answers one line ([`answer_line`], read back by
//! [`parse_answer`]) with `endpoint.open`'s error codes, then splices the
//! stream to the endpoint until both directions end; a refusal closes it,
//! so the origin sends nothing past its request before the answer (bytes
//! left unread reset the stream, the answer with it).
//! The caller is this daemon's (`Caller::User`, its line written here when
//! the endpoint takes one), never anything the origin sent. [`serve`]'s
//! `open` (the daemon's: `endpoint_open::open_waking`, as for a local
//! open) wakes a stopped instance unless the request's `start` is false;
//! the origin hanging up meanwhile (its stream readable at EOF: it sends
//! nothing before the answer) drops the open, unanswered. Everything but
//! [`serve`] is pure.
//!
//! [`refuse`] answers a stream nothing here can open (no bridges, no route
//! to its destination) the same way, its request read first.
//!
//! The origin's end is the user's daemon (`endpoint.open {machine}`): it
//! writes the request, reads the answer byte by byte ([`read_answer`]; the
//! endpoint's bytes may follow it at once) and relays a refusal with its
//! code ([`relayed`]).

use std::io::{Read, Write};
use std::net::Shutdown;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::lent::{self, Files, Peer, Reach};
use crate::devsbd::mux::Conn;
use crate::endpoints::Caller;
use crate::serve::api::ApiError;
use crate::serve::endpoint::Stream;
use crate::serve::endpoint_open::{self, Target};
use crate::serve::helper::EndpointError;
use crate::state::State;

const REQUEST_WAIT: Duration = Duration::from_secs(30);

const REQUEST_LIMIT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub instance: String,
    pub name: String,
    #[serde(default = "yes")]
    pub start: bool,
}

fn yes() -> bool {
    true
}

impl Request {
    pub fn line(&self) -> String {
        let json = serde_json::to_string(self).expect("a request serializes");
        format!("{json}\n")
    }

    pub fn parse(line: &[u8]) -> Result<Request, String> {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        serde_json::from_slice(line).map_err(|e| format!("bad endpoint request: {e}"))
    }
}

pub fn read_request(r: &mut impl Read) -> Result<Request, String> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => return Err("the stream ended before the endpoint request".into()),
            Ok(_) if byte[0] == b'\n' => return Request::parse(&line),
            Ok(_) if line.len() >= REQUEST_LIMIT => return Err(format!("no endpoint request in the first {REQUEST_LIMIT} bytes")),
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("reading the endpoint request: {e}")),
        }
    }
}

pub fn gate(req: &Request, state: &State, reach: &Reach, host_agent: bool) -> Result<Target, ApiError> {
    let lent = lent::lent_instances(state, reach);
    endpoint_open::target(state, &req.instance, &req.name, req.start, host_agent, |key| lent.names.contains(key))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub code: String,
    pub message: String,
}

pub fn answer_line(answer: &Result<(), ApiError>) -> String {
    let json = match answer {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "error": { "code": e.code, "message": e.message } }),
    };
    format!("{json}\n")
}

pub fn parse_answer(line: &[u8]) -> Result<Result<(), Refused>, String> {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let bad = || format!("bad endpoint answer: {}", quoted(line));
    let answer: Value = serde_json::from_slice(line).map_err(|_| bad())?;
    if answer == json!({ "ok": true }) {
        return Ok(Ok(()));
    }
    let error = answer.as_object().filter(|o| o.len() == 1).and_then(|o| o.get("error"));
    let field = |key: &str| error.and_then(|e| e.get(key)).and_then(Value::as_str).map(str::to_string);
    match (field("code"), field("message")) {
        (Some(code), Some(message)) => Ok(Err(Refused { code, message })),
        _ => Err(bad()),
    }
}

fn awaited_request(link: &Stream) -> Result<Request, String> {
    let _ = link.set_read_timeout(Some(REQUEST_WAIT));
    let request = read_request(&mut &*link);
    let _ = link.set_read_timeout(None);
    request
}

const QUOTED: usize = 200;

fn quoted(line: &[u8]) -> String {
    let more = if line.len() > QUOTED { "…" } else { "" };
    format!("{}{more}", String::from_utf8_lossy(&line[..line.len().min(QUOTED)]).escape_debug())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unanswered {
    Closed,
    Bad(String),
}

pub fn read_answer(r: &mut impl Read, gone: impl Fn() -> bool) -> Result<Option<Result<(), Refused>>, Unanswered> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) if line.is_empty() => return Err(Unanswered::Closed),
            Ok(0) => return Err(Unanswered::Bad("the stream ended inside the endpoint answer".into())),
            Ok(_) if byte[0] == b'\n' => return parse_answer(&line).map(Some).map_err(Unanswered::Bad),
            Ok(_) if line.len() >= REQUEST_LIMIT => {
                return Err(Unanswered::Bad(format!("no endpoint answer in the first {REQUEST_LIMIT} bytes")));
            }
            Ok(_) => line.push(byte[0]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if gone() {
                    return Ok(None);
                }
            }
            Err(e) => return Err(Unanswered::Bad(format!("reading the endpoint answer: {e}"))),
        }
    }
}

pub fn unanswered(machine: &str, why: Unanswered) -> ApiError {
    match why {
        Unanswered::Closed => ApiError::failed(format!(
            "`{machine}` closed the endpoint stream unanswered: it doesn't serve endpoints (an older devsandbox there), \
             or its link or daemon went down before answering"
        )),
        Unanswered::Bad(why) => ApiError::failed(format!("{machine}: {why}")),
    }
}

pub fn relayed(machine: &str, refused: Refused) -> ApiError {
    let message = format!("{machine}: {}", refused.message);
    match refused.code.as_str() {
        "invalid" => ApiError::invalid(message),
        "not-found" => ApiError::not_found(message),
        "no-endpoint" => ApiError::no_endpoint(message),
        "not-running" => ApiError::not_running(message),
        "unsupported" => ApiError::unsupported(message),
        "denied" => ApiError::denied(message),
        "failed" => ApiError::failed(message),
        "internal" => ApiError::internal(anyhow::anyhow!(message)),
        other => ApiError::failed(format!("{message} ({other})")),
    }
}

pub fn refuse(link: Stream, e: &ApiError) {
    let _ = awaited_request(&link);
    let _ = (&link).write_all(answer_line(&Err(e.clone())).as_bytes());
    let _ = link.shutdown(Shutdown::Both);
}

pub type Gone<'a> = &'a dyn Fn(Duration) -> bool;

pub fn serve(
    link: Stream,
    files: &Files,
    peer: &Peer,
    host_agent: bool,
    open: impl FnOnce(&Target, Caller, Gone) -> Result<Option<Conn>, ApiError>,
    log: fn(&str),
) {
    let request = awaited_request(&link);
    let what = match &request {
        Ok(req) => format!("{} of {}", req.name.escape_debug(), req.instance.escape_debug()),
        Err(_) => "? of ?".into(),
    };
    let opened = request.map_err(ApiError::invalid).and_then(|req| open_gated(&req, &link, files, peer, host_agent, open, log));
    let opened = match opened {
        Ok(None) => {
            log(&format!("fleet: endpoint {what} for {}: the origin left before its answer", peer.name));
            let _ = link.shutdown(Shutdown::Both);
            return;
        }
        Ok(Some(endpoint)) => Ok(endpoint),
        Err(e) => Err(e),
    };
    let answer = opened.as_ref().map(|_| ()).map_err(Clone::clone);
    match &answer {
        Ok(()) => log(&format!("fleet: endpoint {what} for {}, caller user", peer.name)),
        Err(e) => log(&format!("fleet: refused endpoint {what} for {}: {}", peer.name, e.message.escape_debug())),
    }
    if (&link).write_all(answer_line(&answer).as_bytes()).is_err() {
        return;
    }
    match opened {
        Ok(endpoint) => endpoint_open::splice(link, endpoint),
        Err(_) => {
            let _ = link.shutdown(Shutdown::Both);
        }
    }
}

fn open_gated(
    req: &Request,
    link: &Stream,
    files: &Files,
    peer: &Peer,
    host_agent: bool,
    open: impl FnOnce(&Target, Caller, Gone) -> Result<Option<Conn>, ApiError>,
    log: fn(&str),
) -> Result<Option<Conn>, ApiError> {
    let state = State::load_at(&files.state).map_err(|e| ApiError::failed(format!("{e:#}")))?;
    let (reach, warning) = Reach::load(files, peer.fleet_root.as_deref());
    if let Some(w) = warning {
        log(&format!("fleet: an ENDPOINT stream from {}: {w}", peer.name));
    }
    let target = gate(req, &state, &reach, host_agent)?;
    let caller = Caller::User;
    let gone = |tick: Duration| crate::serve::daemon::hung_up(link, tick);
    let Some(mut endpoint) = open(&target, caller, &gone)? else { return Ok(None) };
    if target.endpoint.writes_caller_line() {
        endpoint
            .write_all(caller.line().as_bytes())
            .map_err(|e| endpoint_open::refusal(&target, &EndpointError::Io(e)))?;
    }
    Ok(Some(endpoint))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::serve::helper::HelperClient;
    use crate::devsbd::proto::caps;
    use crate::serve::helper::tests::{Fake, log, logged, respond};
    use crate::worker_policy::Trust;

    fn scratch(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("dsv-fleet-endpoint-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn req(instance: &str, name: &str) -> Request {
        Request { instance: instance.into(), name: name.into(), start: true }
    }

    #[test]
    fn the_request_is_one_bounded_line() {
        let wire = req("web-1", "zidane").line() + "BYTES";
        let mut r = wire.as_bytes();
        assert_eq!(read_request(&mut r).unwrap(), req("web-1", "zidane"));
        assert_eq!(r, b"BYTES", "nothing past the newline is read");
        let quiet = read_request(&mut &b"{\"instance\":\"web-1\",\"name\":\"z\",\"start\":false}\r\n"[..]).unwrap();
        assert_eq!(quiet, Request { start: false, ..req("web-1", "z") });
        assert!(read_request(&mut &b"{\"instance\":\"web-1\",\"name\":\"z\",\"root\":\"/f\"}\n"[..]).unwrap_err().contains("unknown field `root`"));
        assert!(read_request(&mut &b"{\"instance\":\"web-1\"}\n"[..]).unwrap_err().contains("missing field `name`"));
        assert!(read_request(&mut &b"nope\n"[..]).unwrap_err().starts_with("bad endpoint request"));
        assert_eq!(read_request(&mut &b"{\"instance\":"[..]).unwrap_err(), "the stream ended before the endpoint request");
        let long = "x".repeat(REQUEST_LIMIT + 1);
        assert!(read_request(&mut long.as_bytes()).unwrap_err().starts_with("no endpoint request in the first"));
    }

    #[test]
    fn the_request_wait_never_outlives_the_request() {
        let (origin, ours) = Stream::pair().unwrap();
        (&origin).write_all((req("web", "echo").line() + "BYTES").as_bytes()).unwrap();
        assert_eq!(awaited_request(&ours).unwrap(), req("web", "echo"));
        assert_eq!(ours.read_timeout().unwrap(), None, "the splice waits as long as the endpoint does");
        drop(origin);
        assert!(awaited_request(&ours).is_err());
        assert_eq!(ours.read_timeout().unwrap(), None, "cleared after a refusal too");
    }

    fn instance(name: &str, dir: Option<&Path>) -> String {
        let dir = dir.map(|d| format!("config_dir = {:?}\n", d.to_str().unwrap())).unwrap_or_default();
        format!(
            "[instance.{name}]\ninstance_id = \"id-{name}\"\nsandbox = \"web\"\ncontainer = \"devsandbox-fe-{name}\"\n\
             folder = \"/w\"\nworkspace = \"/w\"\ncreated_unix = 1\n{dir}\
             [[instance.{name}.endpoints]]\nname = \"echo\"\nsocket = \"/run/echo.sock\"\n\
             [[instance.{name}.endpoints]]\nname = \"bare\"\nsocket = \"/run/echo.sock\"\ncaller = \"none\"\n\
             [[instance.{name}.endpoints]]\nname = \"agent\"\ncommand = [\"/bin/cat\"]\n"
        )
    }

    #[test]
    fn the_gate_opens_lent_instances_only_by_exact_name_or_id() {
        let b = scratch("gate");
        let root = b.join("fleet/control_plane");
        let text = instance("web-1", Some(&root.join("cfg"))) + &instance("own", Some(&b.join("mine"))) + &instance("bare", None);
        let state: State = toml::from_str(&text).unwrap();
        let reach = |trust: Trust, own: &[&Path]| Reach { trust, fleet_root: Some(root.clone()), own: own.iter().map(|p| p.to_path_buf()).collect() };
        let worker = reach(Trust::Worker, &[]);
        let code = |r: Result<Target, ApiError>| r.unwrap_err().code;

        let t = gate(&req("web-1", "echo"), &state, &worker, false).unwrap();
        assert_eq!((t.instance.as_str(), t.container.as_str(), t.start), ("web-1", "devsandbox-fe-web-1", true));
        assert_eq!(gate(&req("id-web-1", "echo"), &state, &worker, false).unwrap().instance, "web-1", "by id");
        assert_eq!(code(gate(&req("web", "echo"), &state, &worker, false)), "not-found", "exact names only");
        assert_eq!(code(gate(&req("web-1", "nope"), &state, &worker, false)), "no-endpoint");
        assert_eq!(code(gate(&req("", "echo"), &state, &worker, false)), "invalid");
        assert_eq!(code(gate(&req("web-1", ""), &state, &worker, false)), "invalid");

        let unlent = gate(&req("own", "echo"), &state, &worker, false).unwrap_err();
        let absent = gate(&req("gone", "echo"), &state, &worker, false).unwrap_err();
        assert_eq!((unlent.code, absent.code), ("not-found", "not-found"));
        assert_eq!(unlent.message, "no instance `own`", "the same answer whether it exists or not");
        assert_eq!(code(gate(&req("id-own", "echo"), &state, &worker, false)), "not-found", "nor by id");
        assert_eq!(gate(&req("own", "echo"), &state, &reach(Trust::Worker, &[&b.join("mine")]), false).unwrap().instance, "own", "an own root's");
        assert_eq!(code(gate(&req("bare", "echo"), &state, &worker, false)), "not-found", "no recorded root: never lent");

        let full = reach(Trust::Full, &[]);
        assert_eq!(gate(&req("own", "echo"), &state, &full, false).unwrap().instance, "own", "`full`: any root");
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn the_answer_round_trips() {
        assert_eq!(answer_line(&Ok(())), "{\"ok\":true}\n");
        assert_eq!(parse_answer(answer_line(&Ok(())).as_bytes()), Ok(Ok(())));
        let e = ApiError::not_running("`web-1` isn't running");
        let refused = Refused { code: "not-running".into(), message: "`web-1` isn't running".into() };
        assert_eq!(parse_answer(answer_line(&Err(e)).as_bytes()), Ok(Err(refused)));
        for bad in ["nope", "{\"ok\":false}", "{\"error\":{\"code\":\"x\"}}", "{\"ok\":true,\"error\":{\"code\":\"x\",\"message\":\"y\"}}"] {
            assert!(parse_answer(bad.as_bytes()).unwrap_err().starts_with("bad endpoint answer"), "{bad}");
        }
    }

    #[test]
    fn the_answer_is_read_up_to_its_newline_and_gives_up_once_the_client_left() {
        let wire = answer_line(&Ok(())) + "ENDPOINT";
        let mut r = wire.as_bytes();
        assert_eq!(read_answer(&mut r, || false), Ok(Some(Ok(()))));
        assert_eq!(r, b"ENDPOINT", "the endpoint's bytes stay unread");
        assert_eq!(read_answer(&mut &b""[..], || false), Err(Unanswered::Closed), "closed unanswered");
        let bad = |wire: &[u8]| match read_answer(&mut &*wire, || false) {
            Err(Unanswered::Bad(why)) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(bad(b"{\"ok\""), "the stream ended inside the endpoint answer");
        assert_eq!(bad(b"junk\x07\n"), "bad endpoint answer: junk\\u{7}", "escaped");
        let long = bad(format!("{}\n", "x".repeat(1000)).as_bytes());
        assert_eq!(long, format!("bad endpoint answer: {}…", "x".repeat(QUOTED)), "capped");

        let e = unanswered("box", Unanswered::Closed);
        assert_eq!(e.code, "failed", "ambiguous: an older member, or a link or daemon gone");
        assert!(e.message.contains("`box` closed the endpoint stream unanswered") && e.message.contains("went down"), "{}", e.message);
        let e = unanswered("box", Unanswered::Bad("why".into()));
        assert_eq!((e.code, e.message.as_str()), ("failed", "box: why"));

        let (origin, far) = Stream::pair().unwrap();
        origin.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
        let ticks = std::cell::Cell::new(0);
        let gone = || {
            ticks.set(ticks.get() + 1);
            ticks.get() == 3
        };
        assert_eq!(read_answer(&mut &origin, gone), Ok(None));
        assert_eq!(ticks.get(), 3, "the client is checked between ticks");
        drop(far);
    }

    #[test]
    fn a_refusal_is_relayed_with_its_code() {
        let refused = |code: &str| relayed("box", Refused { code: code.into(), message: "why".into() });
        for code in ["invalid", "not-found", "no-endpoint", "not-running", "unsupported", "denied", "failed", "internal"] {
            let e = refused(code);
            assert_eq!((e.code, e.message.as_str()), (code, "box: why"));
        }
        let e = refused("brand-new");
        assert_eq!((e.code, e.message.as_str()), ("failed", "box: why (brand-new)"));
    }

    #[test]
    fn a_refusal_reads_the_request_then_answers() {
        let (origin, ours) = Stream::pair().unwrap();
        (&origin).write_all(req("web", "echo").line().as_bytes()).unwrap();
        let t = std::thread::spawn(move || refuse(ours, &ApiError::failed("no path to `b` in this host's link graph")));
        let mut got = String::new();
        (&origin).read_to_string(&mut got).unwrap();
        t.join().unwrap();
        let refused = Refused { code: "failed".into(), message: "no path to `b` in this host's link graph".into() };
        assert_eq!(parse_answer(got.as_bytes()), Ok(Err(refused)), "one answer line, not a reset: {got:?}");
    }

    struct World {
        dir: PathBuf,
        root: PathBuf,
        state: PathBuf,
    }

    fn world(tag: &str) -> World {
        let dir = scratch(tag);
        let root = dir.join("fleet/control_plane");
        std::fs::create_dir_all(root.join("cfg")).unwrap();
        let state = dir.join("state.toml");
        let text = instance("web", Some(&root.join("cfg"))) + &instance("down", Some(&root.join("cfg"))) + &instance("unlent", None);
        std::fs::write(&state, text).unwrap();
        World { dir, root, state }
    }

    const ALL: u32 = caps::RPC | caps::ENDPOINT | caps::ENDPOINT_COMMAND;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Bridge {
        Comes,
        Never,
    }

    struct Waking<'a> {
        fake: &'a Fake,
        helper: &'a HelperClient,
        target: &'a Target,
        request: crate::devsbd::endpoint::Request,
        bridge: Bridge,
        gone: Gone<'a>,
        starts: &'a AtomicUsize,
    }

    impl endpoint_open::Wake for Waking<'_> {
        type Opened = Conn;
        fn open(&mut self) -> Result<Conn, EndpointError> {
            self.helper.open_endpoint(&self.target.container, "e of i", &self.request)
        }
        fn ensure_started(&mut self) -> Result<endpoint_open::Woke, String> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            if self.bridge == Bridge::Comes {
                self.fake.add(&self.target.container, ALL, 1, respond);
            }
            Ok(endpoint_open::Woke::Started)
        }
        fn wait_bridge(&mut self, _: Duration) -> Result<(), String> {
            match self.bridge {
                Bridge::Comes => Ok(()),
                Bridge::Never => Err("the helper isn't up yet".into()),
            }
        }
        fn gone(&mut self) -> bool {
            (self.gone)(Duration::ZERO)
        }
    }

    fn served(w: &World, request: &str, bytes: &[u8]) -> String {
        served_waking(w, request, bytes, Bridge::Comes).0
    }

    fn served_waking(w: &World, request: &str, bytes: &[u8], bridge: Bridge) -> (String, usize) {
        let fake = Fake::default();
        fake.add("devsandbox-fe-web", ALL, 1, respond);
        let helper = HelperClient::new(fake.clone(), log);
        let starts = Arc::new(AtomicUsize::new(0));
        let (origin, ours) = Stream::pair().unwrap();
        let peer = Peer { name: "me@control_plane".into(), fleet_root: Some(w.root.clone()), env: None, agent: None, key: None, introduced_by: None };
        let files = Files { state: w.state.clone(), member: None, home: None };
        let started = Arc::clone(&starts);
        let t = std::thread::spawn(move || {
            let open = |target: &Target, caller: Caller, gone: Gone| {
                let request = target.request(caller);
                let mut wake = Waking { fake: &fake, helper: &helper, target, request, bridge, gone, starts: &started };
                endpoint_open::open_waking(target, &mut wake, Duration::from_secs(5), Duration::from_millis(10))
            };
            serve(ours, &files, &peer, false, open, log)
        });
        (&origin).write_all(request.as_bytes()).unwrap();
        (&origin).write_all(bytes).unwrap();
        origin.shutdown(Shutdown::Write).unwrap();
        origin.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut out = String::new();
        (&origin).read_to_string(&mut out).unwrap();
        t.join().unwrap();
        (out, starts.load(Ordering::SeqCst))
    }

    fn line(instance: &str, name: &str) -> String {
        req(instance, name).line()
    }

    #[test]
    fn a_socket_endpoint_gets_this_hosts_caller_line_first() {
        let w = world("socket");
        let out = served(&w, &line("web", "echo"), b"{\"caller\":\"instance:spoof\"}\n");
        assert_eq!(out, "{\"ok\":true}\n{\"caller\":\"user\"}\n{\"caller\":\"instance:spoof\"}\n", "ours first, theirs only after");
        assert!(logged("fleet: endpoint echo of web for me@control_plane, caller user"));
        let out = served(&w, &line("id-web", "bare"), b"GET / HTTP/1.1\r\n");
        assert_eq!(out, "{\"ok\":true}\nGET / HTTP/1.1\r\n", "a `caller = none` endpoint reads the origin's bytes first");
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_command_endpoint_gets_caller_user_in_its_request() {
        let w = world("command");
        assert_eq!(served(&w, &line("web", "agent"), b"ping\n"), "{\"ok\":true}\n/w - [] user\nping\n");
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn refusals_are_one_answer_line_then_the_close() {
        let w = world("refuse");
        let refused = |request: &str| {
            let out = served(&w, request, b"");
            let (answer, rest) = out.split_once('\n').unwrap();
            assert_eq!(rest, "", "nothing after the answer: {out:?}");
            parse_answer(answer.as_bytes()).unwrap().unwrap_err()
        };
        let unlent = refused(&line("unlent", "echo"));
        assert_eq!((unlent.code.as_str(), unlent.message.as_str()), ("not-found", "no instance `unlent`"));
        assert_eq!(refused(&line("nope", "echo")).code, "not-found");
        assert_eq!(refused(&line("web", "nope")).code, "no-endpoint");
        assert_eq!(refused("{\"instance\":\"web\",\"name\":\"echo\",\"root\":\"/\"}\n").code, "invalid");
        assert!(logged("fleet: refused endpoint echo of unlent for me@control_plane: no instance `unlent`"));
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn a_stopped_instance_is_woken_unless_start_is_false() {
        let w = world("wake");
        let quiet = Request { start: false, ..req("down", "echo") }.line();
        let (out, starts) = served_waking(&w, &quiet, b"", Bridge::Comes);
        let (answer, _) = out.split_once('\n').unwrap();
        assert_eq!(parse_answer(answer.as_bytes()).unwrap().unwrap_err().code, "not-running");
        assert_eq!(starts, 0, "`start: false`: nothing started");

        let (out, starts) = served_waking(&w, &line("down", "echo"), b"ping\n", Bridge::Comes);
        assert_eq!(out, "{\"ok\":true}\n{\"caller\":\"user\"}\nping\n", "started, then opened with this host's caller line");
        assert_eq!(starts, 1, "`start` defaults to true");
        let _ = std::fs::remove_dir_all(&w.dir);
    }

    #[test]
    fn an_origin_gone_during_the_wake_gets_no_answer() {
        let w = world("wake-gone");
        let (out, starts) = served_waking(&w, &line("down", "echo"), b"", Bridge::Never);
        assert_eq!((out.as_str(), starts), ("", 1), "started, then dropped unanswered once the origin's EOF shows");
        assert!(logged("fleet: endpoint echo of down for me@control_plane: the origin left before its answer"));
        let _ = std::fs::remove_dir_all(&w.dir);
    }
}
