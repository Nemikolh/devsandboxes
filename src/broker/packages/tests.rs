//! The core over an in-memory connection and a fake registry ([`Fetch`]).

use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use super::*;

const NPM: &str = "registry.npmjs.org";
const TARBALL: &str = "/left-pad/-/left-pad-1.3.0.tgz";

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("dsv-package-cache-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

struct Client {
    input: Cursor<Vec<u8>>,
    output: Vec<u8>,
    fail_after: Option<usize>,
}

impl Client {
    fn new(requests: &str) -> Client {
        Client { input: Cursor::new(requests.as_bytes().to_vec()), output: Vec::new(), fail_after: None }
    }
}

impl Read for Client {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}

impl Write for Client {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_after.is_some_and(|n| self.output.len() + buf.len() > n) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type Answer = Box<dyn Fn(&str) -> io::Result<Response> + Sync>;

type Seen = (String, Vec<Header>, Option<Vec<u8>>);

struct Registry {
    calls: AtomicUsize,
    seen: Mutex<Vec<Seen>>,
    answer: Answer,
}

impl Registry {
    fn new(answer: impl Fn(&str) -> io::Result<Response> + Sync + 'static) -> Registry {
        Registry { calls: AtomicUsize::new(0), seen: Mutex::default(), answer: Box::new(answer) }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Fetch for Registry {
    fn send(&self, req: Request<'_>) -> io::Result<Response> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push((req.url.to_string(), req.headers.to_vec(), req.passthrough.map(<[u8]>::to_vec)));
        match req.body {
            Body::Empty => {}
            Body::Length(_, r) | Body::Chunked(r) => {
                io::copy(r, &mut io::sink())?;
            }
        }
        (self.answer)(req.method)
    }
}

fn ok(body: &'static [u8]) -> io::Result<Response> {
    Ok(Response {
        status: 200,
        reason: "OK".into(),
        headers: vec![
            Header { name: "Content-Type".into(), value: b"application/octet-stream".to_vec() },
            Header { name: "Content-Length".into(), value: body.len().to_string().into_bytes() },
        ],
        length: Length::Exact(body.len() as u64),
        decoded: None,
        body: Box::new(body),
        upgraded: None,
    })
}

struct Cut(&'static [u8]);

impl Read for Cut {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.0.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let n = self.0.len().min(buf.len());
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

fn get(path: &str, extra: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {NPM}\r\n{extra}\r\n")
}

fn serve(cache: &Cache, fetch: &dyn Fetch, client: Client) -> (Vec<Exchange>, String) {
    serve_with(cache, fetch, None, client)
}

fn serve_with(cache: &Cache, fetch: &dyn Fetch, peer: Option<&Arc<dyn Peer>>, client: Client) -> (Vec<Exchange>, String) {
    let mut conn = BufReader::new(client);
    let mut log = Vec::new();
    cache.serve(fetch, peer, NPM, &mut conn, &Undrained, &mut |x| log.push(x.clone()));
    (log, String::from_utf8_lossy(&conn.into_inner().output).into_owned())
}

struct Undrained;

impl Turns for Undrained {
    fn next(&self, _: &mut dyn BufRead) -> bool {
        true
    }

    fn closing(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct Draining(std::sync::atomic::AtomicBool);

impl Turns for Draining {
    fn next(&self, _: &mut dyn BufRead) -> bool {
        !self.closing()
    }

    fn closing(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn a_drain_answers_the_request_in_flight_with_connection_close_and_reads_no_next() {
    let d = dir("drain");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let drain = std::sync::Arc::new(Draining::default());
    let during = std::sync::Arc::clone(&drain);
    let reg = Registry::new(move |_| {
        during.0.store(true, Ordering::SeqCst);
        ok(b"the tarball")
    });
    let mut conn = BufReader::new(Client::new(&(get(TARBALL, "") + &get(TARBALL, ""))));
    let mut log = Vec::new();
    cache.serve(&reg, None, NPM, &mut conn, &*drain, &mut |x| log.push(x.clone()));
    let out = String::from_utf8_lossy(&conn.into_inner().output).into_owned();
    assert_eq!(log.len(), 1, "the next request isn't read: {log:?}");
    assert!(!log[0].keep);
    assert!(out.contains("Connection: close\r\n"), "{out}");
    assert!(out.ends_with("the tarball"), "{out}");

    let mut conn = BufReader::new(Client::new(&(get(TARBALL, "") + &get(TARBALL, ""))));
    let mut passed = Vec::new();
    pass_through(&reg, NPM, &mut conn, &*drain, &mut |x| passed.push(x.clone()));
    let out = String::from_utf8_lossy(&conn.into_inner().output).into_owned();
    assert_eq!(passed.len(), 1, "{passed:?}");
    assert!(out.contains("Connection: close\r\n"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

struct FakePeer {
    pulls: AtomicUsize,
    body: Option<&'static [u8]>,
    delay: Duration,
}

impl FakePeer {
    fn new(body: Option<&'static [u8]>, delay: Duration) -> Arc<FakePeer> {
        Arc::new(FakePeer { pulls: AtomicUsize::new(0), body, delay })
    }

    fn pulls(&self) -> usize {
        self.pulls.load(Ordering::SeqCst)
    }
}

impl Peer for FakePeer {
    fn pull(&self, key: &str, limit: u64, dest: &Path) -> anyhow::Result<u64> {
        self.pulls.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(self.delay);
        assert_eq!(key, store::url_key(&format!("https://{NPM}{TARBALL}")));
        let body = self.body.ok_or_else(|| anyhow::anyhow!("pull refused: no {key} to pull here"))?;
        anyhow::ensure!(body.len() as u64 <= limit, "over the limit");
        std::fs::write(dest, body)?;
        Ok(body.len() as u64)
    }
}

fn as_peer(p: &Arc<FakePeer>) -> Arc<dyn Peer> {
    p.clone()
}

fn blobs(d: &Path) -> usize {
    std::fs::read_dir(d.join("blobs")).map_or(0, |r| r.count())
}

fn temps(d: &Path) -> usize {
    std::fs::read_dir(d.join("tmp")).map_or(0, |r| r.count())
}

#[test]
fn a_kept_tarball_is_served_again_without_upstream() {
    let d = dir("hit");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"the tarball"));
    let (log, out) = serve(&cache, &reg, Client::new(&get(TARBALL, "User-Agent: npm\r\n")));
    assert_eq!((log[0].status, log[0].served), (200, Served::Stored), "{log:?}");
    assert!(out.ends_with("\r\n\r\nthe tarball"), "{out}");
    assert_eq!(reg.seen.lock().unwrap()[0].0, format!("https://{NPM}{TARBALL}"));

    let requests = get(TARBALL, "") + &get(TARBALL, "Connection: close\r\n");
    let (log, out) = serve(&cache, &reg, Client::new(&requests));
    assert_eq!(reg.calls(), 1);
    assert_eq!(log.iter().map(|x| x.served).collect::<Vec<_>>(), [Served::Hit, Served::Hit]);
    assert!(log[0].keep && !log[1].keep);
    assert_eq!(out.matches("HTTP/1.1 200 OK\r\n").count(), 2, "{out}");
    assert_eq!(out.matches("the tarball").count(), 2, "{out}");
    assert!(out.contains("Content-Type: application/octet-stream\r\n"), "{out}");
    assert!(out.contains("Content-Length: 11\r\n"), "{out}");
    assert_eq!(blobs(&d), 1);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn private_requests_are_not_kept() {
    let d = dir("auth");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"private"));
    for extra in ["Authorization: Bearer npm_x\r\n", "authorization: Basic eDp5\r\n", "Cookie: s=1\r\n"] {
        let (log, out) = serve(&cache, &reg, Client::new(&get(TARBALL, extra)));
        assert_eq!((log[0].status, log[0].served), (200, Served::Passed), "{extra}");
        assert!(out.ends_with("private"), "{out}");
    }
    assert_eq!(reg.calls(), 3);
    let seen = reg.seen.lock().unwrap();
    assert!(seen[0].1.iter().any(|h| h.name == "Authorization" && h.value == b"Bearer npm_x"));
    assert_eq!(blobs(&d), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn what_isnt_kept_passes_the_clients_accept_encoding_and_its_answer_stays_encoded() {
    let d = dir("encoded");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| {
        let mut resp = ok(b"gz")?;
        resp.headers.push(Header { name: "Content-Encoding".into(), value: b"gzip".to_vec() });
        Ok(resp)
    });
    let requests = get("/left-pad", "Accept-Encoding: gzip, deflate\r\naccept-encoding: br\r\n") + &get(TARBALL, "Accept-Encoding: gzip\r\n");
    let (log, out) = serve(&cache, &reg, Client::new(&requests));
    let seen = reg.seen.lock().unwrap();
    assert_eq!(seen[0].2.as_deref(), Some(&b"gzip, deflate, br"[..]));
    assert!(!seen[0].1.iter().any(|h| h.name.eq_ignore_ascii_case("accept-encoding")));
    assert_eq!(seen[1].2, None, "a tarball the store may keep is fetched as is");
    assert!(out.contains("Content-Encoding: gzip\r\n"), "{out}");
    assert_eq!(log[0].served, Served::Passed);
    assert_eq!(log.iter().map(|x| x.bytes).sum::<u64>(), out.len() as u64);
    assert!(log.iter().all(|x| x.bytes > 0));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn metadata_and_other_methods_are_not_kept() {
    let d = dir("meta");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|method| {
        assert!(method == "GET" || method == "POST");
        ok(b"{}")
    });
    let post = format!("POST /-/npm/v1/security/advisories/bulk HTTP/1.1\r\nHost: {NPM}\r\nContent-Length: 2\r\n\r\n{{}}");
    let requests = get("/left-pad", "") + &get("/@types%2fnode", "") + &post;
    let (log, _) = serve(&cache, &reg, Client::new(&requests));
    assert_eq!(log.iter().map(|x| (x.served, x.keep)).collect::<Vec<_>>(), [(Served::Passed, true); 3]);
    let (log, _) = serve(&cache, &reg, Client::new(&requests));
    assert_eq!(log.len(), 3);
    assert_eq!(reg.calls(), 6);
    assert_eq!(blobs(&d), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_partial_upstream_body_never_lands() {
    let d = dir("partial");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let cut = Registry::new(|_| {
        let mut r = ok(b"")?;
        r.headers[1].value = b"100".to_vec();
        r.length = Length::Exact(100);
        r.body = Box::new(Cut(b"only part"));
        Ok(r)
    });
    let (log, out) = serve(&cache, &cut, Client::new(&get(TARBALL, "")));
    assert_eq!((log[0].served, log[0].keep), (Served::Missed, false), "{log:?}");
    assert!(out.ends_with("only part"), "{out}");
    let short = Registry::new(|_| {
        let mut r = ok(b"short")?;
        r.length = Length::Exact(100);
        Ok(r)
    });
    serve(&cache, &short, Client::new(&get(TARBALL, "")));
    let others = [
        Registry::new(|_| ok(b"gone").map(|r| Response { status: 404, ..r })),
        Registry::new(|_| ok(b"to the end").map(|r| Response { length: Length::Unframed, headers: Vec::new(), ..r })),
        Registry::new(|_| {
            ok(b"unzipped").map(|r| Response { length: Length::Unframed, decoded: Some(upstream::Encoding::Gzip), ..r })
        }),
    ];
    for reg in &others {
        let (log, _) = serve(&cache, reg, Client::new(&get(TARBALL, "")));
        assert_eq!(log[0].served, Served::Missed, "{log:?}");
    }
    assert_eq!(blobs(&d), 0);
    assert_eq!(temps(&d), 0);
    assert!(cache.store.lookup(&format!("https://{NPM}{TARBALL}")).is_none());
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_chunked_body_is_kept() {
    let d = dir("chunked");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| {
        let headers = vec![Header { name: "Transfer-Encoding".into(), value: b"chunked".to_vec() }];
        ok(b"in chunks").map(|r| Response { length: Length::Unframed, headers, ..r })
    });
    let (log, out) = serve(&cache, &reg, Client::new(&get(TARBALL, "")));
    assert_eq!(log[0].served, Served::Stored);
    assert!(out.contains("Transfer-Encoding: chunked\r\n") && out.ends_with("9\r\nin chunks\r\n0\r\n\r\n"), "{out}");
    let (log, out) = serve(&cache, &reg, Client::new(&get(TARBALL, "")));
    assert_eq!(log[0].served, Served::Hit);
    assert!(out.contains("Content-Length: 9\r\n"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_client_gone_mid_body_still_fills_the_store() {
    let d = dir("gone");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"a tarball the client didn't wait for"));
    let mut client = Client::new(&get(TARBALL, ""));
    client.fail_after = Some(10);
    let (log, _) = serve(&cache, &reg, client);
    assert_eq!((log[0].served, log[0].keep), (Served::Stored, false), "{log:?}");
    let (log, out) = serve(&cache, &reg, Client::new(&get(TARBALL, "")));
    assert_eq!(log[0].served, Served::Hit);
    assert!(out.ends_with("a tarball the client didn't wait for"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn concurrent_misses_fetch_once() {
    let d = dir("flight");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let (started_tx, started) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let started_tx = Mutex::new(started_tx);
    let release_rx = Mutex::new(release_rx);
    let reg = Registry::new(move |_| {
        started_tx.lock().unwrap().send(()).unwrap();
        release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10)).unwrap();
        ok(b"fetched once")
    });
    std::thread::scope(|s| {
        let first = s.spawn(|| serve(&cache, &reg, Client::new(&get(TARBALL, ""))));
        started.recv_timeout(Duration::from_secs(10)).unwrap();
        let second = s.spawn(|| serve(&cache, &reg, Client::new(&get(TARBALL, ""))));
        std::thread::sleep(Duration::from_millis(200));
        release.send(()).unwrap();
        let (a, out_a) = first.join().unwrap();
        let (b, out_b) = second.join().unwrap();
        assert_eq!((a[0].served, b[0].served), (Served::Stored, Served::Hit));
        assert!(out_a.ends_with("fetched once") && out_b.ends_with("fetched once"));
    });
    assert_eq!(reg.calls(), 1);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_waiter_on_a_failed_fetch_fetches_for_itself() {
    let d = dir("failed-flight");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let url = format!("https://{NPM}{TARBALL}");
    let Role::Lead(lead) = cache.flights.join(&url) else { panic!("the first joins as the lead") };
    let reg = Registry::new(|_| ok(b"own copy"));
    std::thread::scope(|s| {
        let waiter = s.spawn(|| serve(&cache, &reg, Client::new(&get(TARBALL, ""))));
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(reg.calls(), 0, "waiting on the lead");
        drop(lead);
        let (log, out) = waiter.join().unwrap();
        assert_eq!(log[0].served, Served::Missed);
        assert!(out.ends_with("own copy"));
    });
    assert_eq!(reg.calls(), 1);
    assert_eq!(blobs(&d), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_miss_is_filled_from_the_peer_without_upstream() {
    let d = dir("peer-hit");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"upstream"));
    let peer = FakePeer::new(Some(b"from the member"), Duration::ZERO);
    let (log, out) = serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get(TARBALL, "")));
    assert_eq!((log[0].status, log[0].served), (200, Served::Peer), "{log:?}");
    assert_eq!(Served::Peer.marker(), "peer");
    assert!(out.ends_with("\r\n\r\nfrom the member"), "{out}");
    assert!(out.contains("Content-Type: application/octet-stream\r\n"), "{out}");
    let (log, out) = serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get(TARBALL, "")));
    assert_eq!(log[0].served, Served::Hit);
    assert!(out.ends_with("from the member"), "{out}");
    assert_eq!((reg.calls(), peer.pulls()), (0, 1));
    let entry = cache.store.lookup(&format!("https://{NPM}{TARBALL}")).unwrap().entry;
    assert_eq!(entry.sha256, hex::encode(&Sha256::digest(b"from the member")[..]));
    assert_eq!(entry.content_type.as_deref(), Some(PEER_CONTENT_TYPE));
    serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get("/left-pad", "")));
    assert_eq!((reg.calls(), peer.pulls()), (1, 1));
    assert_eq!(temps(&d), 0);
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_peer_that_lacks_the_blob_leaves_the_miss_to_upstream() {
    let d = dir("peer-lacks");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"upstream"));
    let peer = FakePeer::new(None, Duration::ZERO);
    let (log, out) = serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get(TARBALL, "")));
    assert_eq!((log[0].served, log[0].reason.as_deref()), (Served::Stored, None), "{log:?}");
    assert!(out.ends_with("upstream"), "{out}");
    assert_eq!((reg.calls(), peer.pulls(), blobs(&d), temps(&d)), (1, 1, 1, 0));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn a_slow_peer_is_given_up_on_and_its_late_blob_never_lands() {
    let d = dir("peer-slow");
    let mut cache = Cache::open(&d, 1 << 20).unwrap();
    cache.peer_wait = Duration::from_millis(50);
    let reg = Registry::new(|_| ok(b"upstream"));
    let peer = FakePeer::new(Some(b"too late"), Duration::from_millis(400));
    let started = std::time::Instant::now();
    let (log, out) = serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get(TARBALL, "")));
    assert!(started.elapsed() < Duration::from_millis(350), "{:?}", started.elapsed());
    assert_eq!(log[0].served, Served::Stored, "{log:?}");
    assert!(out.ends_with("upstream"), "{out}");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!((peer.pulls(), blobs(&d), temps(&d)), (1, 1, 0));
    let (_, out) = serve_with(&cache, &reg, Some(&as_peer(&peer)), Client::new(&get(TARBALL, "")));
    assert!(out.ends_with("upstream"), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn concurrent_misses_pull_from_the_peer_once() {
    let d = dir("peer-flight");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| ok(b"upstream"));
    let peer = FakePeer::new(Some(b"pulled once"), Duration::from_millis(300));
    let dyn_peer = as_peer(&peer);
    std::thread::scope(|s| {
        let first = s.spawn(|| serve_with(&cache, &reg, Some(&dyn_peer), Client::new(&get(TARBALL, ""))));
        std::thread::sleep(Duration::from_millis(100));
        let second = s.spawn(|| serve_with(&cache, &reg, Some(&dyn_peer), Client::new(&get(TARBALL, ""))));
        let (a, out_a) = first.join().unwrap();
        let (b, out_b) = second.join().unwrap();
        assert_eq!((a[0].served, b[0].served), (Served::Peer, Served::Hit));
        assert!(out_a.ends_with("pulled once") && out_b.ends_with("pulled once"));
    });
    assert_eq!((reg.calls(), peer.pulls()), (0, 1));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn eviction_keeps_the_store_under_its_cap() {
    let d = dir("cap");
    let cache = Cache::open(&d, 25).unwrap();
    let reg = Registry::new(|_| ok(b"ten bytes!"));
    for v in 0..5 {
        let path = format!("/left-pad/-/left-pad-1.0.{v}.tgz");
        let (log, _) = serve(&cache, &reg, Client::new(&get(&path, "")));
        assert_eq!(log[0].served, Served::Stored);
        let total: u64 = std::fs::read_dir(d.join("blobs")).unwrap().map(|e| e.unwrap().metadata().unwrap().len()).sum();
        assert!(total <= 25, "{total}");
    }
    let big = Registry::new(|_| ok(&[7; 30]));
    let (log, _) = serve(&cache, &big, Client::new(&get("/big/-/big-1.0.0.tgz", "")));
    assert_eq!((log[0].status, log[0].served), (200, Served::Missed));
    let _ = std::fs::remove_dir_all(&d);
}

#[test]
fn an_upstream_failure_is_a_502_and_keeps_nothing() {
    let d = dir("fail");
    let cache = Cache::open(&d, 1 << 20).unwrap();
    let reg = Registry::new(|_| Err(io::Error::from(upstream::UpstreamError::Unresolved)));
    let (log, out) = serve(&cache, &reg, Client::new(&(get(TARBALL, "") + &get(TARBALL, ""))));
    assert_eq!(log.iter().map(|x| (x.status, x.served)).collect::<Vec<_>>(), [(502, Served::Missed); 2]);
    assert!(out.starts_with("HTTP/1.1 502 "), "{out}");
    assert_eq!(blobs(&d), 0);
    let (log, out) = serve(&cache, &reg, Client::new("GET / HTTP/1.1\nHost: x\r\n\r\n"));
    assert_eq!((log[0].status, log[0].keep), (400, false));
    assert!(out.starts_with("HTTP/1.1 400 "), "{out}");
    let _ = std::fs::remove_dir_all(&d);
}
