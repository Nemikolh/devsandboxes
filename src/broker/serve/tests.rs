//! End to end over a socket pair: the broker in front of a local TLS
//! server with the test CA (`tests/fixtures/broker/`), the claim's
//! upstreams pointed at it ([`Service::with_authority`]) and marked private
//! so the address check lets loopback through.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};
use serde_json::Value;

use super::*;
use crate::broker::policy::tests::{
    FOREIGN, GH, LFS_PORT, MCP_HOST, OWN, caller, git_basic, github, home_with, intercept_home, intercept_state, mcp, mcp_home,
    mcp_registered, mcp_revoking, sentry, state_with, with_auth_host, with_lfs,
};
use crate::broker::upstream::Timeouts;
use crate::credentials::oauth::tests::{GITHUB_TOKEN, field, form, json, path};
use crate::credentials::store::{Record, Secret, Store};

const TOKEN: &str = "REALtoken-0123456789";

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/broker").join(name)
}

pub(crate) type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

fn upstream_tls() -> Arc<ServerConfig> {
    let chain = CertificateDer::pem_file_iter(fixture("localhost.pem")).unwrap().collect::<Result<Vec<_>, _>>().unwrap();
    let key = PrivateKeyDer::from_pem_file(fixture("localhost.key")).unwrap();
    Arc::new(
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap(),
    )
}

pub(crate) fn upstream_server(answer: impl Fn(&str, &[u8]) -> Vec<u8> + Send + Sync + 'static) -> (u16, Seen) {
    let config = upstream_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let log = seen.clone();
    let answer = Arc::new(answer);
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { return };
            let (config, log, answer) = (config.clone(), log.clone(), answer.clone());
            thread::spawn(move || {
                tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut conn = BufReader::new(StreamOwned::new(ServerConnection::new(config).unwrap(), tcp));
                let Ok(Some(raw)) = head::read_raw_head(&mut conn) else { return };
                let parsed = head::parse_head(&raw).unwrap();
                let mut body = Vec::new();
                BodyReader::new(&mut conn, parsed.framing).read_to_end(&mut body).unwrap();
                let raw = String::from_utf8(raw).unwrap();
                let reply = answer(&raw, &body);
                log.lock().unwrap().push((raw, body));
                let tls = conn.get_mut();
                tls.write_all(&reply).unwrap();
                tls.conn.send_close_notify();
                let _ = tls.flush();
            });
        }
    });
    (port, seen)
}

struct Rig {
    dir: PathBuf,
    service: Arc<Service>,
    state: State,
}

impl Rig {
    fn new(tag: &str, upstream_port: u16) -> Rig {
        let claim = private(sentry());
        Rig::with(tag, upstream_port, state_with(claim.clone()), home_with(&claim), "sentry-work", &claim)
    }

    fn intercept(tag: &str, upstream_port: u16) -> Rig {
        let claim = private(github());
        let mut state = intercept_state(claim.clone());
        for c in state.instances.values_mut().flat_map(|i| &mut i.claims).filter(|c| c.kind == "github") {
            c.listeners.clear();
        }
        Rig::with(tag, upstream_port, state, intercept_home(&claim), "github-work", &claim)
    }

    fn fenced(tag: &str, upstream_port: u16) -> Rig {
        let claim = private(crate::credentials::home::tests::github());
        let mut state = intercept_state(claim.clone());
        state.instances.get_mut("web-1").unwrap().github_repos = vec!["o/r".into()];
        Rig::with(tag, upstream_port, state, intercept_home(&claim), "github-work", &claim)
    }

    fn lfs(tag: &str, upstream_port: u16, storage_port: u16) -> Rig {
        let claim = private(crate::credentials::home::tests::github());
        let mut state = intercept_state(claim.clone());
        state.instances.get_mut("web-1").unwrap().github_repos = vec!["o/r".into()];
        state.instances.values_mut().for_each(with_lfs);
        let storage = format!("localhost:{storage_port}");
        let home = intercept_home(&claim);
        Rig::with_service(tag, upstream_port, state, home, "github-work", &claim, |s| s.with_private_host("storage.test", &storage))
    }

    fn with(tag: &str, upstream_port: u16, state: State, home: Home, credential: &str, claim: &claim::Claim) -> Rig {
        Rig::with_service(tag, upstream_port, state, home, credential, claim, |s| s)
    }

    fn with_service(
        tag: &str,
        upstream_port: u16,
        state: State,
        home: Home,
        credential: &str,
        claim: &claim::Claim,
        extra: impl FnOnce(Service) -> Service,
    ) -> Rig {
        Rig::with_idle(tag, upstream_port, state, home, credential, claim, Duration::from_secs(10), extra)
    }

    #[allow(clippy::too_many_arguments, reason = "with_service's rig and the upstream's idle bound")]
    fn with_idle(
        tag: &str,
        upstream_port: u16,
        mut state: State,
        home: Home,
        credential: &str,
        claim: &claim::Claim,
        idle: Duration,
        extra: impl FnOnce(Service) -> Service,
    ) -> Rig {
        let dir = std::env::temp_dir().join(format!("dsv-broker-serve-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("data");
        let cfg = dir.join("cfg");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("devsandboxes.toml"), "[sandbox.web]\nfolder = \".\"\n").unwrap();

        for inst in state.instances.values_mut() {
            inst.config_dir = Some(cfg.clone());
        }
        std::fs::write(data.join("state.toml"), toml::to_string(&state).unwrap()).unwrap();
        std::fs::write(home::path(&data), home::serialize(&home).unwrap()).unwrap();
        Store::in_data(&data).put(credential, &Record::token(Secret::new(TOKEN.into()))).unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_file(fixture("ca.pem")).unwrap()).unwrap();
        let timeouts = Timeouts { connect: Duration::from_secs(5), idle };
        let upstream = Upstream::new(roots, None, timeouts).unwrap();
        let mut service =
            Service::new(data.join("state.toml"), Ok(upstream)).unwrap().with_tokens(crate::credentials::oauth::tests::http());
        for u in &claim.pinned.upstreams {
            service = service.with_authority(&u.host, &format!("localhost:{upstream_port}"));
        }
        Rig { dir, service: Arc::new(extra(service)), state }
    }

    fn port(&self, upstream: &str) -> u16 {
        self.state.instances["web-1"].claims[0].listeners.iter().find(|l| l.upstream == upstream).unwrap().port
    }

    fn oauth(&self, refresh: &str, expires_at: u64, port: u16) {
        let rec = OAuthToken {
            access_token: Secret::new(OLD.into()),
            refresh_token: Some(Secret::new(refresh.into())),
            expires_at: Some(expires_at),
            refresh_expires_at: None,
            token_url: format!("https://127.0.0.1:{port}/token"),
            client_id: "Iv1.c".into(),
            client_secret: None,
            scope: None,
            resource: None,
            body: Default::default(),
            id_claims: None,
        };
        Store::in_data(&self.dir.join("data")).put("sentry-work", &Record::OAuth(rec)).unwrap();
    }

    fn stored(&self) -> String {
        let token = Store::in_data(&self.dir.join("data")).token_now("sentry-work").unwrap().unwrap();
        token.expose().to_string()
    }

    fn broken(&self, credential: &str) -> Option<home::Broken> {
        home::load(&home::path(&self.dir.join("data"))).unwrap()[credential].broken.clone()
    }

    fn config(&self, text: &str) {
        std::fs::write(self.dir.join("cfg/devsandboxes.toml"), text).unwrap();
    }

    fn connect_as(&self, caller: Caller, upstream: &str) -> Client {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let header = ProxyHeader::BaseUrl { upstream: upstream.into(), listener: self.port(upstream) };
        let service = self.service.clone();
        thread::spawn(move || service.serve(&caller, header, theirs));
        Client { host: format!("127.0.0.1:{}", self.port(upstream)), reader: BufReader::new(Box::new(ours)) }
    }

    fn member_roots(&self) -> RootCertStore {
        let ca = MemberCa::load_or_create(&self.dir.join("data")).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(CertificateDer::from_pem_slice(ca.cert_pem().unwrap().as_bytes()).unwrap()).unwrap();
        roots
    }

    fn intercept_to(&self, host: &str, port: u16, sni: Option<&str>, alpn: &[&[u8]]) -> Result<Client, String> {
        self.intercept_as(caller(), host, port, sni, alpn)
    }

    fn intercept_as(&self, caller: Caller, host: &str, port: u16, sni: Option<&str>, alpn: &[&[u8]]) -> Result<Client, String> {
        let tls = self.tls_as(caller, host, port, sni, alpn)?;
        Ok(Client { host: host.to_string(), reader: BufReader::new(Box::new(tls)) })
    }

    fn tls_as(
        &self,
        caller: Caller,
        host: &str,
        port: u16,
        sni: Option<&str>,
        alpn: &[&[u8]],
    ) -> Result<StreamOwned<ClientConnection, UnixStream>, String> {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let header = ProxyHeader::Intercept { host: host.into(), port };
        let service = self.service.clone();
        thread::spawn(move || service.serve(&caller, header, theirs));
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(self.member_roots())
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
        config.enable_sni = sni.is_some();
        let name = ServerName::try_from(sni.unwrap_or(host).to_string()).unwrap();
        let mut tls = StreamOwned::new(ClientConnection::new(Arc::new(config), name).unwrap(), ours);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(|e| e.to_string())?;
        }
        if let Some(p) = tls.conn.alpn_protocol() {
            assert_eq!(p, b"http/1.1");
        }
        Ok(tls)
    }

    fn connect(&self, upstream: &str) -> Client {
        self.connect_as(caller(), upstream)
    }

    fn lfs_listener(&self, caller: Caller) -> Client {
        let (ours, theirs) = UnixStream::pair().unwrap();
        ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let service = self.service.clone();
        thread::spawn(move || service.serve(&caller, ProxyHeader::Lfs { listener: LFS_PORT }, theirs));
        Client { host: format!("127.0.0.1:{LFS_PORT}"), reader: BufReader::new(Box::new(ours)) }
    }

    fn log(&self, n: usize) -> Vec<Value> {
        let mut text = String::new();
        for _ in 0..100 {
            text = std::fs::read_to_string(self.dir.join("data/access.log")).unwrap_or_default();
            if text.lines().count() >= n {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!text.contains(TOKEN) && !text.contains(OWN) && !text.contains(FOREIGN) && !text.contains(GH), "{text}");
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn private(mut claim: claim::Claim) -> claim::Claim {
    for u in &mut claim.pinned.upstreams {
        u.private = true;
    }
    claim
}

trait Duplex: Read + Write + Send {}
impl<T: Read + Write + Send> Duplex for T {}

struct Client {
    host: String,
    reader: BufReader<Box<dyn Duplex>>,
}

#[derive(Debug)]
struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&self.body)))
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|l| {
            let (n, v) = l.split_once(": ")?;
            n.eq_ignore_ascii_case(name).then_some(v)
        })
    }
}

impl Client {
    fn write(&mut self, bytes: &[u8]) {
        let w = self.reader.get_mut();
        w.write_all(bytes).unwrap();
        w.flush().unwrap();
    }

    fn send(&mut self, method: &str, path: &str, extra: &str, body: &[u8]) {
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {}\r\n{extra}", self.host);
        if !body.is_empty() {
            req.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        req.push_str("\r\n");
        let mut bytes = req.into_bytes();
        bytes.extend_from_slice(body);
        self.write(&bytes);
    }

    fn read(&mut self) -> Answer {
        let raw = head::read_raw_head(&mut self.reader).unwrap().expect("an answer");
        let head = String::from_utf8(raw).unwrap();
        let status = head[9..12].parse().unwrap();
        let mut a = Answer { status, head, body: Vec::new() };
        let framing = match (a.header("content-length"), a.header("transfer-encoding")) {
            (Some(n), None) => Framing::Length(n.parse().unwrap()),
            (None, Some("chunked")) => Framing::Chunked,
            (None, None) if status == 100 => Framing::Empty,
            (None, None) => {
                self.reader.read_to_end(&mut a.body).unwrap();
                return a;
            }
            other => panic!("framing {other:?}"),
        };
        BodyReader::new(&mut self.reader, framing).read_to_end(&mut a.body).unwrap();
        a
    }

    fn call(&mut self, method: &str, path: &str, extra: &str, body: &[u8]) -> Answer {
        self.send(method, path, extra, body);
        self.read()
    }

    fn closed(&mut self) -> bool {
        matches!(self.reader.fill_buf(), Ok(b) if b.is_empty())
    }
}

fn bearer(p: &str) -> String {
    format!("Authorization: Bearer {p}\r\n")
}

fn echo(head: &str, _: &[u8]) -> Vec<u8> {
    let auth = head.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("").to_string();
    let body = format!("{{\"you sent\":\"{auth}\"}}");
    format!("HTTP/1.1 200 OK\r\nX-Echo: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        .into_bytes()
}

#[test]
fn a_drain_closes_a_keep_alive_connection_waiting_for_its_next_request() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::new("drain-idle", port);
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert!(!a.head.contains("Connection: close"), "{}", a.head);
    rig.service.drain();
    assert!(c.closed(), "the next request isn't read");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_request_in_flight_at_a_drain_is_answered_with_connection_close_and_is_the_last() {
    let (arrived, upstream_arrived) = std::sync::mpsc::channel();
    let (go, answer_now) = std::sync::mpsc::channel::<()>();
    let (arrived, answer_now) = (Mutex::new(arrived), Mutex::new(answer_now));
    let (port, _) = upstream_server(move |head, body| {
        let _ = arrived.lock().unwrap().send(());
        let _ = answer_now.lock().unwrap().recv_timeout(Duration::from_secs(10));
        echo(head, body)
    });
    let rig = Rig::new("drain-in-flight", port);
    let mut c = rig.connect("sentry.io");
    c.send("GET", "/api/0/", &bearer(OWN), b"");
    upstream_arrived.recv_timeout(Duration::from_secs(10)).unwrap();
    rig.service.drain();
    go.send(()).unwrap();
    let a = c.read();
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(a.header("connection"), Some("close"), "{}", a.head);
    assert!(c.closed());
}

#[test]
fn injects_only_the_slot_redacts_echoes_and_keeps_alive() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::new("inject", port);
    let mut c = rig.connect("sentry.io");
    for path in ["/api/0/", "/api/0/organizations/acme/releases/?q=1"] {
        let a = c.call("GET", path, &format!("{}X-Note: {OWN}\r\n", bearer(OWN)), b"");
        assert_eq!(a.status, 200, "{a:?}");
        let masked = "*".repeat(TOKEN.len());
        assert_eq!(a.header("x-echo"), Some(format!("Bearer {masked}").as_str()), "{}", a.head);
        assert_eq!(a.json()["you sent"], format!("Bearer {masked}"));
        assert!(!a.head.contains("Connection: close"), "{}", a.head);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2, "one upstream connection per request");
    for (head, _) in seen.iter() {
        assert!(head.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nHost: localhost:{port}\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nX-Note: {OWN}\r\n")), "{head}");
        assert_eq!(head.matches(OWN).count(), 1, "{head}");
    }
    assert!(seen[1].0.starts_with("GET /api/0/organizations/acme/releases/?q=1 HTTP/1.1\r\n"));

    let log = rig.log(2);
    assert_eq!(log.len(), 2);
    let l = &log[1];
    assert_eq!(l["verdict"], "allow");
    assert_eq!(l["credential"], "sentry-work");
    assert_eq!(l["scope"], "releases.read");
    assert_eq!(l["route"], "/api/0/organizations/acme/releases/");
    assert_eq!(l["phantom"], "own");
    assert_eq!(l["incarnation"], "inc-web-1");
    assert_eq!(l["status"], 200);
}

#[test]
fn chunk_upload_url_is_rewritten_and_the_post_comes_back_through_the_broker() {
    let (port, seen) = upstream_server(|head, body| {
        if head.starts_with("GET /api/0/organizations/acme/chunk-upload/ ") {
            let json = r#"{"url":"https://us.sentry.io/api/0/organizations/acme/chunk-upload/","chunkSize":8388608}"#;
            format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{json}\r\n0\r\n\r\n", json.len())
                .into_bytes()
        } else {
            let reply = format!("got {} bytes", body.len());
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).into_bytes()
        }
    });
    let rig = Rig::new("chunk", port);
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/organizations/acme/chunk-upload/", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert!(a.header("transfer-encoding").is_none(), "re-framed with a length: {}", a.head);
    let us = rig.port("us.sentry.io");
    let url = a.json()["url"].as_str().unwrap().to_string();
    assert_eq!(url, format!("http://127.0.0.1:{us}/api/0/organizations/acme/chunk-upload/"));

    let path = url.split_once(&format!(":{us}")).unwrap().1;
    let body = b"chunk-bytes";
    let mut req = format!("POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{us}\r\n{}", bearer(OWN));
    req.push_str(&format!("Expect: 100-continue\r\nContent-Length: {}\r\n\r\n", body.len()));
    let mut up = rig.connect("us.sentry.io");
    up.write(req.as_bytes());
    assert_eq!(up.read().status, 100);
    up.write(body);
    let a = up.read();
    assert_eq!((a.status, a.body.as_slice()), (200, &b"got 11 bytes"[..]));

    let seen = seen.lock().unwrap();
    let post = seen.iter().find(|(h, _)| h.starts_with("POST ")).unwrap();
    assert!(post.0.contains(&format!("Authorization: Bearer {TOKEN}\r\n")) && !post.0.contains("Expect"), "{}", post.0);
    assert_eq!(post.1, body);
}

#[test]
fn location_points_back_at_the_loopback() {
    let (port, _) = upstream_server(|_, _| {
        b"HTTP/1.1 302 Found\r\nLocation: https://us.sentry.io/api/0/next/\r\nContent-Length: 0\r\n\r\n".to_vec()
    });
    let rig = Rig::new("location", port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/", &bearer(OWN), b"");
    assert_eq!(a.status, 302);
    assert_eq!(a.header("location"), Some(format!("http://127.0.0.1:{}/api/0/next/", rig.port("us.sentry.io")).as_str()));
}

#[test]
fn refusals_take_the_claims_shape_and_never_reach_upstream() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::new("refuse", port);
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nscopes = [\"org.read\"]\n");
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"));
    let v = a.json();
    assert!(v["detail"].as_str().unwrap().contains("isn't in `access.sentry.scopes`"), "{v}");
    assert_eq!(v["devsandbox"]["verdict"], "refused");
    assert_eq!(v["devsandbox"]["scope"], "issues.read");
    assert_eq!(v["devsandbox"]["credential"], "sentry-work");
    assert_eq!(v["devsandbox"]["request"], Value::Null);
    let a = c.call("GET", "/api/0/organizations/acme/../x/", "", b"");
    assert_eq!(a.status, 400);
    assert!(a.json()["detail"].as_str().unwrap().contains("dot-segment"));
    let a = c.call("POST", "/api/0/projects/a/b/keys/", &bearer(OWN), b"{}");
    assert_eq!(a.status, 403);
    assert!(a.json()["detail"].as_str().unwrap().contains("`never` route"));
    assert!(a.head.contains("Connection: close"), "{}", a.head);
    assert!(c.closed());

    let a = rig.connect("sentry.io").call("GET", "/api/0/", &bearer(FOREIGN), b"");
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("leak")));

    let mut c = rig.connect("sentry.io");
    c.write(b"GET /api/0/ HTTP/1.1\r\nHost: evil.example\r\n\r\n");
    let a = c.read();
    assert_eq!(a.status, 403);
    assert!(a.json()["detail"].as_str().unwrap().contains("Host"));

    let a = rig.connect_as(Caller { instance: "web-1".into(), instance_id: "old".into() }, "sentry.io").call(
        "GET",
        "/api/0/",
        &bearer(OWN),
        b"",
    );
    assert_eq!(a.status, 403);

    assert!(seen.lock().unwrap().is_empty(), "nothing was dialed");
    let verdicts: Vec<String> = rig.log(6).iter().map(|l| l["verdict"].as_str().unwrap().to_string()).collect();
    assert_eq!(verdicts, ["refused", "refused", "refused", "leak", "refused", "refused"]);
    assert_eq!(rig.log(6)[3]["phantom"], "foreign");
}

fn asking(tag: &str, port: u16, secs: u32) -> Rig {
    let mut claim = private(sentry());
    claim.pinned.hold = Some(secs);
    let rig = Rig::with(tag, port, state_with(claim.clone()), home_with(&claim), "sentry-work", &claim);
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nask = [\"issues.read\"]\n");
    rig
}

fn first_pending(asks: &asks::Registry) -> asks::Request {
    for _ in 0..500 {
        if let Some(r) = asks.pending().into_iter().next() {
            return r;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("no request was raised");
}

#[test]
fn a_held_call_goes_upstream_once_approved_and_a_denied_one_is_refused() {
    let (port, seen) = upstream_server(echo);
    let rig = asking("ask-once", port, 30);
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let first = first_pending(service.asks());
        assert_eq!((first.key.scope.as_str(), first.key.credential.as_str(), first.key.repo.as_deref()), ("issues.read", "sentry-work", None));
        assert_eq!((first.instance.as_str(), first.method.as_str(), first.route.as_str()), ("web-1", "GET", "/api/0/issues/1/"));
        service.asks().answer(&first.id, asks::Answer::Once).unwrap();
        let second = first_pending(service.asks());
        service.asks().answer(&second.id, asks::Answer::Deny).unwrap();
        (first.id, second.id)
    });
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/issues/1/?x=1", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(seen.lock().unwrap()[0].0.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")));
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    let (once, denied) = approver.join().unwrap();
    assert_ne!(once, denied);
    assert_eq!(a.status, 403, "{a:?}");
    let v = a.json();
    assert_eq!(
        v["detail"],
        format!("devsandbox: denied for this instance (request {denied}) (devsandbox access revoke {denied})")
    );
    assert_eq!((v["devsandbox"]["verdict"].as_str(), v["devsandbox"]["request"].as_str()), (Some("denied"), Some(denied.as_str())));
    assert_eq!(v["devsandbox"]["scope"], "issues.read");
    assert_eq!(seen.lock().unwrap().len(), 1, "a denied call isn't dialed");
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.json()["devsandbox"]["request"].as_str(), Some(denied.as_str()));
    assert!(rig.service.asks().pending().is_empty());

    let log = rig.log(3);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str()), (Some("allow"), Some("once")));
    assert!(log[2].get("decided").is_none(), "{}", log[2]);
    assert_eq!((log[2]["verdict"].as_str(), log[2]["request"].as_str()), (Some("denied"), Some(denied.as_str())));
    assert_eq!(log[0]["request"].as_str(), Some(once.as_str()));
    assert_eq!((log[1]["verdict"].as_str(), log[1]["decided"].as_str()), (Some("denied"), Some("deny")));
    assert_eq!(log[1]["request"].as_str(), Some(denied.as_str()));
    c.call("GET", "/api/0/", &bearer(OWN), b"");
    let log = rig.log(4);
    assert!(log[3].get("request").is_none() && log[3].get("decided").is_none(), "{}", log[3]);
}

#[test]
fn this_instance_and_always_answers_let_every_next_call_through() {
    for (tag, answer) in [("ask-instance", asks::Answer::Instance), ("ask-always", asks::Answer::Always)] {
        let (port, seen) = upstream_server(echo);
        let rig = asking(tag, port, 30);
        let service = rig.service.clone();
        let approver = thread::spawn(move || {
            let first = first_pending(service.asks());
            service.asks().answer(&first.id, answer).unwrap().unwrap();
            first.id
        });
        let mut c = rig.connect("sentry.io");
        assert_eq!(c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status, 200);
        let id = approver.join().unwrap();
        for _ in 0..2 {
            assert_eq!(c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status, 200);
        }
        assert_eq!(seen.lock().unwrap().len(), 3, "{tag}");
        assert!(rig.service.asks().pending().is_empty(), "{tag}");
        let log = rig.log(3);
        assert_eq!(log[0]["decided"].as_str(), Some(answer.marker()));
        assert!(log[1].get("request").is_none(), "{}", log[1]);
        let data = rig.dir.join("data");
        let kept = crate::credentials::answers::load(&crate::credentials::answers::path(&data)).unwrap();
        let rules = home::load(&home::path(&data)).unwrap()["sentry-work"].rules.clone();
        match answer {
            asks::Answer::Instance => {
                assert_eq!(kept.answers.iter().map(|a| a.id.as_str()).collect::<Vec<_>>(), [id.as_str()]);
                assert!(rules.is_empty());
            }
            _ => {
                assert!(kept.answers.is_empty());
                assert_eq!((rules[0].id.as_deref(), rules[0].sandbox.as_deref()), (Some(id.as_str()), Some("web")));
            }
        }
    }
}

#[test]
fn an_unanswered_hold_is_pending_and_a_late_answer_grants_the_next_call() {
    let (port, seen) = upstream_server(echo);
    let rig = asking("ask-timeout", port, 1);
    let mut c = rig.connect("sentry.io");
    let started = std::time::Instant::now();
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert_eq!(a.status, 403, "{a:?}");
    let v = a.json();
    let id = v["devsandbox"]["request"].as_str().unwrap().to_string();
    assert!(id.starts_with("R-"), "{v}");
    assert_eq!(v["devsandbox"]["verdict"], "pending");
    assert_eq!(v["devsandbox"]["do"], format!("devsbd access wait {id}, then retry; on the host: devsandbox access approve {id}"));
    assert_eq!(
        v["detail"],
        format!("devsandbox: scope `issues.read` of credential `sentry-work` needs permission: request {id} is pending (devsbd access wait {id}, then retry; on the host: devsandbox access approve {id})")
    );
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str()), (Some("pending"), Some("timeout")));
    assert_eq!(log[0]["request"].as_str(), Some(id.as_str()));
    assert!(seen.lock().unwrap().is_empty());

    rig.service.asks().answer(&id, asks::Answer::Once).unwrap();
    let started = std::time::Instant::now();
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_drain_releases_a_held_call_pending_with_retry_after() {
    let (port, seen) = upstream_server(echo);
    let rig = asking("ask-drain", port, 30);
    let service = rig.service.clone();
    let drainer = thread::spawn(move || {
        let id = first_pending(service.asks()).id;
        service.asks().drain();
        id
    });
    let started = std::time::Instant::now();
    let a = rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    let id = drainer.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
    assert_eq!(a.status, 403, "{a:?}");
    assert_eq!(a.header("retry-after"), Some(asks::DRAIN_RETRY_AFTER_SECS.to_string().as_str()));
    let v = a.json();
    assert_eq!((v["devsandbox"]["verdict"].as_str(), v["devsandbox"]["request"].as_str()), (Some("pending"), Some(id.as_str())));
    assert_eq!(v["devsandbox"]["scope"], "issues.read");
    assert_eq!(v["devsandbox"]["do"], format!("devsbd access wait {id}, then retry; on the host: devsandbox access approve {id}"));
    assert!(v["detail"].as_str().unwrap().contains(&format!("request {id} is pending")), "{v}");
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str()), (Some("pending"), Some("drain")));
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_draining_broker_raises_no_request_and_no_popup() {
    let (port, _) = upstream_server(echo);
    let mut claim = private(sentry());
    claim.pinned.hold = Some(30);
    let shown = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let sink = shown.clone();
    let rig = Rig::with_service("ask-draining", port, state_with(claim.clone()), home_with(&claim), "sentry-work", &claim, |s| {
        s.with_notify(move |_, p| sink.lock().unwrap().push((p.title, p.body)))
    });
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nask = [\"issues.read\"]\n");
    rig.service.asks().drain();
    let a = rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert_eq!(a.header("retry-after"), Some(asks::DRAIN_RETRY_AFTER_SECS.to_string().as_str()));
    let v = a.json();
    assert_eq!((v["devsandbox"]["verdict"].as_str(), &v["devsandbox"]["request"]), (Some("pending"), &Value::Null));
    assert!(rig.service.asks().pending().is_empty());
    assert!(shown.lock().unwrap().is_empty(), "no popup");
    assert!(!rig.dir.join("data").join("asks.json").exists(), "nothing written");
}

#[test]
fn a_new_request_pops_up_once_and_a_join_doesnt() {
    let (port, _) = upstream_server(echo);
    let mut claim = private(sentry());
    claim.pinned.hold = Some(1);
    let shown = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let keys = Arc::new(Mutex::new(Vec::<Option<String>>::new()));
    let (sink, keyed) = (shown.clone(), keys.clone());
    let rig = Rig::with_service("ask-popup", port, state_with(claim.clone()), home_with(&claim), "sentry-work", &claim, |s| {
        s.with_notify(move |key, p| {
            keyed.lock().unwrap().push(key.map(str::to_string));
            sink.lock().unwrap().push((p.title, p.body))
        })
    });
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nask = [\"issues.read\"]\n");
    let mut first = rig.connect("sentry.io");
    let opener = thread::spawn(move || first.call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status);
    let request = first_pending(rig.service.asks());
    let mut retry = rig.connect("sentry.io");
    assert_eq!(retry.call("GET", "/api/0/issues/2/", &bearer(OWN), b"").status, 403);
    assert_eq!(opener.join().unwrap(), 403);
    assert_eq!(*keys.lock().unwrap(), [Some(request.id)], "keyed by its request");
    let shown = shown.lock().unwrap();
    assert_eq!(
        *shown,
        [("web-1 asks for sentry-work · issues.read".to_string(), "Answer it in devsandbox's Inbox".to_string())]
    );
}

#[test]
fn a_popups_buttons_answer_its_held_call_once_or_deny_only_that_request() {
    let (port, seen) = upstream_server(echo);
    let mut claim = private(sentry());
    claim.pinned.hold = Some(30);
    let clicks = Arc::new(Mutex::new(vec!["deny", "deny", "once"]));
    let rig = Rig::with_service("ask-popup-buttons", port, state_with(claim.clone()), home_with(&claim), "sentry-work", &claim, |s| {
        let asks = Arc::clone(s.asks());
        s.with_open_inbox().with_notify(move |key, p| {
            let (Some(id), Some(action)) = (key.map(str::to_string), clicks.lock().unwrap().pop()) else { return };
            assert!(p.actions.iter().any(|(k, _)| k == action), "{:?}", p.actions);
            assert_eq!(p.actions.last().map(|(k, l)| (k.as_str(), l.as_str())), Some(("default", "Open Inbox")));
            let asks = Arc::clone(&asks);
            thread::spawn(move || asks.answer_from_popup(&id, action));
        })
    });
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nask = [\"issues.read\"]\n");
    let mut c = rig.connect("sentry.io");
    assert_eq!(c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status, 200, "approved once");
    let mut denied = Vec::new();
    for _ in 0..2 {
        let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
        assert_eq!(a.status, 403, "{a:?}");
        let v = a.json();
        let id = v["devsandbox"]["request"].as_str().unwrap().to_string();
        assert_eq!(v["detail"], format!("devsandbox: denied from its popup, for this request only (request {id}): a retry asks again"));
        assert_eq!((v["devsandbox"]["verdict"].as_str(), &v["devsandbox"]["do"]), (Some("denied"), &Value::Null), "no revoke to run");
        denied.push(id);
    }
    assert_ne!(denied[0], denied[1], "the retry asked again");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(!crate::credentials::answers::path(&rig.dir.join("data")).exists(), "nothing kept");
    assert!(rig.service.asks().pending().is_empty());
    let log = rig.log(3);
    let decided: Vec<_> = log.iter().map(|l| l["decided"].as_str()).collect();
    assert_eq!(decided, [Some("once"), Some("deny-once"), Some("deny-once")]);
}

#[test]
fn request_popups_escape_and_name_the_repo() {
    let key = AskKey { instance_id: "i".into(), credential: "github-work".into(), scope: "pr.write".into(), repo: Some("o/r\u{1b}[2J".into()), presence: None };
    let ask = Ask { key, instance: "web-1".into(), sandbox: "web".into(), kind: "github".into(), method: "POST".into(), route: "/x".into(), hold: Duration::from_secs(1), login: None };
    let title = "web-1 asks for github-work · pr.write".to_string();
    let shown = |p: Popup| (p.title, p.body);
    assert_eq!(shown(request_popup(&ask, false)), (title.clone(), "on o/r\\u{1b}[2J\nAnswer it in devsandbox's Inbox".to_string()));
    let mut tag = ask.clone();
    tag.key.repo = Some("o/r".into());
    tag.key.presence = Some(asks::PresenceAt { route: "DELETE /repos/o/r/git/refs/tags/v1".into(), target: "v1\u{7}".into() });
    assert_eq!(shown(request_popup(&tag, false)), (title.clone(), "on o/r, for v1\\u{7}\nAnswer it in devsandbox's Inbox".to_string()));
    let mut hidden = tag.clone();
    hidden.key.presence = Some(asks::PresenceAt { route: "DELETE /repos/o/r/git/refs/tags/v1".into(), target: "v1\u{202e}x\u{200b}".into() });
    assert_eq!(shown(request_popup(&hidden, false)), (title, "on o/r, for v1\\u{202e}x\\u{200b}\nAnswer it in devsandbox's Inbox".to_string()), "a target can't reorder or hide what Approve answers");
    let buttons = vec![("once".to_string(), "Approve once".to_string()), ("deny".to_string(), "Deny".to_string())];
    assert_eq!((request_popup(&ask, false).actions, request_popup(&tag, false).actions), (buttons.clone(), buttons.clone()), "a scope and a presence request alike");
    let open = [buttons, vec![("default".to_string(), "Open Inbox".to_string())]].concat();
    assert_eq!((request_popup(&ask, true).actions, request_popup(&tag, true).actions), (open.clone(), open), "a click opens the Inbox once a terminal was found");
    assert_eq!(
        waiting("R-1", &tag.key),
        "`DELETE /repos/o/r/git/refs/tags/v1` on `v1\u{7}` (scope `pr.write` on `o/r` of credential `github-work`) \
         needs a person's permission each time: request R-1 is pending"
    );
}

#[test]
fn config_edits_apply_to_the_next_call() {
    let (port, _) = upstream_server(echo);
    let rig = Rig::new("config", port);
    let mut c = rig.connect("sentry.io");
    assert_eq!(c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status, 200);
    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.sentry]\nscopes = [\"org.read\"]\n");
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403);
    assert!(a.json()["detail"].as_str().unwrap().contains("access.sentry.scopes"));
    assert_eq!(c.call("GET", "/api/0/", &bearer(OWN), b"").status, 200);
}

const UNAUTHORIZED: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer\r\nContent-Length: 2\r\n\r\nno";

#[test]
fn a_host_that_intercepts_nothing_never_makes_a_ca_key() {
    let (port, _) = upstream_server(echo);
    let rig = Rig::new("no-ca", port);
    assert_eq!(rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"").status, 200);
    assert!(!rig.dir.join("data").join(crate::daemon_config::MEMBER_CA_KEY).exists());
}

#[test]
fn upstream_401_on_an_injected_call_is_a_login_refusal() {
    let (port, seen) = upstream_server(|_, _| UNAUTHORIZED.to_vec());
    let rig = Rig::new("401", port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403);
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"), "{}", a.head);
    assert_eq!(a.json()["devsandbox"]["do"], "devsandbox login sentry-work");
    let seen = seen.lock().unwrap();
    assert!(seen[1].0.starts_with("GET /api/0/ HTTP/1.1\r\n"), "{}", seen[1].0);
    assert!(seen[1].0.to_ascii_lowercase().contains(&format!("\r\nauthorization: bearer {}\r\n", TOKEN.to_ascii_lowercase())));
    assert_eq!(rig.broken("sentry-work").unwrap().reason, "its `check` route `GET /api/0/` answered 401");
    assert_eq!(rig.log(1).len(), 1, "the check leaves no line");
}

#[test]
fn a_401_the_check_route_doesnt_repeat_marks_nothing() {
    let (port, _) = upstream_server(|head, _| match path(head) {
        "/api/0/" => json(200, "{}"),
        _ => UNAUTHORIZED.to_vec(),
    });
    let rig = Rig::new("401-check-ok", port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403);
    assert_eq!(rig.broken("sentry-work"), None);
}

const OLD: &str = "OLDtoken-9876543210";

fn renewing(head: &str, body: &[u8]) -> Vec<u8> {
    if path(head) == "/token" {
        return match field(&form(body), "refresh_token") {
            Some("ghr_old") => json(200, GITHUB_TOKEN),
            _ => json(400, r#"{"error":"invalid_grant"}"#),
        };
    }
    if !head.to_ascii_lowercase().contains("\r\nauthorization: bearer ghu_live\r\n") {
        return UNAUTHORIZED.to_vec();
    }
    let reply = format!("got {} bytes", body.len());
    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).into_bytes()
}

fn no_tokens_in(log: &[Value]) {
    let text = serde_json::to_string(log).unwrap();
    assert!(!text.contains(OLD) && !text.contains("ghu_live") && !text.contains("ghr_"), "{text}");
}

const RELEASES: &str = "/api/0/organizations/acme/releases/";

#[test]
fn a_401_renews_and_replays_a_held_body() {
    let (port, seen) = upstream_server(renewing);
    let rig = Rig::new("replay", port);
    rig.oauth("ghr_old", Instance::now() + 86_400, port);
    let mut c = rig.connect("sentry.io");
    let a = c.call("POST", RELEASES, &bearer(OWN), br#"{"version":"1"}"#);
    assert_eq!((a.status, a.body.as_slice()), (200, &b"got 15 bytes"[..]), "{a:?}");
    {
        let seen = seen.lock().unwrap();
        let paths: Vec<&str> = seen.iter().map(|(h, _)| path(h)).collect();
        assert_eq!(paths, [RELEASES, "/token", RELEASES]);
        assert!(seen[0].0.contains(&format!("Bearer {OLD}\r\n")), "{}", seen[0].0);
        assert_eq!(seen[0].1, seen[2].1, "the same body, replayed");
    }
    assert_eq!(rig.stored(), "ghu_live");

    assert_eq!(c.call("GET", "/api/0/", &bearer(OWN), b"").status, 200);
    assert_eq!(seen.lock().unwrap().len(), 4);
    let log = rig.log(2);
    no_tokens_in(&log);
    assert_eq!((log[0]["refreshed"].as_bool(), log[0]["status"].as_u64()), (Some(true), Some(200)));
    assert!(log[1].get("refreshed").is_none(), "{}", log[1]);
}

#[test]
fn a_streamed_body_past_the_bound_isnt_replayed() {
    let (port, seen) = upstream_server(renewing);
    let rig = Rig::new("no-replay", port);
    rig.oauth("ghr_old", Instance::now() + 86_400, port);
    let body = vec![b'x'; MAX_REPLAY as usize + 1];
    let a = rig.connect("sentry.io").call("POST", RELEASES, &bearer(OWN), &body);
    assert_eq!(a.status, 403, "{a:?}");
    let v = a.json();
    assert!(v["detail"].as_str().unwrap().contains("streamed past 1048576 bytes"), "{v}");
    assert_eq!(v["devsandbox"]["do"], "devsandbox login sentry-work");
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| path(h).to_string()).collect();
    assert_eq!(paths, [RELEASES, "/token", "/api/0/"], "renewed and checked, not replayed");
    assert_eq!(rig.stored(), "ghu_live");
    assert_eq!(rig.broken("sentry-work"), None, "the check passed with the renewed token");
    assert_eq!(rig.log(1)[0]["refreshed"], true);
}

#[test]
fn renewed_ahead_of_expiry() {
    let (port, seen) = upstream_server(renewing);
    let rig = Rig::new("ahead", port);
    rig.oauth("ghr_old", Instance::now() + 60, port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| path(h).to_string()).collect();
    assert_eq!(paths, ["/token", "/api/0/"]);
    let log = rig.log(1);
    no_tokens_in(&log);
    assert_eq!(log[0]["refreshed"], true);
}

#[test]
fn a_refused_renewal_is_a_login_refusal_and_an_unreachable_one_a_503() {
    let (port, _) = upstream_server(renewing);
    let rig = Rig::new("renew-fail", port);
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    rig.oauth("ghr_old", Instance::now(), closed);
    let a = rig.connect("sentry.io").call("GET", "/api/0/", &bearer(OWN), b"");
    assert_eq!((a.status, a.header("retry-after")), (503, Some("30")), "{a:?}");
    assert!(a.json()["detail"].as_str().unwrap().contains("cannot renew credential `sentry-work`'s token"));
    assert_eq!(rig.broken("sentry-work"), None);

    rig.oauth("ghr_dead", Instance::now(), port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/", &bearer(OWN), b"");
    assert_eq!(a.status, 403, "{a:?}");
    let v = a.json();
    assert!(v["detail"].as_str().unwrap().contains("was refused: invalid_grant"), "{v}");
    assert_eq!(v["devsandbox"]["do"], "devsandbox login sentry-work");
    assert_eq!(rig.broken("sentry-work").unwrap().reason, "its refresh was refused: invalid_grant");
    assert_eq!(rig.stored(), OLD);
}

#[test]
fn uninjected_calls() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::new("uninjected", port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/", "", b"");
    assert_eq!((a.status, a.body.len()), (401, 0));
    assert!(a.header("www-authenticate").is_none());
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(rig.log(1)[0]["verdict"], "uninjected");
}

fn echo_located(head: &str, body: &[u8]) -> Vec<u8> {
    let reply = String::from_utf8(echo(head, body)).unwrap();
    reply.replacen("\r\n", "\r\nLocation: https://api.github.com/next\r\n", 1).into_bytes()
}

fn covered(rig: &Rig) {
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
}

#[test]
fn intercept_terminates_tls_injects_and_keeps_alive() {
    let (port, seen) = upstream_server(echo_located);
    let rig = Rig::intercept("intercept", port);
    covered(&rig);
    let mut c = rig.intercept_to("API.GitHub.com.", 443, Some("api.github.com"), &[b"h2", b"http/1.1"]).unwrap();
    c.host = "api.github.com".into();
    for _ in 0..2 {
        let a = c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"");
        assert_eq!(a.status, 200, "{a:?}");
        let masked = format!("token {}", "*".repeat(TOKEN.len()));
        assert_eq!(a.header("x-echo"), Some(masked.as_str()), "{}", a.head);
        assert_eq!(a.header("location"), Some("https://api.github.com/next"));
    }
    c.host = "evil.example".into();
    let a = c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("Host"), "{a:?}");

    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    for (head, _) in seen.iter() {
        assert!(head.contains(&format!("\r\nAuthorization: token {TOKEN}\r\n")), "{head}");
        assert!(head.starts_with("GET /user HTTP/1.1\r\n"), "{head}");
    }
    let log = rig.log(3);
    let verdicts: Vec<&str> = log.iter().map(|l| l["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["allow", "allow", "refused"]);
    assert_eq!((log[0]["credential"].as_str(), log[0]["scope"].as_str()), (Some("github-work"), Some("user.read")));
}

#[test]
fn intercept_refusals_close_the_stream() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::intercept("intercept-refuse", port);
    covered(&rig);
    for (host, p) in [("sentry.io", 443), ("api.github.com", 8443)] {
        let err = rig.intercept_to(host, p, Some(host), &[b"http/1.1"]).err().expect("closed");
        assert!(!err.is_empty());
    }
    assert!(rig.intercept_to("api.github.com", 443, None, &[]).is_err());
    assert!(rig.intercept_to("api.github.com", 443, Some("github.com"), &[]).is_err());
    let err = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"h2"]).err().expect("no h2");
    assert!(err.contains("NoApplicationProtocol"), "{err}");
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[]).unwrap();
    assert_eq!(c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"").status, 200);
    assert_eq!(seen.lock().unwrap().len(), 1);

    let log = rig.log(6);
    let lines: Vec<String> = log.iter().map(|l| format!("{} {}", l["verdict"], l["reason"])).collect();
    let count = |s: &str| lines.iter().filter(|l| l.contains(s)).count();
    assert_eq!(count("\"refused\" \"`sentry.io:443` is no intercepted upstream of instance `web-1`\""), 1, "{lines:?}");
    assert_eq!(count("`api.github.com:8443` is no intercepted upstream"), 1, "{lines:?}");
    assert_eq!(count("TLS handshake for `api.github.com`"), 3, "{lines:?}");
    assert_eq!(count("\"allow\""), 1, "{lines:?}");
}

#[test]
fn an_auth_host_request_never_reaches_the_upstream() {
    let (port, seen) = upstream_server(echo);
    let mut claim = with_auth_host(private(github()), "github.com");
    let auth = claim.pinned.upstreams.iter_mut().find(|u| u.host == "github.com").unwrap();
    auth.pass = vec![claim::Route::parse("GET /v1/oauth/hello").unwrap()];
    auth.private = false;
    let mut state = intercept_state(claim.clone());
    for c in state.instances.values_mut().flat_map(|i| &mut i.claims).filter(|c| c.kind == "github") {
        c.listeners.clear();
    }
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service("intercept-auth", port, state, intercept_home(&claim), "github-work", &claim, |s| {
        s.with_private_host("github.com", &authority)
    });
    covered(&rig);
    rig.service.leaf("github.com").unwrap();
    for extra in ["".to_string(), format!("Authorization: token {GH}\r\n")] {
        let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
        let a = c.call("POST", "/v1/oauth/token", &extra, b"grant_type=authorization_code&code=c");
        assert_eq!(a.status, 400, "{a:?}");
        let body = a.json();
        assert_eq!(body["error"], "unauthorized_client", "{body}");
        assert!(body["error_description"].as_str().unwrap().contains("devsandbox login github"), "{body}");
    }
    let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
    c.host = "evil.example".into();
    let a = c.call("GET", "/login/oauth/authorize", "", b"");
    let body = a.json();
    assert!(body["error_description"].as_str().unwrap().contains("Host"), "a refusal before policy is OAuth's too: {body}");
    assert_eq!(body["error"], "unauthorized_client", "{body}");
    let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/o/r.git/info/lfs/objects/batch", "Content-Type: application/vnd.git-lfs+json\r\n", b"not json");
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("is an auth host"), "no body read first: {a:?}");
    assert!(seen.lock().unwrap().is_empty(), "nothing was dialed");

    let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", "/v1/oauth/hello", "", b"").status, 200, "a pass-through route goes upstream");
    assert_eq!(c.call("POST", "/v1/oauth/token", "", b"").status, 400, "the token endpoint still doesn't");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.starts_with("GET /v1/oauth/hello HTTP/1.1\r\n") && !seen[0].0.contains("Authorization"), "{}", seen[0].0);
    }

    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"").status, 200);
    assert_eq!(seen.lock().unwrap().len(), 2);
}

const MCP_CHALLENGE: &str = "Bearer resource_metadata=\"https://mcp.example.com/.well-known/oauth-protected-resource/mcp\"";

fn mcp_server(head: &str, _: &[u8]) -> Vec<u8> {
    let auth = head.lines().find_map(|l| l.split_once(": ").filter(|(n, _)| n.eq_ignore_ascii_case("authorization")).map(|(_, v)| v));
    match auth {
        Some(auth) => {
            let body = format!("{{\"you sent\":\"{auth}\"}}");
            format!("HTTP/1.1 200 OK\r\nX-Echo: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                .into_bytes()
        }
        None => format!("HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {MCP_CHALLENGE}\r\nContent-Length: 0\r\n\r\n").into_bytes(),
    }
}

fn mcp_rig(tag: &str, port: u16, home: Home) -> Rig {
    mcp_rig_of(tag, port, home, mcp(), |_| {}, |s| s)
}

fn mcp_rig_of(
    tag: &str,
    port: u16,
    home: Home,
    claim: claim::Claim,
    edit: impl FnOnce(&mut State),
    extra: impl FnOnce(Service) -> Service,
) -> Rig {
    let mut state = state_with(claim.clone());
    for c in state.instances.values_mut().flat_map(|i| &mut i.claims).filter(|c| c.kind == "mcp:example") {
        c.listeners.clear();
    }
    edit(&mut state);
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service(tag, port, state, home, "mcp-example-work", &claim, |s| extra(s.with_private_host(MCP_HOST, &authority)));
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from([MCP_HOST.to_string()])).unwrap();
    rig
}

const INITIALIZE: &[u8] = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;

#[test]
fn a_bare_call_on_a_bare_route_reaches_the_upstream_with_the_real_token_and_comes_back_redacted() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("bare", port, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE);
    assert_eq!(a.status, 200, "{a:?}");
    let masked = format!("Bearer {}", "*".repeat(TOKEN.len()));
    assert_eq!(a.header("x-echo"), Some(masked.as_str()), "{}", a.head);
    assert_eq!(a.json()["you sent"], masked);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let head = seen[0].0.to_ascii_lowercase();
        assert!(head.contains(&format!("\r\nauthorization: bearer {}\r\n", TOKEN.to_ascii_lowercase())), "{}", seen[0].0);
        assert_eq!(head.matches("authorization:").count(), 1, "{}", seen[0].0);
        assert_eq!(seen[0].1, INITIALIZE);
    }
    let log = rig.log(1);
    let l = &log[0];
    assert_eq!((l["verdict"].as_str(), l["phantom"].as_str(), l["credential"].as_str()), (Some("allow"), Some("bare"), Some("mcp-example-work")));
}

#[test]
fn a_bare_call_with_no_credential_goes_as_it_came_and_its_401_comes_back_as_is() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("bare-none", port, Home::default());
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE);
    assert_eq!((a.status, a.header("www-authenticate")), (401, Some(MCP_CHALLENGE)), "{a:?}");
    assert!(a.body.is_empty(), "{a:?}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(!seen[0].0.to_ascii_lowercase().contains("authorization"), "{}", seen[0].0);
    }
    let log = rig.log(1);
    let l = &log[0];
    assert_eq!((l["verdict"].as_str(), l["phantom"].as_str(), l["credential"].as_str()), (Some("uninjected"), Some("bare"), None));
}

#[test]
fn a_sandbox_token_on_a_bare_route_is_replaced_by_the_real_one() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("replaced", port, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", "Authorization: Bearer sandbox-own-token\r\nContent-Type: application/json\r\n", INITIALIZE);
    assert_eq!(a.status, 200, "{a:?}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let head = seen[0].0.to_ascii_lowercase();
        assert!(head.contains(&format!("\r\nauthorization: bearer {}\r\n", TOKEN.to_ascii_lowercase())), "{}", seen[0].0);
        assert_eq!(head.matches("authorization:").count(), 1, "{}", seen[0].0);
        assert!(!head.contains("sandbox-own-token"), "{}", seen[0].0);
    }
    let log = rig.log(1);
    let l = &log[0];
    assert_eq!((l["verdict"].as_str(), l["phantom"].as_str(), l["credential"].as_str()), (Some("allow"), Some("replaced"), Some("mcp-example-work")));
}

fn replaced_recorded(data: &std::path::Path, incarnation: &str) -> Vec<String> {
    use crate::credentials::replaced;
    for _ in 0..100 {
        let kinds: Vec<String> =
            replaced::load(&replaced::path(data)).unwrap().kinds_of("web-1-id", incarnation).into_iter().map(String::from).collect();
        if !kinds.is_empty() {
            return kinds;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Vec::new()
}

fn claimed(rig: &Rig) -> Vec<(String, String)> {
    rig.service.replaced.lock().unwrap().iter().cloned().collect()
}

const SANDBOX_TOKEN: &str = "Authorization: Bearer sandbox-own-token\r\nContent-Type: application/json\r\n";

#[test]
fn a_replaced_call_sent_injected_is_recorded_once_per_incarnation_and_kind() {
    use crate::credentials::replaced;
    let (port, _) = upstream_server(mcp_server);
    let rig = mcp_rig("replaced-record", port, mcp_home(&mcp()));
    let data = rig.dir.join("data");
    let file = replaced::path(&data);
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE).status, 200);
    assert_eq!(c.call("POST", "/mcp", &format!("Authorization: Bearer {OWN}\r\n"), INITIALIZE).status, 200);
    assert!(claimed(&rig).is_empty(), "neither a bare call nor one carrying the phantom is recorded");
    assert_eq!(c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE).status, 200);
    assert_eq!(claimed(&rig), [("inc-web-1".to_string(), "mcp:example".to_string())]);
    assert_eq!(replaced_recorded(&data, "inc-web-1"), ["mcp:example"]);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("sandbox-own-token") && !text.contains(TOKEN), "{text}");
    std::fs::remove_file(&file).unwrap();
    assert_eq!(c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE).status, 200);
    thread::sleep(Duration::from_millis(200));
    assert!(!file.exists(), "recorded once per incarnation and daemon: the next replaced call writes nothing");

    replaced::forget_instance(&data, "web-1-id").unwrap();
    let mut reused: State = toml::from_str(&toml::to_string(&rig.state).unwrap()).unwrap();
    reused.instances.get_mut("web-1").unwrap().incarnation = Some("inc-web-1-again".into());
    std::fs::write(data.join("state.toml"), toml::to_string(&reused).unwrap()).unwrap();
    assert_eq!(c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE).status, 200);
    assert_eq!(replaced_recorded(&data, "inc-web-1-again"), ["mcp:example"], "`rm`, then `run` reusing the id: recorded again");
}

#[test]
fn a_replaced_call_refused_unsent_or_uninjected_records_nothing() {
    let (port, _) = upstream_server(mcp_server);
    let rig = mcp_rig("replaced-none", port, Home::default());
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE).status, 200, "the sandbox's own token goes as it came");
    assert!(claimed(&rig).is_empty(), "with no credential nothing is replaced");

    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("replaced-refused", port, mcp_home(&mcp()));
    Store::in_data(&rig.dir.join("data")).remove("mcp-example-work").unwrap();
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE);
    assert_ne!(a.status, 200, "{a:?}");
    assert!(seen.lock().unwrap().is_empty(), "refused before the upstream");
    assert!(claimed(&rig).is_empty(), "a refusal records nothing");

    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("replaced-placed", port, mcp_home(&mcp()));
    let placing = Placing::of(&rig.dir.join("cfg"), &mcp(), "p");
    let head = format!(
        "POST /mcp HTTP/1.1\r\nHost: {MCP_HOST}\r\n{SANDBOX_TOKEN}Content-Length: {}\r\nConnection: close\r\n\r\n",
        INITIALIZE.len()
    );
    let a = served_placed(&rig, &placing, MCP_HOST, &[head.as_bytes(), INITIALIZE].concat());
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 1, "injected on the placer");
    assert!(claimed(&rig).is_empty(), "a placement's replaced call records nothing: no run here reads it");

    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let rig = mcp_rig("replaced-unsent", closed, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("POST", "/mcp", SANDBOX_TOKEN, INITIALIZE).status, 502);
    assert!(claimed(&rig).is_empty(), "a send that failed records nothing");
    assert!(!crate::credentials::replaced::path(&rig.dir.join("data")).exists());
}

#[test]
fn an_auth_route_of_a_resource_host_is_the_brokers_refusal_while_granted_and_the_upstreams_without() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("auth-route", port, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/token", "Content-Type: application/x-www-form-urlencoded\r\n", b"grant_type=authorization_code&code=c");
    assert_eq!(a.status, 400, "{a:?}");
    let body = a.json();
    assert_eq!(body["error"], "unauthorized_client", "{body}");
    assert!(body["error_description"].as_str().unwrap().contains("`POST /token` on `mcp.example.com` is an auth route"), "{body}");
    assert!(seen.lock().unwrap().is_empty(), "never reaches the upstream");
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["credential"].as_str()), (Some("refused"), Some("mcp-example-work")));

    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("auth-route-none", port, Home::default());
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/token", "Content-Type: application/x-www-form-urlencoded\r\n", b"grant_type=authorization_code&code=c");
    assert_eq!(a.status, 401, "the upstream's answer: {a:?}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, b"grant_type=authorization_code&code=c");
    }
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["credential"].as_str()), (Some("uninjected"), None));
}

const REGISTRATION: &[u8] = br#"{"client_name":"agent","redirect_uris":["http://localhost:33418/callback"],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none"}"#;

const JSON_BODY: &str = "Content-Type: application/json\r\n";

fn registered_rig(tag: &str, port: u16, home: Home) -> Rig {
    mcp_rig_of(tag, port, home, mcp_registered(), |_| {}, |s| s)
}

fn client_minted(rig: &Rig) -> Option<String> {
    State::load_at(&rig.dir.join("data/state.toml")).unwrap().instances["web-1"].claims[0].minted.get(instance::CLIENT_ID).cloned()
}

#[test]
fn a_registration_is_answered_by_the_broker_with_a_phantom_client_kept_in_state_and_never_sent_upstream() {
    for (tag, home) in [("register", mcp_home(&mcp_registered())), ("register-none", Home::default())] {
        let (port, seen) = upstream_server(mcp_server);
        let rig = registered_rig(tag, port, home);
        let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
        let a = c.call("POST", "/register", JSON_BODY, REGISTRATION);
        assert_eq!((a.status, a.header("cache-control"), a.header("content-type")), (201, Some("no-store"), Some("application/json")), "{a:?}");
        let v = a.json();
        let first = v["client_id"].as_str().unwrap().to_string();
        assert!(first.starts_with("dsbx_mcp_example_") && first.len() == "dsbx_mcp_example_".len() + 24, "{first}");
        assert!(v["client_id_issued_at"].as_u64().is_some_and(|t| t > 1_700_000_000), "{v}");
        let echoed = serde_json::json!({
            "redirect_uris": ["http://localhost:33418/callback"],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none",
            "client_name": "agent",
        });
        for (k, want) in echoed.as_object().unwrap() {
            assert_eq!(&v[k], want, "{tag}: {k}");
        }
        assert_eq!(client_minted(&rig).as_deref(), Some(first.as_str()), "{tag}: kept in state.toml");

        let a = c.call("POST", "/register", JSON_BODY, REGISTRATION);
        assert_eq!(a.status, 201, "{a:?}");
        let second = a.json()["client_id"].as_str().unwrap().to_string();
        assert_ne!(second, first);
        assert_eq!(client_minted(&rig).as_deref(), Some(second.as_str()), "{tag}: a second registration replaces the first");

        let a = c.call("POST", "/mcp", &format!("Authorization: Bearer {second}\r\n{JSON_BODY}"), INITIALIZE);
        assert_eq!(a.status, 403, "{tag}: the phantom client in a slot: {a:?}");
        assert!(seen.lock().unwrap().is_empty(), "{tag}: nothing reached the server");
        let log = rig.log(3);
        for l in &log[..2] {
            assert_eq!((l["verdict"].as_str(), l["status"].as_u64(), l["scope"].as_str()), (Some("allow"), Some(201), Some("login")), "{l}");
            assert_eq!((l["kind"].as_str(), l["route"].as_str(), l["credential"].as_str()), (Some("mcp:example"), Some("/register"), None), "{l}");
        }
        assert_eq!((log[2]["verdict"].as_str(), log[2]["phantom"].as_str()), (Some("leak"), Some("own")));
        let text = std::fs::read_to_string(rig.dir.join("data/access.log")).unwrap();
        assert!(!text.contains(&first) && !text.contains(&second), "{text}");
    }
}

#[test]
fn a_registration_for_anything_but_a_public_loopback_client_is_refused_and_mints_nothing() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = registered_rig("register-refused", port, mcp_home(&mcp_registered()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    for (body, error, why) in [
        (r#"{"redirect_uris":["https://evil.example/cb"]}"#, "invalid_redirect_uri", "redirect `https://evil.example/cb`"),
        (
            r#"{"redirect_uris":["http://127.0.0.1/cb"],"token_endpoint_auth_method":"client_secret_basic"}"#,
            "invalid_client_metadata",
            "`client_secret_basic`: only `none`",
        ),
        (
            r#"{"redirect_uris":["http://127.0.0.1/cb"],"grant_types":["authorization_code","client_credentials"]}"#,
            "invalid_client_metadata",
            "grant type `client_credentials`",
        ),
    ] {
        let a = c.call("POST", "/register", JSON_BODY, body.as_bytes());
        assert_eq!(a.status, 400, "{a:?}");
        let v = a.json();
        assert_eq!(v["error"], error, "{v}");
        assert!(v["error_description"].as_str().unwrap().contains(why), "{v}");
    }
    let a = c.call("POST", "/register", "Content-Type: application/x-www-form-urlencoded\r\n", b"redirect_uris=http://127.0.0.1/cb");
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("invalid_client_metadata")), "{a:?}");
    assert_eq!(client_minted(&rig), None);
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the server");
    assert!(rig.log(4).iter().all(|l| l["verdict"] == "refused" && l["status"] == 400));
}

#[test]
fn a_registration_body_the_broker_wont_read_is_refused_closing_and_mints_nothing() {
    let (port, seen) = upstream_server(mcp_server);
    let rig = registered_rig("register-unread", port, mcp_home(&mcp_registered()));
    let client = || rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let big = vec![b' '; exchange::MAX_BODY as usize + 1];
    let mut chunked = format!("POST /register HTTP/1.1\r\nHost: {MCP_HOST}\r\n{JSON_BODY}Transfer-Encoding: chunked\r\n\r\n").into_bytes();
    for part in [&REGISTRATION[..1], &big[..], &REGISTRATION[1..]] {
        chunked.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        chunked.extend_from_slice(part);
        chunked.extend_from_slice(b"\r\n");
    }
    chunked.extend_from_slice(b"0\r\n\r\n");
    let gzip = format!("{JSON_BODY}Content-Encoding: gzip\r\n");
    let mut c = client();
    let a = c.call("POST", "/register", &gzip, REGISTRATION);
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("a client registration with a `Content-Encoding`"), "{a:?}");
    assert!(c.closed());
    let mut c = client();
    let a = c.call("POST", "/register", JSON_BODY, &[&REGISTRATION[..1], &big[..], &REGISTRATION[1..]].concat());
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("a client registration body over 65536 bytes"), "{a:?}");
    assert!(c.closed());
    let mut c = client();
    c.write(&chunked);
    let a = c.read();
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("a client registration body over 65536 bytes"), "chunked: {a:?}");
    assert!(c.closed());
    for a in rig.log(3) {
        assert_eq!((a["verdict"].as_str(), a["status"].as_u64()), (Some("refused"), Some(400)), "{a}");
    }
    assert_eq!(client_minted(&rig), None);
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_placed_instances_registration_goes_to_its_placer_which_mints_its_phantom_client_on_the_placement() {
    let (port, seen) = upstream_server(mcp_server);
    let sent: Relayed = Arc::default();
    let relay = recording(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}", sent.clone());
    let placed = |s: &mut State| {
        let inst = s.instances.get_mut("web-1").unwrap();
        inst.placement = Some(PLACEMENT.into());
        inst.claims.iter_mut().for_each(|c| c.state = Some(instance::ClaimState::None));
    };
    let worker = mcp_rig_of("register-worker", port, Home::new(), mcp_registered(), placed, |s| s.with_relay(relay));
    let mut c = worker.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("POST", "/register", JSON_BODY, REGISTRATION).status, 201);
    {
        let sent = sent.lock().unwrap();
        let (placement, upstream, bytes) = &sent[0];
        assert_eq!((placement.as_str(), upstream.as_str()), (PLACEMENT, MCP_HOST));
        let text = String::from_utf8_lossy(bytes);
        assert!(text.starts_with("POST /register HTTP/1.1\r\n") && text.ends_with(std::str::from_utf8(REGISTRATION).unwrap()), "{text}");
    }
    assert!(seen.lock().unwrap().is_empty() && client_minted(&worker).is_none(), "nothing minted nor sent from the worker");
    assert_eq!(worker.log(1)[0]["verdict"], "relayed");

    let placer = registered_rig("register-placer", port, mcp_home(&mcp_registered()));
    let placing = Placing::of(&placer.dir.join("cfg"), &mcp_registered(), "dsbx_mcp_example_placed");
    let head = format!(
        "POST /register HTTP/1.1\r\nHost: {MCP_HOST}\r\n{JSON_BODY}Content-Length: {}\r\nConnection: close\r\n\r\n",
        REGISTRATION.len()
    );
    let a = served_placed(&placer, &placing, MCP_HOST, &[head.as_bytes(), REGISTRATION].concat());
    assert_eq!(a.status, 201, "{a:?}");
    assert_eq!(placing.minted().get(instance::CLIENT_ID).map(String::as_str), a.json()["client_id"].as_str());
    assert!(client_minted(&placer).is_none(), "on the placement, never in the placer's state.toml");
    assert!(seen.lock().unwrap().is_empty());
}

const REAL_CLIENT: &str = "devsandbox-real-client";
const REAL_CLIENT_SECRET: &str = "REALclientsecret";
const MCP_ACCESS: &str = "REALmcp-access";
const MCP_REFRESH: &str = "REALmcp-refresh";
const MCP_RESOURCE: &str = "https://mcp.example.com/mcp";
const AGENT_REDIRECT: &str = "http://localhost:33418/callback";
const FORM_BODY: &str = "Content-Type: application/x-www-form-urlencoded\r\n";

fn mcp_auth_server(head: &str, body: &[u8]) -> Vec<u8> {
    match path(head) {
        "/register" => json(201, &format!(r#"{{"client_id":"{REAL_CLIENT}","client_secret":"{REAL_CLIENT_SECRET}"}}"#)),
        "/token" => {
            let f = form(body);
            let echo = format!("{} {}", field(&f, "client_secret").unwrap_or_default(), field(&f, "code_verifier").unwrap_or_default());
            match field(&f, "code") {
                Some("echo-error") => json(400, &format!(r#"{{"error":"invalid_request","error_description":"bad client: {echo}"}}"#)),
                _ => json(
                    200,
                    &format!(
                        r#"{{"access_token":"{MCP_ACCESS}","refresh_token":"{MCP_REFRESH}","expires_in":3600,"token_type":"Bearer","scope":"read","echo":"{echo}"}}"#
                    ),
                ),
            }
        }
        _ => mcp_server(head, body),
    }
}

fn agent_registers(rig: &Rig) -> String {
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/register", JSON_BODY, REGISTRATION);
    assert_eq!(a.status, 201, "{a:?}");
    a.json()["client_id"].as_str().unwrap().to_string()
}

fn opened_mcp_flow(rig: &Rig, port: u16, phantom_client: &str) {
    opened_mcp_flow_for(rig, port, phantom_client, "web-1-id");
}

fn opened_mcp_flow_for(rig: &Rig, port: u16, phantom_client: &str, instance_id: &str) {
    let claims = [("mcp:example".to_string(), mcp_registered().pinned.brokered.unwrap())];
    let clients = [("mcp:example".to_string(), phantom_client.to_string())];
    let url = format!(
        "https://{MCP_HOST}/authorize?response_type=code&client_id={phantom_client}&code_challenge={}&code_challenge_method=S256\
         &redirect_uri={}&state=st&scope=read",
        oauth::pkce_challenge(SANDBOX_VERIFIER),
        crate::broker::policy::percent_encode(AGENT_REDIRECT)
    );
    let http = crate::credentials::oauth::tests::http();
    let at = format!("https://127.0.0.1:{port}/register");
    let mut register = |r: &crate::broker::logins::Registration<'_>| {
        oauth::browser::register(&http, &at, r.redirect_uri, r.scope).map_err(|e| format!("{e:#}"))
    };
    let rewritten = crate::broker::logins::rewrite(&url, instance_id, &claims, &clients, HOST_VERIFIER, std::time::Instant::now(), &mut register);
    let crate::broker::logins::Rewrite::Brokered { url, flow } = rewritten else { panic!("{rewritten:?}") };
    assert!(url.contains(&format!("client_id={REAL_CLIENT}")) && url.contains("resource="), "{url}");
    rig.service.logins.record(*flow);
}

fn mcp_exchange(client: &str, redirect: &str) -> Vec<u8> {
    mcp_exchange_code("the-code", client, redirect)
}

fn mcp_exchange_code(code: &str, client: &str, redirect: &str) -> Vec<u8> {
    oauth::form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect),
        ("client_id", client),
        ("code_verifier", SANDBOX_VERIFIER),
        ("resource", MCP_RESOURCE),
    ])
    .into_bytes()
}

fn mcp_token_call(rig: &Rig, body: &[u8]) -> Answer {
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    c.call("POST", "/token", FORM_BODY, body)
}

fn token_posts(seen: &Seen) -> Vec<Vec<(String, String)>> {
    seen.lock().unwrap().iter().filter(|(head, _)| path(head) == "/token").map(|(_, body)| form(body)).collect()
}

#[track_caller]
fn confirmed_mcp_login(rig: &Rig, body: &[u8], replaces: &'static str) -> (Answer, String) {
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let login = r.login.clone().expect("a login request");
        assert_eq!(login.account, None, "an MCP server names no account");
        assert!(login.replaces.as_deref().is_some_and(|w| w.starts_with(replaces)), "{:?}", login.replaces);
        assert_eq!((r.key.credential.as_str(), r.key.scope.as_str(), r.route.as_str()), ("mcp-example-work", "login", "/token"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
        r.id
    });
    let a = mcp_token_call(rig, body);
    (a, approver.join().unwrap())
}

#[test]
fn an_agents_mcp_login_is_exchanged_with_devsandboxs_client_confirmed_stored_and_answered_with_phantoms() {
    let (port, seen) = upstream_server(mcp_auth_server);
    let shown = Shown::default();
    let sink = shown.clone();
    let rig = mcp_rig_of("mcp-login", port, mcp_home(&mcp_registered()), mcp_registered(), |_| {}, |s| {
        s.with_notify(move |_, p| sink.lock().unwrap().push((p.title, p.body)))
    });
    let data = rig.dir.join("data");
    Store::in_data(&data).remove("mcp-example-work").unwrap();
    let phantom_client = agent_registers(&rig);
    opened_mcp_flow(&rig, port, &phantom_client);

    let (a, id) = confirmed_mcp_login(&rig, &mcp_exchange(&phantom_client, AGENT_REDIRECT), "nothing stored");
    assert_eq!((a.status, a.header("cache-control")), (200, Some("no-store")), "{a:?}");
    let text = String::from_utf8_lossy(&a.body).to_string();
    assert!(!text.contains("REAL") && !text.contains(REAL_CLIENT_SECRET) && !text.contains(HOST_VERIFIER), "{text}");
    let v = a.json();
    assert_eq!(v["access_token"], OWN, "the instance's phantom");
    assert_eq!(
        v["echo"],
        format!("{} {}", "*".repeat(REAL_CLIENT_SECRET.len()), "*".repeat(HOST_VERIFIER.len())),
        "the server's echo of devsandbox's secret and the host's verifier, masked"
    );
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    assert!(refresh.starts_with("dsbx_mcp_example_") && refresh != phantom_client, "{refresh}");
    assert_eq!(minted(&rig).get("refresh_token"), Some(&refresh));
    {
        let posts = token_posts(&seen);
        assert_eq!(posts.len(), 1);
        let sent = &posts[0];
        assert_eq!(
            [("client_id", REAL_CLIENT), ("client_secret", REAL_CLIENT_SECRET), ("code_verifier", HOST_VERIFIER), ("redirect_uri", AGENT_REDIRECT)]
                .map(|(k, want)| (field(sent, k), want)),
            [(Some(REAL_CLIENT), REAL_CLIENT), (Some(REAL_CLIENT_SECRET), REAL_CLIENT_SECRET), (Some(HOST_VERIFIER), HOST_VERIFIER), (Some(AGENT_REDIRECT), AGENT_REDIRECT)],
            "devsandbox's client, its secret and the host's verifier: {sent:?}"
        );
        assert_eq!((field(sent, "resource"), field(sent, "code"), field(sent, "grant_type")), (Some(MCP_RESOURCE), Some("the-code"), Some("authorization_code")));
        let registered = seen.lock().unwrap().iter().filter(|(head, _)| path(head) == "/register").count();
        assert_eq!(registered, 1, "devsandbox's client, registered from the host; the agent's never reached the server");
    }
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("mcp-example-work").unwrap() else { panic!("an OAuth record") };
    assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().map(Secret::expose)), (MCP_ACCESS, Some(MCP_REFRESH)));
    assert_eq!((t.client_id.as_str(), t.client_secret.as_ref().map(Secret::expose)), (REAL_CLIENT, Some(REAL_CLIENT_SECRET)), "devsandbox's client");
    assert_eq!((t.token_url.as_str(), t.resource.as_deref(), t.body), ("https://mcp.example.com/token", Some(MCP_RESOURCE), claim::Body::Form));
    assert_eq!(home::load(&home::path(&data)).unwrap()["mcp-example-work"].profiles, Some(vec!["work".to_string()]));
    assert_eq!(
        *shown.lock().unwrap(),
        [("web-1 logs in mcp-example-work".to_string(), "mcp:example login (fills an empty credential)\nAnswer it in devsandbox's Inbox".to_string())]
    );

    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    for extra in [JSON_BODY.to_string(), format!("{}{JSON_BODY}", bearer(OWN))] {
        assert_eq!(c.call("POST", "/mcp", &extra, INITIALIZE).status, 200, "{extra}");
        let seen = seen.lock().unwrap();
        let head = seen.last().unwrap().0.to_ascii_lowercase();
        assert!(head.contains(&format!("\r\nauthorization: bearer {}\r\n", MCP_ACCESS.to_ascii_lowercase())), "the stored token injected: {head}");
    }

    let calls = seen.lock().unwrap().len();
    let a = mcp_token_call(
        &rig,
        oauth::form_encode(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &phantom_client), ("resource", MCP_RESOURCE)])
            .as_bytes(),
    );
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str(), v["scope"].as_str()), (Some(OWN), Some(refresh.as_str()), Some("read")));
    assert_eq!(seen.lock().unwrap().len(), calls, "answered by the broker: nothing reached the server");

    let log = rig.log(5);
    let text = serde_json::to_string(&log).unwrap();
    for s in [MCP_ACCESS, MCP_REFRESH, REAL_CLIENT_SECRET, HOST_VERIFIER, SANDBOX_VERIFIER, phantom_client.as_str(), refresh.as_str()] {
        assert!(!text.contains(s), "{s} in {text}");
    }
    let login = log.iter().find(|l| l["request"].as_str() == Some(id.as_str())).unwrap();
    assert_eq!((login["verdict"].as_str(), login["credential"].as_str(), login["scope"].as_str()), (Some("allow"), Some("mcp-example-work"), Some("login")));
    let refreshed = log.last().unwrap();
    assert_eq!((refreshed["verdict"].as_str(), refreshed["phantom"].as_str()), (Some("allow"), Some("own")));

    opened_mcp_flow(&rig, port, &phantom_client);
    let (a, _) = confirmed_mcp_login(&rig, &mcp_exchange(&phantom_client, AGENT_REDIRECT), "a login, renewable");
    assert_eq!(a.status, 200, "{a:?}");
    let next = a.json()["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(next, refresh);
    assert_eq!(minted(&rig).get("refresh_token"), Some(&next), "a second login replaces the credential and its refresh phantom");
    assert_eq!(token_posts(&seen).len(), 2);

    let refresh_with = |token: &str| {
        let body = oauth::form_encode(&[("grant_type", "refresh_token"), ("refresh_token", token), ("client_id", &phantom_client)]);
        mcp_token_call(&rig, body.as_bytes())
    };
    let store = Store::in_data(&data);
    let Some(Record::OAuth(login)) = store.get("mcp-example-work").unwrap() else { panic!("an OAuth record") };
    let lost = |a: Answer, what: &str| {
        assert_eq!(a.status, 400, "{what}: {a:?}");
        let v = a.json();
        assert_eq!(v["error"], "invalid_grant", "{what}: {v}");
        assert!(v["error_description"].as_str().unwrap().contains("no longer holds the `mcp:example` login"), "{what}: {v}");
    };
    store.put("mcp-example-work", &Record::token(Secret::new("pasted-mcp-token".into()))).unwrap();
    lost(refresh_with(&next), "a pasted token");
    let elsewhere = OAuthToken { token_url: "https://other.example.com/token".into(), ..login.clone() };
    store.put("mcp-example-work", &Record::OAuth(elsewhere)).unwrap();
    lost(refresh_with(&next), "a login at another token URL");
    store.put("mcp-example-work", &Record::OAuth(login)).unwrap();
    assert_eq!(refresh_with(&next).status, 200, "the login unedited passes");
    assert_eq!(token_posts(&seen).len(), 2, "no refresh reached the server");
}

#[test]
fn an_agents_login_on_the_shipped_mcp_linear_claim_creates_a_credential_granted_to_the_instances_profile() {
    const LINEAR: &str = "mcp.linear.app";
    const RESOURCE: &str = "https://mcp.linear.app/mcp";
    const PHANTOM: &str = "dsbx_mcp_linear_own";
    let (port, seen) = upstream_server(mcp_auth_server);
    let claim = crate::credentials::builtin::by_kind("mcp:linear").unwrap().clone();
    let mut claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[PHANTOM]);
    claims.iter_mut().for_each(|c| c.listeners.clear());
    let mut state = State::default();
    state.instances.insert("web-1".into(), crate::broker::policy::tests::instance("web-1", claims));
    let shown = Shown::default();
    let sink = shown.clone();
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service("mcp-linear-new", port, state, Home::new(), "unused", &claim, |s| {
        s.with_private_host(LINEAR, &authority).with_notify(move |_, p| sink.lock().unwrap().push((p.title, p.body)))
    });
    MemberCa::load_or_create(&rig.dir.join("data")).unwrap().ensure_hosts(&BTreeSet::from([LINEAR.to_string()])).unwrap();
    let call = |path: &str, extra: &str, body: &[u8]| rig.intercept_to(LINEAR, 443, Some(LINEAR), &[b"http/1.1"]).unwrap().call("POST", path, extra, body);

    let a = call("/register", JSON_BODY, REGISTRATION);
    assert_eq!(a.status, 201, "{a:?}");
    let phantom_client = a.json()["client_id"].as_str().unwrap().to_string();
    assert!(phantom_client.starts_with("dsbx_mcp_linear_"), "{phantom_client}");

    let url = format!(
        "https://{LINEAR}/authorize?response_type=code&client_id={phantom_client}&code_challenge={}&code_challenge_method=S256\
         &redirect_uri={}&state=st&scope=read",
        oauth::pkce_challenge(SANDBOX_VERIFIER),
        crate::broker::policy::percent_encode(AGENT_REDIRECT)
    );
    let http = crate::credentials::oauth::tests::http();
    let at = format!("https://127.0.0.1:{port}/register");
    let mut register = |r: &crate::broker::logins::Registration<'_>| {
        oauth::browser::register(&http, &at, r.redirect_uri, r.scope).map_err(|e| format!("{e:#}"))
    };
    let brokered = [("mcp:linear".to_string(), claim.pinned.brokered.clone().unwrap())];
    let clients = [("mcp:linear".to_string(), phantom_client.clone())];
    let rewritten = crate::broker::logins::rewrite(&url, "web-1-id", &brokered, &clients, HOST_VERIFIER, std::time::Instant::now(), &mut register);
    let crate::broker::logins::Rewrite::Brokered { url, flow } = rewritten else { panic!("{rewritten:?}") };
    assert!(url.contains(&format!("client_id={REAL_CLIENT}")) && url.ends_with("&resource=https%3A%2F%2Fmcp.linear.app%2Fmcp"), "{url}");
    rig.service.logins.record(*flow);

    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let login = r.login.clone().expect("a login request");
        assert_eq!((login.new, login.account.as_deref(), login.replaces.as_deref()), (true, None, None), "a new credential, no account");
        assert_eq!((r.key.credential.as_str(), r.key.scope.as_str(), r.route.as_str()), ("mcp:linear", "login", "/token"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
        r.id
    });
    let exchange = oauth::form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", "the-code"),
        ("redirect_uri", AGENT_REDIRECT),
        ("client_id", &phantom_client),
        ("code_verifier", SANDBOX_VERIFIER),
        ("resource", RESOURCE),
    ]);
    let a = call("/token", FORM_BODY, exchange.as_bytes());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], PHANTOM, "the instance's phantom");
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    assert!(refresh.starts_with("dsbx_mcp_linear_") && refresh != phantom_client, "{refresh}");
    {
        let posts = token_posts(&seen);
        let [sent] = &posts[..] else { panic!("{posts:?}") };
        assert_eq!(
            ["client_id", "client_secret", "code_verifier", "resource"].map(|k| field(sent, k)),
            [Some(REAL_CLIENT), Some(REAL_CLIENT_SECRET), Some(HOST_VERIFIER), Some(RESOURCE)],
            "devsandbox's client, the host's verifier and the claim's resource: {sent:?}"
        );
    }
    let data = rig.dir.join("data");
    let home = home::load(&home::path(&data)).unwrap();
    assert_eq!(home.keys().collect::<Vec<_>>(), ["mcp:linear"], "named after the kind");
    assert_eq!(home["mcp:linear"].profiles, Some(vec!["work".to_string()]), "granted to the instance's profile");
    assert_eq!(home["mcp:linear"].approved.iter().map(|v| v.version.as_str()).collect::<Vec<_>>(), [claim.version().as_str()]);
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("mcp:linear").unwrap() else { panic!("an OAuth record") };
    assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().map(Secret::expose)), (MCP_ACCESS, Some(MCP_REFRESH)));
    assert_eq!((t.client_id.as_str(), t.client_secret.as_ref().map(Secret::expose)), (REAL_CLIENT, Some(REAL_CLIENT_SECRET)));
    assert_eq!((t.token_url.as_str(), t.resource.as_deref(), t.body), ("https://mcp.linear.app/token", Some(RESOURCE), claim::Body::Form));
    assert_eq!(*shown.lock().unwrap(), [("web-1 logs in mcp:linear".to_string(), "mcp:linear login (new)\nAnswer it in devsandbox's Inbox".to_string())]);

    for path in ["/mcp", "/mcp/readonly"] {
        assert_eq!(call(path, JSON_BODY, INITIALIZE).status, 200, "{path}");
        let seen = seen.lock().unwrap();
        let head = seen.last().unwrap().0.to_ascii_lowercase();
        assert!(head.contains(&format!("\r\nauthorization: bearer {}\r\n", MCP_ACCESS.to_ascii_lowercase())), "{path}: the stored token injected: {head}");
    }

    let a = call("/token", FORM_BODY, oauth::form_encode(&[("token", &refresh), ("token_type_hint", "refresh_token")]).as_bytes());
    assert_eq!(a.status, 400, "{a:?}");
    let v = a.json();
    assert_eq!((v["error"].as_str(), v["devsandbox"]["do"].as_str()), (Some("unsupported_token_type"), Some("devsandbox access revoke mcp:linear")), "{v}");
    assert!(v["error_description"].as_str().unwrap().contains("revoke it at the provider (Linear: Settings → "), "{v}");
    assert_eq!(token_posts(&seen).len(), 1, "the agent's logout never reached the server");
    let text = serde_json::to_string(&rig.log(5)).unwrap();
    for s in [MCP_ACCESS, MCP_REFRESH, REAL_CLIENT_SECRET, HOST_VERIFIER, SANDBOX_VERIFIER, phantom_client.as_str(), refresh.as_str()] {
        assert!(!text.contains(s), "{s} in {text}");
    }
}

#[test]
fn codexs_mcp_login_with_a_client_metadata_document_on_the_shipped_mcp_linear_claim_is_captured_with_devsandboxs_client() {
    const LINEAR: &str = "mcp.linear.app";
    const RESOURCE: &str = "https://mcp.linear.app/mcp";
    const PHANTOM: &str = "dsbx_mcp_linear_own";
    const CODEX_CLIENT: &str = "https://chatgpt.com/oauth/codex/client.json";
    let (port, seen) = upstream_server(mcp_auth_server);
    let claim = crate::credentials::builtin::by_kind("mcp:linear").unwrap().clone();
    let mut claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[PHANTOM]);
    claims.iter_mut().for_each(|c| c.listeners.clear());
    let mut state = State::default();
    state.instances.insert("web-1".into(), crate::broker::policy::tests::instance("web-1", claims));
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service("mcp-linear-cimd", port, state, Home::new(), "unused", &claim, |s| s.with_private_host(LINEAR, &authority));
    MemberCa::load_or_create(&rig.dir.join("data")).unwrap().ensure_hosts(&BTreeSet::from([LINEAR.to_string()])).unwrap();
    let call = |path: &str, extra: &str, body: &[u8]| rig.intercept_to(LINEAR, 443, Some(LINEAR), &[b"http/1.1"]).unwrap().call("POST", path, extra, body);
    let record = || State::load_at(&rig.dir.join("data/state.toml")).unwrap().instances["web-1"].claims[0].clone();
    let open = || {
        let url = format!(
            "https://{LINEAR}/authorize?response_type=code&client_id={}&redirect_uri={}&scope=read&state=st&code_challenge={}\
             &code_challenge_method=S256&resource={}",
            crate::broker::policy::percent_encode(CODEX_CLIENT),
            crate::broker::policy::percent_encode(AGENT_REDIRECT),
            oauth::pkce_challenge(SANDBOX_VERIFIER),
            crate::broker::policy::percent_encode(RESOURCE)
        );
        let http = crate::credentials::oauth::tests::http();
        let at = format!("https://127.0.0.1:{port}/register");
        let mut register = |r: &crate::broker::logins::Registration<'_>| {
            oauth::browser::register(&http, &at, r.redirect_uri, r.scope).map_err(|e| format!("{e:#}"))
        };
        let brokered = [("mcp:linear".to_string(), claim.pinned.brokered.clone().unwrap())];
        let clients = instance::phantom_clients(std::slice::from_ref(&record()));
        assert!(clients.is_empty(), "Codex never registered: no phantom client");
        let rewritten = crate::broker::logins::rewrite(&url, "web-1-id", &brokered, &clients, HOST_VERIFIER, std::time::Instant::now(), &mut register);
        let crate::broker::logins::Rewrite::Brokered { url, flow } = rewritten else { panic!("{rewritten:?}") };
        assert!(url.contains(&format!("client_id={REAL_CLIENT}&")) && !url.contains("chatgpt.com"), "{url}");
        rig.service.logins.record(*flow);
    };
    let exchange = |client: &str| {
        oauth::form_encode(&[
            ("grant_type", "authorization_code"),
            ("code", "the-code"),
            ("redirect_uri", AGENT_REDIRECT),
            ("client_id", client),
            ("code_verifier", SANDBOX_VERIFIER),
            ("resource", RESOURCE),
        ])
    };

    let a = call("/token", FORM_BODY, exchange(CODEX_CLIENT).as_bytes());
    assert_eq!(a.status, 400, "no phantom client, no flow: {a:?}");
    let d = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(d.contains("wasn't opened through devsandbox's opener"), "refused by the flow lookup: {d}");
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the server");

    open();
    let a = call("/token", FORM_BODY, exchange("https://evil.example/client.json").as_bytes());
    assert_eq!(a.status, 400, "{a:?}");
    let d = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(d.contains("`client_id` isn't the one its `mcp:linear` login was opened with (`https://chatgpt.com/oauth/codex/client.json`)"), "{d}");
    assert!(token_posts(&seen).is_empty(), "an exchange for another client than the flow's is never sent");

    open();
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = call("/token", FORM_BODY, exchange(CODEX_CLIENT).as_bytes());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], PHANTOM, "the instance's phantom");
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    {
        let posts = token_posts(&seen);
        let [sent] = &posts[..] else { panic!("{posts:?}") };
        assert_eq!(
            ["client_id", "client_secret", "code_verifier", "resource"].map(|k| field(sent, k)),
            [Some(REAL_CLIENT), Some(REAL_CLIENT_SECRET), Some(HOST_VERIFIER), Some(RESOURCE)],
            "devsandbox's client, never Codex's URL: {sent:?}"
        );
        let registered = seen.lock().unwrap().iter().filter(|(head, _)| path(head) == "/register").count();
        assert_eq!(registered, 2, "devsandbox's client, registered from the host at each open; Codex registered nothing");
    }
    let Some(Record::OAuth(t)) = Store::in_data(&rig.dir.join("data")).get("mcp:linear").unwrap() else { panic!("an OAuth record") };
    assert_eq!((t.client_id.as_str(), t.token_url.as_str(), t.resource.as_deref()), (REAL_CLIENT, "https://mcp.linear.app/token", Some(RESOURCE)));
    let held = record();
    assert_eq!(held.agent_clients, [CODEX_CLIENT], "remembered for its refreshes");
    assert!(!held.minted.contains_key(instance::CLIENT_ID) && !held.phantoms().any(|p| p == CODEX_CLIENT), "never a phantom");

    let calls = seen.lock().unwrap().len();
    let body = oauth::form_encode(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", CODEX_CLIENT)]);
    let a = call("/token", FORM_BODY, body.as_bytes());
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!((a.json()["access_token"].as_str(), a.json()["refresh_token"].as_str()), (Some(PHANTOM), Some(refresh.as_str())));
    let body = oauth::form_encode(&[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", "https://evil.example/client.json")]);
    let a = call("/token", FORM_BODY, body.as_bytes());
    assert_eq!(a.status, 400, "a URL no login named: {a:?}");
    assert_eq!(seen.lock().unwrap().len(), calls, "refreshes answered by the broker");

    let a = call("/mcp", &format!("{}{JSON_BODY}", bearer(CODEX_CLIENT)), INITIALIZE);
    assert_eq!(a.status, 200, "Codex's client id in a slot is no leak: {a:?}");
    let text = serde_json::to_string(&rig.log(4)).unwrap();
    for s in [MCP_ACCESS, MCP_REFRESH, REAL_CLIENT_SECRET, HOST_VERIFIER, SANDBOX_VERIFIER, refresh.as_str()] {
        assert!(!text.contains(s), "{s} in {text}");
    }
}

fn stripe_auth_server(head: &str, body: &[u8]) -> Vec<u8> {
    match path(head) {
        "/mcp/oauth2/register" | "/mcp/oauth2/token" | "/mcp/oauth2/revoke" => mcp_auth_server(&head.replacen(" /mcp/oauth2/", " /", 1), body),
        _ => json(404, "{}"),
    }
}

#[test]
fn an_agents_login_on_the_shipped_mcp_stripe_claim_is_captured_on_its_auth_server_another_host() {
    const MCP: &str = "mcp.stripe.com";
    const ACCESS: &str = "access.stripe.com";
    const RESOURCE: &str = "https://mcp.stripe.com";
    const PHANTOM: &str = "dsbx_mcp_stripe_own";
    let (port, seen) = upstream_server(stripe_auth_server);
    let (mcp_port, mcp_seen) = upstream_server(mcp_server);
    let claim = crate::credentials::builtin::by_kind("mcp:stripe").unwrap().clone();
    let mut claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[PHANTOM]);
    claims.iter_mut().for_each(|c| c.listeners.clear());
    let mut state = State::default();
    state.instances.insert("web-1".into(), crate::broker::policy::tests::instance("web-1", claims));
    let (authority, mcp_authority) = (format!("localhost:{port}"), format!("localhost:{mcp_port}"));
    let rig = Rig::with_service("mcp-stripe-new", port, state, Home::new(), "unused", &claim, |s| {
        s.with_private_host(MCP, &mcp_authority).with_private_host(ACCESS, &authority)
    });
    MemberCa::load_or_create(&rig.dir.join("data")).unwrap().ensure_hosts(&BTreeSet::from([MCP.to_string(), ACCESS.to_string()])).unwrap();
    let call = |host: &str, path: &str, extra: &str, body: &[u8]| rig.intercept_to(host, 443, Some(host), &[b"http/1.1"]).unwrap().call("POST", path, extra, body);
    let posts_to = |at: &str| seen.lock().unwrap().iter().filter(|(head, _)| path(head) == at).map(|(_, body)| form(body)).collect::<Vec<_>>();

    let a = call(ACCESS, "/mcp/oauth2/register", JSON_BODY, REGISTRATION);
    assert_eq!(a.status, 201, "{a:?}");
    let phantom_client = a.json()["client_id"].as_str().unwrap().to_string();
    assert!(phantom_client.starts_with("dsbx_mcp_stripe_"), "{phantom_client}");
    assert!(seen.lock().unwrap().is_empty() && mcp_seen.lock().unwrap().is_empty(), "the agent's registration never reached Stripe");

    let url = format!(
        "https://{ACCESS}/mcp/oauth2/authorize?response_type=code&client_id={phantom_client}&code_challenge={}&code_challenge_method=S256\
         &redirect_uri={}&state=st&scope=mcp",
        oauth::pkce_challenge(SANDBOX_VERIFIER),
        crate::broker::policy::percent_encode(AGENT_REDIRECT)
    );
    let http = crate::credentials::oauth::tests::http();
    let at = format!("https://127.0.0.1:{port}/mcp/oauth2/register");
    let mut register = |r: &crate::broker::logins::Registration<'_>| {
        assert_eq!(r.register, "https://access.stripe.com/mcp/oauth2/register", "registered at the auth server, not the resource host");
        oauth::browser::register(&http, &at, r.redirect_uri, r.scope).map_err(|e| format!("{e:#}"))
    };
    let brokered = [("mcp:stripe".to_string(), claim.pinned.brokered.clone().unwrap())];
    let clients = [("mcp:stripe".to_string(), phantom_client.clone())];
    let rewritten = crate::broker::logins::rewrite(&url, "web-1-id", &brokered, &clients, HOST_VERIFIER, std::time::Instant::now(), &mut register);
    let crate::broker::logins::Rewrite::Brokered { url, flow } = rewritten else { panic!("{rewritten:?}") };
    assert!(url.starts_with("https://access.stripe.com/mcp/oauth2/authorize?"), "{url}");
    assert!(url.contains(&format!("client_id={REAL_CLIENT}")) && url.ends_with("&resource=https%3A%2F%2Fmcp.stripe.com"), "{url}");
    rig.service.logins.record(*flow);

    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let login = r.login.clone().expect("a login request");
        assert_eq!((login.new, login.account.as_deref()), (true, None), "a new credential, no account");
        assert_eq!((r.key.credential.as_str(), r.key.scope.as_str(), r.route.as_str()), ("mcp:stripe", "login", "/mcp/oauth2/token"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let exchange = oauth::form_encode(&[
        ("grant_type", "authorization_code"),
        ("code", "the-code"),
        ("redirect_uri", AGENT_REDIRECT),
        ("client_id", &phantom_client),
        ("code_verifier", SANDBOX_VERIFIER),
        ("resource", RESOURCE),
    ]);
    let a = call(ACCESS, "/mcp/oauth2/token", FORM_BODY, exchange.as_bytes());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], PHANTOM, "the instance's phantom");
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    {
        let posts = posts_to("/mcp/oauth2/token");
        let [sent] = &posts[..] else { panic!("{posts:?}") };
        assert_eq!(
            ["client_id", "client_secret", "code_verifier", "resource"].map(|k| field(sent, k)),
            [Some(REAL_CLIENT), Some(REAL_CLIENT_SECRET), Some(HOST_VERIFIER), Some(RESOURCE)],
            "devsandbox's client, the host's verifier and the claim's resource: {sent:?}"
        );
        assert_eq!(posts_to("/mcp/oauth2/register").len(), 1, "devsandbox's client, registered from the host");
        assert!(mcp_seen.lock().unwrap().is_empty(), "the registration and the exchange went to the auth server alone");
    }
    let data = rig.dir.join("data");
    let home = home::load(&home::path(&data)).unwrap();
    assert_eq!(home["mcp:stripe"].profiles, Some(vec!["work".to_string()]), "granted to the instance's profile");
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("mcp:stripe").unwrap() else { panic!("an OAuth record") };
    assert_eq!((t.access_token.expose(), t.client_id.as_str()), (MCP_ACCESS, REAL_CLIENT));
    assert_eq!((t.token_url.as_str(), t.resource.as_deref()), ("https://access.stripe.com/mcp/oauth2/token", Some(RESOURCE)));

    assert_eq!(call(MCP, "/", JSON_BODY, INITIALIZE).status, 200);
    let head = mcp_seen.lock().unwrap().last().unwrap().0.to_ascii_lowercase();
    assert!(head.starts_with("post / ") && head.contains(&format!("\r\nauthorization: bearer {}\r\n", MCP_ACCESS.to_ascii_lowercase())), "the stored token injected: {head}");
    assert_eq!(mcp_seen.lock().unwrap().len(), 1, "the injected call went to the resource host");
    assert!(seen.lock().unwrap().iter().all(|(head, _)| path(head).starts_with("/mcp/oauth2/")), "and never to the auth server");

    let a = call(ACCESS, "/mcp/oauth2/revoke", FORM_BODY, oauth::form_encode(&[("token", &refresh)]).as_bytes());
    assert_eq!(a.status, 400, "{a:?}");
    let v = a.json();
    assert_eq!((v["error"].as_str(), v["devsandbox"]["do"].as_str()), (Some("unsupported_token_type"), Some("devsandbox access revoke mcp:stripe")), "{v}");
    assert!(v["error_description"].as_str().unwrap().contains("revoke it at the provider (Stripe: Settings → "), "{v}");
    assert!(posts_to("/mcp/oauth2/revoke").is_empty(), "the agent's logout never reached Stripe");

    let a = call(ACCESS, "/mcp/oauth2/token", &format!("{}{FORM_BODY}", bearer(PHANTOM)), exchange.as_bytes());
    assert_eq!(a.status, 400, "{a:?}");
    let d = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(d.contains("the `mcp:stripe` claim's phantom was sent to `POST /mcp/oauth2/token` on `access.stripe.com`, an auth route"), "{d}");
    assert_eq!(posts_to("/mcp/oauth2/token").len(), 1, "the leak never reached Stripe");
    let text = serde_json::to_string(&rig.log(6)).unwrap();
    for s in [MCP_ACCESS, MCP_REFRESH, REAL_CLIENT_SECRET, HOST_VERIFIER, SANDBOX_VERIFIER, phantom_client.as_str(), refresh.as_str()] {
        assert!(!text.contains(s), "{s} in {text}");
    }
}

#[test]
fn an_agents_mcp_exchange_with_no_flow_another_client_or_redirect_and_a_revocation_are_refused_never_forwarded() {
    let (port, seen) = upstream_server(mcp_auth_server);
    let rig = registered_rig("mcp-login-refused", port, mcp_home(&mcp_registered()));
    let phantom_client = agent_registers(&rig);
    #[track_caller]
    fn refused(a: &Answer, wants: &str) {
        assert_eq!(a.status, 400, "{a:?}");
        let d = a.json()["error_description"].as_str().unwrap().to_string();
        assert!(d.contains(wants), "{wants:?} not in {d:?}");
    }
    refused(&mcp_token_call(&rig, &mcp_exchange(&phantom_client, AGENT_REDIRECT)), "wasn't opened through devsandbox's opener");
    opened_mcp_flow(&rig, port, &phantom_client);
    refused(&mcp_token_call(&rig, &mcp_exchange(REAL_CLIENT, AGENT_REDIRECT)), "isn't the client the broker registered");
    let cimd = mcp_exchange("https://chatgpt.com/oauth/codex/client.json", AGENT_REDIRECT);
    refused(&mcp_token_call(&rig, &cimd), "`client_id` isn't the one its `mcp:example` login was opened with");
    opened_mcp_flow(&rig, port, &phantom_client);
    refused(&mcp_token_call(&rig, &mcp_exchange(&phantom_client, "http://127.0.0.1:9999/other")), "isn't the one its `mcp:example` login was opened with");
    refused(&mcp_token_call(&rig, &mcp_exchange(&phantom_client, AGENT_REDIRECT)), "wasn't opened through devsandbox's opener");
    assert!(token_posts(&seen).is_empty(), "nothing reached the token endpoint");

    opened_mcp_flow(&rig, port, &phantom_client);
    let a = mcp_token_call(&rig, &mcp_exchange_code("echo-error", &phantom_client, AGENT_REDIRECT));
    assert_eq!(a.status, 400, "{a:?}");
    let text = String::from_utf8_lossy(&a.body).to_string();
    assert!(!text.contains(REAL_CLIENT_SECRET) && !text.contains(HOST_VERIFIER), "{text}");
    let v = a.json();
    assert_eq!(v["error"], "invalid_request");
    assert_eq!(
        v["error_description"],
        format!("bad client: {} {}", "*".repeat(REAL_CLIENT_SECRET.len()), "*".repeat(HOST_VERIFIER.len())),
        "the provider's error rebuilt, devsandbox's secret and the host's verifier masked"
    );
    assert_eq!(token_posts(&seen).len(), 1, "sent, then answered");
    let revoke = b"token=dsbx_mcp_example_refresh&token_type_hint=refresh_token";
    refused(&mcp_token_call(&rig, revoke), "an agent's logout doesn't revoke the host's `mcp:example` login");
    assert_eq!(token_posts(&seen).len(), 1, "the revocation never reached the token endpoint");

    let none = registered_rig("mcp-login-refused-none", port, Home::default());
    agent_registers(&none);
    refused(&mcp_token_call(&none, revoke), "an agent's logout doesn't revoke the host's `mcp:example` login");
    assert_eq!(token_posts(&seen).len(), 1, "with no credential granted, a revocation still never reaches the server");
    for path in ["/token?x=1", "/register?x=1"] {
        let mut c = none.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
        let a = c.call("POST", path, FORM_BODY, &mcp_exchange(&phantom_client, AGENT_REDIRECT));
        assert_eq!(a.status, 400, "{path}: {a:?}");
        assert!(a.json()["error_description"].as_str().unwrap().contains("with a query"), "{path}: {a:?}");
    }
    assert_eq!(seen.lock().unwrap().iter().filter(|(head, _)| path(head).contains('?')).count(), 0, "a query never goes upstream");
}

#[test]
fn an_agents_logout_is_refused_by_the_broker_whatever_its_token_or_the_grant_and_never_reaches_the_server() {
    let logout = "devsandbox: an agent's logout doesn't revoke the host's `mcp:example` login: revoke it in the provider's connected apps, \
                  or remove the credential on the host";
    let (port, seen) = upstream_server(mcp_auth_server);
    for (tag, claim, at) in [("token", mcp_registered(), "/token"), ("on-token", mcp_revoking("/token"), "/token"), ("apart", mcp_revoking("/revoke"), "/revoke")] {
        for (granted, home, todo) in [
            ("granted", mcp_home(&claim), "devsandbox access revoke mcp-example-work"),
            ("none", Home::default(), "devsandbox access revoke <credential>"),
        ] {
            let rig = mcp_rig_of(&format!("logout-{tag}-{granted}"), port, home, claim.clone(), |_| {}, |s| s);
            let phantom_client = agent_registers(&rig);
            let post = |ct: &str, body: &[u8]| rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap().call("POST", at, ct, body);
            let mut calls = 0;
            for token in [OWN, "dsbx_mcp_example_refresh", "sandbox-own-token", ""] {
                let form = oauth::form_encode(&[("token", token), ("token_type_hint", "refresh_token"), ("client_id", &phantom_client)]);
                let json = serde_json::json!({ "token": token, "token_type_hint": "access_token" }).to_string();
                for (ct, body) in [(FORM_BODY, form.as_bytes()), (JSON_BODY, json.as_bytes())] {
                    let a = post(ct, body);
                    calls += 1;
                    assert_eq!(a.status, 400, "{tag} {granted} {token:?} {ct:?}: {a:?}");
                    let v = a.json();
                    assert_eq!(v["error"], "unsupported_token_type", "{v}");
                    assert_eq!(v["error_description"], format!("{logout} ({todo})"), "{v}");
                    assert_eq!(v["devsandbox"]["do"], todo, "{v}");
                }
            }
            if at == "/revoke" {
                assert_eq!(post(FORM_BODY, b"client_id=c").json()["error"], "unsupported_token_type", "any POST to the revocation endpoint");
                calls += 1;
            }
            let log = rig.log(calls + 1);
            for l in &log[1..] {
                assert_eq!((l["verdict"].as_str(), l["status"].as_u64(), l["scope"].as_str()), (Some("refused"), Some(400), Some("login")), "{l}");
            }
        }
    }
    assert!(seen.lock().unwrap().is_empty(), "no revocation reached the server");

    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn a_registered_clients_token_body_the_broker_cant_read_is_refused_naming_the_credential_and_scope_closing() {
    let (port, seen) = upstream_server(mcp_auth_server);
    let rig = registered_rig("logout-unread", port, mcp_home(&mcp_registered()));
    agent_registers(&rig);
    let client = || rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    #[track_caller]
    fn named(a: &Answer, wants: &str) {
        assert_eq!((a.status, a.header("connection")), (400, Some("close")), "{a:?}");
        let v = a.json();
        assert_eq!(v["error"], "unauthorized_client", "{v}");
        assert!(v["error_description"].as_str().unwrap().contains(wants), "{wants:?} not in {v}");
        assert_eq!((v["devsandbox"]["credential"].as_str(), v["devsandbox"]["scope"].as_str()), (Some("mcp-example-work"), Some("login")), "{v}");
    }
    let mut c = client();
    named(&c.call("POST", "/token", &format!("{FORM_BODY}Content-Encoding: gzip\r\n"), b"token=t"), "a token exchange with a `Content-Encoding`");
    assert!(c.closed());
    let big = "x".repeat(exchange::MAX_BODY as usize);
    let mut c = client();
    c.write(format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Transfer-Encoding: chunked\r\n\r\n6\r\ntoken=\r\n{:x}\r\n{big}\r\n0\r\n\r\n", big.len()).as_bytes());
    named(&c.read(), "a token endpoint request body over 65536 bytes");
    assert!(c.closed());
    for l in &rig.log(3)[1..] {
        assert_eq!((l["verdict"].as_str(), l["credential"].as_str(), l["scope"].as_str()), (Some("refused"), Some("mcp-example-work"), Some("login")), "{l}");
    }
    assert!(seen.lock().unwrap().iter().all(|(head, _)| path(head) == "/register"), "only devsandbox's own registration, never these");
}

#[test]
fn a_chunked_or_expect_continue_revocation_is_refused_keeping_the_connection_as_an_exchanges_refusal_does() {
    let (port, seen) = upstream_server(mcp_auth_server);
    let rig = registered_rig("logout-framing", port, mcp_home(&mcp_registered()));
    agent_registers(&rig);
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let logout = |a: &Answer| {
        assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("unsupported_token_type")), "{a:?}");
        assert_eq!(a.header("connection"), None, "kept alive: {a:?}");
    };
    let revoke = "token=dsbx_mcp_example_refresh&token_type_hint=refresh_token";
    c.write(format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Transfer-Encoding: chunked\r\n\r\n4\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n", &revoke[..4], revoke.len() - 4, &revoke[4..]).as_bytes());
    logout(&c.read());
    c.write(format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Expect: 100-continue\r\nContent-Length: {}\r\n\r\n", revoke.len()).as_bytes());
    assert_eq!(c.read().status, 100, "the body is read before policy");
    c.write(revoke.as_bytes());
    logout(&c.read());
    let a = c.call("POST", "/token", FORM_BODY, b"token_type_hint=refresh_token");
    assert_eq!((a.status, a.header("connection")), (400, None), "an exchange's refusal keeps it too: {a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("without `grant_type`"), "{a:?}");
    logout(&c.call("POST", "/token", FORM_BODY, revoke.as_bytes()));
    let a = c.call("POST", "/token", &format!("{FORM_BODY}Connection: close\r\n"), revoke.as_bytes());
    assert_eq!((a.status, a.header("connection")), (400, Some("close")), "{a:?}");
    assert!(c.closed());
    assert!(seen.lock().unwrap().iter().all(|(head, _)| path(head) == "/register"));
}

#[test]
fn a_revocation_on_a_claim_without_a_registered_client_is_decided_as_before_its_body_unread() {
    let revoke = b"token=sandbox-own-token&token_type_hint=refresh_token";
    let (port, seen) = upstream_server(mcp_server);
    let rig = mcp_rig("logout-pinned-none", port, Home::default());
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("POST", "/token", FORM_BODY, revoke).status, 401, "the upstream's answer");
    assert_eq!(seen.lock().unwrap().last().unwrap().1, revoke, "forwarded as it came");

    let rig = mcp_rig("logout-pinned", port, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    c.write(format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Expect: 100-continue\r\nContent-Length: {}\r\n\r\n", revoke.len()).as_bytes());
    let a = c.read();
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("unauthorized_client")), "refused, no `100 Continue` first: {a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("is an auth route of the `mcp:example` claim"), "{a:?}");
    assert_eq!(a.header("connection"), Some("close"), "its body never read: {a:?}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn a_placed_instances_token_exchange_on_a_registered_client_claim_goes_to_its_placer() {
    let (port, seen) = upstream_server(mcp_server);
    let sent: Relayed = Arc::default();
    let relay = recording(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}", sent.clone());
    let placed = |s: &mut State| {
        let inst = s.instances.get_mut("web-1").unwrap();
        inst.placement = Some(PLACEMENT.into());
        inst.claims.iter_mut().for_each(|c| c.state = Some(instance::ClaimState::Granted));
    };
    let worker = mcp_rig_of("token-worker", port, Home::new(), mcp_registered(), placed, |s| s.with_relay(relay));
    let body = b"grant_type=refresh_token&refresh_token=dsbx_mcp_example_refresh&client_id=dsbx_mcp_example_client";
    assert_eq!(mcp_token_call(&worker, body).status, 400);
    {
        let sent = sent.lock().unwrap();
        let (placement, upstream, bytes) = &sent[0];
        assert_eq!((placement.as_str(), upstream.as_str()), (PLACEMENT, MCP_HOST));
        let text = String::from_utf8_lossy(bytes);
        assert!(text.starts_with("POST /token HTTP/1.1\r\n") && text.ends_with(std::str::from_utf8(body).unwrap()), "{text}");
    }
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(worker.log(1)[0]["verdict"], "relayed");

    let (port, seen) = upstream_server(mcp_auth_server);
    let placer = registered_rig("token-placer", port, mcp_home(&mcp_registered()));
    let placed_phantom = "dsbx_mcp_example_placed";
    let placing = Placing::of(&placer.dir.join("cfg"), &mcp_registered(), placed_phantom);
    let phantom_client = "dsbx_mcp_example_placedclient";
    placing.mint("mcp:example", placed_phantom, &[(instance::CLIENT_ID, phantom_client)]).unwrap();
    opened_mcp_flow_for(&placer, port, phantom_client, PLACEMENT);
    let body = mcp_exchange(phantom_client, AGENT_REDIRECT);
    let head = format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert_eq!((r.instance.as_str(), r.key.credential.as_str()), ("box/web-2", "mcp-example-work"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = served_placed(&placer, &placing, MCP_HOST, &[head.as_bytes(), &body].concat());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], placed_phantom);
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom");
    assert_eq!(placing.minted().get("refresh_token").map(String::as_str), Some(refresh), "minted on the placement");
    assert_eq!(placing.minted().get(instance::CLIENT_ID).map(String::as_str), Some(phantom_client), "its phantom client kept");
    assert!(!minted(&placer).contains_key("refresh_token"), "never in the placer's state.toml");
    let posts = token_posts(&seen);
    assert_eq!((posts.len(), field(&posts[0], "client_id")), (1, Some(REAL_CLIENT)), "exchanged by the placer with devsandbox's client");
    let Some(Record::OAuth(t)) = Store::in_data(&placer.dir.join("data")).get("mcp-example-work").unwrap() else { panic!("stored on the placer") };
    assert_eq!((t.client_id.as_str(), t.resource.as_deref()), (REAL_CLIENT, Some(MCP_RESOURCE)));

    let cimd = "https://chatgpt.com/oauth/codex/client.json";
    opened_mcp_flow_for(&placer, port, cimd, PLACEMENT);
    let body = mcp_exchange(cimd, AGENT_REDIRECT);
    let head = format!("POST /token HTTP/1.1\r\nHost: {MCP_HOST}\r\n{FORM_BODY}Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = served_placed(&placer, &placing, MCP_HOST, &[head.as_bytes(), &body].concat());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(placing.records.lock().unwrap()[0].1.claims[0].agent_clients, [cimd], "a client metadata document's URL remembered on the placement");
    assert!(!minted(&placer).contains_key("refresh_token") && client_minted(&placer).is_none(), "never in the placer's state.toml");
}

const SCOPE_CHALLENGE: &str = "Bearer error=\"insufficient_scope\", \
                               scope=\"files:read files:write admin:everything admin:everything admin:everything admin:everything admin:everything\", \
                               resource_metadata=\"https://mcp.example.com/.well-known/oauth-protected-resource/mcp\"";

fn lacks_scope(challenge: &str) -> Vec<u8> {
    format!("HTTP/1.1 403 Forbidden\r\nWWW-Authenticate: {challenge}\r\nContent-Length: 2\r\n\r\nno").into_bytes()
}

#[test]
fn an_insufficient_scope_403_to_a_bare_call_is_a_login_refusal_in_the_claims_shape() {
    let (port, seen) = upstream_server(|_, _| lacks_scope(SCOPE_CHALLENGE));
    let rig = mcp_rig("scope-bare", port, mcp_home(&mcp()));
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"), "{}", a.head);
    let body = a.json();
    assert_eq!((body["jsonrpc"].as_str(), body["error"]["code"].as_i64()), (Some("2.0"), Some(-32001)), "{body}");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("`mcp.example.com` answered 403 to credential `mcp-example-work`"), "{message}");
    assert!(
        message.contains("lacks the OAuth scope `files:read files:write admin:everything admin:everything admin:everything admin:…`"),
        "the scope asked for, bounded: {message}"
    );
    assert_eq!(body["devsandbox"]["do"], "devsandbox login mcp-example-work");
    assert_eq!((body["devsandbox"]["credential"].as_str(), body["devsandbox"]["scope"].as_str()), (Some("mcp-example-work"), Some("mcp")));
    assert_eq!(seen.lock().unwrap().len(), 1, "no check, no replay");
    assert_eq!(rig.broken("mcp-example-work"), None);
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["status"].as_u64(), log[0]["phantom"].as_str()), (Some("refused"), Some(403), Some("bare")));

    assert_eq!(c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE).status, 403, "the connection is kept");
}

#[test]
fn an_insufficient_scope_403_to_a_phantom_call_is_a_login_refusal() {
    let (port, seen) = upstream_server(|_, _| lacks_scope("Basic realm=\"x\", Bearer error=insufficient_scope"));
    let rig = Rig::new("scope-phantom", port);
    let a = rig.connect("sentry.io").call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"), "{}", a.head);
    let v = a.json();
    assert!(v["detail"].as_str().unwrap().contains("lacks an OAuth scope the server needs"), "{v}");
    assert_eq!(v["devsandbox"]["do"], "devsandbox login sentry-work");
    assert_eq!(seen.lock().unwrap().len(), 1, "no check");
    assert_eq!(rig.broken("sentry-work"), None);
    assert_eq!(rig.log(1)[0]["verdict"], "refused");
}

#[test]
fn an_insufficient_scope_403_to_a_replay_after_a_renewal_is_a_login_refusal() {
    let (port, seen) = upstream_server(|head, body| match renewing(head, body) {
        r if r.starts_with(b"HTTP/1.1 200") && path(head) != "/token" => lacks_scope("Bearer error=\"insufficient_scope\", scope=\"releases\""),
        r => r,
    });
    let rig = Rig::new("scope-replay", port);
    rig.oauth("ghr_old", Instance::now() + 86_400, port);
    let a = rig.connect("sentry.io").call("POST", RELEASES, &bearer(OWN), br#"{"version":"1"}"#);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"), "{}", a.head);
    let v = a.json();
    assert!(v["detail"].as_str().unwrap().contains("lacks the OAuth scope `releases`"), "{v}");
    assert_eq!(v["devsandbox"]["do"], "devsandbox login sentry-work");
    let paths: Vec<String> = seen.lock().unwrap().iter().map(|(h, _)| path(h).to_string()).collect();
    assert_eq!(paths, [RELEASES, "/token", RELEASES], "renewed and replayed, then refused");
    assert_eq!((rig.stored(), rig.broken("sentry-work")), ("ghu_live".to_string(), None));
    let log = rig.log(1);
    no_tokens_in(&log);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["refreshed"].as_bool()), (Some("refused"), Some(true)));
}

#[test]
fn any_other_403_to_an_injected_call_comes_back_as_is() {
    let (port, _) = upstream_server(|head, _| match path(head) {
        "/api/0/issues/1/" => lacks_scope("Bearer error=\"invalid_token\""),
        _ => b"HTTP/1.1 403 Forbidden\r\nContent-Length: 2\r\n\r\nno".to_vec(),
    });
    let rig = Rig::new("scope-other", port);
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/issues/1/", &bearer(OWN), b"");
    assert_eq!((a.status, a.body.as_slice(), a.header("www-authenticate")), (403, &b"no"[..], Some("Bearer error=\"invalid_token\"")), "{a:?}");
    let a = c.call("GET", "/api/0/issues/2/", &bearer(OWN), b"");
    assert_eq!((a.status, a.body.as_slice()), (403, &b"no"[..]), "{a:?}");
    let verdicts: Vec<String> = rig.log(2).iter().map(|l| l["verdict"].as_str().unwrap().to_string()).collect();
    assert_eq!(verdicts, ["allow", "allow"]);
}

#[test]
fn an_insufficient_scope_403_to_an_uninjected_call_comes_back_as_is() {
    let (port, _) = upstream_server(|_, _| lacks_scope(SCOPE_CHALLENGE));
    let rig = mcp_rig("scope-none", port, Home::default());
    let mut c = rig.intercept_to(MCP_HOST, 443, Some(MCP_HOST), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/mcp", "Content-Type: application/json\r\n", INITIALIZE);
    assert_eq!((a.status, a.body.as_slice(), a.header("www-authenticate")), (403, &b"no"[..], Some(SCOPE_CHALLENGE)), "{a:?}");
    assert_eq!(rig.log(1)[0]["verdict"], "uninjected");
}

const CLAUDE_PHANTOM: &str = "sk-ant-oat01-dsbx_own";
const REAL_ACCESS: &str = "sk-ant-oat01-REALaccess";
const REAL_REFRESH: &str = "sk-ant-ort01-REALrefresh";
const SANDBOX_VERIFIER: &str = "sandbox-verifier-0123456789abcdefghijklmnopq";
const HOST_VERIFIER: &str = "host-verifier-0123456789abcdefghijklmnopqrstu";
const TOKEN_PATH: &str = "/v1/oauth/token";

fn token_endpoint(_: &str, body: &[u8]) -> Vec<u8> {
    let sent: Value = serde_json::from_slice(body).unwrap();
    if sent["code"] == "expired" {
        return json(400, r#"{"error":"invalid_grant","error_description":"Invalid 'code' in request."}"#);
    }
    json(
        200,
        &format!(
            r#"{{"access_token":"{REAL_ACCESS}","refresh_token":"{REAL_REFRESH}","expires_in":28800,"scope":"user:inference","token_type":"Bearer","account":{{"uuid":"u-1","email_address":"me@example.com"}},"organization":{{"uuid":"o-1","name":"Acme"}}}}"#
        ),
    )
}

type Shown = Arc<Mutex<Vec<(String, String)>>>;

fn login_rig(tag: &str, port: u16, home: Home) -> (Rig, Shown) {
    login_rig_on(tag, port, home, &[("web-1", "work", CLAUDE_PHANTOM)])
}

fn login_rig_on(tag: &str, port: u16, home: Home, instances: &[(&str, &str, &str)]) -> (Rig, Shown) {
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    let mut state = State::default();
    for (key, profile, phantom) in instances {
        let claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[phantom]);
        let mut inst = crate::broker::policy::tests::instance(key, claims);
        inst.profile = Some(profile.to_string());
        state.instances.insert(key.to_string(), inst);
    }
    let shown = Shown::default();
    let sink = shown.clone();
    let rig = Rig::with_service(tag, port, state, home, "unused", &claim, |s| {
        s.with_notify(move |_, p| sink.lock().unwrap().push((p.title, p.body)))
    });
    rig.service.leaf("platform.claude.com").unwrap();
    (rig, shown)
}

fn opened_flow(rig: &Rig) {
    opened_flow_of(rig, "web-1-id");
}

fn opened_flow_of(rig: &Rig, instance_id: &str) {
    rig.service.logins.record(crate::broker::logins::Flow {
        instance_id: instance_id.into(),
        kind: "anthropic".into(),
        challenge: oauth::pkce_challenge(SANDBOX_VERIFIER),
        verifier: HOST_VERIFIER.into(),
        client: None,
        recorded_at: std::time::Instant::now(),
    });
}

fn code_exchange(code: &str) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": "https://platform.claude.com/oauth/code/callback",
        "client_id": "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
        "code_verifier": SANDBOX_VERIFIER,
        "state": "the-state",
    }))
    .unwrap()
}

fn exchange_call(rig: &Rig, code: &str) -> Answer {
    exchange_call_as(rig, caller(), code)
}

fn exchange_call_as(rig: &Rig, caller: Caller, code: &str) -> Answer {
    let mut c = rig.intercept_as(caller, "platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &code_exchange(code))
}

fn no_secrets_in(text: &str) {
    for s in [REAL_ACCESS, REAL_REFRESH, HOST_VERIFIER, SANDBOX_VERIFIER, CLAUDE_PHANTOM, "the-code"] {
        assert!(!text.contains(s), "{s} in {text}");
    }
}

#[test]
fn a_brokered_login_is_exchanged_with_the_hosts_verifier_confirmed_stored_and_answered_with_phantoms() {
    let (port, seen) = upstream_server(token_endpoint);
    let mut home = Home::new();
    home.insert("claude".into(), home::Entry::new("anthropic", Some(vec!["work".into()])));
    let (rig, shown) = login_rig("login-once", port, home);
    Store::in_data(&rig.dir.join("data")).put("claude", &Record::token(Secret::new("sk-ant-oat01-pasted".into()))).unwrap();
    opened_flow(&rig);
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let login = r.login.clone().expect("a login request");
        assert_eq!((login.account.as_deref().unwrap_or_default(), login.new), ("me@example.com, Acme", false));
        assert_eq!(login.replaces.as_deref(), Some("a pasted token"), "read from the home's store");
        assert!(login.note.is_some_and(|n| n.contains("only in Claude Code")));
        assert_eq!((r.key.credential.as_str(), r.key.scope.as_str(), r.route.as_str()), ("claude", "login", TOKEN_PATH));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
        r.id
    });
    let a = exchange_call(&rig, "the-code");
    let id = approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!((a.header("content-type"), a.header("cache-control")), (Some("application/json"), Some("no-store")));
    let text = String::from_utf8(a.body.clone()).unwrap();
    assert!(!text.contains("REAL"), "{text}");
    let v = a.json();
    assert_eq!(v["access_token"], CLAUDE_PHANTOM);
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    assert!(refresh.starts_with("sk-ant-oat01-dsbx_") && refresh != CLAUDE_PHANTOM, "{refresh}");
    assert_eq!(minted(&rig), BTreeMap::from([("refresh_token".to_string(), refresh.clone())]), "state.toml records it under the claim");
    assert_eq!((v["expires_in"].as_u64(), v["account"]["email_address"].as_str()), (Some(28800), Some("me@example.com")));

    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (head, body) = &seen[0];
        assert!(head.starts_with(&format!("POST {TOKEN_PATH} HTTP/1.1\r\n")), "{head}");
        assert!(head.contains("\r\nContent-Type: application/json\r\n"), "{head}");
        let sent: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(sent["code_verifier"], HOST_VERIFIER, "the host's verifier, never the sandbox's");
        assert_eq!((sent["code"].as_str(), sent["state"].as_str()), (Some("the-code"), Some("the-state")));
    }
    let data = rig.dir.join("data");
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("claude").unwrap() else { panic!("no OAuth record") };
    assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().map(Secret::expose)), (REAL_ACCESS, Some(REAL_REFRESH)));
    assert_eq!((t.token_url.as_str(), t.client_id.as_str()), ("https://platform.claude.com/v1/oauth/token", "9d1c250a-e61b-44d9-88ed-5944d1962f5e"));
    assert_eq!(t.body, crate::credentials::claim::Body::Json, "renewed in the claim's encoding");
    let entry = &home::load(&home::path(&data)).unwrap()["claude"];
    let shipped = crate::credentials::builtin::by_kind("anthropic").unwrap();
    assert_eq!(entry.approved.iter().map(|v| v.version.as_str()).collect::<Vec<_>>(), [shipped.version().as_str()]);
    assert_eq!(*shown.lock().unwrap(), [("web-1 logs in claude as me@example.com, Acme".to_string(), "replaces a pasted token\nAnswer it in devsandbox's Inbox".to_string())]);

    let log = rig.log(1);
    no_secrets_in(&serde_json::to_string(&log).unwrap());
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str(), log[0]["request"].as_str()), (Some("allow"), Some("once"), Some(id.as_str())));
    assert_eq!((log[0]["credential"].as_str(), log[0]["scope"].as_str(), log[0]["status"].as_u64()), (Some("claude"), Some("login"), Some(200)));

    let a = exchange_call(&rig, "the-code");
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("wasn't opened through devsandbox"), "a flow is taken once");
    assert_eq!(seen.lock().unwrap().len(), 1);

    opened_flow(&rig);
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let replaces = r.login.and_then(|l| l.replaces).unwrap_or_default();
        assert!(replaces.starts_with("a login, renewable"), "{replaces}");
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let again = exchange_call(&rig, "the-code").json();
    approver.join().unwrap();
    let next = again["refresh_token"].as_str().unwrap().to_string();
    assert_ne!(next, refresh);
    assert_eq!(minted(&rig), BTreeMap::from([("refresh_token".to_string(), next)]), "a re-login replaces the refresh phantom");

    opened_flow(&rig);
    let service = rig.service.clone();
    let store = Store::in_data(&data);
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        store.put("claude", &Record::token(Secret::new("sk-ant-oat01-host".into()))).unwrap();
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = exchange_call(&rig, "the-code");
    approver.join().unwrap();
    assert_ne!(a.status, 200, "{a:?}");
    let why = a.json()["error_description"].as_str().unwrap_or_default().to_string();
    assert!(why.contains("credential `claude` changed while the login request was pending") && why.contains("log in again"), "{why}");
    assert!(why.contains("now a pasted token"), "{why}");
    assert_eq!(Store::in_data(&data).token_now("claude").unwrap().unwrap().expose(), "sk-ant-oat01-host", "never overwritten");
}

fn minted(rig: &Rig) -> BTreeMap<String, String> {
    State::load_at(&rig.dir.join("data/state.toml")).unwrap().instances["web-1"].claims[0].minted.clone()
}

#[test]
fn a_login_whose_refresh_phantom_cant_be_recorded_is_stored_and_answered_without_one() {
    let (port, _) = upstream_server(token_endpoint);
    let (rig, _) = login_rig("login-gone", port, Home::new());
    opened_flow(&rig);
    let service = rig.service.clone();
    let state = rig.dir.join("data/state.toml");
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        State::update_at(&state, |s| {
            s.instances.clear();
            Ok(())
        })
        .unwrap();
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = exchange_call(&rig, "the-code");
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], CLAUDE_PHANTOM);
    assert!(v.get("refresh_token").is_none(), "{v}");
    assert!(!String::from_utf8_lossy(&a.body).contains("REAL"));
    let Some(Record::OAuth(t)) = Store::in_data(&rig.dir.join("data")).get("anthropic").unwrap() else { panic!("stored") };
    assert_eq!(t.refresh_token.as_ref().map(Secret::expose), Some(REAL_REFRESH), "the home keeps the real one");
    let log = rig.log(1);
    no_secrets_in(&serde_json::to_string(&log).unwrap());
    let reason = log[0]["reason"].as_str().unwrap();
    assert!(reason.starts_with("stored as credential `anthropic`; answered without a refresh token"), "{reason}");
}

const CLAUDE_CLIENT: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const RENEWED_ACCESS: &str = "sk-ant-oat01-REALrenewed";
const RENEWED_REFRESH: &str = "sk-ant-ort01-REALrenewed";

fn renewing_endpoint(head: &str, body: &[u8]) -> Vec<u8> {
    let sent: Value = serde_json::from_slice(body).unwrap();
    if sent["grant_type"] != "refresh_token" {
        return token_endpoint(head, body);
    }
    if sent["refresh_token"] != REAL_REFRESH {
        return json(400, r#"{"error":"invalid_grant","error_description":"Refresh token not found or invalid"}"#);
    }
    json(
        200,
        &format!(r#"{{"access_token":"{RENEWED_ACCESS}","refresh_token":"{RENEWED_REFRESH}","expires_in":28800,"scope":"user:inference","token_type":"Bearer"}}"#),
    )
}

fn refresh_call(rig: &Rig, token: &str) -> Answer {
    let body = serde_json::json!({
        "grant_type": "refresh_token",
        "refresh_token": token,
        "client_id": CLAUDE_CLIENT,
        "scope": "user:profile user:inference",
    });
    let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &serde_json::to_vec(&body).unwrap())
}

fn claude_home() -> Home {
    Home::from([("claude".to_string(), home::Entry::new("anthropic", Some(vec!["work".into()])))])
}

fn login_record(rig: &Rig, port: u16, refresh: &str, expires_at: u64) {
    login_record_at(rig, "claude", port, refresh, expires_at);
}

fn login_record_at(rig: &Rig, key: &str, port: u16, refresh: &str, expires_at: u64) {
    let rec = OAuthToken {
        access_token: Secret::new(REAL_ACCESS.into()),
        refresh_token: Some(Secret::new(refresh.into())),
        expires_at: Some(expires_at),
        refresh_expires_at: None,
        token_url: format!("https://127.0.0.1:{port}{TOKEN_PATH}"),
        client_id: CLAUDE_CLIENT.into(),
        client_secret: None,
        scope: Some("user:inference".into()),
        resource: None,
        body: crate::credentials::claim::Body::Json,
        id_claims: None,
    };
    Store::in_data(&rig.dir.join("data")).put(key, &Record::OAuth(rec)).unwrap();
}

#[track_caller]
fn no_phantom_reached(seen: &Seen) {
    for (head, body) in seen.lock().unwrap().iter() {
        let text = format!("{head}{}", String::from_utf8_lossy(body));
        assert!(!text.contains("dsbx_"), "a phantom reached the token endpoint: {text}");
    }
}

#[test]
fn a_refresh_with_the_refresh_phantom_is_answered_by_the_broker_and_the_home_renews_behind_it() {
    let (port, seen) = upstream_server(renewing_endpoint);
    let (rig, _) = login_rig("refresh-answered", port, claude_home());
    opened_flow(&rig);
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let login = exchange_call(&rig, "the-code").json();
    approver.join().unwrap();
    let refresh = login["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(seen.lock().unwrap().len(), 1, "the code exchange");

    let phantoms = |v: &Value| {
        assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str()), (Some(CLAUDE_PHANTOM), Some(refresh.as_str())), "{v}");
        assert_eq!((v["token_type"].as_str(), v["scope"].as_str()), (Some("Bearer"), Some("user:inference")), "{v}");
        let life = v["expires_in"].as_u64().unwrap();
        assert!((28700..=28800).contains(&life), "the real token's remaining life: {v}");
    };
    let a = refresh_call(&rig, &refresh);
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!((a.header("content-type"), a.header("cache-control")), (Some("application/json"), Some("no-store")));
    phantoms(&a.json());
    assert_eq!(seen.lock().unwrap().len(), 1, "a live real token: nothing reaches the token endpoint");

    login_record(&rig, port, REAL_REFRESH, 1);
    let a = refresh_call(&rig, &refresh);
    assert_eq!(a.status, 200, "{a:?}");
    phantoms(&a.json());
    assert!(!String::from_utf8_lossy(&a.body).contains("REAL"), "{a:?}");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the home renewed the expired real token");
        let (head, body) = &seen[1];
        assert!(head.contains("\r\nContent-Type: application/json\r\n"), "in the record's encoding: {head}");
        let sent: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(sent, serde_json::json!({"grant_type": "refresh_token", "refresh_token": REAL_REFRESH, "client_id": CLAUDE_CLIENT}));
    }
    no_phantom_reached(&seen);
    let Some(Record::OAuth(t)) = Store::in_data(&rig.dir.join("data")).get("claude").unwrap() else { panic!("an OAuth record") };
    assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().map(Secret::expose)), (RENEWED_ACCESS, Some(RENEWED_REFRESH)));
    assert_eq!(minted(&rig), BTreeMap::from([("refresh_token".to_string(), refresh.clone())]), "the phantoms stay");

    let a = refresh_call(&rig, &refresh);
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 2, "renewed once");

    let log = rig.log(4);
    let text = serde_json::to_string(&log).unwrap();
    no_secrets_in(&text);
    for s in [RENEWED_ACCESS, RENEWED_REFRESH, refresh.as_str()] {
        assert!(!text.contains(s), "{s} in {text}");
    }
    let refreshes = &log[1..];
    for l in refreshes {
        assert_eq!((l["verdict"].as_str(), l["credential"].as_str(), l["scope"].as_str()), (Some("allow"), Some("claude"), Some("login")), "{l}");
        assert_eq!((l["status"].as_u64(), l["phantom"].as_str()), (Some(200), Some("own")), "{l}");
        assert!(l["reason"].as_str().unwrap().starts_with("a refresh"), "{l}");
    }
    let renewed: Vec<bool> = refreshes.iter().map(|l| l["refreshed"].as_bool().unwrap_or(false)).collect();
    assert_eq!(renewed, [false, true, false]);
}

#[test]
fn a_refresh_with_anything_but_the_refresh_phantom_or_a_lost_login_is_refused_and_never_forwarded() {
    let (port, seen) = upstream_server(renewing_endpoint);
    let (rig, _) = login_rig("refresh-refused", port, claude_home());
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    State::update_at(&rig.dir.join("data/state.toml"), |s| {
        s.instances.get_mut("web-1").unwrap().claims[0].minted.insert("refresh_token".into(), "sk-ant-oat01-dsbx_refresh".into());
        let mut other = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &["sk-ant-oat01-dsbx_foreign"]);
        other[0].minted.insert("refresh_token".into(), "sk-ant-oat01-dsbx_foreignrefresh".into());
        s.instances.insert("other".into(), crate::broker::policy::tests::instance("other", other));
        Ok(())
    })
    .unwrap();
    login_record(&rig, port, REAL_REFRESH, Instance::now() + 28800);

    #[track_caller]
    fn refused(a: &Answer, error: &str, wants: &str) {
        assert_eq!(a.status, 400, "{a:?}");
        let v = a.json();
        assert_eq!(v["error"], error, "{v}");
        let d = v["error_description"].as_str().unwrap();
        assert!(d.contains(wants), "{wants:?} not in {d:?}");
    }
    let unknown = "isn't this instance's `anthropic` refresh phantom";
    refused(&refresh_call(&rig, REAL_REFRESH), "invalid_grant", unknown);
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_made_up"), "invalid_grant", unknown);
    let a = refresh_call(&rig, CLAUDE_PHANTOM);
    refused(&a, "invalid_grant", "isn't its refresh phantom");
    assert_eq!(a.json()["devsandbox"]["do"], "devsandbox login claude", "the secret a login from here writes");
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_foreign"), "unauthorized_client", "another instance's phantom");
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_foreignrefresh"), "unauthorized_client", "another instance's phantom");
    assert_eq!(refresh_call(&rig, "sk-ant-oat01-dsbx_refresh").status, 200, "the instance's own refresh phantom passes");
    assert!(seen.lock().unwrap().is_empty(), "nothing reached the token endpoint");

    login_record(&rig, port, "sk-ant-ort01-REALdead", 1);
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_refresh"), "invalid_grant", "renewing credential `claude`'s token was refused");
    assert_eq!(seen.lock().unwrap().len(), 1, "the home's own renewal, with the real token");
    no_phantom_reached(&seen);

    let data = rig.dir.join("data");
    let live_but = |edit: &dyn Fn(&mut OAuthToken)| {
        login_record(&rig, port, REAL_REFRESH, Instance::now() + 28800);
        let Some(Record::OAuth(mut t)) = Store::in_data(&data).get("claude").unwrap() else { unreachable!() };
        edit(&mut t);
        Store::in_data(&data).put("claude", &Record::OAuth(t)).unwrap();
    };
    live_but(&|t| t.client_id = "another-client".into());
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_refresh"), "invalid_grant", "no longer holds the `anthropic` login");
    live_but(&|t| t.refresh_token = None);
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_refresh"), "invalid_grant", "no longer holds the `anthropic` login");
    live_but(&|_| {});
    assert_eq!(refresh_call(&rig, "sk-ant-oat01-dsbx_refresh").status, 200, "the same login unedited passes");

    Store::in_data(&data).put("claude", &Record::token(Secret::new("sk-ant-oat01-pasted".into()))).unwrap();
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_refresh"), "invalid_grant", "no longer holds the `anthropic` login");
    Store::in_data(&data).remove("claude").unwrap();
    refused(&refresh_call(&rig, "sk-ant-oat01-dsbx_refresh"), "invalid_grant", "holds no secret any more");
    let ungranted = Home::from([("anthropic".to_string(), home::Entry::new("anthropic", Some(vec!["personal".into()])))]);
    std::fs::write(home::path(&data), home::serialize(&ungranted).unwrap()).unwrap();
    let a = refresh_call(&rig, "sk-ant-oat01-dsbx_refresh");
    refused(&a, "invalid_grant", "no `anthropic` credential is granted to this instance any more");
    assert_eq!(a.json()["devsandbox"]["do"], "devsandbox login anthropic@work", "the secret a login from here would add");
    let other_kind = Home::from([("anthropic".to_string(), home::Entry::new("sentry", None))]);
    std::fs::write(home::path(&data), home::serialize(&other_kind).unwrap()).unwrap();
    let a = refresh_call(&rig, "sk-ant-oat01-dsbx_refresh");
    assert_eq!((a.status, a.json()["error"].as_str()), (403, Some("unauthorized_client")), "refused as its login would be: {a:?}");
    let d = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(d.contains("login or refresh is for credential `anthropic`, which is a `sentry` credential"), "{d}");
    std::fs::write(home::path(&data), home::serialize(&Home::new()).unwrap()).unwrap();
    let a = refresh_call(&rig, "sk-ant-oat01-dsbx_refresh");
    refused(&a, "invalid_grant", "no `anthropic` credential is granted to this instance any more");
    assert_eq!(a.json()["devsandbox"]["do"], "devsandbox login anthropic", "none resolves: the new credential a login would make");
    assert_eq!(seen.lock().unwrap().len(), 1);

    let log = rig.log(14);
    let text = serde_json::to_string(&log).unwrap();
    no_secrets_in(&text);
    assert!(!text.contains("dsbx_"), "{text}");
    let phantoms: Vec<Option<&str>> = log.iter().map(|l| l["phantom"].as_str()).collect();
    assert_eq!(
        phantoms[..6],
        [None, None, Some("own"), Some("foreign"), Some("foreign"), Some("own")],
        "marked as in an inject slot"
    );
    assert_eq!(log[3]["verdict"], "leak");
}

const WEB_2_PHANTOM: &str = "sk-ant-oat01-dsbx_two";

fn shared_anthropic() -> Home {
    Home::from([("anthropic".to_string(), home::Entry::new("anthropic", None))])
}

fn confirm_logins(service: Arc<Service>, n: usize) -> thread::JoinHandle<Vec<asks::Request>> {
    thread::spawn(move || {
        let mut listed = Vec::new();
        for _ in 0..500 {
            listed = service.asks().pending();
            if listed.len() >= n {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        for r in &listed {
            service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
        }
        listed
    })
}

#[test]
fn a_personal_login_next_to_a_shared_work_secret_adds_its_own_and_its_refresh_renews_that_one() {
    let (port, seen) = upstream_server(renewing_endpoint);
    let (rig, shown) = login_rig_on("login-profile-add", port, shared_anthropic(), &[("web-1", "personal", CLAUDE_PHANTOM), ("web-2", "work", WEB_2_PHANTOM)]);
    let data = rig.dir.join("data");
    let store = Store::in_data(&data);
    store.put("anthropic", &Record::token(Secret::new("sk-ant-oat01-work".into()))).unwrap();
    let work = || Store::in_data(&data).token_now("anthropic").unwrap().unwrap().expose().to_string();
    opened_flow(&rig);
    let approver = confirm_logins(rig.service.clone(), 1);
    let a = exchange_call(&rig, "the-code");
    let listed = approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let r = &listed[0];
    let login = r.login.clone().unwrap();
    assert_eq!(
        (r.key.credential.as_str(), login.new, login.profile.as_deref(), login.replaces.as_deref()),
        ("anthropic@personal", false, Some("personal"), None),
        "adds a secret, replaces nothing"
    );
    let refresh = a.json()["refresh_token"].as_str().unwrap().to_string();
    let Some(Record::OAuth(mut t)) = store.get("anthropic@personal").unwrap() else { panic!("stored on `personal`'s secret") };
    assert_eq!(t.access_token.expose(), REAL_ACCESS);
    assert_eq!(work(), "sk-ant-oat01-work", "the shared secret untouched");
    let entry = &home::load(&home::path(&data)).unwrap()["anthropic"];
    assert_eq!((entry.profiles.clone(), entry.for_.keys().map(String::as_str).collect::<Vec<_>>()), (None, vec!["personal"]));
    let popup = "adds profile personal's secret, its other secrets stay\nAnswer it in devsandbox's Inbox".to_string();
    assert_eq!(*shown.lock().unwrap(), [("web-1 logs in anthropic as me@example.com, Acme".to_string(), popup)]);
    let log = rig.log(1);
    assert_eq!(
        (log[0]["credential"].as_str(), log[0]["reason"].as_str()),
        (Some("anthropic@personal"), Some("stored as profile `personal`'s secret, added to credential `anthropic`"))
    );

    (t.expires_at, t.token_url) = (Some(1), format!("https://127.0.0.1:{port}{TOKEN_PATH}"));
    store.put("anthropic@personal", &Record::OAuth(t)).unwrap();
    let a = refresh_call(&rig, &refresh);
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 2, "the code exchange, then `personal`'s renewal");
    let Some(Record::OAuth(t)) = store.get("anthropic@personal").unwrap() else { unreachable!() };
    assert_eq!(t.access_token.expose(), RENEWED_ACCESS);
    assert_eq!(work(), "sk-ant-oat01-work");
    let log = rig.log(2);
    assert_eq!((log[1]["credential"].as_str(), log[1]["verdict"].as_str(), log[1]["refreshed"].as_bool()), (Some("anthropic@personal"), Some("allow"), Some(true)));
}

#[test]
fn a_refresh_renews_the_shared_secret_its_profile_resolves_never_the_one_a_login_would_add() {
    let (port, seen) = upstream_server(renewing_endpoint);
    let (rig, _) = login_rig_on("refresh-profile-shared", port, shared_anthropic(), &[("web-1", "personal", CLAUDE_PHANTOM)]);
    let data = rig.dir.join("data");
    State::update_at(&data.join("state.toml"), |s| {
        s.instances.get_mut("web-1").unwrap().claims[0].minted.insert("refresh_token".into(), "sk-ant-oat01-dsbx_refresh".into());
        Ok(())
    })
    .unwrap();
    login_record_at(&rig, "anthropic", port, REAL_REFRESH, 1);
    let a = refresh_call(&rig, "sk-ant-oat01-dsbx_refresh");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 1, "the home renewed the shared secret");
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("anthropic").unwrap() else { panic!("an OAuth record") };
    assert_eq!(t.access_token.expose(), RENEWED_ACCESS);
    assert!(Store::in_data(&data).get("anthropic@personal").unwrap().is_none(), "no record for `personal`");
    assert!(home::load(&home::path(&data)).unwrap()["anthropic"].for_.is_empty(), "no `for.personal`");
    let log = rig.log(1);
    assert_eq!((log[0]["credential"].as_str(), log[0]["refreshed"].as_bool()), (Some("anthropic"), Some(true)));
}

#[test]
fn a_first_login_from_two_profiles_makes_one_credential_and_the_second_waits_for_it() {
    let (port, _) = upstream_server(token_endpoint);
    let instances = [("web-1", "personal", CLAUDE_PHANTOM), ("web-2", "oss", WEB_2_PHANTOM)];
    let (rig, _) = login_rig_on("login-profile-first", port, Home::new(), &instances);
    let web_2 = || Caller { instance: "web-2".into(), instance_id: "web-2-id".into() };
    opened_flow_of(&rig, "web-1-id");
    opened_flow_of(&rig, "web-2-id");
    let data = rig.dir.join("data");
    thread::scope(|s| {
        let first = s.spawn(|| exchange_call(&rig, "the-code"));
        let r = first_pending(rig.service.asks());
        assert_eq!((r.key.credential.as_str(), r.login.as_ref().map(|l| l.new)), ("anthropic", Some(true)));
        let b = exchange_call_as(&rig, web_2(), "the-code");
        assert_eq!(b.status, 403, "{b:?}");
        let why = b.json()["error_description"].as_str().unwrap_or_default().to_string();
        assert!(why.contains("another sandbox's login for credential `anthropic` is pending"), "both target the new credential: {why}");
        rig.service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
        assert_eq!(first.join().unwrap().status, 200);
    });
    assert_eq!(home::load(&home::path(&data)).unwrap()["anthropic"].profiles, Some(vec!["personal".to_string()]));

    opened_flow_of(&rig, "web-2-id");
    let approver = confirm_logins(rig.service.clone(), 1);
    let b = exchange_call_as(&rig, web_2(), "the-code");
    assert_eq!(b.status, 200, "{b:?}");
    assert_eq!(approver.join().unwrap()[0].key.credential, "anthropic@oss", "once it exists, `oss` adds its own");
    assert_eq!(Store::in_data(&data).token_now("anthropic@oss").unwrap().unwrap().expose(), REAL_ACCESS);
}

#[test]
fn two_profiles_logins_are_pending_at_once_each_adding_its_own_secret() {
    let (port, _) = upstream_server(token_endpoint);
    let instances = [("web-1", "personal", CLAUDE_PHANTOM), ("web-2", "oss", WEB_2_PHANTOM)];
    let (rig, _) = login_rig_on("login-profile-two", port, shared_anthropic(), &instances);
    opened_flow_of(&rig, "web-1-id");
    opened_flow_of(&rig, "web-2-id");
    let approver = confirm_logins(rig.service.clone(), 2);
    let web_2 = Caller { instance: "web-2".into(), instance_id: "web-2-id".into() };
    let (a, b) = thread::scope(|s| {
        let a = s.spawn(|| exchange_call(&rig, "the-code"));
        let b = s.spawn(|| exchange_call_as(&rig, web_2, "the-code"));
        (a.join().unwrap(), b.join().unwrap())
    });
    let mut keys: Vec<String> = approver.join().unwrap().iter().map(|r| r.key.credential.clone()).collect();
    keys.sort();
    assert_eq!(keys, ["anthropic@oss", "anthropic@personal"], "both pending at once");
    assert_eq!((a.status, b.status), (200, 200), "{a:?} {b:?}");
    let data = rig.dir.join("data");
    for key in ["anthropic@personal", "anthropic@oss"] {
        assert_eq!(Store::in_data(&data).token_now(key).unwrap().unwrap().expose(), REAL_ACCESS, "{key}");
    }
    let entry = &home::load(&home::path(&data)).unwrap()["anthropic"];
    assert_eq!(entry.for_.keys().map(String::as_str).collect::<Vec<_>>(), ["oss", "personal"]);
}

#[test]
fn a_single_profile_credentials_re_login_replaces_it_in_place() {
    let (port, _) = upstream_server(token_endpoint);
    let home = Home::from([("anthropic".to_string(), home::Entry::new("anthropic", Some(vec!["personal".into()])))]);
    let (rig, shown) = login_rig_on("login-profile-single", port, home, &[("web-1", "personal", CLAUDE_PHANTOM)]);
    let data = rig.dir.join("data");
    Store::in_data(&data).put("anthropic", &Record::token(Secret::new("sk-ant-oat01-pasted".into()))).unwrap();
    opened_flow(&rig);
    let approver = confirm_logins(rig.service.clone(), 1);
    let a = exchange_call(&rig, "the-code");
    let listed = approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let login = listed[0].login.clone().unwrap();
    assert_eq!(
        (listed[0].key.credential.as_str(), login.profile.as_deref(), login.replaces.as_deref()),
        ("anthropic", None, Some("a pasted token"))
    );
    assert_eq!(Store::in_data(&data).token_now("anthropic").unwrap().unwrap().expose(), REAL_ACCESS);
    assert!(home::load(&home::path(&data)).unwrap()["anthropic"].for_.is_empty(), "no profile secret made");
    let shown = shown.lock().unwrap();
    assert_eq!(shown[0].0, "web-1 logs in anthropic as me@example.com, Acme");
    assert!(shown[0].1.starts_with("replaces a pasted token\n"), "{}", shown[0].1);
    assert_eq!(rig.log(1)[0]["reason"], "stored as credential `anthropic`");
}

const PLACEMENT: &str = "P-0123456789AB";

struct Placing {
    caller: Caller,
    records: Mutex<Vec<(String, Instance)>>,
}

impl Placing {
    fn new(root: &std::path::Path) -> Arc<Placing> {
        let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
        Placing::of(root, &claim, CLAUDE_PHANTOM)
    }

    fn of(root: &std::path::Path, claim: &claim::Claim, phantom: &str) -> Arc<Placing> {
        let claims = crate::broker::policy::tests::claims(std::slice::from_ref(claim), &[phantom]);
        let mut inst = crate::broker::policy::tests::instance("box-web-2", claims);
        inst.instance_id = PLACEMENT.into();
        inst.incarnation = Some(PLACEMENT.into());
        inst.config_dir = Some(root.to_path_buf());
        let caller = Caller { instance: "box/web-2".into(), instance_id: PLACEMENT.into() };
        Arc::new(Placing { caller, records: Mutex::new(vec![("box/web-2".into(), inst)]) })
    }

    fn minted(&self) -> BTreeMap<String, String> {
        self.records.lock().unwrap()[0].1.claims[0].minted.clone()
    }
}

impl placed::Placement for Placing {
    fn caller(&self) -> &Caller {
        &self.caller
    }

    fn records(&self) -> Result<Vec<(String, Instance)>> {
        Ok(self.records.lock().unwrap().clone())
    }

    fn mint(&self, kind: &str, phantom: &str, minted: &[(&str, &str)]) -> Result<()> {
        let mut records = self.records.lock().unwrap();
        let held = records.iter_mut().flat_map(|(_, i)| &mut i.claims).find(|c| c.kind == kind && c.phantom == phantom);
        let held = held.context("no such claim")?;
        for (token, value) in minted {
            held.minted.insert(token.to_string(), value.to_string());
        }
        Ok(())
    }

    fn remember_client(&self, kind: &str, phantom: &str, client: &str) -> Result<()> {
        let mut records = self.records.lock().unwrap();
        let held = records.iter_mut().flat_map(|(_, i)| &mut i.claims).find(|c| c.kind == kind && c.phantom == phantom);
        instance::remember_client(&mut held.context("no such claim")?.agent_clients, client);
        Ok(())
    }
}

fn placed_worker(tag: &str, port: u16, relay: Option<placed::Relay>) -> Rig {
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    let mut claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[CLAUDE_PHANTOM]);
    claims[0].state = Some(instance::ClaimState::None);
    let mut inst = crate::broker::policy::tests::instance("web-1", claims);
    inst.placement = Some(PLACEMENT.into());
    let mut state = State::default();
    state.instances.insert("web-1".into(), inst);
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service(tag, port, state, Home::new(), "unused", &claim, |s| {
        let s = s.with_private_host("platform.claude.com", &authority);
        match relay {
            Some(relay) => s.with_relay(relay),
            None => s,
        }
    });
    rig.service.leaf("platform.claude.com").unwrap();
    rig.service.leaf("claude.ai").unwrap();
    rig
}

fn placer(tag: &str, port: u16) -> (Rig, Arc<Placing>) {
    let claim = crate::credentials::builtin::by_kind("anthropic").unwrap().clone();
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service(tag, port, State::default(), claude_home(), "unused", &claim, |s| {
        s.with_private_host("api.anthropic.com", &authority)
    });
    let placing = Placing::new(&rig.dir.join("cfg"));
    (rig, placing)
}

fn in_process(placer: Arc<Service>, placing: Arc<Placing>) -> placed::Relay {
    Arc::new(move |_, to| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (service, placing) = (placer.clone(), placing.clone());
        let to = match to {
            placed::To::Call(upstream) => Ok(upstream.to_string()),
            placed::To::Lfs(port) => Err(port),
        };
        thread::spawn(move || match &to {
            Ok(upstream) => service.serve_placed(&*placing, placed::To::Call(upstream), theirs),
            Err(port) => service.serve_placed(&*placing, placed::To::Lfs(*port), theirs),
        });
        Ok(ours)
    })
}

fn relayed_to(to: placed::To<'_>) -> String {
    match to {
        placed::To::Call(upstream) => upstream.to_string(),
        placed::To::Lfs(port) => format!("lfs:{port}"),
    }
}

fn recording(answer: &'static [u8], into: Relayed) -> placed::Relay {
    Arc::new(move |inst, to| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (into, placement, upstream) = (into.clone(), inst.placement.clone().unwrap(), relayed_to(to));
        thread::spawn(move || {
            let mut got = Vec::new();
            let _ = (&theirs).read_to_end(&mut got);
            into.lock().unwrap().push((placement, upstream, got));
            let _ = (&theirs).write_all(answer);
        });
        Ok(ours)
    })
}

fn served_placed(placer: &Rig, placing: &Arc<Placing>, upstream: &str, request: &[u8]) -> Answer {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (&ours).write_all(request).unwrap();
    ours.shutdown(std::net::Shutdown::Write).unwrap();
    let (service, placing, upstream) = (placer.service.clone(), placing.clone(), upstream.to_string());
    thread::spawn(move || service.serve_placed(&*placing, placed::To::Call(&upstream), theirs));
    Client { host: String::new(), reader: BufReader::new(Box::new(ours)) }.read()
}

type Relayed = Arc<Mutex<Vec<(String, String, Vec<u8>)>>>;

#[test]
fn a_placed_instances_auth_host_request_goes_to_its_placer_whole_and_never_upstream() {
    let (port, seen) = upstream_server(echo);
    let sent: Relayed = Arc::default();
    let relay = recording(b"HTTP/1.1 418 I'm a teapot\r\nContent-Length: 2\r\nConnection: close\r\n\r\nhi", sent.clone());
    let rig = placed_worker("placed-relay", port, Some(relay));
    let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    c.write(b"POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n");
    let a = c.read();
    assert_eq!((a.status, a.body.as_slice()), (418, &b"hi"[..]), "the placer's answer as it sent it");
    assert!(c.closed(), "a relayed call is its connection's last");
    {
        let sent = sent.lock().unwrap();
        let (placement, upstream, bytes) = &sent[0];
        assert_eq!((placement.as_str(), upstream.as_str()), (PLACEMENT, "platform.claude.com"));
        let want = "POST /v1/oauth/token HTTP/1.1\r\nHost: platform.claude.com\r\nContent-Type: application/json\r\n\
                    Transfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n";
        assert_eq!(String::from_utf8_lossy(bytes), want, "the body streamed, chunked again");
    }
    let mut c = rig.intercept_to("claude.ai", 443, Some("claude.ai"), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", "/oauth/authorize", "", b"").status, 418, "every request to an auth host but a pass probe");
    assert_eq!(sent.lock().unwrap().len(), 2);
    assert!(seen.lock().unwrap().is_empty(), "nothing reached an upstream from the worker");

    let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", "/v1/oauth/hello", "", b"").status, 200, "a pass probe goes from the worker");
    assert_eq!((sent.lock().unwrap().len(), seen.lock().unwrap().len()), (2, 1));
    let big = vec![b'x'; exchange::MAX_BODY as usize + 1];
    let a = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &big);
    assert_eq!(a.status, 413, "{a:?}");
    assert_eq!(a.json()["error"], "unauthorized_client", "in OAuth's shape");
    assert_eq!(sent.lock().unwrap().len(), 2, "never sent");

    let log = rig.log(4);
    let relayed: Vec<(&str, &str, u64)> = log
        .iter()
        .filter(|l| l["verdict"] == "relayed")
        .map(|l| (l["route"].as_str().unwrap(), l["kind"].as_str().unwrap(), l["status"].as_u64().unwrap()))
        .collect();
    assert_eq!(relayed, [(TOKEN_PATH, "anthropic", 418), ("/oauth/authorize", "anthropic", 418)]);
}

#[test]
fn a_placed_login_with_its_placer_down_is_a_503_with_retry_after_and_a_refused_one_says_why() {
    let (port, seen) = upstream_server(echo);
    let down: placed::Relay = Arc::new(|_, _| Err(placed::Unrelayed::Unreachable("cannot reach the member `lap`: no link".into())));
    let rig = placed_worker("placed-down", port, Some(down));
    for _ in 0..2 {
        let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
        let a = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &code_exchange("c"));
        assert_eq!((a.status, a.header("retry-after"), a.header("connection")), (503, Some("30"), Some("close")), "its body unread: {a:?}");
        let v = a.json();
        assert_eq!(v["error"], "server_error", "{v}");
        let why = v["error_description"].as_str().unwrap();
        assert!(why.contains("cannot reach the member `lap`: no link: a login goes through the member that placed this sandbox"), "{why}");
    }
    assert!(seen.lock().unwrap().is_empty());

    let refused: placed::Relay = Arc::new(|_, _| Err(placed::Unrelayed::Refused("this member placed no `P-0123456789AB`".into())));
    let rig = placed_worker("placed-refused", port, Some(refused));
    let a = exchange_call(&rig, "c");
    assert_eq!(a.status, 403, "{a:?}");
    let why = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(why.contains("the member that placed this sandbox refused the call: this member placed no `P-0123456789AB`"), "{why}");

    let rig = placed_worker("placed-unlinked", port, None);
    let a = exchange_call(&rig, "c");
    assert_eq!(a.status, 503, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("this daemon reaches no fleet member"));
}

#[test]
fn a_placed_login_is_exchanged_on_its_placer_with_its_flow_stored_there_and_refreshed_there() {
    let (port, seen) = upstream_server(renewing_endpoint);
    let (placer, placing) = placer("placed-placer", port);
    let rig = placed_worker("placed-login", port, Some(in_process(placer.service.clone(), placing.clone())));
    placer.service.logins.record(crate::broker::logins::Flow {
        instance_id: PLACEMENT.into(),
        kind: "anthropic".into(),
        challenge: oauth::pkce_challenge(SANDBOX_VERIFIER),
        verifier: HOST_VERIFIER.into(),
        client: None,
        recorded_at: std::time::Instant::now(),
    });
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert_eq!((r.instance.as_str(), r.key.instance_id.as_str(), r.key.credential.as_str()), ("box/web-2", PLACEMENT, "claude"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = exchange_call(&rig, "the-code");
    approver.join().unwrap();
    assert_eq!((a.status, a.header("connection")), (200, Some("close")), "{a:?}");
    assert!(!String::from_utf8_lossy(&a.body).contains("REAL"), "{a:?}");
    let v = a.json();
    assert_eq!(v["access_token"], CLAUDE_PHANTOM);
    let refresh = v["refresh_token"].as_str().expect("a refresh phantom").to_string();
    assert_eq!(placing.minted(), BTreeMap::from([("refresh_token".to_string(), refresh.clone())]), "minted on the placement");
    assert!(minted(&rig).is_empty(), "the worker's record isn't written by the placer's login");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let sent: Value = serde_json::from_slice(&seen[0].1).unwrap();
        assert_eq!(sent["code_verifier"], HOST_VERIFIER, "the placer's flow");
    }
    let Some(Record::OAuth(t)) = Store::in_data(&placer.dir.join("data")).get("claude").unwrap() else { panic!("stored on the placer") };
    assert_eq!(t.access_token.expose(), REAL_ACCESS);
    assert_eq!(Store::in_data(&rig.dir.join("data")).get("claude").unwrap(), None, "nothing on the worker");

    let a = refresh_call(&rig, &refresh);
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    assert_eq!((v["access_token"].as_str(), v["refresh_token"].as_str()), (Some(CLAUDE_PHANTOM), Some(refresh.as_str())), "{v}");
    assert_eq!(seen.lock().unwrap().len(), 1, "a live token: nothing reaches the token endpoint");
    let a = refresh_call(&rig, "sk-ant-oat01-dsbx_made_up");
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("invalid_grant")), "decided on the placer: {a:?}");

    let worker_log = rig.log(3);
    no_secrets_in(&serde_json::to_string(&worker_log).unwrap());
    assert!(worker_log.iter().all(|l| l["verdict"] == "relayed" && l["instance"] == "web-1"), "{worker_log:?}");
    let placer_log = placer.log(3);
    no_secrets_in(&serde_json::to_string(&placer_log).unwrap());
    for l in &placer_log {
        assert_eq!((l["instance"].as_str(), l["instance_id"].as_str(), l["incarnation"].as_str()), (Some("box/web-2"), Some(PLACEMENT), Some(PLACEMENT)), "{l}");
    }
    let verdicts: Vec<&str> = placer_log.iter().map(|l| l["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["allow", "allow", "refused"]);
}

#[test]
fn the_placer_refuses_a_pass_probe_and_decides_a_call_the_worker_wrongly_sent_again() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = placer("placer-only", port);
    let probe = b"GET /v1/oauth/hello HTTP/1.1\r\nHost: platform.claude.com\r\nConnection: close\r\n\r\n";
    let a = served_placed(&placer, &placing, "platform.claude.com", probe);
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("a pass probe of a claim's auth host goes from the placed instance's worker"));
    let foreign = b"GET /oauth/authorize HTTP/1.1\r\nHost: claude.ai\r\nConnection: close\r\n\r\n";
    let a = served_placed(&placer, &placing, "platform.claude.com", foreign);
    assert_eq!(a.status, 403, "its own `Host` guard: {a:?}");
    assert!(seen.lock().unwrap().is_empty());
    let bare = b"GET /v1/models HTTP/1.1\r\nHost: api.anthropic.com\r\nConnection: close\r\n\r\n";
    let a = served_placed(&placer, &placing, "api.anthropic.com", bare);
    assert_eq!(a.status, 200, "no phantom: uninjected, as decided there: {a:?}");
    assert!(!seen.lock().unwrap()[0].0.contains("Authorization"));
    let log = placer.log(3);
    assert!(log.iter().all(|l| l["instance"] == "box/web-2"), "{log:?}");
    assert_eq!(log[2]["verdict"], "uninjected");

    let local = crate::broker::policy::tests::instance("local", Vec::new());
    State::update_at(&placer.dir.join("data/state.toml"), |s| {
        s.instances.insert("box/web-2".into(), local);
        Ok(())
    })
    .unwrap();
    let state = placer.service.load(At::Placed(&*placing)).unwrap();
    assert_eq!(state.instances["box/web-2"].instance_id, "local-id", "a placement never replaces a local instance's record");
}

const PLACER_ANSWER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nplacer";

fn github_worker(tag: &str, port: u16, state: instance::ClaimState, relay: Option<placed::Relay>) -> Rig {
    github_worker_with(tag, port, state, relay, |s| s)
}

fn github_worker_with(
    tag: &str,
    port: u16,
    state: instance::ClaimState,
    relay: Option<placed::Relay>,
    extra: impl FnOnce(Service) -> Service,
) -> Rig {
    let claim = crate::credentials::home::tests::github();
    let mut s = intercept_state(claim.clone());
    let inst = s.instances.get_mut("web-1").unwrap();
    inst.placement = Some(PLACEMENT.into());
    inst.github_repos = vec!["o/r".into()];
    for c in inst.claims.iter_mut() {
        c.state = Some(state);
        if c.kind == "github" {
            c.listeners.clear();
        }
    }
    let authority = format!("localhost:{port}");
    Rig::with_service(tag, port, s, intercept_home(&claim), "github-work", &claim, |s| {
        let s = extra(s.with_private_host("github.com", &authority));
        match relay {
            Some(relay) => s.with_relay(relay),
            None => s,
        }
    })
}

fn github_placer(tag: &str, port: u16) -> (Rig, Arc<Placing>) {
    let claim = crate::credentials::home::tests::github();
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service(tag, port, State::default(), intercept_home(&claim), "github-work", &claim, |s| {
        s.with_private_host("github.com", &authority).with_private_host("api.github.com", &authority).with_notify(|_, _| {})
    });
    let placing = Placing::of(&rig.dir.join("cfg"), &claim, GH);
    placing.records.lock().unwrap()[0].1.github_repos = vec!["o/r".into()];
    (rig, placing)
}

fn fetch(repo: &str, service: &str) -> String {
    format!("GET /{repo}.git/info/refs?service={service} HTTP/1.1\r\nHost: github.com\r\n{}Connection: close\r\n\r\n", git_headers())
}

const FETCH_O_R: &str = "/o/r.git/info/refs?service=git-upload-pack";

#[test]
fn a_granted_placed_claims_phantom_goes_over_cred_and_its_bare_calls_go_from_the_worker() {
    let (port, seen) = upstream_server(echo);
    let sent: Relayed = Arc::default();
    let rig = github_worker("placed-granted", port, instance::ClaimState::Granted, Some(recording(PLACER_ANSWER, sent.clone())));
    let mut c = git_client(&rig);
    let a = c.call("GET", FETCH_O_R, &git_headers(), b"");
    assert_eq!((a.status, a.body.as_slice()), (200, &b"placer"[..]), "{a:?}");
    assert!(c.closed(), "a relayed call is its connection's last");
    {
        let sent = sent.lock().unwrap();
        let (placement, upstream, bytes) = &sent[0];
        assert_eq!((placement.as_str(), upstream.as_str()), (PLACEMENT, "github.com"));
        let text = String::from_utf8_lossy(bytes);
        assert!(text.starts_with(&format!("GET {FETCH_O_R} HTTP/1.1\r\nHost: github.com\r\n")), "{text}");
        assert!(text.contains(&git_basic(GH)) && text.ends_with("Connection: close\r\n\r\n"), "the phantom as the tool sent it: {text}");
    }
    assert!(tool_calls(&seen).is_empty(), "the worker never calls upstream with the phantom, nor with its own credential");

    let mut c = git_client(&rig);
    let a = c.call("GET", "/x/y.git/info/refs?service=git-upload-pack", "Git-Protocol: version=2\r\n", b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(c.call("GET", "/o/r.git/info/refs?service=git-upload-pack", "", b"").status, 200, "kept alive");
    let calls = tool_calls(&seen);
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|(h, _)| !h.to_ascii_lowercase().contains("authorization")), "{calls:?}");

    let a = git_client(&rig).call("GET", FETCH_O_R, &git_basic(FOREIGN), b"");
    assert_eq!(a.status, 403, "another instance's phantom is a leak, as locally: {a:?}");
    assert_eq!((sent.lock().unwrap().len(), tool_calls(&seen).len()), (1, 2));

    let log = rig.log(4);
    let verdicts: Vec<&str> = log.iter().map(|l| l["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["relayed", "uninjected", "uninjected", "leak"]);
    assert_eq!((log[0]["kind"].as_str(), log[0]["phantom"].as_str(), log[0]["status"].as_u64()), (Some("github"), Some("own"), Some(200)));
    assert!(log[0]["credential"].is_null(), "named on the placer, not here: {}", log[0]);
}

#[test]
fn a_none_placed_claims_phantom_is_refused_on_the_worker_whatever_its_home_holds() {
    let (port, seen) = upstream_server(echo);
    let sent: Relayed = Arc::default();
    let rig = github_worker("placed-none", port, instance::ClaimState::None, Some(recording(PLACER_ANSWER, sent.clone())));
    let a = git_client(&rig).call("GET", FETCH_O_R, &git_headers(), b"");
    assert_eq!(a.status, 403, "{a:?}");
    let text = String::from_utf8(a.body).unwrap();
    assert!(
        text.contains("no `github` credential is granted to this sandbox on the member that placed it (devsandbox login github on the member that placed this sandbox)"),
        "{text}"
    );
    let a = git_client(&rig).call("GET", "/x/y.git/info/refs?service=git-upload-pack", "", b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert!(sent.lock().unwrap().is_empty(), "nothing over CRED");
    assert_eq!(tool_calls(&seen).len(), 1);
    assert_eq!(rig.log(2)[0]["verdict"], "refused");
}

#[test]
fn with_its_placer_down_only_a_call_over_cred_is_a_503() {
    let (port, seen) = upstream_server(echo);
    let down: placed::Relay = Arc::new(|_, _| Err(placed::Unrelayed::Unreachable("cannot reach the member `lap`: no link".into())));
    let rig = github_worker("placed-cred-down", port, instance::ClaimState::Granted, Some(down));
    let mut c = git_client(&rig);
    let a = c.call("GET", FETCH_O_R, &git_headers(), b"");
    assert_eq!((a.status, a.header("retry-after")), (503, Some("30")), "{a:?}");
    let text = String::from_utf8(a.body).unwrap();
    assert!(text.contains("cannot reach the member `lap`: no link: a credentialed call goes through the member that placed this sandbox"), "{text}");
    for _ in 0..2 {
        assert_eq!(c.call("GET", "/x/y.git/info/refs?service=git-upload-pack", "", b"").status, 200, "the worker's own calls go on");
    }
    assert_eq!(tool_calls(&seen).len(), 2);
}

#[test]
fn the_placer_injects_masks_fences_and_logs_a_placed_call_as_the_placements() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-calls", port);
    let a = served_placed(&placer, &placing, "github.com", fetch("o/r", "git-upload-pack").as_bytes());
    assert_eq!(a.status, 200, "{a:?}");
    let real = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", TOKEN.as_bytes())).unwrap();
    let answered = format!("{}{}", a.head, String::from_utf8_lossy(&a.body));
    assert!(!answered.contains(&real) && !answered.contains(TOKEN), "masked: {answered}");
    assert!(tool_calls(&seen)[0].0.contains(&format!("\r\nAuthorization: Basic {real}\r\n")), "injected on the placer");

    let a = served_placed(&placer, &placing, "github.com", fetch("x/y", "git-upload-pack").as_bytes());
    assert_eq!((a.status, a.header("devsandbox-fence")), (200, Some("outside")), "the placement's fence: {a:?}");
    assert!(!tool_calls(&seen)[1].0.to_ascii_lowercase().contains("authorization"));
    let a = served_placed(&placer, &placing, "github.com", fetch("x/y", "git-receive-pack").as_bytes());
    assert_eq!(a.status, 403, "{a:?}");
    let text = String::from_utf8_lossy(&a.body);
    assert!(text.contains("`x/y` is outside the instance's repo fence"), "{text}");
    assert!(
        text.contains("(add `x/y` to `access.github.repos` in the sandbox's config on the member that placed this sandbox)"),
        "the command is the placer's: {text}"
    );

    assert_eq!(tool_calls(&seen).len(), 2);

    let log = placer.log(3);
    for l in &log {
        assert_eq!((l["instance"].as_str(), l["instance_id"].as_str()), (Some("box/web-2"), Some(PLACEMENT)), "{l}");
    }
    let verdicts: Vec<&str> = log.iter().map(|l| l["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["allow", "outside", "refused"]);
    assert_eq!(log[0]["credential"], "github-work");
}

#[test]
fn a_placed_calls_ask_is_raised_on_the_placer_keyed_by_the_placement() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-ask", port);
    placer.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.github]\nask = [\"repo.read\"]\n");
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert_eq!((r.instance.as_str(), r.key.instance_id.as_str(), r.key.repo.as_deref()), ("box/web-2", PLACEMENT, Some("o/r")));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = served_placed(&placer, &placing, "github.com", fetch("o/r", "git-upload-pack").as_bytes());
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(tool_calls(&seen).len(), 1);
    let log = placer.log(1);
    assert_eq!((log[0]["instance_id"].as_str(), log[0]["decided"].as_str()), (Some(PLACEMENT), Some("once")), "{}", log[0]);
}

#[test]
fn a_placed_instance_answer_is_kept_under_the_placement_and_holds_for_its_next_call() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-kept", port);
    placer.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.github]\nask = [\"repo.read\"]\n");
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Instance, None).unwrap();
    });
    let fetch_o_r = fetch("o/r", "git-upload-pack");
    assert_eq!(served_placed(&placer, &placing, "github.com", fetch_o_r.as_bytes()).status, 200);
    approver.join().unwrap();
    let data = placer.dir.join("data");
    let kept = answers::load(&answers::path(&data)).unwrap().answers;
    let [kept] = &kept[..] else { panic!("{kept:?}") };
    assert_eq!((kept.instance_id.as_str(), kept.instance.as_str(), kept.answer), (PLACEMENT, "box/web-2", answers::Kind::Instance));
    let a = served_placed(&placer, &placing, "github.com", fetch_o_r.as_bytes());
    assert_eq!(a.status, 200, "the kept answer, no ask: {a:?}");
    assert!(placer.service.asks().pending().is_empty());
    assert_eq!(tool_calls(&seen).len(), 2);

    answers::forget_instance(&data, PLACEMENT).unwrap();
    assert!(answers::load(&answers::path(&data)).unwrap().answers.is_empty());
    let service = placer.service.clone();
    let drainer = thread::spawn(move || {
        let id = first_pending(service.asks()).id;
        service.asks().drain();
        id
    });
    let a = served_placed(&placer, &placing, "github.com", fetch_o_r.as_bytes());
    let id = drainer.join().unwrap();
    assert_eq!(a.status, 403, "asked again once forgotten, released pending: {a:?}");
    let text = String::from_utf8_lossy(&a.body).to_string();
    assert!(
        text.contains(&format!("(devsbd access wait {id}, then retry; on the member that placed this sandbox: devsandbox access approve {id})")),
        "the pending `do` waits in the container, approves on the placer: {text}"
    );
}

fn lfs_placer(tag: &str, api: u16, storage: u16) -> (Rig, Arc<Placing>) {
    let claim = crate::credentials::home::tests::github();
    let (authority, storage) = (format!("localhost:{api}"), format!("localhost:{storage}"));
    let rig = Rig::with_service(tag, api, State::default(), intercept_home(&claim), "github-work", &claim, |s| {
        s.with_private_host("github.com", &authority)
            .with_private_host("api.github.com", &authority)
            .with_private_host("storage.test", &storage)
            .with_notify(|_, _| {})
    });
    let placing = Placing::of(&rig.dir.join("cfg"), &claim, GH);
    {
        let mut records = placing.records.lock().unwrap();
        records[0].1.github_repos = vec!["o/r".into()];
        with_lfs(&mut records[0].1);
    }
    (rig, placing)
}

fn lfs_worker(tag: &str, port: u16, relay: placed::Relay) -> Rig {
    let rig = github_worker(tag, port, instance::ClaimState::Granted, Some(relay));
    State::update_at(&rig.dir.join("data/state.toml"), |s| {
        s.instances.values_mut().for_each(with_lfs);
        Ok(())
    })
    .unwrap();
    rig
}

fn big() -> Vec<u8> {
    (0..4 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect()
}

fn big_storage(head: &str, body: &[u8]) -> Vec<u8> {
    if !head.starts_with("GET ") {
        return storage_echo(head, body);
    }
    let mut out = format!("HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n\r\n", big().len()).into_bytes();
    out.extend(big());
    out
}

fn placement_owner() -> lfs::Owner {
    lfs::Owner { instance: "box/web-2".into(), instance_id: PLACEMENT.into(), incarnation: Some(PLACEMENT.into()) }
}

#[test]
fn a_placed_lfs_batch_is_rewritten_on_the_placer_and_its_transfers_go_there_through_the_workers_listener() {
    let (api, api_seen) = upstream_server(lfs_api);
    let (storage, storage_seen) = upstream_server(big_storage);
    let (placer, placing) = lfs_placer("placer-lfs", api, storage);
    let rig = lfs_worker("worker-lfs", api, in_process(placer.service.clone(), placing.clone()));

    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), DOWNLOAD);
    assert_eq!(a.status, 200, "{a:?}");
    hides_storage(&String::from_utf8_lossy(&a.body));
    let download = handle_path(&a.json()["objects"][0]["actions"]["download"]);
    let real = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", TOKEN.as_bytes())).unwrap();
    assert!(api_seen.lock().unwrap()[0].0.contains(&format!("\r\nAuthorization: Basic {real}\r\n")), "injected on the placer");
    {
        let store = placer.service.lfs.lock().unwrap();
        let found = store.get(download.trim_start_matches('/'), &placement_owner(), Instance::now());
        assert!(matches!(found, lfs::Lookup::Found(_)), "owned by the placement");
    }
    assert_eq!(rig.service.lfs.lock().unwrap().len(), 0, "no handle on the worker");

    let got = rig.lfs_listener(caller()).call("GET", &download, &git_basic(GH), b"");
    assert_eq!(got.status, 200, "{}", got.head);
    assert!(got.body == big(), "a {} byte object", got.body.len());
    hides_storage(&got.head);
    {
        let seen = storage_seen.lock().unwrap();
        let head = &seen[0].0;
        assert!(head.starts_with(&format!("GET /obj/a?{SIG} HTTP/1.1\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nAuthorization: {STORAGE_AUTH}\r\n")) && !head.contains(GH), "the stored header, from the placer: {head}");
    }

    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), UPLOAD);
    assert_eq!(a.status, 200, "{a:?}");
    let upload = handle_path(&a.json()["objects"][0]["actions"]["upload"]);
    let got = rig.lfs_listener(caller()).call("PUT", &upload, "", &big());
    assert_eq!(got.status, 200, "{got:?}");
    assert!(String::from_utf8_lossy(&got.body).ends_with(&format!(": {} bytes", big().len())), "{got:?}");
    assert!(storage_seen.lock().unwrap().iter().any(|(h, b)| h.starts_with("PUT /up/a ") && *b == big()), "streamed whole");

    let worker_log = rig.log(4);
    let lfs: Vec<(&str, &str, u64)> = worker_log
        .iter()
        .filter(|l| l["route"] == "lfs")
        .map(|l| (l["method"].as_str().unwrap(), l["verdict"].as_str().unwrap(), l["status"].as_u64().unwrap()))
        .collect();
    assert_eq!(lfs, [("GET", "relayed", 200), ("PUT", "relayed", 200)]);
    let placer_log = placer.log(4);
    hides_storage(&serde_json::to_string(&placer_log).unwrap());
    for route in ["lfs download", "lfs upload"] {
        let l = placer_log.iter().find(|l| l["route"] == route).unwrap_or_else(|| panic!("{route}: {placer_log:?}"));
        assert_eq!((l["instance"].as_str(), l["instance_id"].as_str(), l["credential"].as_str()), (Some("box/web-2"), Some(PLACEMENT), Some("github-work")));
    }
}

#[test]
fn a_placed_lfs_handle_is_refused_to_another_placement_and_unknown_to_the_worker() {
    let (api, _) = upstream_server(lfs_api);
    let (storage, storage_seen) = upstream_server(storage_echo);
    let (placer, placing) = lfs_placer("placer-lfs-foreign", api, storage);
    let rig = lfs_worker("worker-lfs-foreign", api, in_process(placer.service.clone(), placing.clone()));
    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), DOWNLOAD);
    let download = handle_path(&a.json()["objects"][0]["actions"]["download"]);

    let mut inst = placing.records.lock().unwrap()[0].1.clone();
    inst.instance_id = "P-0000000000ZZ".into();
    inst.incarnation = Some("P-0000000000ZZ".into());
    let other = Arc::new(Placing {
        caller: Caller { instance: "box/web-3".into(), instance_id: "P-0000000000ZZ".into() },
        records: Mutex::new(vec![("box/web-3".into(), inst)]),
    });
    let get = format!("GET {download} HTTP/1.1\r\nHost: 127.0.0.1:{LFS_PORT}\r\nConnection: close\r\n\r\n");
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (&ours).write_all(get.as_bytes()).unwrap();
    let service = placer.service.clone();
    thread::spawn(move || service.serve_placed(&*other, placed::To::Lfs(LFS_PORT), theirs));
    let a = Client { host: String::new(), reader: BufReader::new(Box::new(ours)) }.read();
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("leak")), "another placement's handle: {a:?}");

    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (&ours).write_all(get.replace(&format!(":{LFS_PORT}"), ":1").as_bytes()).unwrap();
    let (service, own) = (placer.service.clone(), placing.clone());
    thread::spawn(move || service.serve_placed(&*own, placed::To::Lfs(1), theirs));
    let a = Client { host: String::new(), reader: BufReader::new(Box::new(ours)) }.read();
    assert_eq!(a.status, 403, "not the placement's listener: {a:?}");
    assert!(storage_seen.lock().unwrap().is_empty());

    let local = Rig::lfs("lfs-local-of-placed", api, storage);
    let a = local.lfs_listener(caller()).call("GET", &download, "", b"");
    assert_eq!(a.status, 404, "a worker's own store never holds it: {a:?}");
}

fn served_on<P: placed::Placement + 'static>(placer: &Rig, placement: Arc<P>, to: placed::To<'static>, request: &[u8]) -> Answer {
    let (ours, theirs) = UnixStream::pair().unwrap();
    ours.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    (&ours).write_all(request).unwrap();
    let service = placer.service.clone();
    thread::spawn(move || service.serve_placed(&*placement, to, theirs));
    Client { host: String::new(), reader: BufReader::new(Box::new(ours)) }.read()
}

fn real_placement(placer: &Rig, lfs: Option<u16>) -> Arc<crate::serve::fleet::cred_call::Placed> {
    use crate::serve::fleet::placements::{self, Entry, PlacedClaim};
    let claim = crate::credentials::home::tests::github();
    let held = PlacedClaim {
        kind: "github".into(),
        features: vec!["./github".into()],
        builtin: false,
        native: false,
        version: claim.version(),
        claim: claim.canonical(),
        phantom: GH.into(),
        minted: BTreeMap::new(),
        agent_clients: Vec::new(),
    };
    let entry = Entry {
        id: PLACEMENT.into(),
        machine: "box".into(),
        instance: "web-2".into(),
        sandbox: "web".into(),
        root: placer.dir.join("cfg"),
        profile: Some("work".into()),
        moved: None,
        remotes: Default::default(),
        github: vec!["o/r".into()],
        claims: vec![held],
        lfs,
        sent: None,
    };
    let path = placer.dir.join("data/placements.json");
    placements::update(&path, |all| placements::record(all, entry.clone())).unwrap();
    Arc::new(crate::serve::fleet::cred_call::Placed::new(&path, &entry))
}

fn batch_request(body: &[u8]) -> Vec<u8> {
    let head = format!("POST {BATCH} HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n", lfs_headers(), body.len());
    [head.as_bytes(), body].concat()
}

fn lfs_get(handle: &str, port: u16) -> Vec<u8> {
    format!("GET {handle} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").into_bytes()
}

#[test]
fn a_batch_on_a_real_placement_record_goes_behind_its_lfs_listener_or_is_refused_without_one() {
    let (api, api_seen) = upstream_server(lfs_api);
    let (storage, storage_seen) = upstream_server(storage_echo);
    let (placer, _) = lfs_placer("placer-lfs-record", api, storage);
    let placed = real_placement(&placer, Some(LFS_PORT));
    let a = served_on(&placer, placed.clone(), placed::To::Call("github.com"), &batch_request(DOWNLOAD));
    assert_eq!(a.status, 200, "{a:?}");
    hides_storage(&String::from_utf8_lossy(&a.body));
    let download = handle_path(&a.json()["objects"][0]["actions"]["download"]);
    let got = served_on(&placer, placed, placed::To::Lfs(LFS_PORT), &lfs_get(&download, LFS_PORT));
    assert_eq!(got.status, 200, "the owner the batch stored is the one the transfer looks up: {got:?}");
    assert!(storage_seen.lock().unwrap()[0].0.contains(&format!("\r\nAuthorization: {STORAGE_AUTH}\r\n")));

    let unlistened = real_placement(&placer, None);
    let a = served_on(&placer, unlistened, placed::To::Call("github.com"), &batch_request(DOWNLOAD));
    assert_eq!(a.status, 403, "{a:?}");
    let why = String::from_utf8_lossy(&a.body).to_string();
    assert!(
        why.contains("an LFS batch through the `github` claim needs the sandbox's LFS listener to keep its actions' credentials, and its worker sent none for this placed sandbox"),
        "{why}"
    );
    assert_eq!(api_seen.lock().unwrap().len(), 1, "refused before it goes upstream");
}

#[test]
fn a_local_instances_lfs_handle_presented_through_a_placement_is_a_leak() {
    let (api, _) = upstream_server(lfs_api);
    let (storage, storage_seen) = upstream_server(storage_echo);
    let rig = Rig::lfs("lfs-local-via-placement", api, storage);
    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), DOWNLOAD);
    let download = handle_path(&a.json()["objects"][0]["actions"]["download"]);
    let claim = crate::credentials::home::tests::github();
    let placing = Placing::of(&rig.dir.join("cfg"), &claim, GH);
    with_lfs(&mut placing.records.lock().unwrap()[0].1);
    let a = served_on(&rig, placing, placed::To::Lfs(LFS_PORT), &lfs_get(&download, LFS_PORT));
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("leak")), "{a:?}");
    assert!(storage_seen.lock().unwrap().is_empty());
}

#[test]
fn a_placed_lfs_body_that_stalls_past_its_per_read_wait_is_a_408() {
    let sent: Relayed = Arc::default();
    let relay = recording(PLACER_ANSWER, sent.clone());
    let rig = github_worker_with("worker-lfs-stall", 1, instance::ClaimState::Granted, Some(relay), |s| {
        s.with_lfs_body(Duration::from_secs(60), Duration::from_secs(1))
    });
    State::update_at(&rig.dir.join("data/state.toml"), |s| {
        s.instances.values_mut().for_each(with_lfs);
        Ok(())
    })
    .unwrap();
    let mut c = rig.lfs_listener(caller());
    c.send("PUT", "/0123456789abcdefABCDEF0123456789", "Content-Length: 10\r\n", b"");
    c.write(b"ab");
    let started = std::time::Instant::now();
    let a = c.read();
    assert!(started.elapsed() < Duration::from_secs(10), "the per-read wait, not the whole deadline");
    assert_eq!(a.status, 408, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("the request's body stalled for 1 s"), "{a:?}");
}

#[test]
fn a_placed_lfs_transfer_with_its_placer_down_is_a_503_with_retry_after() {
    let down: placed::Relay = Arc::new(|_, to| {
        assert_eq!(to, placed::To::Lfs(LFS_PORT));
        Err(placed::Unrelayed::Unreachable("cannot reach the member `lap`: no link".into()))
    });
    let rig = lfs_worker("worker-lfs-down", 1, down);
    let a = rig.lfs_listener(caller()).call("GET", "/0123456789abcdefABCDEF0123456789", "", b"");
    assert_eq!((a.status, a.header("retry-after")), (503, Some("30")), "{a:?}");
    let why = a.json()["message"].as_str().unwrap().to_string();
    assert!(why.contains("cannot reach the member `lap`: no link: an LFS transfer goes through the member that placed this sandbox"), "{why}");
    let mut wrong = rig.lfs_listener(caller());
    wrong.host = "127.0.0.1:1".into();
    assert_eq!(wrong.call("GET", "/x", "", b"").status, 403, "the worker's guards first");
}

#[test]
fn a_placed_push_streams_its_body_through_the_placer_in_either_framing_and_after_its_100_continue() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-push", port);
    let rig = github_worker("worker-push", port, instance::ClaimState::Granted, Some(in_process(placer.service.clone(), placing)));
    let pack = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], &big());
    let path = "/o/r.git/git-receive-pack";
    let fields = format!("{}Content-Type: application/x-git-receive-pack-request\r\n", git_basic(GH));

    assert_eq!(git_client(&rig).call("POST", path, &fields, &pack).status, 200);

    let mut c = git_client(&rig);
    c.write(format!("POST {path} HTTP/1.1\r\nHost: github.com\r\n{fields}Transfer-Encoding: chunked\r\n\r\n").as_bytes());
    for part in pack.chunks(300_000) {
        c.write(format!("{:x}\r\n", part.len()).as_bytes());
        c.write(part);
        c.write(b"\r\n");
    }
    c.write(b"0\r\n\r\n");
    assert_eq!(c.read().status, 200);

    let mut c = git_client(&rig);
    let expecting = |repo: &str| {
        format!("POST /{repo}.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\n{fields}Content-Length: {}\r\nExpect: 100-continue\r\n\r\n", pack.len())
    };
    c.write(expecting("o/r").as_bytes());
    assert_eq!(c.read().status, 100, "the placer's, once it let the call through");
    c.write(&pack);
    assert_eq!(c.read().status, 200);

    let real = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", TOKEN.as_bytes())).unwrap();
    let calls = tool_calls(&seen);
    assert_eq!(calls.len(), 3);
    for (head, body) in &calls {
        assert!(head.contains(&format!("\r\nAuthorization: Basic {real}\r\n")), "{head}");
        assert!(body == &pack, "{} bytes of {}", body.len(), pack.len());
    }

    let mut c = git_client(&rig);
    c.write(expecting("x/y").as_bytes());
    assert_eq!(c.read().status, 100, "the placer reads a push's command list before policy");
    c.write(&pack);
    let a = c.read();
    assert_eq!(a.status, 200, "refused in report-status, the pack drained: {a:?}");
    assert!(reported(&a).contains("ng refs/heads/main `x/y` is outside the instance's repo fence"), "{}", reported(&a));
    assert!(c.closed());
    assert_eq!(tool_calls(&seen).len(), 3);
    let worker_log = rig.log(4);
    assert!(worker_log.iter().all(|l| l["verdict"] == "relayed"), "{worker_log:?}");
    assert_eq!(worker_log[3]["status"], 200);
}

#[test]
fn a_new_brokered_login_is_named_on_the_home_or_denied_with_nothing_stored() {
    let (port, _) = upstream_server(token_endpoint);
    let (rig, _) = login_rig("login-new", port, Home::new());
    let data = rig.dir.join("data");
    opened_flow(&rig);
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert_eq!((r.key.credential.as_str(), r.login.as_ref().map(|l| l.new)), ("anthropic", Some(true)));
        service.asks().decide(&r.id, asks::Answer::Once, Some("claude-work")).unwrap();
    });
    assert_eq!(exchange_call(&rig, "the-code").status, 200);
    approver.join().unwrap();
    let home = home::load(&home::path(&data)).unwrap();
    assert_eq!(home.keys().collect::<Vec<_>>(), ["claude-work"]);
    assert_eq!(home["claude-work"].profiles, Some(vec!["work".to_string()]));
    assert!(Store::in_data(&data).token_now("claude-work").unwrap().is_some());

    opened_flow(&rig);
    let service = rig.service.clone();
    let denier = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Deny, None).unwrap();
        r.id
    });
    let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &code_exchange("the-code"));
    let id = denier.join().unwrap();
    assert_eq!(a.status, 400, "{a:?}");
    let v = a.json();
    assert_eq!(v["error"], "access_denied", "{v}");
    assert_eq!(v["error_description"], format!("devsandbox: denied on the home (request {id})"));
    assert_eq!(v["devsandbox"]["request"].as_str(), Some(id.as_str()));
    assert!(!a.head.contains("Connection: close"), "the body was read: the connection stays");
    let next = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &code_exchange("the-code"));
    assert!(next.json()["error_description"].as_str().unwrap().contains("wasn't opened through devsandbox"), "its next request is served");
    assert_eq!(home::load(&home::path(&data)).unwrap().len(), 1, "a denied login stores nothing");
    let log = rig.log(3);
    no_secrets_in(&serde_json::to_string(&log).unwrap());
    assert_eq!((log[1]["verdict"].as_str(), log[1]["decided"].as_str()), (Some("denied"), Some("deny")));
}

#[test]
fn an_exchange_with_no_recorded_flow_is_refused_and_never_forwarded() {
    let (port, seen) = upstream_server(token_endpoint);
    let (rig, shown) = login_rig("login-no-flow", port, Home::new());
    let a = exchange_call(&rig, "the-code");
    assert_eq!(a.status, 400, "{a:?}");
    let v = a.json();
    assert_eq!(v["error"], "unauthorized_client");
    let d = v["error_description"].as_str().unwrap();
    assert!(d.contains("this login wasn't opened through devsandbox") && d.contains("devsandbox login anthropic"), "{d}");
    {
        let shown = shown.lock().unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].0, "credentials");
        let body = &shown[0].1;
        assert!(body.starts_with("web-1: this login wasn't opened through devsandbox's opener"), "{body}");
        assert!(body.contains("a sandbox `BROWSER` that bypasses it") && body.contains("expired (10 minutes)"), "{body}");
        assert!(body.contains("devsandbox login anthropic") && !body.contains("code_verifier"), "{body}");
    }
    let mut c = rig.intercept_to("platform.claude.com", 443, Some("platform.claude.com"), &[b"http/1.1"]).unwrap();
    let again = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", &code_exchange("the-code"));
    assert_eq!(again.status, 400, "{again:?}");
    assert_eq!(shown.lock().unwrap().len(), 1, "coalesced per instance");
    let refresh = br#"{"grant_type":"refresh_token","refresh_token":"sk-ant-ort01-x","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e"}"#;
    let a = c.call("POST", TOKEN_PATH, "Content-Type: application/json\r\n", refresh);
    assert_eq!(a.json()["error"], "invalid_grant", "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("isn't this instance's `anthropic` refresh phantom"), "{a:?}");
    let a = c.call("POST", TOKEN_PATH, "Content-Type: text/plain\r\n", &code_exchange("the-code"));
    assert!(a.json()["error_description"].as_str().unwrap().contains("isn't `application/json`"), "{a:?}");
    assert!(seen.lock().unwrap().is_empty(), "the token endpoint is never called");
    assert!(rig.service.asks().pending().is_empty());
    assert_eq!(shown.lock().unwrap().len(), 1, "a malformed exchange raises no notice");
    let log = rig.log(4);
    assert!(log.iter().all(|l| l["verdict"] == "refused" && l["scope"] == "login"), "{log:?}");
}

#[test]
fn a_providers_invalid_grant_is_explained_and_noticed() {
    let (port, seen) = upstream_server(token_endpoint);
    let (rig, shown) = login_rig("login-invalid-grant", port, Home::new());
    opened_flow(&rig);
    let a = exchange_call(&rig, "expired");
    assert_eq!(a.status, 400, "{a:?}");
    let v = a.json();
    assert_eq!(v["error"], "invalid_grant");
    let d = v["error_description"].as_str().unwrap();
    assert!(d.contains("a link copied by hand can't be brokered") && d.contains("devsandbox login anthropic"), "{d}");
    assert!(!String::from_utf8_lossy(&a.body).contains("Invalid 'code'"), "the provider's body isn't passed on");
    assert_eq!(seen.lock().unwrap().len(), 1);
    assert!(rig.service.asks().pending().is_empty(), "no login request without tokens");
    let shown = shown.lock().unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].0, "credentials");
    assert!(shown[0].1.starts_with("web-1: the provider refused the login's code"), "{:?}", shown[0]);
    let log = rig.log(1);
    no_secrets_in(&serde_json::to_string(&log).unwrap());
    assert_eq!((log[0]["verdict"].as_str(), log[0]["status"].as_u64()), (Some("refused"), Some(400)));
    assert!(log[0]["reason"].as_str().unwrap().contains("a link copied by hand can't be brokered"), "{}", log[0]);
}

#[test]
fn an_invalid_grant_notice_doesnt_swallow_a_no_flow_one_and_the_instance_is_escaped() {
    let (port, _) = upstream_server(token_endpoint);
    let (rig, shown) = login_rig("login-notices", port, Home::new());
    opened_flow(&rig);
    assert_eq!(exchange_call(&rig, "expired").json()["error"], "invalid_grant");
    assert_eq!(exchange_call(&rig, "expired").json()["error"], "unauthorized_client", "its flow was taken");
    {
        let shown = shown.lock().unwrap();
        let bodies: Vec<&str> = shown.iter().map(|(_, b)| b.as_str()).collect();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert!(bodies[0].starts_with("web-1: the provider refused the login's code"), "{bodies:?}");
        assert!(bodies[1].starts_with("web-1: this login wasn't opened through devsandbox's opener"), "{bodies:?}");
    }
    let caller = Caller { instance: "web\u{1b}[2J-2".into(), instance_id: "web-2-id".into() };
    rig.service.notice_login(&caller, exchange::NO_FLOW, "why");
    assert_eq!(shown.lock().unwrap().last().unwrap().1, "web\\u{1b}[2J-2: why");
}

const CODEX_PHANTOM: &str = "dsbx_chatgpt_own";
const CODEX_FOREIGN: &str = "dsbx_chatgpt_foreign";
const CODEX_CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const DEVICE_CALLBACK: &str = "https://auth.openai.com/deviceauth/callback";
const USERCODE_PATH: &str = "/api/accounts/deviceauth/usercode";
const POLL_PATH: &str = "/api/accounts/deviceauth/token";
const USER_CODE: &str = "ABCD-1234";
const REAL_HANDLE: &str = "REALdeviceauthid-0123";
const REAL_CODE: &str = "REALauthorizationcode";
const REAL_SERVER_VERIFIER: &str = "REALserververifier-0123456789";
const REAL_CHALLENGE: &str = "REALserverchallenge";
const REAL_CODEX_REFRESH: &str = "REALcodexrefresh";
const DEAD_CODEX_REFRESH: &str = "REALcodexdead";

fn codex_auth() -> Value {
    serde_json::json!({ "chatgpt_account_id": "acct-1", "chatgpt_plan_type": "plus", "chatgpt_user_id": "user-1" })
}

fn codex_access() -> String {
    codex_access_until(Instance::now() + 3600)
}

fn codex_access_until(exp: u64) -> String {
    let claims = serde_json::json!({ "https://api.openai.com/auth": codex_auth(), "exp": exp });
    crate::credentials::jwt::tests::token(claims, "REALaccesssignature")
}

fn codex_id() -> String {
    let claims = serde_json::json!({ "email": "me@example.com", "https://api.openai.com/auth": codex_auth(), "exp": Instance::now() + 3600 });
    crate::credentials::jwt::tests::token(claims, "REALidsignature")
}

fn renewed_codex_access(n: usize) -> String {
    let auth = serde_json::json!({ "chatgpt_account_id": "acct-1", "chatgpt_plan_type": "pro", "chatgpt_user_id": "user-1" });
    let claims = serde_json::json!({ "https://api.openai.com/auth": auth, "exp": Instance::now() + 7200 });
    crate::credentials::jwt::tests::token(claims, &format!("REALrenewedaccess{n}"))
}

fn renewed_codex_id() -> String {
    let claims = serde_json::json!({ "email": "new@example.com", "https://api.openai.com/auth": codex_auth(), "iat": 1000, "exp": 1600 });
    crate::credentials::jwt::tests::token(claims, "REALrenewedid")
}

fn rotated_codex_refresh(n: usize) -> String {
    format!("REALcodexrotated{n}")
}

fn real_codex_values() -> Vec<String> {
    let mut real: Vec<String> =
        [REAL_HANDLE, REAL_CODE, REAL_SERVER_VERIFIER, REAL_CHALLENGE, REAL_CODEX_REFRESH, DEAD_CODEX_REFRESH].into_iter().map(String::from).collect();
    real.extend([codex_access(), codex_id(), "REALaccesssignature".into(), "REALidsignature".into()]);
    real.extend([renewed_codex_id(), "REALrenewedid".into()]);
    for n in 1..=2 {
        real.extend([renewed_codex_access(n), format!("REALrenewedaccess{n}"), rotated_codex_refresh(n)]);
    }
    real
}

fn openai(pending_polls: usize) -> impl Fn(&str, &[u8]) -> Vec<u8> + Send + Sync + 'static {
    let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    move |head: &str, body: &[u8]| {
        let path = head.split(' ').nth(1).unwrap_or_default();
        match path {
            USERCODE_PATH => json(200, &format!(r#"{{"device_auth_id":"{REAL_HANDLE}","user_code":"{USER_CODE}","interval":"0"}}"#)),
            POLL_PATH => {
                let sent: Value = serde_json::from_slice(body).unwrap();
                if sent != serde_json::json!({ "device_auth_id": REAL_HANDLE, "user_code": USER_CODE }) {
                    return json(404, "{}");
                }
                if polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < pending_polls {
                    return json(403, &format!(r#"{{"error":{{"message":"pending for {REAL_HANDLE}","code":"deviceauth_authorization_unknown"}}}}"#));
                }
                json(
                    200,
                    &format!(r#"{{"authorization_code":"{REAL_CODE}","code_challenge":"{REAL_CHALLENGE}","code_verifier":"{REAL_SERVER_VERIFIER}"}}"#),
                )
            }
            "/oauth/token" if body.first() == Some(&b'{') => {
                let sent: Value = serde_json::from_slice(body).unwrap();
                let n = match sent["refresh_token"].as_str() {
                    Some(REAL_CODEX_REFRESH) => 1,
                    Some(t) if t == rotated_codex_refresh(1) => 2,
                    Some(dead @ DEAD_CODEX_REFRESH) => {
                        return json(400, &format!(r#"{{"error":"invalid_grant","error_description":"refresh token {dead} was revoked"}}"#));
                    }
                    _ => return json(400, r#"{"error":"refresh_token_reused","error_description":"Your refresh token has already been used"}"#),
                };
                let expires_in = if n == 1 { "" } else { r#","expires_in":100000000"# };
                json(
                    200,
                    &format!(
                        r#"{{"id_token":"{}","access_token":"{}","refresh_token":"{}"{expires_in}}}"#,
                        renewed_codex_id(),
                        renewed_codex_access(n),
                        rotated_codex_refresh(n)
                    ),
                )
            }
            "/oauth/token" => {
                let sent = form(body);
                let real = field(&sent, "code") == Some(REAL_CODE) && field(&sent, "code_verifier") == Some(REAL_SERVER_VERIFIER);
                if !real || field(&sent, "redirect_uri") != Some(DEVICE_CALLBACK) {
                    return json(400, r#"{"error":"invalid_grant","error_description":"Invalid authorization code"}"#);
                }
                json(
                    200,
                    &format!(
                        r#"{{"id_token":"{}","access_token":"{}","refresh_token":"{REAL_CODEX_REFRESH}","expires_in":3600,"token_type":"Bearer"}}"#,
                        codex_id(),
                        codex_access()
                    ),
                )
            }
            _ => json(500, "{}"),
        }
    }
}

fn codex_rig(tag: &str, port: u16, home: Home) -> Rig {
    let claim = crate::credentials::builtin::by_kind("chatgpt").unwrap().clone();
    let mut state = State::default();
    let claims = |p: &str| crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[p]);
    state.instances.insert("web-1".into(), crate::broker::policy::tests::instance("web-1", claims(CODEX_PHANTOM)));
    state.instances.insert("other".into(), crate::broker::policy::tests::instance("other", claims(CODEX_FOREIGN)));
    let rig = Rig::with_service(tag, port, state, home, "unused", &claim, |s| s.with_notify(|_, _| {}));
    rig.service.leaf("auth.openai.com").unwrap();
    rig.service.leaf("chatgpt.com").unwrap();
    rig
}

fn codex_home() -> Home {
    Home::from([("chatgpt".to_string(), home::Entry::new("chatgpt", Some(vec!["work".into()])))])
}

fn other() -> Caller {
    Caller { instance: "other".into(), instance_id: "other-id".into() }
}

struct Codex<'a> {
    rig: &'a Rig,
    caller: Caller,
    seen: Vec<Answer>,
}

#[test]
fn a_brokered_login_drops_the_phantom_files_run_filled_from_the_homes_login() {
    use crate::credentials::instance::tests::{NOW, chatgpt_login, codex_auth_json};
    let (port, _) = upstream_server(openai(1));
    let rig = codex_rig("relogin-files", port, codex_home());
    let mut markers = [CODEX_PHANTOM, "dsbx_chatgpt_runid", "dsbx_chatgpt_runrefresh"].into_iter();
    let (mut rendered, _) = codex_auth_json(&chatgpt_login("acct-old"), &[], NOW, |_| Ok(markers.next().unwrap().to_string()));
    let plain = instance::File { path: "/home/dev/.other/token".into(), owner: "dev".into(), content: CODEX_PHANTOM.into(), from_login: false };
    assert_eq!(rendered.minted["id_token"], "dsbx_chatgpt_runid");
    rendered.files.push(plain.clone());
    let state = rig.dir.join("data/state.toml");
    State::update_at(&state, |s| {
        s.instances.get_mut("web-1").unwrap().claims[0] = rendered.clone();
        Ok(())
    })
    .unwrap();

    let mut codex = Codex { rig: &rig, caller: caller(), seen: Vec::new() };
    let handle = codex.usercode();
    assert_eq!(codex.poll(&handle).status, 403);
    let issued = codex.poll(&handle).json();
    let (code, verifier) = (issued["authorization_code"].as_str().unwrap().to_string(), issued["code_verifier"].as_str().unwrap().to_string());
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let a = codex.exchange(&code, &verifier);
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");

    let claim = State::load_at(&state).unwrap().instances["web-1"].claims[0].clone();
    assert_eq!(claim.files, [plain], "Codex wrote its own auth.json: `start` no longer writes back the run's account");
    assert_eq!(claim.minted["refresh_token"], a.json()["refresh_token"].as_str().unwrap());
    assert_ne!(claim.minted["id_token"], "dsbx_chatgpt_runid");
}

impl Codex<'_> {
    fn post(&mut self, path: &str, content_type: &str, body: &[u8]) -> &Answer {
        let mut c = self.rig.intercept_as(self.caller.clone(), "auth.openai.com", 443, Some("auth.openai.com"), &[b"http/1.1"]).unwrap();
        self.seen.push(c.call("POST", path, &format!("Content-Type: {content_type}\r\n"), body));
        self.seen.last().unwrap()
    }

    fn usercode(&mut self) -> String {
        let body = serde_json::to_vec(&serde_json::json!({ "client_id": CODEX_CLIENT })).unwrap();
        let a = self.post(USERCODE_PATH, "application/json", &body);
        assert_eq!(a.status, 200, "{a:?}");
        a.json()["device_auth_id"].as_str().unwrap().to_string()
    }

    fn poll(&mut self, handle: &str) -> &Answer {
        let body = serde_json::to_vec(&serde_json::json!({ "device_auth_id": handle, "user_code": USER_CODE })).unwrap();
        self.post(POLL_PATH, "application/json", &body)
    }

    fn exchange(&mut self, code: &str, verifier: &str) -> &Answer {
        let form = format!(
            "grant_type=authorization_code&client_id={CODEX_CLIENT}&code={code}&redirect_uri={}&code_verifier={verifier}",
            crate::broker::policy::percent_encode(DEVICE_CALLBACK)
        );
        self.post("/oauth/token", "application/x-www-form-urlencoded", form.as_bytes())
    }

    #[track_caller]
    fn nothing_real(&self) {
        for a in &self.seen {
            let text = format!("{}{}", a.head, String::from_utf8_lossy(&a.body));
            for real in real_codex_values() {
                assert!(!text.contains(&real), "`{real}` reached the sandbox: {text}");
            }
        }
    }
}

#[test]
fn a_brokered_device_login_leaves_the_sandbox_only_phantoms_and_stores_the_real_tokens_with_their_id_claims() {
    let (port, seen) = upstream_server(openai(1));
    let rig = codex_rig("device-login", port, codex_home());
    let mut codex = Codex { rig: &rig, caller: caller(), seen: Vec::new() };

    let handle = codex.usercode();
    let v = codex.seen[0].json();
    assert!(handle.starts_with("dsbx_chatgpt_") && handle != CODEX_PHANTOM, "{handle}");
    assert_eq!((v["user_code"].as_str(), v["interval"].as_str()), (Some(USER_CODE), Some("0")), "shown and read as Codex expects");
    {
        let seen = seen.lock().unwrap();
        assert!(seen[0].0.starts_with(&format!("POST {USERCODE_PATH} HTTP/1.1\r\n")), "{}", seen[0].0);
        assert_eq!(serde_json::from_slice::<Value>(&seen[0].1).unwrap(), serde_json::json!({ "client_id": CODEX_CLIENT }));
    }

    let pending = codex.poll(&handle);
    assert_eq!(pending.status, 403, "Codex polls again on a 403: {pending:?}");
    assert_eq!(pending.json(), serde_json::json!({ "error": "deviceauth_authorization_unknown" }), "rebuilt: only the provider's plain code");
    let issued = codex.poll(&handle).json();
    assert_eq!(codex.seen[2].status, 200);
    let (code, verifier) = (issued["authorization_code"].as_str().unwrap().to_string(), issued["code_verifier"].as_str().unwrap().to_string());
    assert!(code.starts_with("dsbx_chatgpt_") && verifier.starts_with("dsbx_chatgpt_") && code != verifier, "{issued}");
    assert_eq!(issued["code_challenge"], oauth::pkce_challenge(&verifier));
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        for (_, body) in &seen[1..] {
            assert_eq!(serde_json::from_slice::<Value>(body).unwrap()["device_auth_id"], REAL_HANDLE, "the real handle, never the phantom");
        }
    }

    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let login = r.login.clone().expect("a login request");
        assert_eq!((login.account.as_deref().unwrap_or_default(), login.new), ("me@example.com, acct-1", false), "read from the id token");
        assert_eq!(login.replaces.as_deref(), Some("nothing stored"));
        assert_eq!((r.key.credential.as_str(), r.key.scope.as_str(), r.route.as_str()), ("chatgpt", "login", "/oauth/token"));
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let before = Instance::now();
    let a = codex.exchange(&code, &verifier);
    let issued_within = before..=Instance::now();
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let v = a.json();
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let sent = form(&seen[3].1);
        assert_eq!((field(&sent, "code"), field(&sent, "code_verifier")), (Some(REAL_CODE), Some(REAL_SERVER_VERIFIER)));
        assert_eq!((field(&sent, "redirect_uri"), field(&sent, "client_id")), (Some(DEVICE_CALLBACK), Some(CODEX_CLIENT)));
    }
    let jwt = |k: &str| crate::credentials::jwt::parse(v[k].as_str().unwrap()).map(|j| (j.claims, j.signature.to_string())).unwrap();
    let (access, access_marker) = jwt("access_token");
    let (id, id_marker) = jwt("id_token");
    assert_eq!(access_marker, CODEX_PHANTOM, "the instance's phantom is the access token's marker");
    assert_eq!(access["https://api.openai.com/auth"]["chatgpt_account_id"], "acct-1", "the real token's claims Codex reads");
    assert_eq!((id["email"].as_str(), id["https://api.openai.com/auth"]["chatgpt_account_id"].as_str()), (Some("me@example.com"), Some("acct-1")));
    let refresh = v["refresh_token"].as_str().unwrap().to_string();
    assert_eq!(
        minted(&rig),
        BTreeMap::from([("id_token".to_string(), id_marker.clone()), ("refresh_token".to_string(), refresh.clone())]),
        "both recorded under the claim"
    );
    assert!(id_marker.starts_with("dsbx_chatgpt_") && ![CODEX_PHANTOM, refresh.as_str()].contains(&id_marker.as_str()));
    assert_eq!(v["expires_in"], 3600);

    let data = rig.dir.join("data");
    let Some(Record::OAuth(t)) = Store::in_data(&data).get("chatgpt").unwrap() else { panic!("no OAuth record") };
    let exp = crate::credentials::jwt::parse(t.access_token.expose()).unwrap().claims["exp"].as_u64().unwrap();
    assert!(issued_within.contains(&(exp - 3600)), "{exp} isn't an hour from {issued_within:?}");
    assert_eq!((t.access_token.expose(), t.refresh_token.as_ref().map(Secret::expose)), (codex_access_until(exp).as_str(), Some(REAL_CODEX_REFRESH)));
    assert_eq!(
        (t.token_url.as_str(), t.client_id.as_str(), t.body),
        ("https://auth.openai.com/oauth/token", CODEX_CLIENT, claim::Body::Json),
        "renewed in the claim's refresh encoding, Codex's own"
    );
    let stored = t.id_claims.expect("the id token's claims");
    assert!(stored.claims.contains("me@example.com") && !stored.claims.contains("REAL"), "{stored:?}");

    let again = codex.exchange(&code, &verifier);
    assert_eq!(again.status, 400, "taken once: {again:?}");
    assert!(again.json()["error_description"].as_str().unwrap().contains("no poll of this instance gave"), "{again:?}");
    assert_eq!(seen.lock().unwrap().len(), 4);

    let mut c = rig.intercept_to("chatgpt.com", 443, Some("chatgpt.com"), &[b"http/1.1"]).unwrap();
    let leak = c.call("GET", "/backend-api/codex/models", &format!("Authorization: Bearer {}\r\n", v["id_token"].as_str().unwrap()), b"");
    assert_eq!(leak.status, 403, "the id token's phantom is never injected: {leak:?}");
    assert!(String::from_utf8_lossy(&leak.body).contains("`id_token` phantom"), "{leak:?}");
    assert_eq!(seen.lock().unwrap().len(), 4);

    let id_phantom = v["id_token"].as_str().unwrap();
    let as_refresh = serde_json::json!({ "grant_type": "refresh_token", "refresh_token": id_phantom, "client_id": CODEX_CLIENT });
    let a = codex.post("/oauth/token", "application/json", &serde_json::to_vec(&as_refresh).unwrap());
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("invalid_grant")), "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("isn't its refresh phantom"), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 4, "never forwarded");

    codex.nothing_real();
    let log = rig.log(7);
    let text = serde_json::to_string(&log).unwrap();
    for real in real_codex_values().iter().map(String::as_str).chain([handle.as_str(), code.as_str(), verifier.as_str(), refresh.as_str()]) {
        assert!(!text.contains(real), "`{real}` in {text}");
    }
    let lines: Vec<(&str, &str)> = log.iter().map(|l| (l["verdict"].as_str().unwrap(), l["reason"].as_str().unwrap_or_default())).collect();
    assert_eq!(lines[0], ("allow", "a device login's user code, answered with a phantom handle"));
    assert_eq!(lines[1], ("allow", "a device login's poll, still pending (403)"));
    assert_eq!(lines[2], ("allow", "a device login's poll, its code and verifier answered as phantoms"));
    assert_eq!(lines[3], ("allow", "stored as credential `chatgpt`"));
    assert!(log[..4].iter().all(|l| l["scope"] == "login" && l["kind"] == "chatgpt"), "{log:?}");
}

fn codex_record(rig: &Rig, edit: impl FnOnce(&mut OAuthToken)) -> OAuthToken {
    let store = Store::in_data(&rig.dir.join("data"));
    let Some(Record::OAuth(mut t)) = store.get("chatgpt").unwrap() else { panic!("no OAuth record") };
    edit(&mut t);
    store.put("chatgpt", &Record::OAuth(t.clone())).unwrap();
    t
}

fn codex_refresh(codex: &mut Codex, token: &str, reason: &str) -> Value {
    let body = serde_json::json!({ "client_id": CODEX_CLIENT, "grant_type": "refresh_token", "refresh_reason": reason, "refresh_token": token });
    let a = codex.post("/oauth/token", "application/json", &serde_json::to_vec(&body).unwrap());
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!((a.header("content-type"), a.header("cache-control")), (Some("application/json"), Some("no-store")));
    a.json()
}

#[test]
fn codexs_json_refresh_gets_fresh_jwt_phantoms_and_the_home_renews_the_rotating_login_in_json() {
    use crate::credentials::jwt;
    let (port, seen) = upstream_server(openai(0));
    let rig = codex_rig("codex-refresh", port, codex_home());
    let mut codex = Codex { rig: &rig, caller: caller(), seen: Vec::new() };
    let handle = codex.usercode();
    let issued = codex.poll(&handle).json();
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Once, None).unwrap();
    });
    let login = codex.exchange(issued["authorization_code"].as_str().unwrap(), issued["code_verifier"].as_str().unwrap()).json();
    approver.join().unwrap();
    let refresh = login["refresh_token"].as_str().unwrap().to_string();
    let id_marker = jwt::marker(login["id_token"].as_str().unwrap()).to_string();
    assert_eq!(seen.lock().unwrap().len(), 3, "the user code, the poll and the exchange");
    let at_login = codex_record(&rig, |t| t.token_url = format!("https://127.0.0.1:{port}/oauth/token"));

    let phantoms = |v: &Value, real: &OAuthToken, email: &str| {
        let now = Instance::now();
        let (a, i) = (jwt::parse(v["access_token"].as_str().unwrap()).unwrap(), jwt::parse(v["id_token"].as_str().unwrap()).unwrap());
        assert_eq!((a.signature, i.signature), (CODEX_PHANTOM, id_marker.as_str()), "the instance's markers: {v}");
        let r = jwt::parse(real.access_token.expose()).unwrap();
        assert_eq!(a.claims["https://api.openai.com/auth"], r.claims["https://api.openai.com/auth"], "the current real token's claims");
        assert_eq!(a.claims["exp"], r.claims["exp"], "the real token's own `exp`");
        assert_eq!(real.expires_at, r.claims["exp"].as_u64(), "the record is due when the phantom Codex refreshes by nears its end");
        let iat = |c: &serde_json::Map<String, Value>| c["iat"].as_u64().unwrap();
        assert!((now - 5..=now).contains(&iat(&a.claims)) && (now - 5..=now).contains(&iat(&i.claims)), "fresh: {v}");
        assert_eq!(i.claims["email"], email);
        assert_eq!(v["refresh_token"], refresh.as_str(), "the same refresh phantom");
        let life = v["expires_in"].as_u64().unwrap();
        assert!(real.expires_at.unwrap() - life <= now && now - 5 <= real.expires_at.unwrap() - life, "the record's: {v}");
        jwt::parse(v["id_token"].as_str().unwrap()).unwrap().claims
    };

    let v = codex_refresh(&mut codex, &refresh, "unauthorized_recovery");
    phantoms(&v, &at_login, "me@example.com");
    assert_eq!(seen.lock().unwrap().len(), 3, "a live real token: never forwarded, nothing renewed");

    codex_record(&rig, |t| t.expires_at = Some(1));
    let v = codex_refresh(&mut codex, &refresh, "proactive_expiry");
    let renewed = codex_record(&rig, |_| {});
    let id = phantoms(&v, &renewed, "new@example.com");
    assert_eq!(id["exp"].as_u64().unwrap() - id["iat"].as_u64().unwrap(), 600, "the new id token's own life");
    let pro = jwt::parse(v["access_token"].as_str().unwrap()).unwrap();
    assert_eq!(pro.claims["https://api.openai.com/auth"]["chatgpt_plan_type"], "pro", "the renewed token's claims");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4, "exactly one renewal");
        let (head, body) = &seen[3];
        assert!(head.starts_with("POST /oauth/token HTTP/1.1\r\n") && head.contains("\r\nContent-Type: application/json\r\n"), "{head}");
        let sent: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(sent, serde_json::json!({ "grant_type": "refresh_token", "refresh_token": REAL_CODEX_REFRESH, "client_id": CODEX_CLIENT }));
    }
    assert!(renewed.access_token.expose().ends_with(".REALrenewedaccess1"), "the renewed access token stored");
    assert_eq!(renewed.refresh_token.as_ref().map(Secret::expose), Some(rotated_codex_refresh(1).as_str()), "the rotated refresh token stored");
    let claims = renewed.id_claims.as_ref().unwrap();
    assert!(claims.claims.contains("new@example.com") && !claims.claims.contains("REAL"), "the answer's id token's claims: {claims:?}");
    assert_eq!(renewed.body, claim::Body::Json);

    let v = codex_refresh(&mut codex, &refresh, "unauthorized_recovery");
    phantoms(&v, &renewed, "new@example.com");
    assert_eq!(seen.lock().unwrap().len(), 4, "renewed once: an answer with no `expires_in` is due by its token's `exp`");
    codex_record(&rig, |t| t.expires_at = Some(1));
    let v = codex_refresh(&mut codex, &refresh, "proactive_expiry");
    phantoms(&v, &codex_record(&rig, |_| {}), "new@example.com");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 5);
        let sent: Value = serde_json::from_slice(&seen[4].1).unwrap();
        assert_eq!(sent["refresh_token"], rotated_codex_refresh(1), "the rotated one, its one holder the home");
    }
    assert_eq!(codex_record(&rig, |_| {}).refresh_token.unwrap().expose(), rotated_codex_refresh(2));
    codex_refresh(&mut codex, &refresh, "unauthorized_recovery");
    assert_eq!(seen.lock().unwrap().len(), 5, "an `expires_in` past the token's life: due by its `exp`, not renewed yet");

    let form = format!("grant_type=refresh_token&refresh_token={refresh}&client_id={CODEX_CLIENT}");
    let a = codex.post("/oauth/token", "application/x-www-form-urlencoded", form.as_bytes());
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("a refresh to the `chatgpt` claim's token endpoint that isn't `application/json`"), "{a:?}");
    let a = codex.post("/oauth/token", "text/plain", b"{}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("isn't `application/x-www-form-urlencoded` (a refresh `application/json`)"), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 5, "neither forwarded");

    codex_record(&rig, |t| {
        t.refresh_token = Some(Secret::new(DEAD_CODEX_REFRESH.into()));
        t.expires_at = Some(1);
    });
    let body = serde_json::json!({ "client_id": CODEX_CLIENT, "grant_type": "refresh_token", "refresh_token": refresh });
    let a = codex.post("/oauth/token", "application/json", &serde_json::to_vec(&body).unwrap());
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("invalid_grant")), "{a:?}");
    let why = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(why.contains("was revoked") && !why.contains(DEAD_CODEX_REFRESH), "the provider's words, its echo of the real token masked: {why}");
    assert_eq!(seen.lock().unwrap().len(), 6);

    no_phantom_reached(&seen);
    codex.nothing_real();
    let log = rig.log(11);
    let text = serde_json::to_string(&log).unwrap();
    for real in real_codex_values().iter().map(String::as_str).chain([refresh.as_str()]) {
        assert!(!text.contains(real), "`{real}` in {text}");
    }
    let renewals: Vec<(&str, bool)> =
        log[3..8].iter().map(|l| (l["reason"].as_str().unwrap(), l["refreshed"].as_bool().unwrap_or(false))).collect();
    let answered = "a refresh, answered with the instance's phantoms";
    assert_eq!(renewals, [(answered, false), (answered, true), (answered, false), (answered, true), (answered, false)]);
}

#[test]
fn a_device_login_refuses_a_poll_with_another_user_code_and_a_new_login_past_the_instances_cap() {
    let (port, seen) = upstream_server(openai(usize::MAX));
    let rig = codex_rig("device-capped", port, codex_home());
    let mut codex = Codex { rig: &rig, caller: caller(), seen: Vec::new() };
    let handle = codex.usercode();
    let body = serde_json::to_vec(&serde_json::json!({ "device_auth_id": handle, "user_code": "WXYZ-0000" })).unwrap();
    let a = codex.post(POLL_PATH, "application/json", &body);
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["error_description"].as_str().unwrap().contains("`user_code` isn't its login's"), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 1, "never polled upstream");
    assert_eq!(codex.poll(&handle).status, 403, "its own user code still polls");

    for _ in 1..crate::broker::logins::MAX_FLOWS_PER_INSTANCE {
        codex.usercode();
    }
    assert_eq!(seen.lock().unwrap().len(), 5);
    let request = serde_json::to_vec(&serde_json::json!({ "client_id": CODEX_CLIENT })).unwrap();
    let a = codex.post(USERCODE_PATH, "application/json", &request);
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("unauthorized_client")), "{a:?}");
    let why = a.json()["error_description"].as_str().unwrap().to_string();
    assert!(why.contains("already has 4 device logins pending") && why.contains("devsandbox login chatgpt"), "{why}");
    assert_eq!(seen.lock().unwrap().len(), 5, "the provider isn't asked for a fifth");
    assert_eq!(codex.poll(&handle).status, 403, "the oldest flow is kept");
    codex.nothing_real();
}

#[test]
fn a_device_login_refuses_another_instances_phantoms_a_real_handle_an_unknown_code_and_a_deny() {
    let (port, seen) = upstream_server(openai(0));
    let rig = codex_rig("device-refused", port, codex_home());
    let mut codex = Codex { rig: &rig, caller: caller(), seen: Vec::new() };
    let mut intruder = Codex { rig: &rig, caller: other(), seen: Vec::new() };

    #[track_caller]
    fn refused(a: &Answer, error: &str, wants: &str) {
        assert_eq!(a.status, 400, "{a:?}");
        let v = a.json();
        assert_eq!(v["error"], error, "{v}");
        assert!(v["error_description"].as_str().unwrap().contains(wants), "{wants:?} not in {v}");
    }
    refused(codex.poll(REAL_HANDLE), "unauthorized_client", "is no device login this instance started");
    refused(codex.exchange(REAL_CODE, REAL_SERVER_VERIFIER), "unauthorized_client", "no poll of this instance gave");
    refused(codex.exchange("dsbx_chatgpt_madeup", "dsbx_chatgpt_v"), "unauthorized_client", "no poll of this instance gave");
    assert!(seen.lock().unwrap().is_empty(), "nothing forwarded");

    let handle = codex.usercode();
    refused(intruder.poll(&handle), "unauthorized_client", "another instance's device login phantom");
    assert_eq!(seen.lock().unwrap().len(), 1, "the intruder's poll isn't forwarded");
    let issued = codex.poll(&handle).json();
    let (code, verifier) = (issued["authorization_code"].as_str().unwrap().to_string(), issued["code_verifier"].as_str().unwrap().to_string());
    refused(intruder.exchange(&code, &verifier), "unauthorized_client", "another instance's device login phantom");
    refused(codex.exchange(&code, "dsbx_chatgpt_wrong"), "unauthorized_client", "isn't the one its poll gave");
    refused(codex.exchange(&code, &verifier), "unauthorized_client", "no poll of this instance gave");
    assert_eq!(seen.lock().unwrap().len(), 2, "no exchange reached the provider");

    let handle = codex.usercode();
    let issued = codex.poll(&handle).json();
    let service = rig.service.clone();
    let denier = thread::spawn(move || {
        let r = first_pending(service.asks());
        service.asks().decide(&r.id, asks::Answer::Deny, None).unwrap();
    });
    let a = codex.exchange(issued["authorization_code"].as_str().unwrap(), issued["code_verifier"].as_str().unwrap());
    denier.join().unwrap();
    assert_eq!((a.status, a.json()["error"].as_str()), (400, Some("access_denied")), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), 5, "the user code, the poll and the exchange");
    assert!(Store::in_data(&rig.dir.join("data")).get("chatgpt").unwrap().is_none(), "a denied login stores nothing");
    assert!(minted(&rig).is_empty());

    let r = codex.post(USERCODE_PATH, "application/json", br#"{"client_id":"someone-else"}"#);
    refused(r, "unauthorized_client", "`client_id` isn't the `chatgpt` claim's");
    let r = codex.post(POLL_PATH, "text/plain", b"{}");
    refused(r, "unauthorized_client", "a device login request that isn't `application/json`");
    assert_eq!(seen.lock().unwrap().len(), 5);

    codex.nothing_real();
    intruder.nothing_real();
    let log = rig.log(14);
    let phantoms: Vec<Option<&str>> = log.iter().map(|l| l["phantom"].as_str()).collect();
    assert_eq!(phantoms.iter().filter(|p| **p == Some("foreign")).count(), 2, "{log:?}");
    assert_eq!(log.iter().filter(|l| l["verdict"] == "leak").count(), 2, "{log:?}");
}

#[test]
fn an_uncovered_host_is_covered_on_demand() {
    let (port, _) = upstream_server(echo);
    let rig = Rig::intercept("intercept-ensure", port);
    covered(&rig);
    rig.service.leaf("github.com").unwrap();
    let hosts = MemberCa::load_or_create(&rig.dir.join("data")).unwrap().hosts();
    assert_eq!(hosts, BTreeSet::from(["api.github.com".to_string(), "github.com".to_string()]));
    let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"").status, 200);
}

const NPM: &str = "registry.npmjs.org";
const TARBALL: &str = "/left-pad/-/left-pad-1.3.0.tgz";

fn registry(head: &str, body: &[u8]) -> Vec<u8> {
    let answer = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
    if head.starts_with(&format!("GET {TARBALL} ")) {
        answer("tarball-bytes")
    } else if head.starts_with("GET /left-pad ") {
        answer("{\"name\":\"left-pad\"}")
    } else {
        echo(head, body)
    }
}

fn cache_rig(tag: &str, port: u16, store: &std::path::Path) -> Rig {
    let claim = private(github());
    let mut state = intercept_state(claim.clone());
    for c in state.instances.values_mut().flat_map(|i| &mut i.claims).filter(|c| c.kind == "github") {
        c.listeners.clear();
    }
    let side = |hosts: &[&str]| crate::credentials::instance::Intercept {
        port: 29003,
        hosts: hosts.iter().map(|h| h.to_string()).collect(),
        caches: hosts.iter().map(|h| h.to_string()).collect(),
        git: None,
        lfs: None,
        proxy_env: Vec::new(),
        bundle: "/b".into(),
        installed: None,
        secret: None,
    };
    state.instances.get_mut("web-1").unwrap().intercept = Some(side(&["api.github.com", NPM]));
    let mut plain = crate::broker::policy::tests::instance("plain", Vec::new());
    plain.intercept = Some(side(&[NPM]));
    state.instances.insert("plain".into(), plain);
    let registry = format!("localhost:{port}");
    Rig::with_service(tag, port, state, intercept_home(&claim), "github-work", &claim, |s| {
        s.with_private_host(NPM, &registry).with_packages(store, 1 << 20)
    })
}

fn cover(rig: &Rig, hosts: &[&str]) {
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&hosts.iter().map(|h| h.to_string()).collect()).unwrap();
}

#[test]
fn a_cache_host_no_claim_takes_is_served_by_the_package_cache() {
    let (port, seen) = upstream_server(registry);
    let store = std::env::temp_dir().join(format!("dsv-broker-serve-packages-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&store);
    let rig = cache_rig("packages", port, &store);
    cover(&rig, &["api.github.com", NPM]);
    let plain = Caller { instance: "plain".into(), instance_id: "plain-id".into() };

    let mut c = rig.intercept_as(plain.clone(), NPM, 443, Some(NPM), &[b"http/1.1"]).unwrap();
    let a = c.call("GET", TARBALL, "", b"");
    assert_eq!((a.status, a.body.as_slice()), (200, &b"tarball-bytes"[..]), "{a:?}");
    assert_eq!(c.call("GET", "/left-pad", "", b"").body, b"{\"name\":\"left-pad\"}");
    rig.log(2);
    let mut c = rig.intercept_as(plain.clone(), NPM, 443, Some(NPM), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", TARBALL, "", b"").body, b"tarball-bytes");
    rig.log(3);
    let mut c = rig.intercept_to(NPM, 443, Some(NPM), &[b"http/1.1"]).unwrap();
    assert_eq!(c.call("GET", TARBALL, "", b"").body, b"tarball-bytes");
    rig.log(4);
    assert_eq!(seen.lock().unwrap().len(), 2, "the tarball fetched once");

    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    c.host = "api.github.com".into();
    let a = c.call("GET", "/user", &format!("Authorization: token {GH}\r\n"), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert!(seen.lock().unwrap()[2].0.contains(&format!("\r\nAuthorization: token {TOKEN}\r\n")));
    rig.log(5);
    assert!(rig.intercept_as(plain.clone(), "api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).is_err());
    assert!(rig.intercept_as(plain, NPM, 8443, Some(NPM), &[b"http/1.1"]).is_err());

    let log = rig.log(7);
    let got: Vec<(String, &str, &str, &str)> = log
        .iter()
        .map(|l| {
            let s = |k: &str| l[k].as_str().unwrap_or_default();
            (l["instance"].as_str().unwrap().to_string(), s("kind"), s("verdict"), s("route"))
        })
        .collect();
    let line = |i: &str, k, v, r| (i.to_string(), k, v, r);
    assert_eq!(
        got,
        [
            line("plain", "packages", "stored", TARBALL),
            line("plain", "packages", "passed", "/left-pad"),
            line("plain", "packages", "hit", TARBALL),
            line("web-1", "packages", "hit", TARBALL),
            line("web-1", "github", "allow", "/user"),
            line("plain", "", "refused", ""),
            line("plain", "", "refused", ""),
        ]
    );
    assert_eq!(log[5]["reason"], "instance `plain` claims no credential");
    assert!(log.iter().take(4).all(|l| l["status"] == 200), "{log:?}");
    assert!(log.iter().take(4).all(|l| l["ms"].is_u64() && l["bytes"].as_u64() > Some(0)), "{log:?}");
    assert!(log[4].get("ms").is_none() && log[4].get("bytes").is_none(), "only packages lines carry them: {log:?}");
    let _ = std::fs::remove_dir_all(&store);
}

fn git_tls(rig: &Rig) -> WsTls {
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["github.com".to_string()])).unwrap();
    rig.tls_as(caller(), "github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap()
}

fn git_client(rig: &Rig) -> Client {
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("github.com", 443, Some("github.com"), &[b"http/1.1"]).unwrap();
    c.host = "github.com".into();
    c
}

fn tool_calls(seen: &Seen) -> Vec<(String, Vec<u8>)> {
    seen.lock().unwrap().iter().filter(|(h, _)| !h.contains("\r\nUser-Agent: devsandbox-broker\r\n")).cloned().collect()
}

fn git_headers() -> String {
    format!("{}Git-Protocol: version=2\r\n", git_basic(GH))
}

#[test]
fn git_fetch_in_the_fence_injects_into_the_basic_slot() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::fenced("git-in", port);
    let a = git_client(&rig).call("GET", "/o/r.git/info/refs?service=git-upload-pack", &git_headers(), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(a.header("devsandbox-fence"), None);
    let seen = tool_calls(&seen);
    let head = &seen[0].0;
    let real = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", TOKEN.as_bytes())).unwrap();
    assert!(head.contains(&format!("\r\nAuthorization: Basic {real}\r\n")), "{head}");
    assert!(head.contains("\r\nGit-Protocol: version=2\r\n"), "{head}");
    assert!(head.starts_with("GET /o/r.git/info/refs?service=git-upload-pack HTTP/1.1\r\n"), "{head}");
    assert_eq!(rig.log(1)[0]["scope"], "repo.read");
}

#[test]
fn a_pasted_tokens_reported_expiry_is_recorded_and_noticed_once_a_day() {
    let end = Instance::now() + 3 * 86_400;
    let reported = crate::inbox::rfc3339(end).replace('T', " ").replace('Z', " UTC");
    let (port, _) = upstream_server(move |_, _| {
        format!("HTTP/1.1 200 OK\r\nGitHub-Authentication-Token-Expiration: {reported}\r\nContent-Length: 0\r\n\r\n")
            .into_bytes()
    });
    let claim = private(crate::credentials::home::tests::github());
    for (tag, credential) in [("expiry", "github-work"), ("expiry-profile", "github-work@work")] {
        let mut state = intercept_state(claim.clone());
        state.instances.get_mut("web-1").unwrap().github_repos = vec!["o/r".into()];
        let mut creds = intercept_home(&claim);
        if credential.contains('@') {
            creds.get_mut("github-work").unwrap().for_.insert("work".into(), home::ProfileSecret::default());
        }
        let shown = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = shown.clone();
        let rig = Rig::with_service(tag, port, state, creds, credential, &claim, |s| {
            s.with_notify(move |key, p| {
                assert_eq!((key, p.title.as_str()), (None, "credentials"));
                sink.lock().unwrap().push(p.body)
            })
        });
        let mut c = git_client(&rig);
        for _ in 0..2 {
            let a = c.call("GET", "/o/r.git/info/refs?service=git-upload-pack", &git_headers(), b"");
            assert_eq!(a.status, 200, "{a:?}");
        }
        let entry = home::load(&home::path(&rig.dir.join("data"))).unwrap()["github-work"].clone();
        match credential.split_once('@') {
            Some((_, p)) => assert_eq!((entry.expires_of(Some(p)), entry.expires()), (Some(end), None), "on the profile's secret only"),
            None => assert_eq!(entry.expires(), Some(end)),
        }
        let shown = shown.lock().unwrap();
        assert_eq!(shown.len(), 1, "{shown:?}");
        let rfc = crate::inbox::rfc3339(end);
        assert!(shown[0].starts_with(&format!("credential `{credential}` expires in ")) && shown[0].contains(&rfc), "{}", shown[0]);
    }
}

#[test]
fn git_without_the_phantom_on_a_private_upstream_is_challenged() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::fenced("git-challenge", port);
    let a = git_client(&rig).call("GET", "/o/r.git/info/refs?service=git-upload-pack", "Git-Protocol: version=2\r\n", b"");
    assert_eq!((a.status, a.header("www-authenticate")), (401, Some("Basic realm=\"devsandbox\"")), "{a:?}");
    assert!(seen.lock().unwrap().is_empty());
    assert_eq!(rig.log(1)[0]["verdict"], "uninjected");
}

#[test]
fn git_fetch_outside_the_fence_goes_stripped_and_marked() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::fenced("git-out", port);
    let a = git_client(&rig).call("GET", "/x/y.git/info/refs?service=git-upload-pack", &git_headers(), b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(a.header("devsandbox-fence"), Some("outside"), "{}", a.head);
    let seen = tool_calls(&seen);
    let head = &seen[0].0;
    assert!(!head.to_ascii_lowercase().contains("authorization"), "{head}");
    assert!(head.contains("\r\nGit-Protocol: version=2\r\n"), "{head}");
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["status"].as_u64()), (Some("outside"), Some(200)));
}

#[test]
fn an_outside_401_is_the_brokers_403() {
    let (port, _) = upstream_server(|_, _| UNAUTHORIZED.to_vec());
    let rig = Rig::fenced("git-out-401", port);
    let a = git_client(&rig).call("GET", "/x/y.git/info/refs?service=git-upload-pack", &git_headers(), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(!a.head.to_ascii_lowercase().contains("www-authenticate"), "{}", a.head);
    assert_eq!(a.header("content-type"), Some("text/plain; charset=utf-8"));
    let text = String::from_utf8(a.body).unwrap();
    assert!(text.contains("`x/y` is outside the instance's repo fence"), "{text}");
    assert!(text.contains("add `x/y` to `access.github.repos`"), "{text}");
    assert_eq!(rig.broken("github-work"), None, "no credential was sent: nothing to mark");
}

#[test]
fn pushes_are_refused_at_info_refs_before_upstream() {
    let (port, seen) = upstream_server(echo);
    let rig = Rig::fenced("git-push", port);
    let mut c = git_client(&rig);
    let a = c.call("GET", "/x/y.git/info/refs?service=git-receive-pack", &git_headers(), b"");
    assert_eq!(a.status, 403, "{a:?}");
    let text = String::from_utf8(a.body).unwrap();
    assert!(text.starts_with("devsandbox: `x/y` is outside the instance's repo fence"), "{text}");

    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.github]\nscopes = [\"repo.read\"]\n");
    let a = c.call("GET", "/o/r.git/info/refs?service=git-receive-pack", &git_headers(), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(String::from_utf8(a.body).unwrap().contains("scope `git.push` isn't in `access.github.scopes`"));
    assert_eq!(c.call("GET", "/o/r.git/info/refs?service=git-upload-pack", &git_headers(), b"").status, 200);
    assert_eq!(tool_calls(&seen).len(), 1, "only the fetch went upstream");
}

fn renamed(head: &str, body: &[u8]) -> Vec<u8> {
    let repo = r#"{"id":42,"node_id":"R_42","full_name":"N/R"}"#;
    match head.split(' ').nth(1).unwrap() {
        "/repos/o/r" => b"HTTP/1.1 301 Moved\r\nLocation: https://api.github.com/repositories/42\r\nContent-Length: 0\r\n\r\n".to_vec(),
        "/repositories/42" if head.contains("User-Agent: devsandbox-broker") => {
            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{repo}", repo.len()).into_bytes()
        }
        _ => echo(head, body),
    }
}

#[test]
fn a_renamed_repo_is_pinned_and_called_by_its_current_name() {
    let (port, seen) = upstream_server(renamed);
    let rig = Rig::fenced("renamed", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    assert_eq!(c.call("GET", "/repos/o/r/pulls", &auth, b"").status, 200);
    assert_eq!(c.call("GET", "/repositories/42", &auth, b"").status, 200);
    let tool = tool_calls(&seen);
    assert!(tool[0].0.starts_with("GET /repos/N/R/pulls HTTP/1.1\r\n"), "{}", tool[0].0);
    assert!(tool[0].0.contains(&format!("\r\nAuthorization: token {TOKEN}\r\n")), "{}", tool[0].0);
    assert!(tool[1].0.starts_with("GET /repositories/42 HTTP/1.1\r\n"), "{}", tool[1].0);
    assert_eq!(seen.lock().unwrap().len(), 4, "the old name and the id looked up once each");
    let state = State::load_at(&rig.dir.join("data/state.toml")).unwrap();
    assert_eq!((state.github_ids["o/r"].id, state.github_ids["o/r"].node_id.as_str()), (42, "R_42"));
}

fn github_api(head: &str, body: &[u8]) -> Vec<u8> {
    let answer =
        |s: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{s}", s.len()).into_bytes();
    let broker = head.contains("User-Agent: devsandbox-broker");
    match head.split(' ').nth(1).unwrap() {
        "/repos/o/r" if broker => answer(r#"{"id":42,"node_id":"R_42","full_name":"o/r"}"#),
        "/graphql" if broker => {
            answer(r#"{"data":{"node":{"__typename":"Repository","databaseId":7,"id":"R_7","nameWithOwner":"x/y"}}}"#)
        }
        _ => echo(head, body),
    }
}

#[test]
fn graphql_goes_upstream_marked_once_decided() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("graphql", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");

    let viewer = br#"{"query":"query { viewer { login } }"}"#;
    assert_eq!(c.call("POST", "/graphql", &auth, viewer).status, 200);
    let pr = br#"{ "query": "mutation($input: CreatePullRequestInput!) { createPullRequest(input: $input) { pullRequest { url } } }",
        "variables": { "input": { "repositoryId": "R_42", "baseRefName": "main", "headRefName": "x", "title": "t" } } }"#;
    let a = c.call("POST", "/graphql", &auth, pr);
    assert_eq!(a.status, 200, "{a:?}");
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(viewer).unwrap();
    let gz = gz.finish().unwrap();
    assert_eq!(c.call("POST", "/graphql", &format!("{auth}Content-Encoding: gzip\r\n"), &gz).status, 200);

    let tool = tool_calls(&seen);
    assert_eq!(tool.len(), 3, "{tool:?}");
    for ((head, body), sent) in tool.iter().zip([&viewer[..], &pr[..], viewer]) {
        let marked = graphql::mark_body(sent).unwrap().body;
        assert_eq!(String::from_utf8_lossy(body), String::from_utf8_lossy(&marked), "{head}");
        assert!(String::from_utf8_lossy(body).contains("dsbx__t: __typename"));
        assert!(head.starts_with("POST /graphql HTTP/1.1\r\n") && head.contains(&format!("\r\nAuthorization: token {TOKEN}\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nContent-Length: {}\r\n", body.len())), "{head}");
        assert!(!head.to_ascii_lowercase().contains("content-encoding"), "{head}");
    }

    let refused = |extra: &str, body: &[u8]| {
        let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
        c.call("POST", "/graphql", &format!("{auth}{extra}"), body)
    };
    let out = br#"{"query":"mutation { createPullRequest(input: {repositoryId: \"R_42\", headRepositoryId: \"R_7\"}) { clientMutationId } }"}"#;
    let a = refused("", out);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("names `x/y`, outside the instance's repo fence"), "{:?}", a.json());
    let a = refused("", br#"[{"query":"{ a }"}]"#);
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("a batch of GraphQL requests"));
    let a = refused("Content-Encoding: gzip\r\n", viewer);
    assert_eq!(a.status, 400, "{a:?}");
    assert_eq!(tool_calls(&seen).len(), 3);

    let log = rig.log(6);
    let scopes: Vec<_> = log.iter().map(|l| (l["verdict"].as_str().unwrap(), l["scope"].as_str())).collect();
    assert_eq!(
        scopes,
        [
            ("allow", Some("api.read")),
            ("allow", Some("pr.write")),
            ("allow", Some("api.read")),
            ("refused", Some("pr.write")),
            ("refused", None),
            ("refused", None)
        ]
    );
}

fn fork_head(head: &str, body: &[u8]) -> Vec<u8> {
    let answer =
        |s: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{s}", s.len()).into_bytes();
    let broker = head.contains("User-Agent: devsandbox-broker");
    match head.split(' ').nth(1).unwrap() {
        "/repos/o/r" if broker => answer(r#"{"id":42,"node_id":"R_42","full_name":"o/r"}"#),
        "/repositories/7" if broker => answer(r#"{"id":7,"node_id":"R_7","full_name":"x/y"}"#),
        "/graphql" if broker && String::from_utf8_lossy(body).contains("headRepository") => {
            answer(r#"{"data":{"node":{"__typename":"PullRequest","headRepository":{"databaseId":7}}}}"#)
        }
        "/graphql" if broker => answer(
            r#"{"data":{"node":{"__typename":"PullRequest","repository":{"databaseId":42,"id":"R_42","nameWithOwner":"o/r"}}}}"#,
        ),
        _ => echo(head, body),
    }
}

#[test]
fn a_branch_update_of_a_pull_request_whose_head_is_outside_is_refused() {
    let (port, seen) = upstream_server(fork_head);
    let rig = Rig::fenced("update-branch", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    let update = br#"{"query":"mutation { updatePullRequestBranch(input: {pullRequestId: \"PR_1\"}) { clientMutationId } }"}"#;
    let a = c.call("POST", "/graphql", &auth, update);
    assert_eq!(a.status, 403, "{a:?}");
    let message = a.json()["message"].as_str().unwrap().to_string();
    assert!(message.contains("names a pull request whose head is `x/y`, outside the instance's repo fence"), "{message}");
    assert!(tool_calls(&seen).is_empty(), "nothing dialed but the home's lookups");
}

fn private_parent(head: &str, body: &[u8]) -> Vec<u8> {
    let answer =
        |s: &str| format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{s}", s.len()).into_bytes();
    let broker = head.contains("User-Agent: devsandbox-broker");
    match head.split(' ').nth(1).unwrap() {
        "/repos/o/r" | "/repositories/42" if broker => answer(
            r#"{"id":42,"node_id":"R_42","full_name":"o/r","fork":true,"parent":{"id":7,"private":true,"visibility":"private"}}"#,
        ),
        "/repositories/7" if broker => answer(r#"{"id":7,"node_id":"R_7","full_name":"x/y","private":true}"#),
        _ => echo(head, body),
    }
}

#[test]
fn a_merge_upstream_from_a_private_parent_outside_is_refused() {
    let (port, seen) = upstream_server(private_parent);
    let rig = Rig::fenced("merge-upstream", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    let a = c.call("POST", "/repos/o/r/merge-upstream", &auth, br#"{"branch":"main"}"#);
    assert_eq!(a.status, 403, "{a:?}");
    let message = a.json()["message"].as_str().unwrap().to_string();
    assert!(message.contains("merges from the fork's parent, `x/y`, which isn't public and is outside the instance's repo fence"), "{message}");
    assert!(tool_calls(&seen).is_empty(), "nothing dialed but the home's lookups");
}

#[test]
fn a_graphql_body_past_the_bound_is_refused() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("graphql-big", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let head = format!(
        "POST /graphql HTTP/1.1\r\nHost: api.github.com\r\nAuthorization: token {GH}\r\nContent-Length: {}\r\n\r\n",
        graphql::MAX_BODY + 1
    );
    c.write(head.as_bytes());
    let a = c.read();
    assert_eq!(a.status, 413, "{a:?}");
    assert!(c.closed());
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn the_read_fence_sends_json_to_the_api_host_only() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("graphql-host", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string(), "uploads.github.com".to_string()])).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    let viewer = br#"{"query":"query { viewer { login } }"}"#;

    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let form = format!("{auth}Content-Type: application/x-www-form-urlencoded\r\n");
    assert_eq!(c.call("POST", "/graphql", &form, viewer).status, 200);
    let tool = tool_calls(&seen);
    let [(head, _)] = &tool[..] else { panic!("{tool:?}") };
    assert!(head.contains("\r\nContent-Type: application/json\r\n"), "{head}");
    assert_eq!(head.to_ascii_lowercase().matches("content-type").count(), 1, "{head}");

    let before = seen.lock().unwrap().len();
    let a = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap().call(
        "POST",
        "/graphql?query=%7Bviewer%7Blogin%7D%7D",
        &auth,
        viewer,
    );
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("a GraphQL call with a query string"), "{:?}", a.json());
    for (method, path, body) in [("POST", "/graphql", &viewer[..]), ("GET", "/search/issues?q=is:private", b"")] {
        let mut c = rig.intercept_to("uploads.github.com", 443, Some("uploads.github.com"), &[b"http/1.1"]).unwrap();
        c.host = "uploads.github.com".into();
        let a = c.call(method, path, &auth, body);
        assert_eq!(a.status, 403, "{a:?}");
        assert!(a.json()["message"].as_str().unwrap().contains("only `api.github.com` serves it"), "{:?}", a.json());
    }
    assert_eq!(seen.lock().unwrap().len(), before);
}

#[test]
fn a_compare_against_another_fork_is_refused_with_nothing_dialed() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("compare-fork", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    let cmp = br#"{"query":"query($h: String!) { repository(owner: \"o\", name: \"r\") { ref(qualifiedName: \"main\") { compare(headRef: $h) { aheadBy } } } }","variables":{"h":"alice:main"}}"#;
    for (method, path, body, status) in
        [("GET", "/repos/o/r/compare/main...alice:main", &b""[..], 403), ("POST", "/graphql", &cmp[..], 400)]
    {
        let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
        let a = c.call(method, path, &auth, body);
        assert_eq!(a.status, status, "{a:?}");
        assert!(a.json()["message"].as_str().unwrap().contains("another fork of the"), "{:?}", a.json());
    }
    assert!(seen.lock().unwrap().is_empty());
}

fn github_graphql(head: &str, body: &[u8]) -> Vec<u8> {
    if head.contains("User-Agent: devsandbox-broker") || !head.starts_with("POST /graphql ") {
        return github_api(head, body);
    }
    let repo = |id: u64, vis: &str| serde_json::json!({ "name": format!("r{id}"), "dsbx__t": "Repository", "dsbx__id": id, "dsbx__vis": vis });
    let data = serde_json::json!({
        "data": { "a": repo(42, "PRIVATE"), "b": repo(5, "PUBLIC"), "c": repo(6, "PRIVATE"), "dsbx__t": "Query" },
    });
    let status = if head.contains("X-Fail: 1") { "500 Oops" } else { "200 OK" };
    let marked = String::from_utf8_lossy(body).contains("dsbx__t: __typename");
    let data = if marked { data.to_string() } else { r#"{"unmarked":true}"#.to_string() };
    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{data}", data.len()).into_bytes()
}

#[test]
fn a_fenced_graphql_answer_reaches_the_tool_pruned() {
    let (port, seen) = upstream_server(github_graphql);
    let rig = Rig::fenced("graphql-prune", port);
    covered(&rig);
    let auth = format!("Authorization: token {GH}\r\n");
    let q = br#"{"query":"{ a: repository(owner: \"o\", name: \"r\") { name } b: repository(owner: \"cli\", name: \"cli\") { name } c: repository(owner: \"x\", name: \"y\") { name } }"}"#;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(q).unwrap();
    let gz = gz.finish().unwrap();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    for (extra, body) in [(String::new(), &q[..]), ("Content-Encoding: gzip\r\n".to_string(), &gz[..])] {
        let a = c.call("POST", "/graphql", &format!("{auth}{extra}"), body);
        assert_eq!(a.status, 200, "{a:?}");
        assert_eq!(a.json(), serde_json::json!({ "data": { "a": { "name": "r42" }, "b": { "name": "r5" }, "c": null } }));
        assert_eq!(a.header(FENCE_HEADER), Some("pruned"), "{a:?}");
    }
    let tool = tool_calls(&seen);
    assert_eq!(tool.len(), 2, "{tool:?}");
    for (head, body) in &tool {
        assert!(String::from_utf8_lossy(body).contains("{ name  dsbx__t: __typename dsbx__id: databaseId dsbx__vis: visibility}"), "{}", String::from_utf8_lossy(body));
        assert!(head.contains(&format!("\r\nContent-Length: {}\r\n", body.len())) && !head.to_ascii_lowercase().contains("content-encoding"), "{head}");
    }
    let log = rig.log(2);
    assert_eq!(log[1]["reason"], "pruned 1 object outside the repo fence", "{log:?}");

    let a = c.call("POST", "/graphql", &format!("{auth}X-Fail: 1\r\n"), q);
    assert_eq!(a.status, 500, "{a:?}");
    assert_eq!(a.json()["data"]["c"], serde_json::Value::Null, "an error's `data` is pruned too: {a:?}");

    let n = seen.lock().unwrap().len();
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let a = c.call("POST", "/graphql", &auth, br#"{"query":"{ viewer { nope } }"}"#);
    assert_eq!(a.status, 400, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("`User.nope` isn't in the broker's GitHub schema"), "{a:?}");
    assert_eq!(seen.lock().unwrap().len(), n);
}

fn github_lists(head: &str, body: &[u8]) -> Vec<u8> {
    let answer = |v: Value| {
        let s = v.to_string();
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{s}", s.len()).into_bytes()
    };
    let broker = head.contains("User-Agent: devsandbox-broker");
    let path = head.split(' ').nth(1).unwrap();
    let url = |r: &str| format!("https://api.github.com/repos/{r}");
    let repo = |id: u64, r: &str, private: bool| serde_json::json!({ "id": id, "full_name": r, "private": private });
    match path {
        "/graphql" if broker && String::from_utf8_lossy(body).contains("visibility") => answer(serde_json::json!({ "data": {
            "r0": { "databaseId": 5, "visibility": "PUBLIC" },
            "r1": { "databaseId": 42, "visibility": "PRIVATE" },
            "r2": { "databaseId": 6, "visibility": "PRIVATE" },
        } })),
        _ if broker => github_api(head, body),
        p if p.starts_with("/search/issues?") => answer(serde_json::json!({ "total_count": 3, "items": [
            { "n": 1, "repository_url": url("o/r") },
            { "n": 2, "repository_url": url("cli/cli") },
            { "n": 3, "repository_url": url("x/y") },
        ] })),
        "/notifications" => answer(serde_json::json!([
            { "n": 1, "repository": repo(42, "o/r", true) },
            { "n": 2, "repository": repo(5, "cli/cli", false) },
            { "n": 3, "repository": repo(6, "x/y", true) },
        ])),
        "/users/alice/received_events" => answer(serde_json::json!([
            { "n": 1, "public": false, "repo": { "id": 42, "name": "o/r" } },
            { "n": 2, "public": true, "repo": { "id": 5, "name": "cli/cli" } },
            { "n": 3, "public": true, "repo": { "id": 6, "name": "x/y" } },
        ])),
        _ => echo(head, body),
    }
}

#[test]
fn a_repo_less_list_reaches_the_tool_cut_to_the_fence() {
    let (port, seen) = upstream_server(github_lists);
    let rig = Rig::fenced("rest-lists", port);
    covered(&rig);
    let auth = format!("Authorization: token {GH}\r\n");
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let ns = |v: &Value| v.as_array().unwrap().iter().map(|i| i["n"].as_u64().unwrap()).collect::<Vec<_>>();
    let a = c.call("GET", "/search/issues?q=repo:o/r+is:private", &auth, b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!((ns(&a.json()["items"]), &a.json()["total_count"]), (vec![1, 2], &serde_json::json!(3)));
    assert_eq!(a.header(FENCE_HEADER), Some("pruned"), "{a:?}");
    let a = c.call("GET", "/notifications", &auth, b"");
    assert_eq!((a.status, ns(&a.json())), (200, vec![1, 2]), "{a:?}");
    assert_eq!(a.header(FENCE_HEADER), Some("pruned"), "{a:?}");
    let a = c.call("GET", "/users/alice/received_events", &auth, b"");
    assert_eq!((a.status, ns(&a.json())), (200, vec![1, 2]), "{a:?}");
    assert_eq!(a.header(FENCE_HEADER), Some("pruned"), "{a:?}");

    let seen = seen.lock().unwrap();
    let lookups: Vec<String> = seen
        .iter()
        .filter(|(h, b)| h.starts_with("POST /graphql ") && String::from_utf8_lossy(b).contains("visibility"))
        .map(|(h, b)| {
            assert!(h.contains(&format!("\r\nAuthorization: Bearer {TOKEN}\r\n")), "{h}");
            String::from_utf8_lossy(b).into_owned()
        })
        .collect();
    assert_eq!(lookups.len(), 1, "one batched lookup: {lookups:?}");
    for alias in [r#"r0:repository(owner:\"cli\",name:\"cli\")"#, r#"r1:repository(owner:\"o\",name:\"r\")"#, r#"r2:repository(owner:\"x\",name:\"y\")"#] {
        assert!(lookups[0].contains(alias), "the fence's own repo is asked too: {}", lookups[0]);
    }
    assert!(!lookups[0].contains("r3:"), "{}", lookups[0]);
    let log = rig.log(3);
    for line in &log {
        assert_eq!(line["reason"], "pruned 1 item outside the repo fence", "{log:?}");
    }
}

#[test]
fn a_search_outside_the_fence_goes_public_only_or_without_the_credential() {
    let (port, seen) = upstream_server(|head, body| match path(head) {
        "/graphql" if String::from_utf8_lossy(body).contains("visibility") => {
            let vis = match String::from_utf8_lossy(body).contains(r#"name:\"pub\""#) {
                true => r#"{"data":{"r0":{"databaseId":9,"visibility":"PUBLIC"}}}"#,
                false => r#"{"data":{"r0":{"databaseId":8,"visibility":"PRIVATE"}}}"#,
            };
            format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{vis}", vis.len()).into_bytes()
        }
        p if p.starts_with("/search/code?q=needs+auth") => UNAUTHORIZED.to_vec(),
        p if p.starts_with("/search/") => {
            let auth = head.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("-");
            let body = r#"{"total_count":0,"incomplete_results":false,"items":[]}"#;
            format!("HTTP/1.1 200 OK\r\nX-Echo: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
                .into_bytes()
        }
        _ => github_api(head, body),
    });
    let rig = Rig::fenced("search-outside", port);
    covered(&rig);
    let auth = format!("Authorization: token {GH}\r\n");
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let a = c.call("GET", "/search/code?q=repo:x/y+the", &auth, b"");
    assert_eq!((a.status, a.header(FENCE_HEADER)), (200, Some("outside")), "{a:?}");
    assert_eq!(a.header("X-Echo"), Some("-"), "{a:?}");
    let a = c.call("GET", "/search/issues?q=repo:o/r+the", &auth, b"");
    assert_eq!((a.status, a.header(FENCE_HEADER)), (200, None), "{a:?}");
    let a = c.call("GET", "/search/issues?per_page=5&q=org:x+the&sort=updated", &auth, b"");
    assert_eq!((a.status, a.header(FENCE_HEADER)), (200, None), "{a:?}");
    let a = c.call("GET", "/search/code?q=repo:x/pub+the", &auth, b"");
    assert_eq!((a.status, a.header(FENCE_HEADER)), (200, None), "{a:?}");
    let a = c.call("GET", "/search/issues?q=is:private+the", &auth, b"");
    assert_eq!((a.status, a.header(FENCE_HEADER)), (200, Some("outside")), "{a:?}");
    let tool = tool_calls(&seen);
    let [(private_code, _), (scoped, _), (public, _), (public_code, _), (private_issues, _)] = &tool[..] else {
        panic!("{tool:?}")
    };
    for out in [private_code, private_issues] {
        assert!(!out.to_ascii_lowercase().contains("authorization"), "{out}");
    }
    assert!(scoped.starts_with("GET /search/issues?q=repo:o/r+the "), "{scoped}");
    assert!(public.starts_with("GET /search/issues?per_page=5&q=org%3Ax%20the%20is%3Apublic&sort=updated "), "{public}");
    assert!(public_code.starts_with("GET /search/code?q=repo:x/pub+the "), "{public_code}");
    for with in [scoped, public, public_code] {
        assert!(with.contains(&format!("\r\nAuthorization: token {TOKEN}\r\n")), "goes with it: {with}");
    }

    let a = c.call("GET", "/search/code?q=needs+auth", &auth, b"");
    assert_eq!(a.status, 403, "{a:?}");
    let why = a.json()["message"].as_str().unwrap().to_string();
    assert!(why.contains("a search neither scoped to the instance's repo fence (`repo:` qualifiers naming only its repos) nor made public-only goes without a credential, and `api.github.com` answered 401 to it"), "{why}");
    assert!(!why.contains("access.github.repos"), "{why}");
    let a = c.call("GET", "/search/code?q=a&q=b", &auth, b"");
    assert_eq!(a.status, 400, "{a:?}");
    assert_eq!(tool_calls(&seen).len(), 6);
    let log = rig.log(7);
    let verdicts: Vec<_> = log.iter().map(|l| l["verdict"].as_str().unwrap()).collect();
    assert_eq!(verdicts, ["outside", "allow", "allow", "allow", "outside", "refused", "refused"]);
    assert_eq!(log[2]["reason"], PUBLIC_ONLY, "{log:?}");
    assert!(log[3]["reason"].is_null(), "{log:?}");
}

#[test]
fn a_graphql_search_not_scoped_to_the_fence_is_refused_with_nothing_sent() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("search-graphql", port);
    covered(&rig);
    let auth = format!("Authorization: token {GH}\r\n");
    let var = |q: &str| {
        serde_json::json!({ "query": "query($q: String!) { search(query: $q, type: ISSUE) { issueCount } }", "variables": { "q": q } })
            .to_string()
    };
    let literal = |q: &str| serde_json::json!({ "query": format!("{{ search(query: {q:?}, type: ISSUE) {{ issueCount }} }}") }).to_string();
    for body in [literal("repo:o/r x"), var("repo:o/r x")] {
        let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
        assert_eq!(c.call("POST", "/graphql", &auth, body.as_bytes()).status, 200);
    }
    assert_eq!(tool_calls(&seen).len(), 2);
    for body in [literal("secret"), var("secret"), var("repo:o/r OR is:private")] {
        let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
        let a = c.call("POST", "/graphql", &auth, body.as_bytes());
        assert_eq!(a.status, 403, "{a:?}");
        let why = a.json()["message"].as_str().unwrap().to_string();
        assert!(why.contains("isn't scoped to the instance's repo fence: a search names only its repos, by `repo:` qualifiers"), "{why}");
    }
    assert_eq!(tool_calls(&seen).len(), 2, "nothing of a refused call is sent");
}

fn github_answers(head: &str, body: &[u8]) -> Vec<u8> {
    let typed = |ty: &str, s: String| format!("HTTP/1.1 200 OK\r\nContent-Type: {ty}\r\nContent-Length: {}\r\n\r\n{s}", s.len()).into_bytes();
    let path = head.split(' ').nth(1).unwrap();
    let issue = |r: &str| serde_json::json!({ "title": "t", "repository_url": format!("https://api.github.com/repos/{r}") });
    let event = |r: &str| serde_json::json!({ "event": "cross-referenced", "source": { "type": "issue", "issue": issue(r) } });
    let broker = head.contains("User-Agent: devsandbox-broker");
    match path {
        "/graphql" if broker && String::from_utf8_lossy(body).contains("visibility") => typed(
            "application/json",
            serde_json::json!({ "data": {
                "r0": { "databaseId": 42, "visibility": "PRIVATE" },
                "r1": { "databaseId": 6, "visibility": "PRIVATE" },
            } })
            .to_string(),
        ),
        _ if broker => github_api(head, body),
        "/repos/o/r/issues/1/timeline" => {
            typed("application/json; charset=utf-8", serde_json::json!([event("x/y"), event("o/r")]).to_string())
        }
        "/repos/o/r/contents/secret.json" => typed("application/vnd.github.raw", RAW_FILE.into()),
        "/repos/o/r/contents/logo.png" => typed("image/png", RAW_FILE.into()),
        "/repos/o/r/issues/2/timeline" => typed("application/javascript", format!("/**/x({RAW_FILE})")),
        "/repos/o/r/issues/3" => format!(
            "HTTP/1.1 404 Not Found\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{RAW_FILE}",
            RAW_FILE.len()
        )
        .into_bytes(),
        p if p.starts_with("/repos/o/r/issues?n=") => typed("Application/Vnd.GitHub+JSON", "x".repeat(p[20..].parse().unwrap())),
        _ => echo(head, body),
    }
}

const RAW_FILE: &str = r#"{"id":6,"full_name":"x/y","private":true}"#;

#[test]
fn a_rest_answer_reaches_the_tool_scrubbed_of_other_repos() {
    let (port, _) = upstream_server(github_answers);
    let rig = Rig::fenced("rest-scrub", port);
    covered(&rig);
    let auth = format!("Authorization: token {GH}\r\n");
    let mut c = rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let a = c.call("GET", "/repos/o/r/issues/1/timeline", &auth, b"");
    assert_eq!(a.status, 200, "{a:?}");
    assert_eq!(a.json()[0]["source"], serde_json::json!({ "type": "issue", "issue": null }), "{a:?}");
    assert_eq!(a.json()[1]["source"]["issue"]["title"], "t", "{a:?}");
    assert_eq!(a.header(FENCE_HEADER), Some("pruned"), "{a:?}");

    let a = c.call("GET", "/repos/o/r/contents/secret.json", &auth, b"");
    assert_eq!((a.status, String::from_utf8_lossy(&a.body).as_ref()), (200, RAW_FILE), "{a:?}");
    assert_eq!(a.header(FENCE_HEADER), None, "{a:?}");

    let a = c.call("GET", &format!("/repos/o/r/issues?n={}", rewrite::MAX_REWRITE + 1), &auth, b"");
    assert_eq!(a.status, 502, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("too large to check against the repo fence"), "{a:?}");

    let a = c.call("GET", "/repos/o/r/contents/logo.png", &auth, b"");
    assert_eq!((a.status, String::from_utf8_lossy(&a.body).as_ref()), (200, RAW_FILE), "{a:?}");
    let a = c.call("GET", "/repos/o/r/issues/3", &auth, b"");
    assert_eq!((a.status, String::from_utf8_lossy(&a.body).as_ref()), (404, RAW_FILE), "an error page passes: {a:?}");
    let a = c.call("GET", "/repos/o/r/issues/2/timeline", &auth, b"");
    assert_eq!(a.status, 502, "{a:?}");
    assert!(!String::from_utf8_lossy(&a.body).contains("x/y"), "{a:?}");
    let message = a.json()["message"].as_str().unwrap().to_string();
    assert!(message.contains("is `application/javascript`, neither JSON nor raw content"), "{message}");
    let log = rig.log(6);
    assert_eq!(log[0]["reason"], "pruned 1 object outside the repo fence");
    assert_eq!(log[1]["reason"], Value::Null);
    assert_eq!((log[2]["verdict"].as_str(), log[2]["status"].as_u64()), (Some("refused"), Some(502)));
    assert_eq!((log[5]["verdict"].as_str(), log[5]["status"].as_u64()), (Some("refused"), Some(502)));
}

#[test]
fn a_graphql_answer_is_pruned_or_refused() {
    let ids = BTreeSet::from([1]);
    let introspection = BTreeSet::new();
    let write_as = |body: &'static [u8], max: usize, strict: bool, line: &mut Line| {
        let read_fence = ReadFence {
            ids: &ids,
            introspection: &introspection,
            strict,
            shape: None,
            too_large: Refusal::new(502, "refused", "too large to check"),
            unreadable: Refusal::new(502, "refused", "can't be checked"),
        };
        let respond = Respond { read_fence: Some(read_fence), ..respond(&[], None, max, false) };
        let mut out = Vec::new();
        let keep = respond.write(response(Length::Exact(body.len() as u64), &[(FENCE_HEADER, "x")], body), &mut out, line).unwrap();
        (keep, String::from_utf8(out).unwrap())
    };
    let write = |body: &'static [u8], max: usize, line: &mut Line| write_as(body, max, true, line);
    let kept: &'static [u8] = br#"{"data":{"dsbx__t":"Query","r":{"dsbx__t":"Repository","dsbx__id":1,"dsbx__vis":"PRIVATE","n":1}}}"#;
    let mut line = Line::default();
    let (keep, text) = write(kept, 1024, &mut line);
    assert!(keep && text.ends_with("\r\n\r\n{\"data\":{\"r\":{\"n\":1}}}"), "{text}");
    assert!(!text.contains(FENCE_HEADER), "nothing pruned, the upstream's own dropped: {text}");
    assert_eq!(line.reason, None);

    let pruned: &'static [u8] = br#"{"data":{"dsbx__t":"Query","r":{"dsbx__t":"Repository","dsbx__id":2,"dsbx__vis":"PRIVATE"}}}"#;
    let (_, text) = write(pruned, 1024, &mut line);
    assert!(text.contains(&format!("\r\n{FENCE_HEADER}: pruned\r\n")) && text.ends_with("{\"data\":{\"r\":null}}"), "{text}");
    assert_eq!(line.reason.as_deref(), Some("pruned 1 object outside the repo fence"));

    for (body, max, why) in [(&b"<html>"[..], 1024, "can't be checked"), (kept, 8, "too large to check")] {
        let mut line = Line::default();
        let (keep, text) = write(body, max, &mut line);
        assert!(keep && text.starts_with("HTTP/1.1 502 ") && text.contains(why) && !text.contains("dsbx__"), "{text}");
        assert_eq!((line.verdict.as_str(), line.status), ("refused", 502));
    }

    let mut line = Line::default();
    let (_, text) = write_as(b"<html>", 1024, false, &mut line);
    assert!(text.ends_with("\r\n\r\n<html>"), "{text}");
    let (_, text) = write_as(kept, 8, false, &mut line);
    assert!(text.starts_with("HTTP/1.1 502 "), "{text}");
}

#[test]
fn a_repo_list_is_cut_or_refused() {
    let list = policy::RepoList { list: github::lists::List::Notifications, ids: [1].into(), names: BTreeSet::new() };
    let visibility = |_: &[String]| std::collections::BTreeMap::new();
    let write = |body: &'static [u8], max: usize, line: &mut Line| {
        let repos = RepoFilter {
            list: &list,
            visibility: &visibility,
            shape: None,
            too_large: Refusal::new(502, "refused", "too large to cut"),
            unreadable: Refusal::new(502, "refused", "can't be cut"),
        };
        let respond = Respond { repos: Some(repos), ..respond(&[], None, max, false) };
        let mut out = Vec::new();
        respond.write(response(Length::Exact(body.len() as u64), &[], body), &mut out, line).unwrap();
        String::from_utf8(out).unwrap()
    };
    let kept: &'static [u8] = br#"[{"repository":{"id":1,"full_name":"o/r","private":true}}]"#;
    let mut line = Line::default();
    let text = write(kept, 1024, &mut line);
    let body: Value = serde_json::from_str(text.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body, serde_json::from_slice::<Value>(kept).unwrap());
    assert!(!text.contains(FENCE_HEADER), "{text}");
    assert_eq!(line.reason, None);
    for (body, max, why) in [(&b"{}"[..], 1024, "can't be cut"), (kept, 8, "too large to cut")] {
        let mut line = Line::default();
        let text = write(body, max, &mut line);
        assert!(text.starts_with("HTTP/1.1 502 ") && text.contains(why), "{text}");
        assert_eq!((line.verdict.as_str(), line.status), ("refused", 502));
    }
}

#[test]
fn a_rest_answer_is_scrubbed_after_its_list_cut_or_refused() {
    let list = policy::RepoList { list: github::lists::List::Notifications, ids: [1].into(), names: BTreeSet::new() };
    let ids = BTreeSet::from([1]);
    let visibility = |_: &[String]| std::collections::BTreeMap::new();
    let write = |body: &'static [u8], ty: &str, strict: bool, listed: bool, line: &mut Line| {
        let repos = listed.then(|| RepoFilter {
            list: &list,
            visibility: &visibility,
            shape: None,
            too_large: Refusal::new(502, "refused", "too large to cut"),
            unreadable: Refusal::new(502, "refused", "can't be cut"),
        });
        let scrub = Scrub {
            ids: &ids,
            visibility: &visibility,
            strict,
            shape: None,
            too_large: Refusal::new(502, "refused", "too large to check"),
            unreadable: Refusal::new(502, "refused", "can't be checked"),
            not_json: Refusal::new(502, "refused", "not JSON"),
        };
        let respond = Respond { repos, scrub: Some(scrub), ..respond(&[], None, 1024, false) };
        let mut out = Vec::new();
        let length = Length::Exact(body.len() as u64);
        let headers: &[(&str, &str)] = if ty.is_empty() { &[] } else { &[("Content-Type", ty)] };
        respond.write(response(length, headers, body), &mut out, line).unwrap();
        String::from_utf8(out).unwrap()
    };
    let body: &'static [u8] = br#"[{"repository":{"id":2,"full_name":"x/y","private":true}},{"repository":{"id":1,"full_name":"o/r","private":true},"head":{"id":3,"full_name":"a/r","private":true}}]"#;
    let mut line = Line::default();
    let text = write(body, "application/json", true, true, &mut line);
    assert!(text.ends_with(r#"[{"head":null,"repository":{"full_name":"o/r","id":1,"private":true}}]"#), "{text}");
    assert_eq!(text.matches(&format!("\r\n{FENCE_HEADER}: pruned\r\n")).count(), 1, "{text}");
    assert_eq!(line.reason.as_deref(), Some("pruned 1 item and 1 object outside the repo fence"));

    let mut line = Line::default();
    assert!(write(body, "text/plain", true, false, &mut line).ends_with(std::str::from_utf8(body).unwrap()));
    assert!(write(b"<html>", "application/json", true, false, &mut line).starts_with("HTTP/1.1 502 "));
    assert!(write(b"<html>", "application/problem+json", false, false, &mut Line::default()).ends_with("\r\n\r\n<html>"));

    for ty in ["application/vnd.github.raw", "Text/Plain; charset=utf-8", "image/png", "application/x-tar"] {
        let mut line = Line::default();
        assert!(write(body, ty, true, false, &mut line).ends_with(std::str::from_utf8(body).unwrap()), "{ty}");
        assert_eq!(line.reason, None, "{ty}");
    }
    for ty in ["application/javascript", "text/javascript", "image", "image/", ""] {
        let mut line = Line::default();
        let text = write(body, ty, true, false, &mut line);
        assert!(text.starts_with("HTTP/1.1 502 ") && text.contains("not JSON") && !text.contains("x/y"), "{ty}: {text}");
        assert_eq!((line.verdict.as_str(), line.status), ("refused", 502), "{ty}");
    }
    assert!(write(body, "application/javascript", false, false, &mut Line::default()).ends_with(std::str::from_utf8(body).unwrap()));
    assert!(write(b"", "", true, false, &mut Line::default()).starts_with("HTTP/1.1 200 "));
}

#[test]
fn a_presence_body_is_read_before_policy_and_bounded() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("presence-body", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let client = || rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");
    let mut c = client();

    let draft = br#"{"tag_name":"v1","draft":true}"#;
    assert_eq!(c.call("POST", "/repos/o/r/releases", &auth, draft).status, 200, "a draft isn't asked");
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        let p = r.key.presence.clone().unwrap();
        assert_eq!((p.route.as_str(), p.target.as_str()), ("POST /repos/o/r/releases", "v1"));
        assert_eq!(r.key.scope, "releases.write");
        service.asks().answer(&r.id, asks::Answer::Once).unwrap();
    });
    let publish = br#"{"tag_name":"v1"}"#;
    assert_eq!(c.call("POST", "/repos/o/r/releases", &auth, publish).status, 200, "held, then let through once");
    approver.join().unwrap();
    let tool = tool_calls(&seen);
    assert_eq!(tool.iter().map(|(_, b)| b.as_slice()).collect::<Vec<_>>(), [&draft[..], &publish[..]], "sent as read");

    for (extra, body, status, why) in [
        ("Content-Encoding: gzip\r\n", &publish[..], 400, "a body with a `Content-Encoding`"),
        ("", b"tag_name=v1", 400, "a body that isn't strict JSON"),
        ("", br#"{"tag_name":"v0","tag_name":"v1"}"#, 400, "twice in one object"),
    ] {
        let a = client().call("POST", "/repos/o/r/releases", &format!("{auth}{extra}"), body);
        assert_eq!(a.status, status, "{a:?}");
        assert!(a.json()["message"].as_str().unwrap().contains(why), "{:?}", a.json());
    }
    let mut c = client();
    let head = format!(
        "POST /repos/o/r/git/refs HTTP/1.1\r\nHost: api.github.com\r\n{auth}Content-Length: {}\r\n\r\n",
        presence::MAX_BODY + 1
    );
    c.write(head.as_bytes());
    let a = c.read();
    assert_eq!(a.status, 413, "{a:?}");
    assert!(c.closed());
    assert_eq!(tool_calls(&seen).len(), 2, "no refused call went upstream");
}

#[test]
fn a_pull_requests_body_is_read_before_policy_for_its_head() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("pull-head", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let client = || rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");

    let foreign = br#"{"head":"alice:b","base":"main","title":"t"}"#;
    let a = client().call("POST", "/repos/o/r/pulls", &auth, foreign);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("`alice:b` names a branch of `alice`'s fork"), "{:?}", a.json());
    let a = client().call("POST", "/repos/o/r/pulls", &auth, b"head=b");
    assert_eq!(a.status, 400, "{a:?}");
    assert!(tool_calls(&seen).is_empty(), "nothing refused went upstream");

    let own = br#"{ "head": "o:b",  "base": "main", "title": "t" }"#;
    let mut c = client();
    assert_eq!(c.call("POST", "/repos/o/r/pulls", &auth, own).status, 200);
    let tool = tool_calls(&seen);
    assert_eq!(tool.iter().map(|(_, b)| b.as_slice()).collect::<Vec<_>>(), [&own[..]], "sent byte for byte");
    assert!(tool[0].0.starts_with("POST /repos/o/r/pulls HTTP/1.1\r\n"), "{}", tool[0].0);
}

#[test]
fn a_forks_body_is_read_before_policy_for_its_organization() {
    let (port, seen) = upstream_server(github_api);
    let rig = Rig::fenced("fork-org", port);
    let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
    ca.ensure_hosts(&BTreeSet::from(["api.github.com".to_string()])).unwrap();
    let client = || rig.intercept_to("api.github.com", 443, Some("api.github.com"), &[b"http/1.1"]).unwrap();
    let auth = format!("Authorization: token {GH}\r\n");

    let a = client().call("POST", "/repos/o/r/forks", &auth, br#"{"organization":"acme"}"#);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("forks into the organization `acme`"), "{:?}", a.json());
    let a = client().call("POST", "/repos/o/r/forks", &auth, b"[]");
    assert_eq!(a.status, 400, "{a:?}");
    assert!(tool_calls(&seen).is_empty(), "nothing refused went upstream");

    let own = b"{}\n";
    assert_eq!(client().call("POST", "/repos/o/r/forks", &auth, own).status, 200);
    assert_eq!(client().call("POST", "/repos/o/r/forks", &auth, b"").status, 200);
    let tool = tool_calls(&seen);
    assert_eq!(tool.iter().map(|(_, b)| b.as_slice()).collect::<Vec<_>>(), [&own[..], b""], "sent byte for byte");
    assert!(tool[0].0.starts_with("POST /repos/o/r/forks HTTP/1.1\r\n"), "{}", tool[0].0);
}

const STORAGE_AUTH: &str = "RemoteAuth STORAGE-secret-42";
const SIG: &str = "X-Amz-Signature=SIG0123456789";
const BATCH: &str = "/o/r.git/info/lfs/objects/batch";
const DOWNLOAD: &[u8] = br#"{"operation":"download","transfers":["basic"],"objects":[{"oid":"a","size":5}]}"#;
const UPLOAD: &[u8] = br#"{"operation":"upload","transfers":["basic"],"objects":[{"oid":"a","size":5}]}"#;

fn lfs_api(head: &str, body: &[u8]) -> Vec<u8> {
    let auth = head.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("").to_string();
    let actions = match route::lfs_operation(body).unwrap() {
        route::LfsOp::Download => serde_json::json!({ "download": {
            "href": format!("https://storage.test/obj/a?{SIG}"),
            "header": { "Authorization": STORAGE_AUTH, "X-Batch-Auth": auth },
            "expires_in": 600,
        } }),
        route::LfsOp::Upload => serde_json::json!({
            "upload": { "href": "https://storage.test/up/a", "header": { "Authorization": STORAGE_AUTH, "Content-Type": "application/octet-stream" } },
            "verify": { "href": "https://storage.test/verify", "header": { "Authorization": STORAGE_AUTH } },
        }),
    };
    let body = serde_json::json!({ "transfer": "basic", "objects": [{ "oid": "a", "size": 5, "actions": actions }] }).to_string();
    format!("HTTP/1.1 200 OK\r\nContent-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\n\r\n{body}", body.len())
        .into_bytes()
}

fn storage_echo(head: &str, body: &[u8]) -> Vec<u8> {
    let first = head.lines().next().unwrap_or("").to_string();
    let auth = head.lines().find_map(|l| l.strip_prefix("Authorization: ")).unwrap_or("").to_string();
    let reply = format!("{first} with {auth}: {} bytes", body.len());
    format!("HTTP/1.1 200 OK\r\nX-Seen-Auth: {auth}\r\nContent-Length: {}\r\n\r\n{reply}", reply.len()).into_bytes()
}

fn lfs_headers() -> String {
    format!("{}Content-Type: application/vnd.git-lfs+json\r\n", git_basic(GH))
}

fn handle_path(action: &Value) -> String {
    assert!(action.get("header").is_none(), "{action}");
    let href = action["href"].as_str().unwrap();
    href.strip_prefix(&format!("http://127.0.0.1:{LFS_PORT}")).unwrap_or_else(|| panic!("{href}")).to_string()
}

fn hides_storage(text: &str) {
    for hidden in ["STORAGE-secret", "SIG0123456789", "storage.test", TOKEN, GH] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
}

#[test]
fn lfs_transfers_go_through_handles_with_the_stored_header() {
    let (api, api_seen) = upstream_server(lfs_api);
    let (storage, storage_seen) = upstream_server(storage_echo);
    let rig = Rig::lfs("lfs", api, storage);

    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), DOWNLOAD);
    assert_eq!(a.status, 200, "{a:?}");
    hides_storage(&String::from_utf8_lossy(&a.body));
    let action = &a.json()["objects"][0]["actions"]["download"];
    assert_eq!(action["expires_in"], 600);
    let download = handle_path(action);
    let real = String::from_utf8(crate::broker::redact::basic_auth(b"x-access-token", TOKEN.as_bytes())).unwrap();
    {
        let seen = api_seen.lock().unwrap();
        assert!(seen[0].0.contains(&format!("\r\nAuthorization: Basic {real}\r\n")), "{}", seen[0].0);
        assert_eq!(seen[0].1, DOWNLOAD, "the read-ahead body went upstream as sent");
    }

    let mut t = rig.lfs_listener(caller());
    for _ in 0..2 {
        let got = t.call("GET", &download, &git_basic(GH), b"");
        assert_eq!(got.status, 200, "{got:?}");
        hides_storage(&format!("{}{}", got.head, String::from_utf8_lossy(&got.body)));
    }
    {
        let seen = storage_seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "one connection per transfer, the client's kept alive");
        let head = &seen[0].0;
        assert!(head.starts_with(&format!("GET /obj/a?{SIG} HTTP/1.1\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nAuthorization: {STORAGE_AUTH}\r\n")), "{head}");
        assert!(head.contains(&format!("\r\nX-Batch-Auth: Basic {real}\r\n")), "an echoed header is used, not shown: {head}");
        assert!(!head.contains(GH) && head.matches("Authorization:").count() == 1, "{head}");
    }
    let a = rig.lfs_listener(caller()).call("PUT", &download, "", b"bytes");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("`PUT` to an LFS download transfer, which takes `GET`"));

    let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), UPLOAD);
    assert_eq!(a.status, 200, "{a:?}");
    hides_storage(&String::from_utf8_lossy(&a.body));
    let actions = &a.json()["objects"][0]["actions"];
    let (upload, verify) = (handle_path(&actions["upload"]), handle_path(&actions["verify"]));
    let got = rig.lfs_listener(caller()).call("PUT", &upload, "Content-Type: text/plain\r\n", b"hello");
    assert_eq!((got.status, String::from_utf8_lossy(&got.body).ends_with(": 5 bytes")), (200, true), "{got:?}");
    assert_eq!(rig.lfs_listener(caller()).call("POST", &verify, "", br#"{"oid":"a","size":5}"#).status, 200);
    {
        let seen = storage_seen.lock().unwrap();
        let put = seen.iter().find(|(h, _)| h.starts_with("PUT /up/a ")).unwrap();
        assert_eq!(put.1, b"hello");
        assert!(put.0.contains("\r\nContent-Type: application/octet-stream\r\n") && !put.0.contains("text/plain"), "{}", put.0);
        assert!(seen.iter().any(|(h, _)| h.starts_with("POST /verify ")));
    }

    let before = storage_seen.lock().unwrap().len();
    let a = rig.lfs_listener(caller()).call("GET", "/0123456789abcdefABCDEF0123456789", "", b"");
    assert_eq!(a.status, 404, "{a:?}");
    assert_eq!(rig.lfs_listener(caller()).call("GET", &format!("{download}?x=1"), "", b"").status, 404);
    let other = Caller { instance: "other".into(), instance_id: "other-id".into() };
    let a = rig.lfs_listener(other).call("GET", &download, "", b"");
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("leak")), "{a:?}");
    let mut wrong = rig.lfs_listener(caller());
    wrong.host = "127.0.0.1:1".into();
    assert_eq!(wrong.call("GET", &download, "", b"").status, 403);
    assert_eq!(storage_seen.lock().unwrap().len(), before);

    let log = rig.log(11);
    let text = serde_json::to_string(&log).unwrap();
    hides_storage(&text);
    assert!(!text.contains(download.trim_start_matches('/')), "no handle in the log: {text}");
    let routes = |route: &str, verdict: &str| log.iter().filter(|l| l["route"] == route && l["verdict"] == verdict).count();
    assert_eq!(routes("lfs download", "allow"), 2, "{text}");
    assert_eq!(routes("lfs download", "refused"), 1, "{text}");
    assert_eq!((routes("lfs upload", "allow"), routes("lfs verify", "allow")), (1, 1), "{text}");
    assert_eq!((routes("lfs", "refused"), routes("lfs", "leak")), (3, 1), "{text}");
    let l = log.iter().find(|l| l["route"] == "lfs upload").unwrap();
    assert_eq!((l["credential"].as_str(), l["kind"].as_str(), l["incarnation"].as_str()), (Some("github-work"), Some("github"), Some("inc-web-1")));
    let batches: Vec<&Value> = log.iter().filter(|l| l["route"] == "/o/r.git/info/lfs/objects/batch").collect();
    let scopes: Vec<&str> = batches.iter().map(|l| l["scope"].as_str().unwrap()).collect();
    assert_eq!(scopes, ["repo.read", "git.push"]);
}

#[test]
fn lfs_batches_outside_the_fence_or_malformed() {
    let (api, seen) = upstream_server(lfs_api);
    let rig = Rig::lfs("lfs-out", api, 1);
    let outside = "/x/y.git/info/lfs/objects/batch";
    let a = git_client(&rig).call("POST", outside, &lfs_headers(), DOWNLOAD);
    assert_eq!((a.status, a.header("devsandbox-fence")), (200, Some("outside")), "{a:?}");
    assert!(a.json()["objects"][0]["actions"]["download"]["href"].as_str().unwrap().starts_with("https://storage.test/"));
    assert!(!seen.lock().unwrap()[0].0.to_ascii_lowercase().contains("authorization"));

    let a = git_client(&rig).call("POST", outside, &lfs_headers(), UPLOAD);
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["message"].as_str().unwrap().contains("`x/y` is outside the instance's repo fence"));
    for (body, status) in [(&br#"{"operation":"verify"}"#[..], 400), (b"{}", 400), (b"", 400)] {
        let a = git_client(&rig).call("POST", BATCH, &lfs_headers(), body);
        assert_eq!(a.status, status, "{a:?}");
    }
    let mut c = git_client(&rig);
    c.send("POST", BATCH, &format!("{}Content-Length: {}\r\n", lfs_headers(), route::MAX_LFS_BATCH + 1), b"");
    assert_eq!(c.read().status, 413);
    assert_eq!(seen.lock().unwrap().len(), 1, "only the outside download went upstream");
}

#[test]
fn an_lfs_batch_past_the_bound_or_not_json_passes() {
    let store = Mutex::new(lfs::Store::new(10));
    let owner = lfs::Owner { instance: "web-1".into(), instance_id: "web-1-id".into(), incarnation: None };
    let body: &'static [u8] =
        br#"{"objects":[{"actions":{"download":{"href":"https://s.example/a","header":{"Authorization":"x"}}}}]}"#;
    let write = |body: &'static [u8], max: usize, line: &mut Line| {
        let lfs = LfsRewrite { store: &store, owner: owner.clone(), port: LFS_PORT, kind: None, credential: None };
        let respond = Respond { lfs: Some(lfs), ..respond(&[], None, max, false) };
        let mut out = Vec::new();
        respond.write(response(Length::Exact(body.len() as u64), &[], body), &mut out, line).unwrap();
        String::from_utf8(out).unwrap()
    };
    let mut line = Line::default();
    let text = write(body, 1024, &mut line);
    assert!(text.contains(&format!("http://127.0.0.1:{LFS_PORT}/")) && !text.contains("Authorization"), "{text}");
    assert_eq!(line.reason, None);
    let text = write(body, 8, &mut line);
    assert!(text.ends_with(std::str::from_utf8(body).unwrap()), "{text}");
    assert!(line.reason.as_deref().unwrap().contains("not rewritten"));
    let mut line = Line::default();
    assert!(write(b"<html>", 1024, &mut line).ends_with("\r\n\r\n<html>"));
    assert_eq!(store.lock().unwrap().len(), 1);
}

fn response(length: Length, headers: &[(&str, &str)], body: &'static [u8]) -> Response {
    Response {
        status: 200,
        reason: "OK".into(),
        headers: headers.iter().map(|(n, v)| Header { name: n.to_string(), value: v.as_bytes().to_vec() }).collect(),
        length,
        decoded: None,
        body: Box::new(body),
        upgraded: None,
    }
}

fn respond<'a>(listeners: &'a [(String, u16)], fields: Option<&'a [String]>, max: usize, http10: bool) -> Respond<'a> {
    Respond { http10, keep: true, outside: false, secrets: None, listeners, fields, lfs: None, orgs: None, read_fence: None, repos: None, scrub: None, max_rewrite: max }
}

#[test]
fn rewrite_past_its_bound_passes_through() {
    let listeners = vec![("us.sentry.io".to_string(), 29002)];
    let fields = vec!["url".to_string()];
    let body: &'static [u8] = br#"{"url":"https://us.sentry.io/x"}"#;
    let len = body.len().to_string();
    let headers = [("Content-Length", len.as_str()), ("Connection", "x-hop"), ("X-Hop", "1"), ("Keep-Alive", "t")];

    let mut out = Vec::new();
    let mut line = Line::default();
    let keep = respond(&listeners, Some(&fields), 1024, false)
        .write(response(Length::Exact(body.len() as u64), &headers, body), &mut out, &mut line)
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(keep);
    assert!(text.ends_with("\r\n\r\n{\"url\":\"http://127.0.0.1:29002/x\"}"), "{text}");
    assert!(text.contains("Content-Length: 34\r\n"), "{text}");
    assert!(!text.contains("X-Hop") && !text.contains("Keep-Alive") && !text.contains("Connection"), "{text}");
    assert_eq!(line.reason, None);

    let mut out = Vec::new();
    respond(&listeners, Some(&fields), 8, false)
        .write(response(Length::Exact(body.len() as u64), &headers, body), &mut out, &mut line)
        .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.ends_with(&format!("Content-Length: {len}\r\n\r\n{}", String::from_utf8_lossy(body))), "{text}");
    assert!(line.reason.as_deref().unwrap().contains("not rewritten"));

    let mut out = Vec::new();
    respond(&listeners, Some(&fields), 8, false).write(response(Length::Unframed, &[], body), &mut out, &mut line).unwrap();
    let mut r = BufReader::new(&out[..]);
    let raw = head::read_raw_head(&mut r).unwrap().unwrap();
    assert!(String::from_utf8(raw).unwrap().contains("Transfer-Encoding: chunked\r\n"));
    let mut got = Vec::new();
    BodyReader::new(r, Framing::Chunked).read_to_end(&mut got).unwrap();
    assert_eq!(got, body);
}

#[test]
fn unframed_to_http10_closes() {
    let mut out = Vec::new();
    let keep = respond(&[], None, 0, true).write(response(Length::Unframed, &[], b"to the end"), &mut out, &mut Line::default());
    let text = String::from_utf8(out).unwrap();
    assert!(!keep.unwrap());
    assert!(text.contains("Connection: close\r\n\r\nto the end"), "{text}");
}

fn org_filter<'a>(id_of: &'a dyn Fn(&str) -> Option<String>, fields: &'a [String], allowed: &'a [String]) -> OrgFilter<'a> {
    OrgFilter {
        fields,
        allowed,
        id_of,
        shape: None,
        too_large: Refusal::new(502, "refused", "too large to filter"),
        not_a_list: Refusal::new(502, "refused", "nothing to filter"),
    }
}

#[test]
fn an_org_list_is_cut_to_the_fence_or_refused_past_the_bound() {
    let fields = vec!["id".to_string(), "slug".to_string()];
    let allowed = vec!["acme".to_string()];
    let id_of = |slug: &str| (slug == "acme").then(|| "11".to_string());
    let write = |body: &'static [u8], max: usize, line: &mut Line| {
        let respond = Respond { orgs: Some(org_filter(&id_of, &fields, &allowed)), ..respond(&[], None, max, false) };
        let mut out = Vec::new();
        let keep = respond.write(response(Length::Exact(body.len() as u64), &[], body), &mut out, line).unwrap();
        (keep, String::from_utf8(out).unwrap())
    };
    let list: &'static [u8] = br#"[{"slug":"ACME","id":"11"},{"slug":"other","id":"33"},{"id":11},{"id":"33"}]"#;
    let mut line = Line::default();
    let (keep, text) = write(list, 1024, &mut line);
    assert!(keep);
    assert!(text.ends_with("\r\n\r\n[{\"id\":\"11\",\"slug\":\"ACME\"},{\"id\":11}]"), "{text}");
    assert_eq!(line.reason, None);

    let mut line = Line::default();
    let (keep, text) = write(br#"{"orgs":[{"slug":"other"}]}"#, 1024, &mut line);
    assert!(keep && text.starts_with("HTTP/1.1 502 ") && text.contains("nothing to filter") && !text.contains("other"), "{text}");
    assert_eq!((line.verdict.as_str(), line.status), ("refused", 502));

    let mut line = Line::default();
    let (keep, text) = write(list, 8, &mut line);
    assert!(keep);
    assert!(text.starts_with("HTTP/1.1 502 ") && text.contains("too large to filter") && !text.contains("other"), "{text}");
    assert_eq!((line.verdict.as_str(), line.status), ("refused", 502));
}

fn org_rig(tag: &str, port: u16, orgs: &[&str]) -> Rig {
    let claim = private(crate::broker::policy::tests::org_fenced());
    let mut home = home_with(&claim);
    home.get_mut("sentry-work").unwrap().orgs = orgs.iter().map(|s| s.to_string()).collect();
    Rig::with(tag, port, state_with(claim.clone()), home, "sentry-work", &claim)
}

fn mock_sentry(head: &str, _: &[u8]) -> Vec<u8> {
    let ok = |body: &str| format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes();
    let line = head.lines().next().unwrap_or_default();
    match line {
        "GET /api/0/organizations/acme/ HTTP/1.1" => ok(r#"{"id":"11","slug":"acme"}"#),
        "GET /api/0/organizations/ HTTP/1.1" => {
            let body = r#"[{"id":"11","slug":"acme"},{"id":"33","slug":"other"}]"#;
            match head.contains("X-Fail: 1") {
                true => format!("HTTP/1.1 500 Oops\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes(),
                false => ok(body),
            }
        }
        _ => ok("[]"),
    }
}

#[test]
fn an_org_named_by_id_is_resolved_with_the_credential_on_the_calls_upstream() {
    let (port, seen) = upstream_server(mock_sentry);
    let rig = org_rig("org-id", port, &["acme"]);
    let mut c = rig.connect("us.sentry.io");
    let a = c.call("GET", "/api/0/organizations/11/releases/", &bearer(OWN), b"");
    assert_eq!(a.status, 200, "{a:?}");
    let a = c.call("GET", "/api/0/organizations/33/releases/", &bearer(OWN), b"");
    assert_eq!(a.status, 403, "{a:?}");
    assert!(a.json()["detail"].as_str().unwrap().contains("org id `33` is none of the orgs"), "{a:?}");
    let seen = seen.lock().unwrap();
    let heads: Vec<&str> = seen.iter().map(|(h, _)| h.lines().next().unwrap()).collect();
    assert_eq!(heads, ["GET /api/0/organizations/acme/ HTTP/1.1", "GET /api/0/organizations/11/releases/ HTTP/1.1"], "one lookup, cached");
    assert!(seen[0].0.to_ascii_lowercase().contains(&format!("authorization: bearer {}\r\n", TOKEN.to_ascii_lowercase())), "{}", seen[0].0);
    assert!(seen[0].0.contains(&format!("Host: localhost:{port}\r\n")), "{}", seen[0].0);
}

#[test]
fn an_org_list_reaches_the_tool_cut_to_the_fence() {
    let (port, _) = upstream_server(mock_sentry);
    let rig = org_rig("org-list", port, &["acme"]);
    let mut c = rig.connect("sentry.io");
    let a = c.call("GET", "/api/0/organizations/", &bearer(OWN), b"");
    assert_eq!((a.status, a.json()), (200, serde_json::json!([{ "id": "11", "slug": "acme" }])), "{a:?}");
    let a = c.call("GET", "/api/0/organizations/", &format!("{}X-Fail: 1\r\n", bearer(OWN)), b"");
    assert_eq!(a.status, 500, "{a:?}");
    assert_eq!(a.json().as_array().unwrap().len(), 2, "an error passes as it came");
}

const WS_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
pub(crate) const WS_PATH: &str = "/backend-api/codex/responses";

fn ws_accept(key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes());
    String::from_utf8(crate::broker::redact::base64(digest.as_ref())).unwrap()
}

pub(crate) fn read_head_from(r: &mut impl Read) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(r.read(&mut byte).unwrap(), 1, "closed inside a head: {}", String::from_utf8_lossy(&head));
        head.push(byte[0]);
    }
    String::from_utf8(head).unwrap()
}

fn field_of<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (n, v) = l.split_once(": ")?;
        n.eq_ignore_ascii_case(name).then_some(v)
    })
}

pub(crate) enum Ws {
    Answer(&'static str),
    Echo,
    Push(usize),
    Close(&'static [u8]),
    Greet(&'static [u8]),
    Silent,
}

pub(crate) struct WsUpstream {
    pub(crate) port: u16,
    pub(crate) heads: Arc<Mutex<Vec<String>>>,
    pub(crate) ended: std::sync::mpsc::Receiver<Vec<u8>>,
}

pub(crate) fn ws_upstream(mode: Ws) -> WsUpstream {
    use crate::broker::websocket::tests::{bridge, pattern};
    let config = upstream_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let heads: Arc<Mutex<Vec<String>>> = Arc::default();
    let (tx, ended) = std::sync::mpsc::channel();
    let (log, mode) = (heads.clone(), Arc::new(mode));
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { return };
            let (config, log, tx, mode) = (config.clone(), log.clone(), tx.clone(), mode.clone());
            thread::spawn(move || {
                tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
                let mut tls = StreamOwned::new(ServerConnection::new(config).unwrap(), tcp);
                let head = read_head_from(&mut tls);
                log.lock().unwrap().push(head.clone());
                if let Ws::Answer(answer) = *mode {
                    tls.write_all(answer.as_bytes()).unwrap();
                    tls.conn.send_close_notify();
                    let _ = tls.flush();
                    return;
                }
                let key = field_of(&head, "sec-websocket-key").unwrap_or_default();
                let auth = field_of(&head, "authorization").unwrap_or_default();
                let switched = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nSec-WebSocket-Extensions: permessage-deflate\r\nX-Echo: {auth}\r\n\r\n",
                    ws_accept(key)
                );
                let greeting = match *mode {
                    Ws::Greet(bytes) => bytes,
                    _ => b"",
                };
                tls.write_all(&[switched.as_bytes(), greeting].concat()).unwrap();
                tls.flush().unwrap();
                let StreamOwned { conn, sock } = tls;
                let (app, pumped) = bridge(conn, sock, Vec::new());
                app.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
                let mut got = Vec::new();
                match &*mode {
                    Ws::Echo | Ws::Greet(_) => {
                        let _ = io::copy(&mut &app, &mut &app);
                    }
                    Ws::Push(n) => {
                        let mut w = app.try_clone().unwrap();
                        let push = pattern(2, *n);
                        let pushing = thread::spawn(move || w.write_all(&push));
                        let _ = (&app).read_to_end(&mut got);
                        let _ = pushing.join();
                    }
                    Ws::Close(bytes) => {
                        (&app).write_all(bytes).unwrap();
                        app.shutdown(std::net::Shutdown::Write).unwrap();
                        let _ = (&app).read_to_end(&mut got);
                    }
                    Ws::Silent => {
                        let _ = (&app).read_to_end(&mut got);
                    }
                    Ws::Answer(_) => unreachable!(),
                }
                drop(app);
                let _ = pumped.join();
                let _ = tx.send(got);
            });
        }
    });
    WsUpstream { port, heads, ended }
}

fn ws_rig(tag: &str, port: u16, idle: Duration) -> Rig {
    ws_rig_aged(tag, port, idle, crate::broker::websocket::MAX_SESSION)
}

fn ws_rig_aged(tag: &str, port: u16, idle: Duration, max: Duration) -> Rig {
    let claim = crate::credentials::builtin::by_kind("chatgpt").unwrap().clone();
    let mut state = State::default();
    let claims = |p: &str| crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[p]);
    state.instances.insert("web-1".into(), crate::broker::policy::tests::instance("web-1", claims(CODEX_PHANTOM)));
    state.instances.insert("other".into(), crate::broker::policy::tests::instance("other", claims(CODEX_FOREIGN)));
    let mut entry = home::Entry::new("chatgpt", Some(vec!["work".into()]));
    entry.approve(home::Version::of(&claim));
    let home = Home::from([("chatgpt".to_string(), entry)]);
    let authority = format!("localhost:{port}");
    let rig = Rig::with_idle(tag, port, state, home, "chatgpt", &claim, idle, |s| {
        s.with_private_host("chatgpt.com", &authority).with_notify(|_, _| {}).with_max_session(max)
    });
    rig.service.leaf("chatgpt.com").unwrap();
    rig.service.leaf("auth.openai.com").unwrap();
    rig
}

pub(crate) fn handshake(phantom: &str) -> String {
    format!(
        "Authorization: Bearer {phantom}\r\nchatgpt-account-id: acct-1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {WS_KEY}\r\nSec-WebSocket-Version: 13\r\n\
         Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits\r\nOpenAI-Beta: responses_websockets=2026-02-06\r\n"
    )
}

type WsTls = StreamOwned<ClientConnection, UnixStream>;

fn ws_tls(rig: &Rig, host: &str) -> WsTls {
    rig.tls_as(caller(), host, 443, Some(host), &[b"http/1.1"]).unwrap()
}

fn ws_send(tls: &mut WsTls, host: &str, method: &str, path: &str, fields: &str, body: &[u8]) {
    let head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{fields}\r\n");
    tls.write_all(&[head.as_bytes(), body].concat()).unwrap();
    tls.flush().unwrap();
}

fn ws_answer(tls: &mut WsTls) -> Answer {
    let head = read_head_from(tls);
    let status = head[9..12].parse().unwrap();
    let mut a = Answer { status, head, body: Vec::new() };
    a.body.resize(a.header("content-length").map_or(0, |n| n.parse().unwrap()), 0);
    tls.read_exact(&mut a.body).unwrap();
    a
}

fn ws_closed(tls: &mut WsTls) -> bool {
    matches!(tls.read(&mut [0u8; 1]), Ok(0))
}

fn ws_open(rig: &Rig, phantom: &str) -> (String, UnixStream) {
    ws_open_with(rig, phantom, b"")
}

fn ws_open_with(rig: &Rig, phantom: &str, first: &[u8]) -> (String, UnixStream) {
    let mut tls = ws_tls(rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(phantom), first);
    let head = read_head_from(&mut tls);
    assert!(head.starts_with("HTTP/1.1 101 Switching Protocols\r\n"), "{head}");
    let StreamOwned { conn, sock } = tls;
    let (app, _) = crate::broker::websocket::tests::bridge(conn, sock, Vec::new());
    app.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    (head, app)
}

#[test]
fn a_websocket_handshake_goes_upstream_with_the_real_token_and_is_relayed_both_ways_at_once() {
    use crate::broker::websocket::tests::pattern;
    assert_eq!(ws_accept(WS_KEY), "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=", "RFC 6455's example");
    let down = 8 << 20;
    let up = ws_upstream(Ws::Push(down));
    let rig = ws_rig("ws-switch", up.port, Duration::from_secs(10));
    let (head, app) = ws_open(&rig, CODEX_PHANTOM);
    assert_eq!(field_of(&head, "sec-websocket-accept"), Some(ws_accept(WS_KEY).as_str()), "{head}");
    assert_eq!((field_of(&head, "upgrade"), field_of(&head, "connection")), (Some("websocket"), Some("Upgrade")), "{head}");
    assert_eq!(field_of(&head, "sec-websocket-extensions"), Some("permessage-deflate"), "{head}");
    let masked = format!("Bearer {}", "*".repeat(TOKEN.len()));
    assert_eq!(field_of(&head, "x-echo"), Some(masked.as_str()), "the 101's fields are masked as any answer's");

    let sent = pattern(1, 8 << 20);
    let mut w = app.try_clone().unwrap();
    let sending = sent.clone();
    let writer = thread::spawn(move || w.write_all(&sending).unwrap());
    let mut got = vec![0u8; down];
    (&app).read_exact(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == pattern(2, down), "the upstream's bytes, all of them in order, while the client's went up");
    app.shutdown(std::net::Shutdown::Write).unwrap();
    let received = up.ended.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(received == sent, "the client's bytes, all of them in order: {} of {}", received.len(), sent.len());

    let heads = up.heads.lock().unwrap();
    assert_eq!(heads.len(), 1);
    let h = &heads[0];
    assert!(h.starts_with(&format!("GET {WS_PATH} HTTP/1.1\r\n")), "{h}");
    for field in [
        format!("Authorization: Bearer {TOKEN}"),
        "chatgpt-account-id: acct-1".into(),
        format!("Sec-WebSocket-Key: {WS_KEY}"),
        "Sec-WebSocket-Version: 13".into(),
        "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits".into(),
        "OpenAI-Beta: responses_websockets=2026-02-06".into(),
        "Connection: Upgrade".into(),
        "Upgrade: websocket".into(),
    ] {
        assert!(h.contains(&format!("\r\n{field}\r\n")), "`{field}` not in {h}");
    }
    assert!(!h.contains(CODEX_PHANTOM) && !h.contains("Connection: close"), "{h}");

    let log = rig.log(1);
    assert_eq!(log.len(), 1, "one line, at the open: {log:?}");
    let l = &log[0];
    assert_eq!((l["verdict"].as_str(), l["status"].as_u64(), l["scope"].as_str(), l["phantom"].as_str()), (Some("allow"), Some(101), Some("model"), Some("own")));
    assert_eq!((l["method"].as_str(), l["route"].as_str(), l["kind"].as_str(), l["credential"].as_str()), (Some("GET"), Some(WS_PATH), Some("chatgpt"), Some("chatgpt")));
}

#[test]
fn a_websocket_echoes_and_either_side_closing_ends_the_other() {
    use crate::broker::websocket::tests::{pattern, read_all};
    let up = ws_upstream(Ws::Echo);
    let rig = ws_rig("ws-echo", up.port, Duration::from_secs(10));
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    let sent = pattern(3, 4 << 20);
    let mut w = app.try_clone().unwrap();
    let sending = sent.clone();
    let writer = thread::spawn(move || w.write_all(&sending).unwrap());
    let mut got = vec![0u8; sent.len()];
    (&app).read_exact(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == sent, "echoed whole and in order");
    app.shutdown(std::net::Shutdown::Write).unwrap();
    up.ended.recv_timeout(Duration::from_secs(30)).expect("the client's close ends the upstream's side");
    assert!(read_all(app).join().unwrap().is_empty());

    let up = ws_upstream(Ws::Close(b"bye"));
    let rig = ws_rig("ws-upstream-closes", up.port, Duration::from_secs(10));
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    assert_eq!(read_all(app).join().unwrap(), b"bye", "what the upstream sent, then the end");
    up.ended.recv_timeout(Duration::from_secs(30)).unwrap();
}

#[test]
fn a_websocket_where_no_byte_moves_for_the_idle_bound_is_closed() {
    use crate::broker::websocket::tests::read_all;
    let up = ws_upstream(Ws::Silent);
    let rig = ws_rig("ws-idle", up.port, Duration::from_millis(500));
    let started = std::time::Instant::now();
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    assert!(read_all(app).join().unwrap().is_empty());
    up.ended.recv_timeout(Duration::from_secs(10)).expect("the upstream's side is closed too");
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(500) && took < Duration::from_secs(10), "{took:?}");
}

#[test]
fn any_other_upgrade_is_refused_at_its_head_as_before_and_never_dialed() {
    let up = ws_upstream(Ws::Echo);
    let rig = ws_rig("ws-refused", up.port, Duration::from_secs(10));
    let refused = |a: &Answer, what: &str| {
        assert_eq!(a.status, 400, "{what}: {a:?}");
        assert!(String::from_utf8_lossy(&a.body).contains("protocol upgrades are not brokered"), "{what}: {a:?}");
        assert_eq!(a.header("connection"), Some("close"), "{what}: {a:?}");
    };
    let ws = handshake(CODEX_PHANTOM);
    for (what, host, method, path, fields, body) in [
        ("a route not in the claim's `websocket`", "chatgpt.com", "GET", "/backend-api/codex/models", ws.clone(), &b""[..]),
        ("a POST", "chatgpt.com", "POST", WS_PATH, ws.clone(), b""),
        ("a body", "chatgpt.com", "GET", WS_PATH, format!("{ws}Content-Length: 2\r\n"), b"hi"),
        ("h2c", "chatgpt.com", "GET", WS_PATH, ws.replace("Upgrade: websocket", "Upgrade: h2c"), b""),
        ("an auth host", "auth.openai.com", "GET", WS_PATH, ws.clone(), b""),
    ] {
        let mut tls = ws_tls(&rig, host);
        ws_send(&mut tls, host, method, path, &fields, body);
        refused(&ws_answer(&mut tls), what);
        assert!(ws_closed(&mut tls), "{what}");
    }

    let base = Rig::new("ws-base-url", up.port);
    let mut c = base.connect("sentry.io");
    let a = c.call("GET", "/api/0/", &format!("{}{}", bearer(OWN), handshake(OWN).split_once("\r\n").unwrap().1), b"");
    refused(&a, "base-URL mode");
    assert!(c.closed());
    assert!(up.heads.lock().unwrap().is_empty(), "none dialed");
}

#[test]
fn an_upstream_answer_other_than_101_is_relayed_and_the_connection_closes() {
    let up = ws_upstream(Ws::Answer("HTTP/1.1 426 Upgrade Required\r\nContent-Type: text/plain\r\nContent-Length: 5\r\n\r\nnope!"));
    let rig = ws_rig("ws-426", up.port, Duration::from_secs(10));
    let mut tls = ws_tls(&rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
    let a = ws_answer(&mut tls);
    assert_eq!((a.status, a.body.as_slice(), a.header("connection")), (426, &b"nope!"[..], Some("close")), "{a:?}");
    assert!(a.header("upgrade").is_none(), "{a:?}");
    assert!(ws_closed(&mut tls));
    assert_eq!(up.heads.lock().unwrap().len(), 1);
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["status"].as_u64()), (Some("allow"), Some(426)));
}

#[test]
fn a_websocket_handshake_is_decided_like_any_call() {
    use crate::broker::websocket::tests::read_all;
    let up = ws_upstream(Ws::Echo);
    let rig = ws_rig("ws-policy", up.port, Duration::from_secs(10));
    let mut tls = ws_tls(&rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_FOREIGN), b"");
    let a = ws_answer(&mut tls);
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("leak")), "{a:?}");
    assert!(ws_closed(&mut tls));

    rig.config("[sandbox.web]\nfolder = \".\"\n[sandbox.web.access.chatgpt]\nask = [\"model\"]\n");
    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let first = first_pending(service.asks());
        assert_eq!((first.key.scope.as_str(), first.method.as_str(), first.route.as_str()), ("model", "GET", WS_PATH));
        service.asks().answer(&first.id, asks::Answer::Once).unwrap();
        let second = first_pending(service.asks());
        service.asks().answer(&second.id, asks::Answer::Deny).unwrap();
    });
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    (&app).write_all(b"held, then through").unwrap();
    let mut got = [0u8; 18];
    (&app).read_exact(&mut got).unwrap();
    assert_eq!(&got, b"held, then through");
    app.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(read_all(app).join().unwrap().is_empty());

    let mut tls = ws_tls(&rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
    let a = ws_answer(&mut tls);
    approver.join().unwrap();
    assert_eq!((a.status, a.json()["devsandbox"]["verdict"].as_str()), (403, Some("denied")), "{a:?}");
    assert!(ws_closed(&mut tls));
    assert_eq!(up.heads.lock().unwrap().len(), 1, "only the approved handshake went upstream");
}

#[test]
fn bytes_sent_right_behind_a_head_go_first_both_ways() {
    use crate::broker::websocket::tests::read_all;
    let up = ws_upstream(Ws::Greet(b"greeting in the 101's own write;"));
    let rig = ws_rig("ws-early", up.port, Duration::from_secs(10));
    let (head, app) = ws_open_with(&rig, CODEX_PHANTOM, b"first frame in the handshake's own write;");
    assert!(!head.contains("greeting"), "{head}");
    (&app).write_all(b" then more").unwrap();
    let want = b"greeting in the 101's own write;first frame in the handshake's own write; then more";
    let mut got = vec![0u8; want.len()];
    (&app).read_exact(&mut got).unwrap();
    assert_eq!(String::from_utf8_lossy(&got), String::from_utf8_lossy(want), "the upstream's greeting, then the client's bytes echoed in order");
    app.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(read_all(app).join().unwrap().is_empty());
    up.ended.recv_timeout(Duration::from_secs(30)).unwrap();
}

#[test]
fn a_busy_websocket_is_closed_at_its_maximum_age() {
    use crate::broker::websocket::tests::read_all;
    let up = ws_upstream(Ws::Echo);
    let max = Duration::from_millis(700);
    let rig = ws_rig_aged("ws-aged", up.port, Duration::from_secs(10), max);
    let started = std::time::Instant::now();
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    let mut w = app.try_clone().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let ticking = thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) && w.write_all(b".").is_ok() {
            thread::sleep(Duration::from_millis(50));
        }
    });
    let echoed = read_all(app).join().unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    ticking.join().unwrap();
    let took = started.elapsed();
    assert!(!echoed.is_empty() && took >= max && took < Duration::from_secs(10), "{} bytes echoed, {took:?}", echoed.len());
    up.ended.recv_timeout(Duration::from_secs(10)).expect("the upstream's side is closed too");
}

#[test]
fn a_handshake_when_state_toml_cant_be_read_gets_the_503_any_call_gets() {
    let up = ws_upstream(Ws::Echo);
    let rig = ws_rig("ws-no-state", up.port, Duration::from_secs(10));
    let mut tls = ws_tls(&rig, "chatgpt.com");
    std::fs::write(rig.dir.join("data/state.toml"), "not = [toml").unwrap();
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
    let a = ws_answer(&mut tls);
    assert_eq!((a.status, a.header("connection")), (503, Some("close")), "{a:?}");
    assert!(ws_closed(&mut tls));
    assert!(up.heads.lock().unwrap().is_empty());
}

#[test]
fn a_placed_instance_reads_the_access_table_its_placer_sent_over_its_copys() {
    let data = std::env::temp_dir().join(format!("dsv-broker-placer-access-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let copy = data.join("copy");
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::write(copy.join("devsandboxes.toml"), "[sandbox.web]\nimage = \"x\"\n[sandbox.web.access.sentry]\nscopes = [\"own:copy\"]\n").unwrap();
    let registry = asks::Registry::new(data.clone());
    let grants = Grants::new(&registry);
    let files = Files { data: &data, github: None, orgs: None, grants: &grants, placement: false };
    let mut inst = crate::broker::policy::tests::instance("web-1", Vec::new());
    inst.config_dir = Some(copy);
    assert_eq!(files.access(&inst, "sentry").unwrap().unwrap().scopes, ["own:copy"], "none received: its copy's");
    let sent = Access { scopes: vec!["project:read".into()], ..Access::default() };
    inst.placer_access = Some(BTreeMap::from([("sentry".to_string(), sent.clone())]));
    assert_eq!(files.access(&inst, "sentry").unwrap(), Some(sent), "the placer's, over its copy's");
    assert_eq!(files.access(&inst, "github").unwrap(), None, "a kind the placer's table leaves out has none");
    inst.config_dir = None;
    assert!(files.access(&inst, "sentry").is_ok(), "the copy isn't read");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn an_instances_declared_profiles_come_from_its_config_never_a_placed_ones_nor_an_unreadable_one() {
    let data = std::env::temp_dir().join(format!("dsv-broker-declared-profiles-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    let root = data.join("root");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("devsandboxes.toml"), "[profiles.work]\n[profiles.personal]\n[sandbox.web]\nimage = \"x\"\n").unwrap();
    let registry = asks::Registry::new(data.clone());
    let grants = Grants::new(&registry);
    let files = Files { data: &data, github: None, orgs: None, grants: &grants, placement: false };
    let mut inst = crate::broker::policy::tests::instance("web-1", Vec::new());
    inst.config_dir = Some(root.clone());
    assert_eq!(files.declared_profiles(&inst), ["personal", "work"]);
    inst.placer_access = Some(BTreeMap::new());
    assert!(files.declared_profiles(&inst).is_empty(), "the worker's record of a placed instance: its config is the placer's");
    inst.placer_access = None;
    std::fs::write(root.join("devsandboxes.toml"), "not = [toml").unwrap();
    assert!(files.declared_profiles(&inst).is_empty());
    inst.config_dir = None;
    assert!(files.declared_profiles(&inst).is_empty());
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn the_known_profiles_count_this_hosts_placements_holding_claims() {
    let data = std::env::temp_dir().join(format!("dsv-broker-known-placed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&data);
    std::fs::create_dir_all(&data).unwrap();
    let registry = asks::Registry::new(data.clone());
    let grants = Grants::new(&registry);
    let files = Files { data: &data, github: None, orgs: None, grants: &grants, placement: false };
    assert_eq!(files.known(&State::default()), home::Known::default());
    let placed = r#"{"version":VERSION,"placements":[{"id":"P-1","machine":"box","instance":"web-2","sandbox":"web","root":"/w","profile":"work",
        "claims":[{"kind":"anthropic","features":[],"version":"v","claim":"","phantom":"p"}]}]}"#;
    let placed = placed.replace("VERSION", &crate::serve::fleet::placements::VERSION.to_string());
    std::fs::write(data.join("placements.json"), placed).unwrap();
    let known = files.known(&State::default());
    assert_eq!(known.profiles.into_iter().collect::<Vec<_>>(), ["work"]);
    let shared = home::Home::from([("anthropic".to_string(), home::Entry::new("anthropic", None))]);
    let known = files.known(&State::default());
    let target = home::login_target(&shared, "anthropic", None, Some("personal"), &known).unwrap();
    assert_eq!(target.key.to_string(), "anthropic@personal", "a local personal login leaves the placed `work` instance's secret");
    let _ = std::fs::remove_dir_all(&data);
}

#[test]
fn a_refusal_decided_on_the_placer_names_its_command_there() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-todo", port);
    assert!(Store::in_data(&placer.dir.join("data")).remove("github-work").unwrap());
    let a = served_placed(&placer, &placing, "github.com", fetch("o/r", "git-upload-pack").as_bytes());
    assert_eq!(a.status, 403, "{a:?}");
    let text = String::from_utf8_lossy(&a.body);
    assert!(
        text.contains("no secret is stored for credential `github-work` (devsandbox login github-work on the member that placed this sandbox)"),
        "{text}"
    );
    assert!(tool_calls(&seen).is_empty());

    let local = Rig::fenced("local-todo", port);
    assert!(Store::in_data(&local.dir.join("data")).remove("github-work").unwrap());
    let a = git_client(&local).call("GET", FETCH_O_R, &git_headers(), b"");
    let text = String::from_utf8(a.body).unwrap();
    assert!(text.contains("(devsandbox login github-work)\n"), "a local instance's says it as is: {text}");
}

#[test]
fn an_instances_relays_past_its_cap_are_a_503_until_one_ends() {
    let (port, _) = upstream_server(echo);
    let held: Arc<Mutex<Vec<UnixStream>>> = Arc::default();
    let into = held.clone();
    let relay: placed::Relay = Arc::new(move |_, _| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        into.lock().unwrap().push(theirs);
        Ok(ours)
    });
    let rig = github_worker_with("placed-cap", port, instance::ClaimState::Granted, Some(relay), |s| s.with_max_relays(2));
    let waiting_for = |n: usize| {
        for _ in 0..500 {
            if held.lock().unwrap().len() == n {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("{n} relays never opened");
    };
    let mut first = git_client(&rig);
    first.send("GET", FETCH_O_R, &git_headers(), b"");
    waiting_for(1);
    let mut second = git_client(&rig);
    second.send("GET", FETCH_O_R, &git_headers(), b"");
    waiting_for(2);
    let a = git_client(&rig).call("GET", FETCH_O_R, &git_headers(), b"");
    assert_eq!((a.status, a.header("retry-after")), (503, Some("30")), "{a:?}");
    let text = String::from_utf8(a.body).unwrap();
    assert!(text.contains("this sandbox already has 2 calls in flight to the member that placed it"), "{text}");
    assert_eq!(git_client(&rig).call("GET", "/x/y.git/info/refs?service=git-upload-pack", "", b"").status, 200, "its own calls aren't capped");

    let one = held.lock().unwrap().remove(0);
    (&one).write_all(PLACER_ANSWER).unwrap();
    drop(one);
    assert_eq!(first.read().status, 200);
    let instance = &rig.state.instances["web-1"].instance_id;
    let ended = (0..500).any(|_| {
        thread::sleep(Duration::from_millis(10));
        rig.service.relays.take(instance, 2).is_some()
    });
    assert!(ended, "the first call still counts though its answer was read");
    let mut third = git_client(&rig);
    third.send("GET", FETCH_O_R, &git_headers(), b"");
    waiting_for(2);
    held.lock().unwrap().clear();
    assert_eq!(second.read().status, 503, "a placer that closes unanswered");
    assert_eq!(third.read().status, 503);
}

#[test]
fn a_relayed_call_the_sandbox_drops_leaves_one_worker_line() {
    let (port, _) = upstream_server(echo);
    let sent: Relayed = Arc::default();
    let rig = github_worker("placed-eof", port, instance::ClaimState::Granted, Some(recording(PLACER_ANSWER, sent.clone())));
    let mut tls = git_tls(&rig);
    let head = format!("POST /o/r.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: 100\r\n\r\n0123456789", git_basic(GH));
    tls.write_all(head.as_bytes()).unwrap();
    tls.conn.send_close_notify();
    tls.flush().unwrap();
    tls.sock.shutdown(std::net::Shutdown::Write).unwrap();
    let log = rig.log(1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.log(1).len(), 1, "{log:?}");
    assert_eq!(log[0]["verdict"], "error", "{}", log[0]);
    assert!(log[0]["reason"].as_str().unwrap().starts_with("the sandbox's end of the call failed"), "{}", log[0]);

    let (go, gate) = std::sync::mpsc::channel::<()>();
    let gate = Arc::new(Mutex::new(gate));
    let relay: placed::Relay = Arc::new(move |_, _| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let gate = gate.clone();
        thread::spawn(move || {
            let _ = head::read_raw_head(&mut BufReader::new(&theirs));
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
            let _ = (&theirs).write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = std::io::copy(&mut &theirs, &mut std::io::sink());
        });
        Ok(ours)
    });
    let rig = github_worker("placed-continue", port, instance::ClaimState::Granted, Some(relay));
    let mut tls = git_tls(&rig);
    let head = format!(
        "POST /o/r.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: 10\r\nExpect: 100-continue\r\n\r\n",
        git_basic(GH)
    );
    tls.write_all(head.as_bytes()).unwrap();
    tls.flush().unwrap();
    thread::sleep(Duration::from_millis(200));
    drop(tls);
    go.send(()).unwrap();
    let log = rig.log(1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(rig.log(1).len(), 1, "{log:?}");
    assert_eq!(log[0]["verdict"], "error", "{}", log[0]);
}

const PLACER_101: &str =
    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: from-the-placer\r\n\r\n";

type CredHeads = Arc<Mutex<Vec<String>>>;

fn ws_cred(serve: impl Fn(UnixStream) + Send + Sync + 'static) -> (placed::Relay, CredHeads) {
    let heads: CredHeads = Arc::default();
    let (into, serve) = (heads.clone(), Arc::new(serve));
    let relay: placed::Relay = Arc::new(move |_, _| {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (into, serve) = (into.clone(), serve.clone());
        thread::spawn(move || {
            theirs.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
            into.lock().unwrap().push(read_head_from(&mut &theirs));
            serve(theirs);
        });
        Ok(ours)
    });
    (relay, heads)
}

fn ws_worker(tag: &str, port: u16, idle: Duration, max: Duration, relay: placed::Relay) -> Rig {
    let claim = crate::credentials::builtin::by_kind("chatgpt").unwrap().clone();
    let mut claims = crate::broker::policy::tests::claims(std::slice::from_ref(&claim), &[CODEX_PHANTOM]);
    claims[0].state = Some(instance::ClaimState::Granted);
    let mut inst = crate::broker::policy::tests::instance("web-1", claims);
    inst.placement = Some(PLACEMENT.into());
    let mut state = State::default();
    state.instances.insert("web-1".into(), inst);
    let authority = format!("localhost:{port}");
    let rig = Rig::with_idle(tag, port, state, Home::new(), "unused", &claim, idle, |s| {
        s.with_private_host("chatgpt.com", &authority).with_notify(|_, _| {}).with_max_session(max).with_max_relays(1).with_relay(relay)
    });
    rig.service.leaf("chatgpt.com").unwrap();
    rig
}

fn ws_placer(tag: &str, port: u16) -> (Rig, Arc<Placing>) {
    let claim = crate::credentials::builtin::by_kind("chatgpt").unwrap().clone();
    let mut entry = home::Entry::new("chatgpt", Some(vec!["work".into()]));
    entry.approve(home::Version::of(&claim));
    let home = Home::from([("chatgpt".to_string(), entry)]);
    let authority = format!("localhost:{port}");
    let rig = Rig::with_service(tag, port, State::default(), home, "chatgpt", &claim, |s| {
        s.with_private_host("chatgpt.com", &authority).with_notify(|_, _| {})
    });
    let placing = Placing::of(&rig.dir.join("cfg"), &claim, CODEX_PHANTOM);
    (rig, placing)
}

#[test]
fn a_placed_websocket_handshake_goes_over_cred_and_its_session_rides_that_stream() {
    use crate::broker::websocket::tests::{pattern, read_all};
    let up = ws_upstream(Ws::Echo);
    let (done, ended) = std::sync::mpsc::channel();
    let done = Mutex::new(done);
    let (relay, heads) = ws_cred(move |s| {
        (&s).write_all(format!("{PLACER_101}greeting;").as_bytes()).unwrap();
        let _ = io::copy(&mut &s, &mut &s);
        let _ = done.lock().unwrap().send(());
    });
    let rig = ws_worker("placed-ws", up.port, Duration::from_secs(10), crate::broker::websocket::MAX_SESSION, relay);
    let (head, app) = ws_open_with(&rig, CODEX_PHANTOM, b"first;");
    assert_eq!(field_of(&head, "sec-websocket-accept"), Some("from-the-placer"), "the placer's 101 as it sent it: {head}");

    let sent = pattern(5, 4 << 20);
    let mut w = app.try_clone().unwrap();
    let sending = sent.clone();
    let writer = thread::spawn(move || w.write_all(&sending).unwrap());
    let mut got = vec![0u8; "greeting;first;".len() + sent.len()];
    (&app).read_exact(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == [&b"greeting;first;"[..], &sent].concat(), "the placer's bytes first, then the tool's echoed whole and in order");

    let mut tls = ws_tls(&rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
    let a = ws_answer(&mut tls);
    assert_eq!((a.status, a.header("retry-after")), (503, Some("30")), "the session holds the instance's one relay: {a:?}");

    app.shutdown(std::net::Shutdown::Write).unwrap();
    ended.recv_timeout(Duration::from_secs(30)).expect("the tool's close ends the CRED stream");
    assert!(read_all(app).join().unwrap().is_empty());
    let reopened = (0..100).any(|_| {
        let mut tls = ws_tls(&rig, "chatgpt.com");
        ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
        let switched = read_head_from(&mut tls).starts_with("HTTP/1.1 101 ");
        if !switched {
            thread::sleep(Duration::from_millis(100));
        }
        switched
    });
    assert!(reopened, "the relay is given back at the session's end");

    let heads = heads.lock().unwrap();
    let h = &heads[0];
    assert!(h.starts_with(&format!("GET {WS_PATH} HTTP/1.1\r\nHost: chatgpt.com\r\n")), "{h}");
    for field in [
        format!("Authorization: Bearer {CODEX_PHANTOM}"),
        "Upgrade: websocket".into(),
        format!("Sec-WebSocket-Key: {WS_KEY}"),
        "Sec-WebSocket-Version: 13".into(),
        "Sec-WebSocket-Extensions: permessage-deflate; client_max_window_bits".into(),
    ] {
        assert!(h.contains(&format!("\r\n{field}\r\n")), "`{field}` not in {h}");
    }
    assert!(h.ends_with("\r\nConnection: Upgrade\r\n\r\n") && !h.contains("close"), "{h}");
    assert!(up.heads.lock().unwrap().is_empty(), "nothing reached the upstream from the worker");

    let log = rig.log(3);
    let lines: Vec<(&str, u64)> = log.iter().map(|l| (l["verdict"].as_str().unwrap(), l["status"].as_u64().unwrap())).collect();
    assert_eq!(lines[..2], [("relayed", 101), ("refused", 503)], "the session's line at its open: {log:?}");
    assert_eq!((log[0]["kind"].as_str(), log[0]["phantom"].as_str(), log[0]["route"].as_str()), (Some("chatgpt"), Some("own"), Some(WS_PATH)));
}

#[test]
fn a_placed_websocket_is_closed_at_the_idle_and_age_bounds() {
    use crate::broker::websocket::tests::read_all;
    let (done, ended) = std::sync::mpsc::channel();
    let done = Mutex::new(done);
    let (relay, _) = ws_cred(move |s| {
        (&s).write_all(PLACER_101.as_bytes()).unwrap();
        let _ = (&s).read_to_end(&mut Vec::new());
        let _ = done.lock().unwrap().send(());
    });
    let idle = Duration::from_millis(500);
    let rig = ws_worker("placed-ws-idle", 1, idle, crate::broker::websocket::MAX_SESSION, relay);
    let started = std::time::Instant::now();
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    assert!(read_all(app).join().unwrap().is_empty());
    ended.recv_timeout(Duration::from_secs(10)).expect("the CRED stream is closed too");
    let took = started.elapsed();
    assert!(took >= idle && took < Duration::from_secs(10), "{took:?}");

    let (done, ended) = std::sync::mpsc::channel();
    let done = Mutex::new(done);
    let (relay, _) = ws_cred(move |s| {
        (&s).write_all(PLACER_101.as_bytes()).unwrap();
        let _ = io::copy(&mut &s, &mut &s);
        let _ = done.lock().unwrap().send(());
    });
    let max = Duration::from_millis(700);
    let rig = ws_worker("placed-ws-aged", 1, Duration::from_secs(10), max, relay);
    let started = std::time::Instant::now();
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    let mut w = app.try_clone().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let ticking = thread::spawn(move || {
        while !stopped.load(std::sync::atomic::Ordering::SeqCst) && w.write_all(b".").is_ok() {
            thread::sleep(Duration::from_millis(50));
        }
    });
    let echoed = read_all(app).join().unwrap();
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    ticking.join().unwrap();
    let took = started.elapsed();
    assert!(!echoed.is_empty() && took >= max && took < Duration::from_secs(10), "{} bytes echoed, {took:?}", echoed.len());
    ended.recv_timeout(Duration::from_secs(10)).expect("the CRED stream is closed too");
}

#[test]
fn a_placed_handshakes_other_answer_is_relayed_and_a_placer_gone_ends_the_session() {
    use crate::broker::websocket::tests::read_all;
    let (relay, heads) = ws_cred(|s| {
        (&s).write_all(b"HTTP/1.1 426 Upgrade Required\r\nContent-Length: 5\r\nConnection: close\r\n\r\nnope!").unwrap();
    });
    let rig = ws_worker("placed-ws-426", 1, Duration::from_secs(10), crate::broker::websocket::MAX_SESSION, relay);
    let mut tls = ws_tls(&rig, "chatgpt.com");
    ws_send(&mut tls, "chatgpt.com", "GET", WS_PATH, &handshake(CODEX_PHANTOM), b"");
    let a = ws_answer(&mut tls);
    assert_eq!((a.status, a.body.as_slice()), (426, &b"nope!"[..]), "{a:?}");
    assert!(ws_closed(&mut tls));
    assert_eq!(heads.lock().unwrap().len(), 1);
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["status"].as_u64()), (Some("relayed"), Some(426)));

    let (relay, _) = ws_cred(|s| {
        (&s).write_all(format!("{PLACER_101}bye").as_bytes()).unwrap();
    });
    let rig = ws_worker("placed-ws-gone", 1, Duration::from_secs(10), crate::broker::websocket::MAX_SESSION, relay);
    let started = std::time::Instant::now();
    let (_, app) = ws_open(&rig, CODEX_PHANTOM);
    assert_eq!(read_all(app).join().unwrap(), b"bye", "what the placer sent, then the end");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_placed_websocket_is_injected_on_the_placer_and_relayed_both_ways_through_both_brokers() {
    use crate::broker::websocket::tests::pattern;
    let down = 4 << 20;
    let up = ws_upstream(Ws::Push(down));
    let (placer, placing) = ws_placer("placer-ws", up.port);
    let relay = in_process(placer.service.clone(), placing);
    let rig = ws_worker("placed-ws-chain", up.port, Duration::from_secs(10), crate::broker::websocket::MAX_SESSION, relay);
    let (head, app) = ws_open(&rig, CODEX_PHANTOM);
    assert_eq!(field_of(&head, "sec-websocket-accept"), Some(ws_accept(WS_KEY).as_str()), "{head}");
    let masked = format!("Bearer {}", "*".repeat(TOKEN.len()));
    assert_eq!(field_of(&head, "x-echo"), Some(masked.as_str()), "masked on the placer: {head}");

    let sent = pattern(1, 4 << 20);
    let mut w = app.try_clone().unwrap();
    let sending = sent.clone();
    let writer = thread::spawn(move || w.write_all(&sending).unwrap());
    let mut got = vec![0u8; down];
    (&app).read_exact(&mut got).unwrap();
    writer.join().unwrap();
    assert!(got == pattern(2, down), "the upstream's bytes, all of them in order, while the tool's went up");
    app.shutdown(std::net::Shutdown::Write).unwrap();
    let received = up.ended.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(received == sent, "the tool's bytes, all of them in order: {} of {}", received.len(), sent.len());

    let heads = up.heads.lock().unwrap();
    assert_eq!(heads.len(), 1);
    let h = &heads[0];
    for field in [format!("Authorization: Bearer {TOKEN}"), format!("Sec-WebSocket-Key: {WS_KEY}"), "Connection: Upgrade".into(), "Upgrade: websocket".into()] {
        assert!(h.contains(&format!("\r\n{field}\r\n")), "`{field}` not in {h}");
    }
    assert!(!h.contains(CODEX_PHANTOM), "{h}");
    let l = &placer.log(1)[0];
    assert_eq!((l["verdict"].as_str(), l["status"].as_u64(), l["instance"].as_str()), (Some("allow"), Some(101), Some("box/web-2")), "{l}");
    let l = &rig.log(1)[0];
    assert_eq!((l["verdict"].as_str(), l["status"].as_u64()), (Some("relayed"), Some(101)), "{l}");
}

const ID_A: &str = "85cb967a1e305cc7f7e56f8aba884c0fd82aa1e1";
const ID_B: &str = "4ce1a9accd8f46eba39ed239be12d0fb2fd7d22d";
const ID_ZERO: &str = "0000000000000000000000000000000000000000";
const PUSH_CAPS: &str = "report-status-v2 side-band-64k quiet object-format=sha1 agent=git/2.56.1-Linux";
const RECEIVE_PACK: &str = "/o/r.git/git-receive-pack";

fn receive_pack_body(commands: &[(&str, &str, &str)], pack: &[u8]) -> Vec<u8> {
    receive_pack_with(commands, PUSH_CAPS, pack)
}

fn receive_pack_with(commands: &[(&str, &str, &str)], caps: &str, pack: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (i, (old, new, name)) in commands.iter().enumerate() {
        let caps = if i == 0 { format!("\0{caps}") } else { String::new() };
        out.extend(receive_pack::tests::pkt(format!("{old} {new} {name}{caps}\n")));
    }
    out.extend_from_slice(b"0000");
    out.extend_from_slice(pack);
    out
}

fn reported(a: &Answer) -> String {
    String::from_utf8_lossy(&a.body).into_owned()
}

fn pushing(tag: &str, port: u16, hold: Option<u32>) -> Rig {
    pushing_with(tag, port, hold, |s| s)
}

fn pushing_with(tag: &str, port: u16, hold: Option<u32>, extra: impl FnOnce(Service) -> Service) -> Rig {
    let mut claim = private(crate::credentials::home::tests::github());
    claim.pinned.hold = hold;
    let mut state = intercept_state(claim.clone());
    state.instances.get_mut("web-1").unwrap().github_repos = vec!["o/r".into()];
    Rig::with_service(tag, port, state, intercept_home(&claim), "github-work", &claim, |s| extra(s.with_notify(|_, _| {})))
}

fn push_fields() -> String {
    format!("{}Content-Type: application/x-git-receive-pack-request\r\n", git_basic(GH))
}

fn push_to(c: &mut Client, path: &str, body: &[u8]) -> Answer {
    c.call("POST", path, &push_fields(), body)
}

fn answer_next(service: &Arc<Service>, answer: asks::Answer) -> asks::Request {
    let r = first_pending(service.asks());
    service.asks().answer(&r.id, answer).unwrap();
    r
}

#[test]
fn a_tag_push_holds_before_anything_goes_upstream_and_once_answered_goes_as_sent() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-tag", port, None);
    let body = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main"), (ID_ZERO, ID_A, "refs/tags/v1")], &big());
    let (service, upstream) = (rig.service.clone(), seen.clone());
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert!(tool_calls(&upstream).is_empty(), "nothing upstream while held");
        let p = r.key.presence.clone().unwrap();
        assert_eq!((p.route.as_str(), p.target.as_str()), ("POST /o/r.git/git-receive-pack", "refs/tags/v1"));
        assert_eq!((r.key.scope.as_str(), r.key.repo.as_deref()), ("git.push", Some("o/r")));
        service.asks().answer(&r.id, asks::Answer::Once).unwrap();
    });
    let mut c = git_client(&rig);
    let a = push_to(&mut c, RECEIVE_PACK, &body);
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    let calls = tool_calls(&seen);
    assert_eq!(calls.len(), 1);
    assert!(calls[0].1 == body, "the command list and the pack as sent: {} bytes of {}", calls[0].1.len(), body.len());
    assert!(calls[0].0.contains("\r\nContent-Length: "), "{}", calls[0].0);

    let plain = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main"), (ID_ZERO, ID_A, "refs/heads/new")], b"PACK-plain");
    assert_eq!(push_to(&mut c, RECEIVE_PACK, &plain).status, 200, "kept alive, a branch push isn't asked");
    assert!(rig.service.asks().pending().is_empty());
    assert!(tool_calls(&seen)[1].1 == plain);

    let log = rig.log(2);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str()), (Some("allow"), Some("once")), "{}", log[0]);
    assert_eq!(log[0]["refs"], serde_json::json!(["refs/tags/v1"]));
    assert!(log[1].get("refs").is_none() && log[1].get("request").is_none(), "{}", log[1]);
}

#[test]
fn a_denied_tag_push_is_refused_in_report_status_and_never_sent() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-deny", port, None);
    let body = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main"), (ID_ZERO, ID_A, "refs/tags/v1")], &big());
    let service = rig.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Deny).id);
    let mut c = git_client(&rig);
    let a = push_to(&mut c, RECEIVE_PACK, &body);
    let id = approver.join().unwrap();
    assert_eq!((a.status, a.header("content-type")), (200, Some(receive_pack::RESULT_TYPE)), "{a:?}");
    assert!(a.header("connection").is_none(), "the pack drained, kept alive: {}", a.head);
    let text = reported(&a);
    let denied = format!("denied for this instance (request {id}) (devsandbox access revoke {id})");
    assert!(text.contains(&format!("devsandbox: {denied}\n")), "the reason on side-band 2: {text}");
    assert!(text.contains(&format!("ng refs/tags/v1 {denied}\n")), "{text}");
    assert!(text.contains(&format!("ng refs/heads/main {}\n", receive_pack::OTHER_REFUSED)), "{text}");

    let a = push_to(&mut c, RECEIVE_PACK, &body);
    assert!(reported(&a).contains(&format!("ng refs/heads/main {denied}\n")), "a kept deny names no ref: {}", reported(&a));
    assert!(tool_calls(&seen).is_empty(), "the upstream got nothing");
    let log = rig.log(2);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str(), log[0]["status"].as_u64()), (Some("denied"), Some("deny"), Some(200)));
    assert_eq!(log[0]["refs"], serde_json::json!(["refs/tags/v1"]));
    assert_eq!((log[1]["verdict"].as_str(), log[1]["request"].as_str()), (Some("denied"), Some(id.as_str())));
}

#[test]
fn an_unanswered_tag_push_is_refused_pending() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-timeout", port, Some(1));
    let body = receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v1")], b"PACK-tag");
    let a = push_to(&mut git_client(&rig), RECEIVE_PACK, &body);
    assert_eq!(a.status, 200, "{a:?}");
    let id = first_pending(rig.service.asks()).id;
    let text = reported(&a);
    assert!(
        text.contains(&format!("ng refs/tags/v1 `POST /o/r.git/git-receive-pack` on `refs/tags/v1` (scope `git.push` on `o/r` of credential `github-work`) needs a person's permission each time: request {id} is pending")),
        "{text}"
    );
    assert!(tool_calls(&seen).is_empty());
    let log = rig.log(1);
    assert_eq!((log[0]["verdict"].as_str(), log[0]["decided"].as_str()), (Some("pending"), Some("timeout")));
}

#[test]
fn a_branch_deletion_asks_and_several_asked_refs_are_asked_in_turn() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-delete", port, None);
    let service = rig.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Once).key.presence.unwrap().target);
    let gone = receive_pack_body(&[(ID_A, ID_ZERO, "refs/heads/gone")], b"");
    let mut c = git_client(&rig);
    assert_eq!(push_to(&mut c, RECEIVE_PACK, &gone).status, 200);
    assert_eq!(approver.join().unwrap(), "refs/heads/gone");
    assert!(tool_calls(&seen)[0].1 == gone);

    let service = rig.service.clone();
    let approver = thread::spawn(move || {
        let first = answer_next(&service, asks::Answer::Once);
        let second = answer_next(&service, asks::Answer::Once);
        [first, second].map(|r| r.key.presence.unwrap().target)
    });
    let both = receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v2"), (ID_B, ID_ZERO, "refs/heads/old")], b"PACK-both");
    assert_eq!(push_to(&mut c, RECEIVE_PACK, &both).status, 200);
    assert_eq!(approver.join().unwrap(), ["refs/tags/v2", "refs/heads/old"]);
    assert!(tool_calls(&seen)[1].1 == both);
    assert_eq!(rig.log(2)[1]["refs"], serde_json::json!(["refs/tags/v2", "refs/heads/old"]));
}

#[test]
fn a_signed_or_unreadable_push_is_refused_before_policy() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-unread", port, None);
    let a = push_to(&mut git_client(&rig), RECEIVE_PACK, receive_pack::tests::SIGNED_PUSH);
    assert_eq!(a.status, 200, "{a:?}");
    assert!(reported(&a).contains("ng refs/heads/signed a signed push (`push-cert`) doesn't go through the broker"), "{}", reported(&a));

    let mut broken = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], b"");
    broken.truncate(broken.len() - 4);
    broken.extend(receive_pack::tests::pkt("nonsense\n"));
    broken.extend_from_slice(b"0000PACK");
    let a = push_to(&mut git_client(&rig), RECEIVE_PACK, &broken);
    assert_eq!(a.status, 200, "{a:?}");
    assert!(reported(&a).contains("ng refs/heads/main a push whose command list doesn't parse: `nonsense` isn't"), "{}", reported(&a));

    let mut c = git_client(&rig);
    let a = push_to(&mut c, RECEIVE_PACK, b"0009junk\n0000PACK");
    assert_eq!((a.status, a.header("content-type")), (400, Some("text/plain; charset=utf-8")), "no report-status negotiated: {a:?}");
    assert!(reported(&a).contains("a push whose command list doesn't parse"), "{}", reported(&a));
    assert!(c.closed());

    let a = git_client(&rig).call("POST", RECEIVE_PACK, &format!("{}Content-Encoding: br\r\n", push_fields()), b"0000");
    assert_eq!(a.status, 400, "{a:?}");
    assert!(seen.lock().unwrap().iter().all(|(h, _)| !h.contains("receive-pack")), "nothing reached the upstream");
    assert!(rig.service.asks().pending().is_empty());
}

#[test]
fn a_probe_and_a_gzip_push_go_as_sent_and_a_refusal_without_report_status_is_text() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-probe", port, None);
    let mut c = git_client(&rig);
    assert_eq!(push_to(&mut c, RECEIVE_PACK, b"0000").status, 200);
    assert_eq!(tool_calls(&seen)[0].1, b"0000");

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], &big())).unwrap();
    let gzipped = gz.finish().unwrap();
    let a = c.call("POST", RECEIVE_PACK, &format!("{}Content-Encoding: gzip\r\n", push_fields()), &gzipped);
    assert_eq!(a.status, 200, "{a:?}");
    let sent = &tool_calls(&seen)[1];
    assert!(sent.1 == gzipped && sent.0.contains("\r\nContent-Encoding: gzip\r\n"), "the original bytes, still gzip");

    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v1")], b"PACK")).unwrap();
    let service = rig.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Deny));
    let a = c.call("POST", RECEIVE_PACK, &format!("{}Content-Encoding: gzip\r\n", push_fields()), &gz.finish().unwrap());
    approver.join().unwrap();
    assert!(reported(&a).contains("ng refs/tags/v1 denied for this instance"), "read under gzip: {}", reported(&a));

    let a = push_to(&mut git_client(&rig), "/x/y.git/git-receive-pack", &receive_pack_with(&[(ID_A, ID_B, "refs/heads/main")], "agent=x", b"PACK"));
    assert_eq!((a.status, a.header("content-type")), (403, Some("text/plain; charset=utf-8")), "{a:?}");
    assert!(reported(&a).contains("`x/y` is outside the instance's repo fence"), "{}", reported(&a));
    assert_eq!(tool_calls(&seen).len(), 2);
}

#[test]
fn a_refused_push_whose_pack_runs_past_the_drain_bound_is_a_403_and_closes() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing_with("push-drain", port, None, |s| s.with_max_push_drain(1024));
    let mut c = git_client(&rig);
    let small = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], &[b'P'; 1024]);
    let a = push_to(&mut c, "/x/y.git/git-receive-pack", &small);
    assert_eq!(a.status, 200, "within the bound: {a:?}");
    let body = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], &big());
    let head = format!("POST /x/y.git/git-receive-pack HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: {}\r\n\r\n", push_fields(), body.len());
    c.write(head.as_bytes());
    c.write(&body[..64 * 1024]);
    let a = c.read();
    assert_eq!((a.status, a.header("connection")), (403, Some("close")), "{a:?}");
    assert!(reported(&a).contains("`x/y` is outside the instance's repo fence"), "{}", reported(&a));
    assert!(tool_calls(&seen).is_empty());
}

fn slow_upstream(signal_at: usize) -> (u16, Arc<Mutex<Vec<u8>>>, std::sync::mpsc::Receiver<()>) {
    let config = upstream_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let got: Arc<Mutex<Vec<u8>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel();
    let record = got.clone();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { return };
            tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            let mut conn = BufReader::new(StreamOwned::new(ServerConnection::new(config.clone()).unwrap(), tcp));
            let Ok(Some(raw)) = head::read_raw_head(&mut conn) else { continue };
            let parsed = head::parse_head(&raw).unwrap();
            let raw = String::from_utf8(raw).unwrap();
            let mut body = BodyReader::new(&mut conn, parsed.framing);
            let reply = if raw.contains("git-receive-pack") {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let n = body.read(&mut buf).unwrap();
                    if n == 0 {
                        break;
                    }
                    let mut got = record.lock().unwrap();
                    let before = got.len();
                    got.extend_from_slice(&buf[..n]);
                    if before < signal_at && got.len() >= signal_at {
                        let _ = tx.send(());
                    }
                    drop(got);
                    thread::sleep(Duration::from_millis(1));
                }
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec()
            } else {
                let mut rest = Vec::new();
                body.read_to_end(&mut rest).unwrap();
                github_api(&raw, &rest)
            };
            let tls = conn.get_mut();
            tls.write_all(&reply).unwrap();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });
    (port, got, rx)
}

#[test]
fn a_pushs_pack_streams_to_a_slow_upstream_once_its_command_list_is_decided() {
    let body = receive_pack_body(&[(ID_A, ID_B, "refs/heads/main")], &big());
    let first = 256 * 1024;
    let (port, got, early) = slow_upstream(first);
    let rig = pushing("push-stream", port, None);
    let mut c = git_client(&rig);
    c.write(format!("POST {RECEIVE_PACK} HTTP/1.1\r\nHost: github.com\r\n{}Transfer-Encoding: chunked\r\n\r\n", push_fields()).as_bytes());
    let chunk = |c: &mut Client, part: &[u8]| {
        c.write(format!("{:x}\r\n", part.len()).as_bytes());
        c.write(part);
        c.write(b"\r\n");
    };
    chunk(&mut c, &body[..first]);
    early.recv_timeout(Duration::from_secs(10)).expect("the upstream reads the pack before the tool has sent it all");
    for part in body[first..].chunks(100_000) {
        chunk(&mut c, part);
    }
    c.write(b"0\r\n\r\n");
    let a = c.read();
    assert_eq!((a.status, a.body.as_slice()), (200, &b"ok"[..]), "{a:?}");
    assert!(*got.lock().unwrap() == body, "{} bytes of {}", got.lock().unwrap().len(), body.len());
}

#[test]
fn a_placed_push_is_asked_on_its_placer_and_its_body_relayed_after_the_placers_100_continue() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-push-ask", port);
    let rig = github_worker("worker-push-ask", port, instance::ClaimState::Granted, Some(in_process(placer.service.clone(), placing)));
    let body = receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v1")], &big());
    let expecting = format!(
        "POST {RECEIVE_PACK} HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: {}\r\nExpect: 100-continue\r\n\r\n",
        push_fields(),
        body.len()
    );
    let (service, worker) = (placer.service.clone(), rig.service.clone());
    let approver = thread::spawn(move || {
        let r = first_pending(service.asks());
        assert!(worker.asks().pending().is_empty(), "the worker never asks");
        assert_eq!((r.instance.as_str(), r.key.instance_id.as_str()), ("box/web-2", PLACEMENT));
        assert_eq!(r.key.presence.as_ref().unwrap().target, "refs/tags/v1");
        service.asks().answer(&r.id, asks::Answer::Once).unwrap();
    });
    let mut c = git_client(&rig);
    c.write(expecting.as_bytes());
    assert_eq!(c.read().status, 100, "the placer's, before it reads the command list");
    c.write(&body);
    let a = c.read();
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    assert!(tool_calls(&seen)[0].1 == body, "sent intact from the placer");

    let service = placer.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Deny));
    let mut c = git_client(&rig);
    c.write(expecting.as_bytes());
    assert_eq!(c.read().status, 100);
    c.write(&body);
    let a = c.read();
    approver.join().unwrap();
    assert_eq!(a.status, 200, "{a:?}");
    assert!(reported(&a).contains("ng refs/tags/v1 denied for this instance"), "{}", reported(&a));
    assert_eq!(tool_calls(&seen).len(), 1);

    let placer_log = placer.log(2);
    assert_eq!(placer_log[0]["refs"], serde_json::json!(["refs/tags/v1"]));
    assert_eq!((placer_log[1]["verdict"].as_str(), placer_log[1]["decided"].as_str()), (Some("denied"), Some("deny")));
    let worker_log = rig.log(2);
    assert!(worker_log.iter().all(|l| l["verdict"] == "relayed" && l.get("refs").is_none()), "{worker_log:?}");
}

fn git_upstream(root: PathBuf) -> u16 {
    let config = upstream_tls();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { return };
            let (config, root) = (config.clone(), root.clone());
            thread::spawn(move || {
                tcp.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
                let mut conn = BufReader::new(StreamOwned::new(ServerConnection::new(config).unwrap(), tcp));
                let Ok(Some(raw)) = head::read_raw_head(&mut conn) else { return };
                let parsed = head::parse_head(&raw).unwrap();
                if parsed.expect_continue {
                    conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
                }
                let mut body = Vec::new();
                BodyReader::new(&mut conn, parsed.framing).read_to_end(&mut body).unwrap();
                let reply = match parsed.target.path().contains(".git/") {
                    true => receive_pack::tests::backend(&root, &parsed, &body, &[]),
                    false => github_api(&String::from_utf8(raw).unwrap(), &body),
                };
                let tls = conn.get_mut();
                tls.write_all(&reply).unwrap();
                tls.conn.send_close_notify();
                let _ = tls.flush();
            });
        }
    });
    port
}

fn connect_proxy(service: Arc<Service>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for tcp in listener.incoming() {
            let Ok(tcp) = tcp else { return };
            let service = service.clone();
            thread::spawn(move || {
                let mut from_git = BufReader::new(tcp.try_clone().unwrap());
                let mut line = String::new();
                while from_git.read_line(&mut line).is_ok_and(|n| n > 0) && line != "\r\n" {
                    line.clear();
                }
                (&tcp).write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").unwrap();
                let (ours, theirs) = UnixStream::pair().unwrap();
                thread::spawn(move || service.serve(&caller(), ProxyHeader::Intercept { host: "github.com".into(), port: 443 }, theirs));
                let mut to_broker = ours.try_clone().unwrap();
                let up = thread::spawn(move || {
                    let _ = std::io::copy(&mut from_git, &mut to_broker);
                    let _ = to_broker.shutdown(std::net::Shutdown::Write);
                });
                let _ = std::io::copy(&mut &ours, &mut &tcp);
                let _ = tcp.shutdown(std::net::Shutdown::Write);
                let _ = up.join();
            });
        }
    });
    port
}

fn git_via(work: &std::path::Path, proxy: u16, ca: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(work)
        .args(["-c", &format!("http.proxy=http://127.0.0.1:{proxy}"), "-c", &format!("http.sslCAInfo={}", ca.display())])
        .args(["-c", "http.version=HTTP/1.1", "-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    for v in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY", "no_proxy", "NO_PROXY"] {
        cmd.env_remove(v);
    }
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_SSL_NO_VERIFY", "GIT_SSL_CAINFO", "GIT_CONFIG_COUNT", "GIT_CONFIG_PARAMETERS", "GIT_ASKPASS", "SSH_ASKPASS"] {
        cmd.env_remove(v);
    }
    cmd.output().unwrap()
}

struct RealGit {
    root: PathBuf,
    work: PathBuf,
    rig: Rig,
    proxy: u16,
    ca: PathBuf,
    url: String,
}

impl RealGit {
    fn new(tag: &str, hold: Option<u32>) -> RealGit {
        use crate::broker::receive_pack::tests::{bare, ok, pseudo_random, temp};
        let root = temp(tag);
        std::fs::create_dir_all(root.join("o")).unwrap();
        bare(&root.join("o"), "r.git", "sha1");
        let work = root.join("work");
        ok(&root, &["init", "-q", "work"]);
        std::fs::write(work.join("big"), pseudo_random(8000)).unwrap();
        ok(&work, &["add", "big"]);
        ok(&work, &["commit", "-q", "-m", "a"]);

        let rig = pushing(tag, git_upstream(root.clone()), hold);
        let mut ca = MemberCa::load_or_create(&rig.dir.join("data")).unwrap();
        ca.ensure_hosts(&BTreeSet::from(["github.com".to_string()])).unwrap();
        let ca_file = root.join("ca.pem");
        std::fs::write(&ca_file, ca.cert_pem().unwrap()).unwrap();
        let proxy = connect_proxy(rig.service.clone());
        let url = format!("https://x-access-token:{GH}@github.com/o/r.git");
        RealGit { root, work, rig, proxy, ca: ca_file, url }
    }

    fn push(&self, args: &[&str]) -> std::process::Output {
        git_via(&self.work, self.proxy, &self.ca, &[&["push"], args].concat())
    }

    fn refs(&self) -> String {
        crate::broker::receive_pack::tests::ok(&self.root.join("o/r.git"), &["for-each-ref", "--format=%(refname)"])
    }
}

impl Drop for RealGit {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn real_git_pushes_a_tag_once_approved_and_prints_a_refused_ones_reason() {
    let git = RealGit::new("push-real-git", None);
    let RealGit { work, rig, url, .. } = &git;
    let ok = crate::broker::receive_pack::tests::ok;
    ok(work, &["tag", "v1"]);
    ok(work, &["tag", "v2"]);

    let service = rig.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Once).key.presence.unwrap().target);
    let out = git_via(work, git.proxy, &git.ca, &["-c", "http.postBuffer=1024", "push", url, "HEAD:refs/heads/main", "v1"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(approver.join().unwrap(), "refs/tags/v1");
    assert_eq!(git.refs(), "refs/heads/main\nrefs/tags/v1");

    let service = rig.service.clone();
    let approver = thread::spawn(move || answer_next(&service, asks::Answer::Deny).id);
    let out = git.push(&[url, "v2"]);
    let id = approver.join().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(stderr.contains(&format!(" ! [remote rejected] v2 -> v2 (denied for this instance (request {id})")), "{stderr}");
    assert!(stderr.contains("remote: devsandbox: denied for this instance"), "{stderr}");
    assert_eq!(git.refs(), "refs/heads/main\nrefs/tags/v1", "nothing of the refused push reached the repo");
}

#[test]
fn real_git_prints_a_long_refs_pending_refusal_with_its_do_in_full() {
    let git = RealGit::new("push-real-long", Some(1));
    let tag = (0..8).map(|i| format!("part{i}-{}", "x".repeat(40))).collect::<Vec<_>>().join("/");
    crate::broker::receive_pack::tests::ok(&git.work, &["tag", &tag]);
    let out = git.push(&[&git.url, &tag]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    let id = first_pending(git.rig.service.asks()).id;
    let todo = format!("(devsbd access wait {id}, then retry; on the host: devsandbox access approve {id})");
    let rejected = stderr.lines().find(|l| l.contains("[remote rejected]")).unwrap_or_else(|| panic!("{stderr}"));
    assert!(rejected.ends_with(&format!("{todo})")) && rejected.contains("…"), "the reason cut, its `do` whole: {rejected}");
    let remote = stderr.lines().find(|l| l.starts_with("remote: devsandbox: ")).unwrap_or_else(|| panic!("{stderr}"));
    assert!(remote.contains(&format!("on `refs/tags/{tag}`")) && remote.trim_end().ends_with(&todo), "channel 2 whole: {remote}");
    assert_eq!(git.refs(), "");
}

#[test]
fn a_decided_refusal_whose_pack_cant_be_drained_still_leaves_its_access_log_line() {
    let (port, seen) = upstream_server(echo);
    let rig = pushing("push-hangup", port, None);
    let body = receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v1")], &big());
    let mut c = git_client(&rig);
    c.write(format!("POST {RECEIVE_PACK} HTTP/1.1\r\nHost: github.com\r\n{}Content-Length: {}\r\n\r\n", push_fields(), body.len()).as_bytes());
    c.write(&body[..64 * 1024]);
    let held = first_pending(rig.service.asks());
    drop(c);
    rig.service.asks().answer(&held.id, asks::Answer::Deny).unwrap();
    let log = rig.log(1);
    let l = &log[0];
    assert_eq!((l["verdict"].as_str(), l["decided"].as_str(), l["status"].as_u64()), (Some("denied"), Some("deny"), Some(0)), "{l}");
    assert!(l["reason"].as_str().unwrap().contains("unanswered, its pack's drain failed"), "{l}");
    assert_eq!(l["refs"], serde_json::json!(["refs/tags/v1"]));
    assert!(tool_calls(&seen).is_empty());
}

#[test]
fn a_placed_push_held_on_several_asks_outlasts_the_workers_answer_wait() {
    let (port, seen) = upstream_server(echo);
    let (placer, placing) = github_placer("placer-push-slow", port);
    let relay = in_process(placer.service.clone(), placing);
    let wait = Duration::from_millis(500);
    let rig = github_worker_with("worker-push-slow", port, instance::ClaimState::Granted, Some(relay), |s| s.with_answer_wait(wait));
    let body = receive_pack_body(&[(ID_ZERO, ID_A, "refs/tags/v1"), (ID_B, ID_ZERO, "refs/heads/old")], &big());
    let service = placer.service.clone();
    let approver = thread::spawn(move || {
        for _ in 0..2 {
            let r = first_pending(service.asks());
            thread::sleep(Duration::from_millis(400));
            service.asks().answer(&r.id, asks::Answer::Once).unwrap();
        }
    });
    let started = std::time::Instant::now();
    let a = push_to(&mut git_client(&rig), RECEIVE_PACK, &body);
    approver.join().unwrap();
    assert!(started.elapsed() > wait, "{:?}", started.elapsed());
    assert_eq!(a.status, 200, "the worker's write and read wait on the placer's holds untimed: {a:?}");
    assert!(tool_calls(&seen)[0].1 == body);
}
