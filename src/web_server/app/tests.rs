use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use serde_json::Value;

use super::*;
use crate::web_server::daemon::VerbFailed;
use crate::web_server::devices::MAX_VERIFIES_PER_ADDRESS;
use crate::web_server::fake::{Fake, Script, Waited, eventually, token};
use crate::web_server::http;
use crate::web_server::status::row;

const IPHONE: &str =
    "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
const PAGE: &[Asset] = &[("/index.html", b"page", "text/html; charset=utf-8")];
const NODE: &str = "devsandbox-mac.tail1.ts.net";
const NODE_ORIGIN: &str = "https://devsandbox-mac.tail1.ts.net";

fn revoked() -> String {
    "e".repeat(64)
}

struct Rig {
    addr: SocketAddr,
    fake: Arc<Fake>,
    devices: Devices,
    dashboard: Arc<Dashboard>,
    tailnet: http::tests::Socket,
    node: Arc<Mutex<Option<String>>>,
    handler: http::Handler,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.dashboard.watcher.stop();
    }
}

fn snapshot() -> Value {
    json!({
        "dir": "/cfg",
        "instances": [
            row("web-1", json!({})),
            row("web-2", json!({"status": {"state": "exited", "text": "Exited (0)"}})),
            row("host-1", json!({"container": null, "os_sandbox": true, "status": {"state": "host"}})),
            row("host-2", json!({"container": null, "os_sandbox": false, "status": {"state": "host"}})),
        ],
        "error": null,
    })
}

fn rig() -> Rig {
    rig_with(Script::failing("no spawns here"))
}

fn rig_with(spawner: Arc<Script>) -> Rig {
    let fake = Fake::new();
    fake.answer("roots.list", |_| Ok(json!([{ "root": "/cfg", "sandboxes": [{ "name": "web" }], "error": null }])));
    let verifier = fake.clone();
    let devices = Devices::new(Arc::new(move |t: &str| verifier.verify(t).map_err(|e| e.to_string())));
    let env = json!({ "PATH": "/bin" }).as_object().cloned().unwrap();
    let dashboard = Arc::new(Dashboard::new(Arc::new(fake.clone()), devices.clone(), env));
    dashboard.watcher.start();
    let address: Address = Arc::new(|| Some("http://192.168.0.237:7690/".into()));
    let node = Arc::new(Mutex::new(Some(NODE.to_string())));
    let named = node.clone();
    let mut app = App::new(Arc::new(fake.clone()), devices.clone(), dashboard.clone(), address, PAGE)
        .with_node(Arc::new(move || named.lock().unwrap().clone()));
    app.wait_tick = Duration::from_millis(50);
    app.spawner = spawner;
    app.terminal_grace = GRACE;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(app).handler();
    let on_tailnet = handler.clone();
    let tailnet = http::tests::start_tailnet(http::Limits::default(), |_| true, move |request, conn| on_tailnet(request, conn));
    let serving = handler.clone();
    thread::spawn(move || http::serve(listener, serving));
    eventually("the watcher's first change", || devices.device(None, "-").unwrap().generation == 1);
    eventually("the watch", || fake.link_calls().iter().any(|(m, _)| m == "instances.watch"));
    fake.emit("instances.snapshot", snapshot());
    eventually("the instances", || dashboard.watcher.view().instances.len() == 4);
    Rig { addr, fake, devices, dashboard, tailnet, node, handler }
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
    reply(&out)
}

fn reply(out: &[u8]) -> Reply {
    let text = String::from_utf8_lossy(out).into_owned();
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

    fn listen_on(&self, ip: std::net::IpAddr) -> SocketAddr {
        let listener = TcpListener::bind((ip, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = self.handler.clone();
        thread::spawn(move || http::serve(listener, handler));
        addr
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
fn writes_want_a_post_from_the_page() {
    let rig = rig();
    let cookie = authed();
    for path in ["/api/actions", "/api/sessions/end"] {
        assert_eq!(rig.get(path, &[("Cookie", &cookie)]).status, 405, "{path}");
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
    let dashboard = Arc::new(Dashboard::new(Arc::new(fake.clone()), devices.clone(), Default::default()));
    let mut app = App::new(Arc::new(fake.clone()), devices, dashboard, Arc::new(|| None), PAGE);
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
    assert_eq!(rig.door("/api/pair/wait", &[PAIRING]).status, 200, "an answered wait has freed its slot already");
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
fn a_request_naming_another_host_is_refused_and_loopback_names_admitted_on_127_0_0_1() {
    let rig = rig();
    let cookie = authed();
    let r = rig.get("/", &[("Host", "evil.example"), ("Cookie", &cookie)]);
    assert_eq!(r.status, 421);
    assert_eq!(rig.get("/api/me", &[("Host", "evil.example:7690"), ("Cookie", &cookie)]).status, 421);
    for host in ["127.0.0.1:7690", "localhost:5173", "[::1]:7690"] {
        assert_eq!(rig.get("/", &[("Host", host)]).status, 200, "{host}");
    }
    assert_eq!(rig.get("/", &[("Host", "192.168.0.237:7690")]).status, 421, "a LAN address is no host on 127.0.0.1");
    assert!(rig.fake.calls().is_empty());
}

#[test]
fn on_the_lan_address_only_that_address_is_a_host() {
    let Some(lan) = crate::web_server::network::lan_address(&crate::web_server::network::interfaces()) else { return };
    let rig = rig();
    let on_lan = rig.listen_on(lan.into());
    assert_eq!(send(on_lan, "GET", "/", &[]).status, 200, "Host: {on_lan}");
    assert_eq!(send(on_lan, "GET", "/", &[("Host", &lan.to_string())]).status, 200);
    for host in ["127.0.0.1:7690", "localhost", "[::1]", NODE, "evil.example"] {
        assert_eq!(send(on_lan, "GET", "/", &[("Host", host)]).status, 421, "{host}");
    }
    let r = send(on_lan, "POST", "/api/pair", &[("Origin", &format!("http://{on_lan}")), ("User-Agent", IPHONE)]);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(rig.fake.calls().last().unwrap().1["address"], json!(lan.to_string()), "the client is the peer");
}

#[test]
fn on_tcp_a_tailnet_name_is_no_host() {
    let rig = rig();
    for host in ["mac.tail1.ts.net:7690", "Mac.Tail1.ts.net", NODE] {
        assert_eq!(rig.get("/", &[("Host", host)]).status, 421, "{host}");
    }
}

#[test]
fn on_tcp_a_write_wants_the_http_origin() {
    let rig = rig();
    let host = ("Host", "localhost:7690");
    assert_eq!(rig.door("/api/pair", &[host, ("Origin", "https://localhost:7690")]).status, 403);
    assert!(rig.fake.calls().is_empty());
    let r = rig.door("/api/pair", &[host, ("Origin", "http://localhost:7690")]);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.cookies.iter().all(|c| !c.contains("Secure")), "{:?}", r.cookies);
}

#[test]
fn a_forwarded_address_is_ignored_and_the_peer_counted() {
    let rig = rig();
    rig.door("/api/pair", &[("X-Forwarded-For", "100.101.102.103")]);
    assert_eq!(rig.fake.calls().last().unwrap(), &("webPairing.open".to_string(), json!({"name": "iPhone · Safari", "address": "127.0.0.1"})));
    rig.fake.set_waited(Waited::Hold);
    let origin = rig.origin();
    let waiting: Vec<_> = (0..MAX_WAITS_PER_ADDRESS)
        .map(|i| {
            let (addr, origin) = (rig.addr, origin.clone());
            thread::spawn(move || send(addr, "POST", "/api/pair/wait", &[("Origin", &origin), ("X-Forwarded-For", &format!("100.64.0.{i}")), PAIRING]))
        })
        .collect();
    eventually("the waits", || rig.fake.live_waiters.load(Ordering::SeqCst) == MAX_WAITS_PER_ADDRESS);
    let refused = rig.door("/api/pair/wait", &[("X-Forwarded-For", "100.64.0.99"), PAIRING]);
    assert_eq!(refused.status, 429, "every forged address counts under the peer");
    rig.fake.set_waited(Waited::Answer("pending", None));
    for w in waiting {
        assert_eq!(w.join().unwrap().status, 200);
    }
}

const SAM_PHONE: &str = "devsbts1 100.101.0.9 Sam%E2%80%99s%20iPhone sam@example.com\n";

fn on_node(rig: &Rig, preamble: &str, method: &str, path: &str, headers: &[(&str, &str)]) -> Reply {
    let mut all = vec![("Host", NODE), ("Origin", NODE_ORIGIN), ("User-Agent", IPHONE)];
    for (name, value) in headers {
        all.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        all.push((name, value));
    }
    let mut stream = UnixStream::connect(&rig.tailnet.0).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(preamble.as_bytes()).unwrap();
    stream.write_all(raw(rig.addr, method, path, &all).as_bytes()).unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).unwrap();
    reply(&out)
}

#[test]
fn on_the_node_a_request_is_admitted_on_its_dns_name_only_and_only_once_it_is_ready() {
    let rig = rig();
    for host in [NODE, "DevSandbox-Mac.tail1.ts.net:443"] {
        assert_eq!(on_node(&rig, SAM_PHONE, "GET", "/", &[("Host", host)]).status, 200, "{host}");
    }
    assert_eq!(on_node(&rig, SAM_PHONE, "GET", "/api/me", &[("Cookie", &authed())]).json(), json!({"device": "D-1"}));
    for host in ["mac.tail1.ts.net", "127.0.0.1", "localhost:7690", "192.168.0.237", "devsandbox-mac.tail1.ts.net:7690", "evil.example"] {
        assert_eq!(on_node(&rig, SAM_PHONE, "GET", "/", &[("Host", host)]).status, 421, "{host}");
    }
    assert_eq!(rig.get("/", &[("Host", NODE)]).status, 421, "the node's name is no host on TCP");
    *rig.node.lock().unwrap() = None;
    assert_eq!(on_node(&rig, SAM_PHONE, "GET", "/", &[]).status, 421, "not ready");
    assert!(rig.fake.calls().iter().all(|(m, _)| m == "webDevices.verify"), "{:?}", rig.fake.calls());
}

#[test]
fn on_the_node_a_write_wants_its_https_origin() {
    let rig = rig();
    for origin in ["http://devsandbox-mac.tail1.ts.net", "https://devsandbox-mac.tail1.ts.net:443", "https://mac.tail1.ts.net"] {
        assert_eq!(on_node(&rig, SAM_PHONE, "POST", "/api/pair", &[("Origin", origin)]).status, 403, "{origin}");
    }
    assert_eq!(on_node(&rig, SAM_PHONE, "POST", "/api/actions", &[("Origin", "http://devsandbox-mac.tail1.ts.net"), ("Cookie", &authed())]).status, 403);
    assert!(rig.fake.calls().is_empty(), "{:?}", rig.fake.calls());
    assert_eq!(on_node(&rig, SAM_PHONE, "POST", "/api/pair", &[]).status, 200);
}

#[test]
fn pairing_on_the_node_sets_secure_cookies_and_names_the_preambles_node_and_address() {
    let rig = rig();
    let r = on_node(&rig, SAM_PHONE, "POST", "/api/pair", &[("X-Forwarded-For", "100.64.0.66")]);
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.cookies, ["devsandbox_pair=P-REQ.req-secret; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=300; Secure"]);
    assert_eq!(
        rig.fake.calls().last().unwrap(),
        &("webPairing.open".to_string(), json!({"name": "Sam’s iPhone · Safari", "address": "100.101.0.9"}))
    );
    let nameless = on_node(&rig, "devsbts1 100.101.0.10 - -\n", "POST", "/api/pair", &[]);
    assert_eq!(nameless.json()["name"], "iPhone · Safari");
    let hidden = on_node(&rig, "devsbts1 100.101.0.11 %E2%80%8B%20 -\n", "POST", "/api/pair", &[]);
    assert_eq!(hidden.json()["name"], "iPhone · Safari", "a node name with nothing visible is none");
    rig.fake.set_waited(Waited::Answer("approved", Some("new-token")));
    let r = on_node(&rig, SAM_PHONE, "POST", "/api/pair/wait", &[PAIRING]);
    assert_eq!(
        r.cookies,
        [
            "devsandbox_web=new-token; HttpOnly; SameSite=Strict; Path=/; Max-Age=34560000; Secure",
            "devsandbox_pair=; HttpOnly; SameSite=Strict; Path=/api/pair; Max-Age=0; Secure",
        ]
    );
}

#[test]
fn on_the_node_the_wait_slots_count_each_preamble_address_apart() {
    let rig = Arc::new(rig());
    rig.fake.set_waited(Waited::Hold);
    let wait = |preamble: &'static str| {
        let rig = rig.clone();
        thread::spawn(move || on_node(&rig, preamble, "POST", "/api/pair/wait", &[PAIRING, ("X-Forwarded-For", "100.64.0.77")]).status)
    };
    let waiting: Vec<_> = (0..MAX_WAITS_PER_ADDRESS).map(|_| wait(SAM_PHONE)).collect();
    eventually("the waits", || rig.fake.live_waiters.load(Ordering::SeqCst) == MAX_WAITS_PER_ADDRESS);
    assert_eq!(on_node(&rig, SAM_PHONE, "POST", "/api/pair/wait", &[PAIRING]).status, 429, "the same node");
    let other = wait("devsbts1 100.101.0.12 - -\n");
    eventually("another node's wait", || rig.fake.live_waiters.load(Ordering::SeqCst) == MAX_WAITS_PER_ADDRESS + 1);
    rig.fake.set_waited(Waited::Answer("pending", None));
    for w in waiting {
        assert_eq!(w.join().unwrap(), 200);
    }
    assert_eq!(other.join().unwrap(), 200);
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
    rig.fake.emit("webDevices.changed", json!({}));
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
    rig.fake.hang_up();
    eventually("the watcher's reconnect", || rig.fake.subscribed() == 2);
    eventually("the cache cleared", || rig.get("/api/me", &[("Cookie", &cookie)]).status == 401);
    assert_eq!(verifies(), 2);
}

fn post_json(rig: &Rig, path: &str, body: &Value, headers: &[(&str, &str)]) -> Reply {
    let body = body.to_string();
    let origin = rig.origin();
    let cookie = authed();
    let mut all = vec![("Origin", origin.as_str()), ("Cookie", cookie.as_str()), ("Content-Type", "application/json")];
    for (name, value) in headers {
        all.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        all.push((name, value));
    }
    let mut head = format!("POST {path} HTTP/1.1\r\nHost: {}\r\n", rig.addr);
    for (name, value) in all {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(rig.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    stream.write_all(head.as_bytes()).unwrap();
    let mut out = Vec::new();
    stream.read_to_end(&mut out).unwrap();
    let text = String::from_utf8_lossy(&out).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    Reply { status: head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0), cookies: Vec::new(), body: body.to_string() }
}

struct Events(BufReader<TcpStream>);

impl Events {
    fn open(rig: &Rig) -> Events {
        let stream = TcpStream::connect(rig.addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(stream);
        reader.get_mut().write_all(raw(rig.addr, "GET", "/api/events", &[("Cookie", &authed())]).as_bytes()).unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("HTTP/1.1 200"), "{line}");
        while line != "\r\n" {
            line.clear();
            reader.read_line(&mut line).unwrap();
            assert!(!line.is_empty(), "the head ended early");
        }
        Events(reader)
    }

    fn next(&mut self) -> Option<(String, Value)> {
        let (mut name, mut data) = (String::new(), Value::Null);
        loop {
            let mut line = String::new();
            if self.0.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let line = line.trim_end_matches('\n');
            if let Some(n) = line.strip_prefix("event: ") {
                name = n.to_string();
            } else if let Some(d) = line.strip_prefix("data: ") {
                data = serde_json::from_str(d).unwrap();
            } else if line.is_empty() && !name.is_empty() {
                return Some((name, data));
            }
        }
    }

    fn until(&mut self, what: &str, found: impl Fn(&str, &Value) -> bool) -> Value {
        loop {
            let (name, data) = self.next().unwrap_or_else(|| panic!("the stream ended before {what}"));
            if found(&name, &data) {
                return data;
            }
        }
    }
}

fn verb_says_stopping(fake: &Fake) {
    *fake.verb.lock().unwrap() = Some(Arc::new(|_: &str, _: &Value, on: &mut crate::web_server::daemon::OnNote| {
        on("output", &json!({ "request": 1, "stream": "stderr", "data": "stopping\n" }));
        Ok(())
    }));
}

#[test]
fn the_event_stream_sends_the_state_first() {
    let rig = rig();
    let mut events = Events::open(&rig);
    let (name, state) = events.next().unwrap();
    assert_eq!(name, "state");
    let names: Vec<&str> = state["instances"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["host-1", "host-2", "web-1", "web-2"]);
    assert_eq!(state["daemon"], json!({"connected": true, "error": null}));
    assert_eq!(state["roots"], json!([{"root": "/cfg", "sandboxes": ["web"], "error": null, "snapshotError": null}]));
    assert_eq!((state["jobs"].clone(), state["sessions"].clone()), (json!([]), json!({})));
}

#[test]
fn the_event_stream_sends_the_state_again_when_the_sessions_change() {
    let rig = rig();
    let mut events = Events::open(&rig);
    events.next().unwrap();
    rig.fake.answer("sessions.list", |_| {
        Ok(json!({ "sessions": ["1797262784-0a1f running detached 2026-12-15T08:06:22Z env TERM=xterm-256color COLORTERM=truecolor zidane"] }))
    });
    rig.dashboard.sessions.poll();
    let state = events.until("the sessions", |name, data| name == "state" && data["sessions"]["web-1"].is_array());
    assert_eq!(state["sessions"]["web-1"][0]["program"], "zidane");
}

#[test]
fn a_jobs_output_streams_live_and_a_new_stream_gets_it_whole() {
    let rig = rig();
    verb_says_stopping(&rig.fake);
    let mut events = Events::open(&rig);
    events.next().unwrap();
    let started = post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "web-1"}), &[]);
    assert_eq!(started.status, 202);
    let output = events.until("the output", |name, _| name == "output");
    assert_eq!(output, json!({"job": 1, "data": "stopping\n"}));
    events.until("the job done", |name, data| name == "state" && data["jobs"][0]["state"] == "done");
    let mut late = Events::open(&rig);
    assert_eq!(late.next().unwrap().0, "state");
    assert_eq!(late.next().unwrap(), ("output".to_string(), json!({"job": 1, "data": "stopping\n"})));
}

#[test]
fn a_revoked_devices_event_stream_closes_and_its_next_request_is_refused() {
    let rig = rig();
    let mut events = Events::open(&rig);
    events.next().unwrap();
    rig.fake.known.lock().unwrap().remove(&token());
    rig.fake.emit("webDevices.changed", json!({}));
    let started = Instant::now();
    while events.next().is_some() {}
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    assert_eq!(rig.get("/api/events", &[("Cookie", &authed())]).status, 401);
}

#[test]
fn an_action_starts_a_verb_the_instance_offers() {
    let rig = rig();
    let r = post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "web-1"}), &[]);
    assert_eq!(r.status, 202);
    let job = &r.json()["job"];
    assert_eq!((job["id"].clone(), job["verb"].clone(), job["instance"].clone(), job["root"].clone()), (json!(1), json!("stop"), json!("web-1"), json!("/cfg")));
    assert_eq!(job["state"], "running");
    eventually("the verb", || rig.fake.link_calls().iter().any(|(m, _)| m == "stop"));
    let (_, params) = rig.fake.link_calls().into_iter().find(|(m, _)| m == "stop").unwrap();
    assert_eq!(params, json!({"root": "/cfg", "env": {"PATH": "/bin"}, "instance": "web-1"}));
}

#[test]
fn an_action_from_another_origin_is_refused() {
    let rig = rig();
    let r = post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "web-1"}), &[("Origin", "http://localhost:5173")]);
    assert_eq!(r.status, 403);
    assert!(!rig.fake.link_calls().iter().any(|(m, _)| m == "stop"));
}

#[test]
fn an_action_the_state_doesnt_offer_an_unknown_instance_or_a_bad_body_is_refused() {
    let rig = rig();
    let stopped = post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "web-2"}), &[]);
    assert_eq!((stopped.status, stopped.json()["error"].clone()), (409, json!("can't stop `web-2` while it's stopped")));
    let unknown = post_json(&rig, "/api/actions", &json!({"verb": "start", "instance": "nope"}), &[]);
    assert_eq!((unknown.status, unknown.json()), (404, json!({"error": "no instance `nope`"})));
    let rm = post_json(&rig, "/api/actions", &json!({"verb": "rm", "instance": "web-1"}), &[]);
    assert_eq!((rm.status, rm.json()), (400, json!({"error": "verb must be one of start, stop, rebuild"})));
    let garbage = post_json(&rig, "/api/actions", &json!("not json"), &[]);
    assert_eq!(garbage.status, 400);
    let big = post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "x".repeat(5000)}), &[]);
    assert_eq!(big.status, 413);
}

#[test]
fn a_second_action_on_an_instance_with_a_verb_running_is_busy() {
    let rig = rig();
    let release = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let held = release.clone();
    *rig.fake.verb.lock().unwrap() = Some(Arc::new(move |_: &str, _: &Value, _: &mut crate::web_server::daemon::OnNote| {
        let (go, cv) = &*held;
        let mut go = go.lock().unwrap();
        while !*go {
            go = cv.wait(go).unwrap();
        }
        Err(VerbFailed { error: "devsandbox stop: exit 1".into(), exit: Some(1) })
    }));
    assert_eq!(post_json(&rig, "/api/actions", &json!({"verb": "stop", "instance": "web-1"}), &[]).status, 202);
    let busy = post_json(&rig, "/api/actions", &json!({"verb": "rebuild", "instance": "web-1"}), &[]);
    assert_eq!((busy.status, busy.json()), (409, json!({"error": "web-1: a stop is already running"})));
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
    eventually("the job failed", || rig.dashboard.jobs.list()[0].state == "failed");
    let job = &rig.dashboard.jobs.list()[0];
    assert_eq!((job.exit, job.error.as_deref()), (Some(1), Some("devsandbox stop: exit 1")));
}

#[test]
fn ending_a_session_removes_it_in_the_instances_root_and_lists_again_at_once() {
    let rig = rig();
    rig.dashboard.sessions.start();
    let lists = || rig.fake.link_calls().iter().filter(|(m, _)| m == "sessions.list").count();
    eventually("the first poll", || lists() == 1);
    let r = post_json(&rig, "/api/sessions/end", &json!({"instance": "web-1", "session": "1797262784-0a1f"}), &[]);
    assert_eq!((r.status, r.json()), (200, json!({"ok": true})));
    let removed = rig.fake.link_calls().into_iter().find(|(m, _)| m == "sessions.rm").unwrap().1;
    assert_eq!(removed, json!({"root": "/cfg", "instance": "web-1", "id": "1797262784-0a1f"}));
    let asked = Instant::now();
    eventually("the poll after the end", || lists() == 2);
    assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
}

#[test]
fn ending_a_session_from_another_origin_or_with_a_malformed_id_is_refused() {
    let rig = rig();
    let body = json!({"instance": "web-1", "session": "1797262784-0a1f"});
    assert_eq!(post_json(&rig, "/api/sessions/end", &body, &[("Origin", "http://localhost:5173")]).status, 403);
    let bad = post_json(&rig, "/api/sessions/end", &json!({"instance": "web-1", "session": "../x"}), &[]);
    assert_eq!((bad.status, bad.json()), (400, json!({"error": "session must be <unix secs:010>-<4 hex>"})));
    assert_eq!(post_json(&rig, "/api/sessions/end", &json!({"instance": "nope", "session": "1797262784-0a1f"}), &[]).status, 404);
    assert!(!rig.fake.link_calls().iter().any(|(m, _)| m == "sessions.rm"));
    rig.fake.answer("sessions.rm", |_| Err(crate::web_server::daemon::DaemonError::Refused { code: "internal".into(), message: "no helper".into() }));
    let failed = post_json(&rig, "/api/sessions/end", &body, &[]);
    assert_eq!((failed.status, failed.json()), (500, json!({"error": "devsandbox sessions.rm: no helper"})));
}

#[test]
fn parse_action_wants_a_known_verb_and_a_name() {
    assert_eq!(parse_action(&json!({"verb": "start", "instance": "a"})), Ok(("start".into(), "a".into())));
    assert_eq!(parse_action(&Value::Null), Err("expected an object".into()));
    assert_eq!(parse_action(&json!({"verb": "start", "instance": ""})), Err("instance must be a name".into()));
    assert_eq!(parse_end_session(&json!({"instance": "a", "session": "1797262784-0a1f"})), Ok(("a".into(), "1797262784-0a1f".into())));
    assert_eq!(parse_end_session(&json!([])), Err("expected an object".into()));
}

const SESSION: &str = "1797262784-0a1f";
const GRACE: Duration = Duration::from_millis(300);
const OPCODE_TEXT: u8 = 0x1;
const OPCODE_CLOSE: u8 = 0x8;

fn terminal_query(extra: &str) -> String {
    format!("instance=web-1&session={SESSION}&cols=80&rows=24{extra}")
}

fn upgrade(rig: &Rig, query: &str, headers: &[(&str, &str)]) -> Result<BufReader<TcpStream>, u16> {
    let origin = rig.origin();
    let cookie = authed();
    let mut all = vec![
        ("Origin", origin.as_str()),
        ("Cookie", cookie.as_str()),
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("Sec-WebSocket-Version", "13"),
    ];
    for (name, value) in headers {
        all.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
        all.push((name, value));
    }
    let stream = TcpStream::connect(rig.addr).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut reader = BufReader::new(stream);
    reader.get_mut().write_all(raw(rig.addr, "GET", &format!("/api/terminal?{query}"), &all).as_bytes()).unwrap();
    let mut head = String::new();
    while !head.ends_with("\r\n\r\n") {
        assert!(reader.read_line(&mut head).unwrap() > 0, "closed inside the head: {head}");
    }
    match head.split(' ').nth(1).and_then(|s| s.parse().ok()) {
        Some(101) => Ok(reader),
        Some(status) => Err(status),
        None => panic!("{head}"),
    }
}

fn ws_send(conn: &BufReader<TcpStream>, opcode: u8, payload: &[u8]) {
    let mut frame = vec![0x80 | opcode];
    match payload.len() {
        n if n < 126 => frame.push(0x80 | n as u8),
        n => {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(n as u16).to_be_bytes());
        }
    }
    let mask = [0x12, 0x34, 0x56, 0x78];
    frame.extend_from_slice(&mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    conn.get_ref().write_all(&frame).unwrap();
}

fn ws_read(conn: &mut BufReader<TcpStream>) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    conn.read_exact(&mut head).unwrap();
    let len = match head[1] & 0x7f {
        126 => {
            let mut n = [0u8; 2];
            conn.read_exact(&mut n).unwrap();
            usize::from(u16::from_be_bytes(n))
        }
        127 => {
            let mut n = [0u8; 8];
            conn.read_exact(&mut n).unwrap();
            u64::from_be_bytes(n) as usize
        }
        n => usize::from(n),
    };
    let mut payload = vec![0u8; len];
    conn.read_exact(&mut payload).unwrap();
    (head[0] & 0x0f, payload)
}

fn read_until(conn: &mut BufReader<TcpStream>, wanted: &str) -> String {
    let mut seen = String::new();
    while !seen.contains(wanted) {
        let (opcode, payload) = ws_read(conn);
        assert_eq!(opcode, OPCODE_TEXT, "{seen:?} then {:?}", String::from_utf8_lossy(&payload));
        seen.push_str(&String::from_utf8(payload).expect("every frame is whole UTF-8"));
    }
    seen
}

fn read_close(conn: &mut BufReader<TcpStream>) -> (u16, String) {
    loop {
        let (opcode, payload) = ws_read(conn);
        if opcode == OPCODE_CLOSE {
            return (u16::from_be_bytes([payload[0], payload[1]]), String::from_utf8(payload[2..].to_vec()).unwrap());
        }
    }
}

fn input(conn: &BufReader<TcpStream>, message: Value) {
    ws_send(conn, OPCODE_TEXT, message.to_string().as_bytes());
}

fn reaped(pid: u32) -> bool {
    unsafe { libc::kill(pid as libc::pid_t, 0) == -1 }
}

#[test]
fn a_terminal_runs_exec_in_the_named_session_on_a_pty_of_the_page_size_and_relays_both_ways() {
    let script = Script::new("printf '$ '; read line; stty size; echo \"got:$line\"; sleep 5");
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "$ ");
    let mut want: Vec<String> = ["exec", "--from-elsewhere", "containers", "--session", SESSION, "-i", "-t", "--", "@/web-1", "env", "TERM=xterm-256color", "COLORTERM=truecolor"]
        .map(String::from)
        .to_vec();
    want.extend(crate::commands::exec::SHELL_FALLBACK_CMD.map(String::from));
    let spawned = script.spawned();
    assert_eq!((spawned[0].0.clone(), spawned[0].1, spawned[0].2), (want, 80, 24));
    input(&conn, json!({"type": "nonsense"}));
    ws_send(&conn, OPCODE_TEXT, b"not json");
    input(&conn, json!({"type": "resize", "cols": 120, "rows": 40}));
    input(&conn, json!({"type": "input", "data": "ls\r"}));
    let seen = read_until(&mut conn, "got:ls");
    assert!(seen.contains("40 120"), "{seen:?}");
}

#[test]
fn a_code_point_split_across_pty_reads_reaches_the_page_whole() {
    let rig = rig_with(Script::new("printf 'caf\\303'; sleep 0.3; printf '\\251!'; sleep 5"));
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    let seen = read_until(&mut conn, "!");
    assert!(seen.contains("caf\u{e9}!") && !seen.contains('\u{fffd}'), "{seen:?}");
}

#[test]
fn the_programs_exit_closes_the_socket_with_its_code() {
    let script = Script::new("exit 3");
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query("&program=zidane"), &[]).unwrap();
    assert_eq!(read_close(&mut conn), (1000, "exit 3".into()));
    assert_eq!(script.spawned()[0].0.last().map(String::as_str), Some("zidane"));
    ws_send(&conn, OPCODE_CLOSE, &1000u16.to_be_bytes());
}

fn hup_script(file: &std::path::Path) -> String {
    format!("trap 'echo hup > {}; exit 0' HUP; echo ready; while :; do sleep 0.1; done", file.display())
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dsv-web-terminal-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("hup")
}

#[test]
fn the_page_going_hangs_up_exec_and_reaps_it() {
    let file = scratch("page");
    let script = Script::new(&hup_script(&file));
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "ready");
    ws_send(&conn, OPCODE_CLOSE, &1000u16.to_be_bytes());
    let pid = script.spawned()[0].3.unwrap();
    eventually("the hang-up", || file.exists());
    eventually("the reap", || reaped(pid));
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn a_revoked_devices_terminal_closes_1008_and_hangs_up_exec() {
    let file = scratch("revoked");
    let script = Script::new(&hup_script(&file));
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "ready");
    rig.fake.known.lock().unwrap().remove(&token());
    rig.fake.emit("webDevices.changed", json!({}));
    assert_eq!(read_close(&mut conn), (1008, "device revoked".into()));
    eventually("the revocation's own hang-up", || file.exists());
    ws_send(&conn, OPCODE_CLOSE, &1008u16.to_be_bytes());
    let pid = script.spawned()[0].3.unwrap();
    eventually("the reap", || reaped(pid));
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

fn revoke(rig: &Rig) {
    rig.fake.known.lock().unwrap().remove(&token());
    rig.fake.emit("webDevices.changed", json!({}));
}

#[test]
fn a_revocation_between_the_upgrade_and_the_spawn_hangs_up_exec_as_it_starts() {
    let script = Script::new("echo ready; sleep 30");
    let (entered, go) = (std::sync::mpsc::channel(), std::sync::mpsc::channel::<()>());
    let (entered_tx, go_rx) = (Mutex::new(entered.0), Mutex::new(go.1));
    *script.before.lock().unwrap() = Some(Box::new(move || {
        entered_tx.lock().unwrap().send(()).unwrap();
        go_rx.lock().unwrap().recv().unwrap();
    }));
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    entered.1.recv_timeout(Duration::from_secs(5)).unwrap();
    revoke(&rig);
    assert_eq!(read_close(&mut conn), (1008, "device revoked".into()));
    go.0.send(()).unwrap();
    eventually("the spawn", || !script.spawned().is_empty());
    let pid = script.spawned()[0].3.unwrap();
    eventually("the hang-up sent as exec started", || reaped(pid));
    ws_send(&conn, OPCODE_CLOSE, &1008u16.to_be_bytes());
}

#[test]
fn after_a_revocation_the_pages_input_never_reaches_the_pty() {
    let file = scratch("input");
    let script = Script::new(&format!("trap '' HUP; echo ready; while read l; do echo \"$l\" >> {}; done", file.display()));
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "ready");
    input(&conn, json!({"type": "input", "data": "before\r"}));
    eventually("the input before", || std::fs::read_to_string(&file).is_ok_and(|t| t.contains("before")));
    revoke(&rig);
    assert_eq!(read_close(&mut conn), (1008, "device revoked".into()));
    input(&conn, json!({"type": "input", "data": "leak\r"}));
    thread::sleep(Duration::from_millis(200));
    ws_send(&conn, OPCODE_CLOSE, &1008u16.to_be_bytes());
    let pid = script.spawned()[0].3.unwrap();
    eventually("the reap", || reaped(pid));
    assert!(!std::fs::read_to_string(&file).unwrap().contains("leak"));
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn exec_ignoring_the_hang_up_is_killed_after_the_grace() {
    let script = Script::new("trap '' HUP; echo ready; while :; do sleep 0.1; done");
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "ready");
    let pid = script.spawned()[0].3.unwrap();
    let closed = Instant::now();
    ws_send(&conn, OPCODE_CLOSE, &1000u16.to_be_bytes());
    thread::sleep(GRACE / 2);
    assert!(!reaped(pid), "still there inside the grace");
    eventually("the kill", || reaped(pid));
    assert!(closed.elapsed() >= GRACE, "{:?}", closed.elapsed());
}

#[test]
fn a_process_a_hung_up_exec_leaves_behind_goes_with_its_group() {
    let file = scratch("group");
    let script = Script::new(&format!(
        "(trap '' HUP; exec sleep 30 </dev/null >/dev/null 2>&1) & echo $! > {}; echo ready; wait",
        file.display()
    ));
    let rig = rig_with(script.clone());
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut conn, "ready");
    let sleeper: u32 = std::fs::read_to_string(&file).unwrap().trim().parse().unwrap();
    let pid = script.spawned()[0].3.unwrap();
    let closed = Instant::now();
    ws_send(&conn, OPCODE_CLOSE, &1000u16.to_be_bytes());
    eventually("the sleeper killed", || reaped(sleeper));
    assert!(closed.elapsed() < GRACE, "killed by the grace's SIGKILL, not when the PTY ended: {:?}", closed.elapsed());
    eventually("exec reaped", || reaped(pid));
    let _ = std::fs::remove_dir_all(file.parent().unwrap());
}

#[test]
fn a_spawn_that_fails_closes_1011_with_why() {
    let rig = rig_with(Script::failing(&"no such binary ".repeat(20)));
    let mut conn = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    let (code, reason) = read_close(&mut conn);
    assert_eq!(code, 1011);
    assert!(reason.starts_with("can't start devsandbox exec: no such binary") && reason.chars().count() == 120, "{reason}");
}

#[test]
fn a_terminal_is_refused_before_the_upgrade_for_each_check_in_turn() {
    let script = Script::new("exit 0");
    let rig = rig_with(script.clone());
    let stale = format!("devsandbox_web={}", revoked());
    let q = terminal_query("");
    assert_eq!(upgrade(&rig, &q, &[("Host", "evil.example")]).err(), Some(421));
    assert_eq!(upgrade(&rig, &q, &[("Origin", "http://evil.example")]).err(), Some(403));
    assert_eq!(upgrade(&rig, &q, &[("Cookie", "")]).err(), Some(401));
    assert_eq!(upgrade(&rig, &q, &[("Cookie", &stale)]).err(), Some(401));
    assert_eq!(upgrade(&rig, "instance=web-1&session=nope&cols=80&rows=24", &[]).err(), Some(400));
    assert_eq!(upgrade(&rig, &format!("instance=web-2&session={SESSION}&cols=80&rows=24"), &[]).err(), Some(409));
    assert_eq!(upgrade(&rig, &format!("instance=nope&session={SESSION}&cols=80&rows=24"), &[]).err(), Some(409));
    assert_eq!(rig.get(&format!("/api/terminal?{q}"), &[("Cookie", &authed())]).status, 404, "not a handshake");
    assert!(script.spawned().is_empty());
}

#[test]
fn a_terminal_whose_device_cant_be_verified_is_503() {
    let script = Script::new("exit 0");
    let rig = rig_with(script.clone());
    rig.fake.down.store(true, Ordering::SeqCst);
    assert_eq!(upgrade(&rig, &terminal_query(""), &[]).err(), Some(503));
    assert!(script.spawned().is_empty());
}

#[test]
fn on_the_node_a_terminal_wants_its_https_origin() {
    let script = Script::new("exit 0");
    let rig = rig_with(script.clone());
    let cookie = authed();
    let handshake = [
        ("Cookie", cookie.as_str()),
        ("Upgrade", "websocket"),
        ("Connection", "Upgrade"),
        ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("Sec-WebSocket-Version", "13"),
    ];
    let stopped = format!("/api/terminal?instance=web-2&session={SESSION}&cols=80&rows=24");
    assert_eq!(on_node(&rig, SAM_PHONE, "GET", &stopped, &handshake).status, 409, "past the Origin and the device");
    let mut plain = handshake.to_vec();
    plain.push(("Origin", "http://devsandbox-mac.tail1.ts.net"));
    assert_eq!(on_node(&rig, SAM_PHONE, "GET", &stopped, &plain).status, 403);
    assert!(script.spawned().is_empty());
}

fn host_terminals(rig: &Rig, on: bool) {
    rig.fake.known.lock().unwrap().get_mut(&token()).unwrap().host_terminals = on;
    rig.fake.emit("webDevices.changed", json!({}));
    let verified = || rig.devices.device(Some(&token()), "127.0.0.1").ok().and_then(|v| v.device);
    eventually("the change", || verified().is_some_and(|k| k.host_terminals == on));
}

fn host_query(instance: &str, extra: &str) -> String {
    format!("instance={instance}&session={SESSION}&cols=80&rows=24{extra}")
}

#[test]
fn a_terminal_on_the_host_wants_the_devices_permission_and_the_os_sandbox() {
    let script = Script::new("echo ready; sleep 30");
    let rig = rig_with(script.clone());
    assert_eq!(upgrade(&rig, &host_query("host-1", ""), &[]).err(), Some(403));
    assert_eq!(upgrade(&rig, &host_query("host-2", ""), &[]).err(), Some(403));
    assert!(script.spawned().is_empty());
    host_terminals(&rig, true);
    assert_eq!(upgrade(&rig, &host_query("host-2", ""), &[]).err(), Some(409), "never without the OS's sandbox");
    for (extra, command) in [("", None), ("&program=zidane", Some("zidane"))] {
        let mut conn = upgrade(&rig, &host_query("host-1", extra), &[]).unwrap();
        read_until(&mut conn, "ready");
        let head = ["exec", "--from-elsewhere", "sandboxed", "--session", SESSION, "-i", "-t", "--", "@/host-1"];
        let want: Vec<&str> = head.into_iter().chain(command).collect();
        assert_eq!(script.spawned().last().unwrap().0, want);
    }
}

#[test]
fn withdrawing_the_permission_hangs_up_the_terminals_on_the_host_and_no_other() {
    let script = Script::new("echo ready; read line; echo \"got:$line\"; sleep 30");
    let rig = rig_with(script.clone());
    host_terminals(&rig, true);
    let mut on_host = upgrade(&rig, &host_query("host-1", ""), &[]).unwrap();
    read_until(&mut on_host, "ready");
    let pid = script.spawned()[0].3.unwrap();
    let mut in_container = upgrade(&rig, &terminal_query(""), &[]).unwrap();
    read_until(&mut in_container, "ready");
    host_terminals(&rig, false);
    assert_eq!(read_close(&mut on_host), (1008, HOST_TERMINALS_OFF.into()));
    ws_send(&on_host, OPCODE_CLOSE, &1008u16.to_be_bytes());
    eventually("the reap", || reaped(pid));
    input(&in_container, json!({"type": "input", "data": "still\r"}));
    read_until(&mut in_container, "got:still");
    assert_eq!(upgrade(&rig, &host_query("host-1", ""), &[]).err(), Some(403));
}

#[test]
fn a_device_without_the_permission_never_hears_of_what_runs_on_the_host() {
    let rig = rig();
    rig.fake.known.lock().unwrap().insert("f".repeat(64), Known { id: "D-2".into(), host_terminals: true });
    rig.fake.answer("sessions.list", |params| {
        let secret = if params["instance"] == "host-1" { "psql postgres://me:hunter2@db" } else { "zidane" };
        Ok(json!({ "sessions": [format!("1797262784-0a1f running detached 2026-12-15T08:06:22Z {secret}")] }))
    });
    let mut plain = Events::open(&rig);
    let (_, state) = plain.next().unwrap();
    assert_eq!(state["hostTerminals"], json!({"allowed": false, "command": "devsandbox web set D-1 --host-terminals on"}));
    rig.dashboard.sessions.poll();
    let asked = |instance: &str| rig.fake.link_calls().iter().filter(|(m, p)| m == "sessions.list" && p["instance"] == instance).count();
    assert_eq!(asked("host-1"), 0, "with nobody to show it to it isn't asked for");

    let _permitted = rig.dashboard.sessions.watch_host(&"f".repeat(64), Arc::new(AtomicBool::new(true)));
    rig.dashboard.sessions.poll();
    assert_eq!(asked("host-1"), 1);
    assert!(rig.fake.link_calls().iter().any(|(_, p)| p["instance"] == "host-1" && p["device"] == "f".repeat(64)));
    rig.dashboard.hub.changed();
    let state = plain.until("the state", |name, data| name == "state" && data["sessions"]["web-1"].is_array());
    assert!(!state.to_string().contains("hunter2") && state["sessions"]["host-1"].is_null(), "{state}");

    host_terminals(&rig, true);
    let state = plain.until("the permission", |name, data| name == "state" && data["hostTerminals"]["allowed"] == true);
    assert_eq!(state["sessions"]["host-1"][0]["program"], "other");
    host_terminals(&rig, false);
    let state = plain.until("its end", |name, data| name == "state" && data["hostTerminals"]["allowed"] == false);
    assert!(!state.to_string().contains("hunter2"), "{state}");
}

#[test]
fn ending_a_session_on_the_host_wants_the_permission_and_sends_whose_device_asks() {
    let rig = rig();
    let body = json!({"instance": "host-1", "session": "1797262784-0a1f"});
    let refused = post_json(&rig, "/api/sessions/end", &body, &[]);
    assert_eq!(refused.status, 403);
    assert!(refused.json()["error"].as_str().unwrap().contains("`devsandbox web set D-1 --host-terminals on`"));
    host_terminals(&rig, true);
    assert_eq!(post_json(&rig, "/api/sessions/end", &body, &[]).status, 200);
    let ended = rig.fake.link_calls().into_iter().filter(|(m, _)| m == "sessions.rm").collect::<Vec<_>>();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].1["device"], json!(token()));
}
