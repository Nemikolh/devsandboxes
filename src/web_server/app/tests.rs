use std::io::{Read, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, mpsc};
use std::thread;

use serde_json::Value;

use super::*;
use crate::serve::api::{PairingOpened, PairingWaited};
use crate::web_server::daemon::{self, Notifications, Waiter};
use crate::web_server::devices::MAX_VERIFIES_PER_ADDRESS;
use crate::web_server::http;

const IPHONE: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
const PAGE: &[Asset] = &[("/index.html", b"page", "text/html; charset=utf-8")];

fn token() -> String {
    "d".repeat(64)
}

fn revoked() -> String {
    "e".repeat(64)
}

#[derive(Clone)]
enum Waited {
    Answer(&'static str, Option<&'static str>),
    Hold,
}

struct Fake {
    known: Mutex<HashMap<String, String>>,
    down: AtomicBool,
    calls: Mutex<Vec<(String, Value)>>,
    open: Mutex<Result<(), DaemonError>>,
    waited: Mutex<Waited>,
    changed: Condvar,
    hold_verify: Mutex<bool>,
    held_verifies: AtomicUsize,
    live_waiters: AtomicUsize,
    subscribed: AtomicUsize,
    notes: Mutex<Option<mpsc::Sender<String>>>,
}

impl Fake {
    fn new() -> Arc<Fake> {
        Arc::new(Fake {
            known: Mutex::new([(token(), "D-1".to_string())].into()),
            down: AtomicBool::new(false),
            calls: Mutex::new(Vec::new()),
            open: Mutex::new(Ok(())),
            waited: Mutex::new(Waited::Answer("pending", None)),
            changed: Condvar::new(),
            hold_verify: Mutex::new(false),
            held_verifies: AtomicUsize::new(0),
            live_waiters: AtomicUsize::new(0),
            subscribed: AtomicUsize::new(0),
            notes: Mutex::new(None),
        })
    }

    fn reachable(&self) -> Result<(), DaemonError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(DaemonError::Unreachable("cannot connect to devsandbox serve".into()));
        }
        Ok(())
    }

    fn log(&self, method: &str, params: Value) {
        self.calls.lock().unwrap().push((method.to_string(), params));
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.calls.lock().unwrap().clone()
    }

    fn set_waited(&self, waited: Waited) {
        *self.waited.lock().unwrap() = waited;
        self.changed.notify_all();
    }

    fn release_verifies(&self) {
        *self.hold_verify.lock().unwrap() = false;
        self.changed.notify_all();
    }

    fn emit(&self, method: &str) {
        if let Some(notes) = &*self.notes.lock().unwrap() {
            let _ = notes.send(method.to_string());
        }
    }
}

struct FakeWaiter(Arc<Fake>);

impl Drop for FakeWaiter {
    fn drop(&mut self) {
        self.0.live_waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Waiter for FakeWaiter {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError> {
        self.0.log("webPairing.wait", json!({ "id": id, "secret": secret }));
        let deadline = Instant::now() + within;
        let mut waited = self.0.waited.lock().unwrap();
        loop {
            if let Waited::Answer(state, token) = &*waited {
                let device = token.map(|_| "D-2".to_string());
                return Ok(PairingWaited { state: state.to_string(), token: token.map(String::from), device });
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(PairingWaited { state: "pending".into(), token: None, device: None });
            }
            waited = self.0.changed.wait_timeout(waited, left).unwrap().0;
        }
    }
}

struct FakeNotes(mpsc::Receiver<String>);

impl Notifications for FakeNotes {
    fn next(&mut self, within: Duration) -> Result<Option<String>, DaemonError> {
        match self.0.recv_timeout(within) {
            Ok(method) => Ok(Some(method)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(DaemonError::Unreachable("the daemon closed the connection".into())),
        }
    }
}

impl Daemon for Arc<Fake> {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError> {
        self.reachable()?;
        self.log("webPairing.open", json!({ "name": name, "address": address }));
        self.open.lock().unwrap().clone()?;
        Ok(PairingOpened { id: "P-REQ".into(), code: "482913".into(), secret: "req-secret".into() })
    }

    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
        self.reachable()?;
        self.live_waiters.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeWaiter(self.clone())))
    }

    fn verify(&self, token: &str) -> Result<Option<String>, DaemonError> {
        self.reachable()?;
        self.log("webDevices.verify", json!({ "token": token }));
        let mut hold = self.hold_verify.lock().unwrap();
        if *hold {
            self.held_verifies.fetch_add(1, Ordering::SeqCst);
            while *hold {
                hold = self.changed.wait(hold).unwrap();
            }
        }
        Ok(self.known.lock().unwrap().get(token).cloned())
    }

    fn subscribe(&self) -> Result<Box<dyn Notifications>, DaemonError> {
        self.reachable()?;
        let (send, recv) = mpsc::channel();
        *self.notes.lock().unwrap() = Some(send);
        self.subscribed.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(FakeNotes(recv)))
    }
}

struct Rig {
    addr: SocketAddr,
    fake: Arc<Fake>,
    devices: Devices,
    stop: Arc<AtomicBool>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn rig() -> Rig {
    let fake = Fake::new();
    let verifier = fake.clone();
    let devices = Devices::new(Arc::new(move |t: &str| verifier.verify(t).map_err(|e| e.to_string())));
    let hosts: Hosts = Arc::new(|| Arc::new(["192.168.0.237".to_string()].into()));
    let mut app = App::new(Arc::new(fake.clone()), devices.clone(), hosts, Arc::new(|| Some("http://192.168.0.237:7690/".into())), PAGE);
    app.wait_tick = Duration::from_millis(50);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(app).handler();
    thread::spawn(move || http::serve(listener, handler));
    let stop = Arc::new(AtomicBool::new(false));
    let watched: (Arc<dyn Daemon>, Devices, Arc<AtomicBool>) = (Arc::new(fake.clone()), devices.clone(), stop.clone());
    thread::spawn(move || daemon::watch(watched.0, watched.1, watched.2));
    eventually("the watcher's first change", || devices.device(None, "-").unwrap().generation == 1);
    Rig { addr, fake, devices, stop }
}

#[derive(Debug)]
struct Reply {
    status: u16,
    cookies: Vec<String>,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.body))
    }
}

fn raw(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> String {
    let mut head = format!("{method} {path} HTTP/1.1\r\n");
    if !headers.iter().any(|(n, _)| n.eq_ignore_ascii_case("host")) {
        head.push_str(&format!("Host: {addr}\r\n"));
    }
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if method == "POST" {
        head.push_str("Content-Length: 0\r\n");
    }
    head + "\r\n"
}

fn send(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(raw(addr, method, path, headers).as_bytes()).unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let cookies = head.lines().filter_map(|l| l.strip_prefix("Set-Cookie: ")).map(String::from).collect();
    Reply { status, cookies, body: body.to_string() }
}

impl Rig {
    fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn get(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        send(self.addr, "GET", path, headers)
    }

    fn door(&self, path: &str, headers: &[(&str, &str)]) -> Reply {
        let origin = self.origin();
        let mut all = vec![("Origin", origin.as_str()), ("User-Agent", IPHONE)];
        for (name, value) in headers {
            all.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            all.push((name, value));
        }
        send(self.addr, "POST", path, &all)
    }
}

fn authed() -> String {
    format!("devsandbox_web={}", token())
}

const PAIRING: (&str, &str) = ("Cookie", "devsandbox_pair=P-REQ.req-secret");

fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_page_is_anyones_and_the_api_a_verified_devices_only() {
    let rig = rig();
    assert_eq!(rig.get("/", &[]).body, "page");
    let stale = format!("devsandbox_web={}", revoked());
    for path in ["/api/events", "/api/address", "/api/nope"] {
        assert_eq!(rig.get(path, &[]).status, 401, "{path}");
        assert_eq!(rig.get(path, &[("Cookie", &stale)]).status, 401, "{path}");
    }
    assert_eq!(rig.door("/api/actions", &[]).status, 401);
    let address = rig.get("/api/address", &[("Cookie", &authed())]);
    assert_eq!((address.status, address.json()), (200, json!({"url": "http://192.168.0.237:7690/"})));
    assert_eq!(rig.get("/api/nope", &[("Cookie", &authed())]).status, 404);
}

#[test]
fn routes_still_to_come_answer_501_past_the_door() {
    let rig = rig();
    let cookie = authed();
    for path in ["/api/events", "/api/terminal"] {
        let r = rig.get(path, &[("Cookie", &cookie)]);
        assert_eq!((r.status, r.json()), (501, json!({"error": "not yet"})), "{path}");
    }
    for path in ["/api/actions", "/api/sessions/end"] {
        assert_eq!(rig.door(path, &[("Cookie", &cookie)]).status, 501, "{path}");
        assert_eq!(rig.get(path, &[("Cookie", &cookie)]).status, 405, "{path}");
        assert_eq!(rig.door(path, &[("Cookie", &cookie), ("Origin", "http://localhost:5173")]).status, 403, "{path}");
    }
}

#[test]
fn api_me_says_whether_this_browser_is_a_device_and_whether_its_cookie_is_disowned() {
    let rig = rig();
    let me = rig.get("/api/me", &[("Cookie", &authed())]);
    assert_eq!((me.status, me.json()), (200, json!({"device": "D-1"})));
    let none = rig.get("/api/me", &[]);
    assert_eq!((none.status, none.json()), (401, json!({"paired": false, "stale": false})));
    let stale = rig.get("/api/me", &[("Cookie", &format!("devsandbox_web={}", revoked()))]);
    assert_eq!((stale.status, stale.json()), (401, json!({"paired": false, "stale": true})));
}

#[test]
fn a_cookie_not_shaped_like_a_device_token_is_unpaired_without_asking_the_daemon() {
    let rig = rig();
    let r = rig.get("/api/me", &[("Cookie", "devsandbox_web=junk")]);
    assert_eq!((r.status, r.json()), (401, json!({"paired": false, "stale": true})));
    assert!(rig.fake.calls().is_empty(), "{:?}", rig.fake.calls());
}

#[test]
fn past_the_verifies_one_address_may_have_in_flight_it_answers_429() {
    let rig = rig();
    *rig.fake.hold_verify.lock().unwrap() = true;
    let me = |i: usize| {
        let addr = rig.addr;
        thread::spawn(move || send(addr, "GET", "/api/me", &[("Cookie", &format!("devsandbox_web={i:064x}"))]))
    };
    let flying: Vec<_> = (0..MAX_VERIFIES_PER_ADDRESS).map(me).collect();
    eventually("the verifies", || rig.fake.held_verifies.load(Ordering::SeqCst) == MAX_VERIFIES_PER_ADDRESS);
    let refused = me(99).join().unwrap();
    assert_eq!((refused.status, refused.json()["retryAfter"].clone()), (429, json!(1)));
    rig.fake.release_verifies();
    for r in flying {
        assert_eq!(r.join().unwrap().status, 401);
    }
}

#[test]
fn an_unreachable_daemon_answers_503_not_401() {
    let rig = rig();
    rig.fake.down.store(true, Ordering::SeqCst);
    let me = rig.get("/api/me", &[("Cookie", &authed())]);
    assert_eq!(me.status, 503);
    assert_eq!(me.json()["error"], "the devsandbox daemon: cannot connect to devsandbox serve");
    assert_eq!(rig.get("/api/events", &[("Cookie", &authed())]).status, 503);
    assert_eq!(rig.door("/api/pair", &[]).status, 503);
    assert_eq!(rig.door("/api/pair/wait", &[PAIRING]).status, 503);
}

#[test]
fn pairing_opens_a_request_with_the_code_in_the_body_and_the_id_and_secret_only_in_a_cookie() {
    let rig = rig();
    let r = rig.door("/api/pair", &[]);
    assert_eq!((r.status, r.json()), (200, json!({"code": "482913", "name": "iPhone · Safari"})));
    assert!(!r.body.contains("P-REQ") && !r.body.contains("req-secret"), "{}", r.body);
    assert_eq!(r.cookies, ["devsandbox_pair=P-REQ.req-secret; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300"]);
    assert_eq!(rig.fake.calls().last().unwrap(), &("webPairing.open".to_string(), json!({"name": "iPhone · Safari", "address": "127.0.0.1"})));
}

#[test]
fn a_pairing_request_from_another_origin_or_not_a_post_is_refused() {
    let rig = rig();
    assert_eq!(rig.door("/api/pair", &[("Origin", "http://evil.example")]).status, 403);
    assert_eq!(rig.door("/api/pair/wait", &[PAIRING, ("Origin", "http://evil.example")]).status, 403);
    assert_eq!(rig.door("/api/pair", &[("Origin", "")]).status, 403);
    let r = rig.get("/api/pair", &[]);
    assert_eq!((r.status, r.json()), (405, json!({"error": "POST only"})));
    assert!(rig.fake.calls().is_empty());
}

#[test]
fn a_limited_request_is_429_with_when_to_retry_and_a_bad_name_400() {
    let rig = rig();
    let why = "2 requests already open from this address: retry in 7s";
    *rig.fake.open.lock().unwrap() = Err(DaemonError::Refused { code: "busy".into(), message: why.into() });
    let busy = rig.door("/api/pair", &[]);
    assert_eq!((busy.status, busy.json()), (429, json!({"error": why, "retryAfter": 7})));
    *rig.fake.open.lock().unwrap() = Err(DaemonError::Refused { code: "invalid".into(), message: "the name is empty".into() });
    let invalid = rig.door("/api/pair", &[]);
    assert_eq!((invalid.status, invalid.json()), (400, json!({"error": "the name is empty"})));
    *rig.fake.open.lock().unwrap() = Err(DaemonError::Refused { code: "internal".into(), message: "disk full".into() });
    assert_eq!(rig.door("/api/pair", &[]).status, 503);
}

#[test]
fn paths_are_routed_with_their_dot_segments_resolved() {
    for (raw, path) in [
        ("/", "/"),
        ("/api/me", "/api/me"),
        ("/x/../api/me", "/api/me"),
        ("/api/../", "/"),
        ("/api/..", "/"),
        ("/../../api/me", "/api/me"),
        ("/api/./me", "/api/me"),
        ("/api/%2E%2e/api/me", "/api/me"),
        ("/api/.", "/api/"),
        ("//api//me", "/api/me"),
        ("/t/my.app/x/", "/t/my.app/x/"),
        ("/..hidden/x", "/..hidden/x"),
    ] {
        assert_eq!(normalize_path(raw), path, "{raw}");
    }
}

#[test]
fn a_dotted_path_to_the_api_meets_the_door_and_one_out_of_it_gets_the_page() {
    let rig = rig();
    let me = rig.get("/x/../api/me", &[]);
    assert_eq!((me.status, me.json()), (401, json!({"paired": false, "stale": false})));
    assert_eq!(rig.get("/x/../api/me", &[("Cookie", &authed())]).json(), json!({"device": "D-1"}));
    assert_eq!(rig.get("/api/%2e%2e/api/address", &[]).status, 401);
    assert_eq!(rig.get("//api//address", &[]).status, 401);
    let page = rig.get("/api/../", &[]);
    assert_eq!((page.status, page.body.as_str()), (200, "page"));
}

#[test]
fn a_wait_past_the_limit_is_refused_before_its_body_is_read() {
    let rig = rig();
    rig.fake.set_waited(Waited::Hold);
    let origin = rig.origin();
    let held: Vec<TcpStream> = (0..MAX_WAITS_PER_ADDRESS)
        .map(|_| {
            let mut stream = TcpStream::connect(rig.addr).unwrap();
            let head = raw(rig.addr, "POST", "/api/pair/wait", &[("Origin", &origin), PAIRING]);
            stream.write_all(head.as_bytes()).unwrap();
            stream
        })
        .collect();
    eventually("the waits", || rig.fake.live_waiters.load(Ordering::SeqCst) == MAX_WAITS_PER_ADDRESS);
    let mut slow = TcpStream::connect(rig.addr).unwrap();
    slow.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let head = format!("POST /api/pair/wait HTTP/1.1\r\nHost: {}\r\nOrigin: {origin}\r\nCookie: {}\r\nContent-Length: 100\r\n\r\n", rig.addr, PAIRING.1);
    slow.write_all(head.as_bytes()).unwrap();
    let mut answer = [0u8; 12];
    slow.read_exact(&mut answer).unwrap();
    assert_eq!(&answer, b"HTTP/1.1 429");
    drop(held);
}

#[test]
fn retry_after_reads_the_seconds_the_daemon_names() {
    assert_eq!(retry_after("the daemon is restarting: retry in 1s"), Some(1));
    assert_eq!(retry_after("retry in 12 s, please"), Some(12));
    assert_eq!(retry_after("nope"), None);
    assert_eq!(retry_after("retry in s"), None);
    assert_eq!(retry_after("retry in 5sec"), None);
}

#[test]
fn approval_sets_the_device_cookie_and_clears_the_request_with_no_token_in_the_body() {
    let rig = rig();
    rig.fake.set_waited(Waited::Answer("approved", Some("new-token")));
    let r = rig.door("/api/pair/wait", &[PAIRING]);
    assert_eq!((r.status, r.json()), (200, json!({"state": "approved"})));
    assert!(!r.body.contains("new-token") && !r.body.contains("D-2"), "{}", r.body);
    assert_eq!(
        r.cookies,
        [
            "devsandbox_web=new-token; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000",
            "devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0",
        ]
    );
    assert_eq!(rig.fake.calls().last().unwrap(), &("webPairing.wait".to_string(), json!({"id": "P-REQ", "secret": "req-secret"})));
}

#[test]
fn denied_expired_unknown_and_pending_pass_on_clearing_the_request_once_it_ended() {
    let rig = rig();
    for state in ["denied", "expired", "unknown", "pending"] {
        rig.fake.set_waited(Waited::Answer(state, None));
        let r = rig.door("/api/pair/wait", &[PAIRING]);
        assert_eq!(r.json(), json!({"state": state}));
        let cleared = ["devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0"];
        assert_eq!(r.cookies, if state == "pending" { &[][..] } else { &cleared[..] }, "{state}");
    }
    rig.fake.set_waited(Waited::Answer("approved", None));
    assert_eq!(rig.door("/api/pair/wait", &[PAIRING]).json(), json!({"state": "unknown"}));
    let none = rig.door("/api/pair/wait", &[]);
    assert_eq!(none.json(), json!({"state": "unknown"}));
    assert_eq!(none.cookies, ["devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0"]);
}

#[test]
fn a_wait_ends_pending_after_its_time() {
    let fake = Fake::new();
    fake.set_waited(Waited::Hold);
    let devices = Devices::new(Arc::new(|_: &str| Ok(None)));
    let mut app = App::new(Arc::new(fake.clone()), devices, Arc::new(|| Arc::new(HashSet::new())), Arc::new(|| None), PAGE);
    app.wait_tick = Duration::from_millis(50);
    app.pair_wait = Duration::from_millis(300);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(app).handler();
    thread::spawn(move || http::serve(listener, handler));
    let started = Instant::now();
    let origin = format!("http://{addr}");
    let r = send(addr, "POST", "/api/pair/wait", &[("Origin", &origin), PAIRING]);
    assert_eq!((r.status, r.json()), (200, json!({"state": "pending"})));
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(fake.live_waiters.load(Ordering::SeqCst), 0);
}

#[test]
fn one_address_waits_on_at_most_two_requests_at_once() {
    let rig = rig();
    rig.fake.set_waited(Waited::Hold);
    let origin = rig.origin();
    let waiting: Vec<_> = (0..MAX_WAITS_PER_ADDRESS)
        .map(|_| {
            let (addr, origin) = (rig.addr, origin.clone());
            thread::spawn(move || send(addr, "POST", "/api/pair/wait", &[("Origin", &origin), PAIRING]))
        })
        .collect();
    eventually("the waits", || rig.fake.live_waiters.load(Ordering::SeqCst) == MAX_WAITS_PER_ADDRESS);
    let refused = rig.door("/api/pair/wait", &[PAIRING]);
    assert_eq!((refused.status, refused.json()["retryAfter"].clone()), (429, json!(1)));
    rig.fake.set_waited(Waited::Answer("pending", None));
    for w in waiting {
        assert_eq!(w.join().unwrap().status, 200);
    }
    assert_eq!(rig.door("/api/pair/wait", &[PAIRING]).status, 200);
}

#[test]
fn a_wait_whose_browser_hangs_up_closes_its_daemon_connection() {
    let rig = rig();
    rig.fake.set_waited(Waited::Hold);
    let mut stream = TcpStream::connect(rig.addr).unwrap();
    let origin = rig.origin();
    stream.write_all(raw(rig.addr, "POST", "/api/pair/wait", &[("Origin", &origin), PAIRING]).as_bytes()).unwrap();
    eventually("the wait", || rig.fake.live_waiters.load(Ordering::SeqCst) == 1);
    drop(stream);
    eventually("the wait's connection closed", || rig.fake.live_waiters.load(Ordering::SeqCst) == 0);
}

#[test]
fn a_request_naming_another_host_is_refused_and_this_machines_addresses_admitted() {
    let rig = rig();
    let cookie = authed();
    let r = rig.get("/", &[("Host", "evil.example"), ("Cookie", &cookie)]);
    assert_eq!(r.status, 421);
    assert_eq!(rig.get("/api/me", &[("Host", "evil.example:7690"), ("Cookie", &cookie)]).status, 421);
    assert_eq!(rig.get("/", &[("Host", "192.168.0.237:7690")]).status, 200);
    assert!(rig.fake.calls().is_empty());
}

#[test]
fn a_devices_change_closes_a_revoked_devices_streams_and_refuses_its_next_request() {
    let rig = rig();
    let cookie = authed();
    assert_eq!(rig.get("/api/me", &[("Cookie", &cookie)]).status, 200);
    let verified = rig.devices.device(Some(&token()), "127.0.0.1").unwrap();
    let closed = Arc::new(AtomicBool::new(false));
    let c = closed.clone();
    let _stream = rig.devices.track(&token(), verified.generation, move || c.store(true, Ordering::SeqCst));
    rig.fake.known.lock().unwrap().remove(&token());
    rig.fake.emit("webDevices.changed");
    eventually("the stream closed", || closed.load(Ordering::SeqCst));
    assert_eq!(rig.get("/api/me", &[("Cookie", &cookie)]).status, 401);
}

#[test]
fn a_reconnected_watcher_forgets_what_it_may_have_missed() {
    let rig = rig();
    let cookie = authed();
    assert_eq!(rig.get("/api/me", &[("Cookie", &cookie)]).status, 200);
    assert_eq!(rig.get("/api/me", &[("Cookie", &cookie)]).status, 200);
    let verifies = || rig.fake.calls().iter().filter(|(m, _)| m == "webDevices.verify").count();
    assert_eq!(verifies(), 1);
    rig.fake.known.lock().unwrap().remove(&token());
    rig.fake.notes.lock().unwrap().take();
    eventually("the watcher's reconnect", || rig.fake.subscribed.load(Ordering::SeqCst) == 2);
    eventually("the cache cleared", || rig.get("/api/me", &[("Cookie", &cookie)]).status == 401);
    assert_eq!(verifies(), 2);
}
