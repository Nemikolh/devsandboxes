//! The package cache's serving core (docs/architecture/daemon/package-cache.md):
//! answers the requests of one intercepted connection to a registry host,
//! already in plaintext inside the TLS the broker terminates.
//!
//! A tarball request ([`keepable`]: a bodiless `GET` on a
//! [`tarball::is_tarball`] path, without `Authorization` or `Cookie`) is
//! answered from the [`store`] when it's kept there. Otherwise it's fetched
//! upstream and streamed to the client and, when the answer is a whole
//! `200` ([`fillable`]), into a temp file hashed on the way and renamed into
//! the store once the body has ended where its framing says. Any other
//! request is passed through, streamed both ways, never kept.
//!
//! One fetch per URL at a time ([`Flights`]): a tarball request that
//! misses while another fetches the same URL waits for that fetch, then
//! reads the blob; when that fetch kept nothing it fetches for itself,
//! without keeping.
//!
//! A tarball miss for an instance another fleet member placed here asks
//! that member first ([`Peer`]), under the URL's lead: a blob it keeps is
//! pulled into the store as an upstream one is, the request answered from
//! it. A peer that lacks it, fails or takes longer than the cache's
//! [`PEER_WAIT`] leaves the miss to upstream.
//!
//! Without a store (it can't be opened) [`pass_through`] answers every
//! request as one that isn't kept.
//!
//! A connection's [`Turns`] is the broker's drain: asked before each
//! request after the first whether to read it, and whether the request in
//! flight is answered with `Connection: close` as the connection's last.

pub mod store;
pub mod tarball;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::audit::Line;
use super::body::BodyReader;
use super::head::{self, Framing, Header, RequestHead, Version};
use super::refusal::Refusal;
use super::serve::{Respond, upstream_headers};
use super::upstream::{self, Body, Length, Request, Response, Upstream};
use store::{Entry, Hit, Store};

pub const PEER_WAIT: Duration = Duration::from_secs(3);

pub const PEER_CONTENT_TYPE: &str = "application/octet-stream";

pub trait Peer: Send + Sync {
    fn pull(&self, key: &str, limit: u64, dest: &Path) -> anyhow::Result<u64>;
}

pub type Peers = Arc<dyn Fn(&crate::state::Instance) -> Option<Arc<dyn Peer>> + Send + Sync>;

pub trait Fetch: Sync {
    fn send(&self, req: Request<'_>) -> io::Result<Response>;
}

impl Fetch for Upstream {
    fn send(&self, req: Request<'_>) -> io::Result<Response> {
        Upstream::send(self, req)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Served {
    Hit,
    Stored,
    Peer,
    Missed,
    Passed,
}

impl Served {
    pub fn marker(self) -> &'static str {
        match self {
            Served::Hit => "hit",
            Served::Stored => "stored",
            Served::Peer => "peer",
            Served::Missed => "missed",
            Served::Passed => "passed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exchange {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub served: Served,
    pub reason: Option<String>,
    pub keep: bool,
    pub ms: u64,
    pub bytes: u64,
}

impl Exchange {
    fn new(head: &RequestHead, path: String) -> Exchange {
        Exchange { method: head.method.clone(), path, status: 0, served: Served::Passed, reason: None, keep: false, ms: 0, bytes: 0 }
    }
}

pub trait Turns {
    fn next(&self, conn: &mut dyn BufRead) -> bool;

    fn closing(&self) -> bool;
}

pub struct Cache {
    store: Store,
    flights: Flights,
    peer_wait: Duration,
}

impl Cache {
    pub fn open(dir: &Path, max: u64) -> io::Result<Cache> {
        Ok(Cache { store: Store::open(dir, max)?, flights: Flights::default(), peer_wait: PEER_WAIT })
    }

    pub fn serve<S: Read + Write>(
        &self,
        fetch: &dyn Fetch,
        peer: Option<&Arc<dyn Peer>>,
        host: &str,
        conn: &mut BufReader<S>,
        turns: &dyn Turns,
        log: &mut dyn FnMut(&Exchange),
    ) {
        serve_each(conn, turns, log, |head, conn| self.request(fetch, peer, host, head, conn, turns));
    }

    pub fn request<S: Read + Write>(
        &self,
        fetch: &dyn Fetch,
        peer: Option<&Arc<dyn Peer>>,
        host: &str,
        head: &RequestHead,
        conn: &mut BufReader<S>,
        turns: &dyn Turns,
    ) -> Exchange {
        let path = head.target.path().to_string();
        let url = format!("https://{host}{path}");
        let mut x = Exchange::new(head, path);
        let answered = match keepable(host, head) {
            true => self.tarball(fetch, peer, &url, head, conn.get_mut(), turns, &mut x),
            false => pass(fetch, &url, head, conn, turns, &mut x),
        };
        match answered {
            Ok(keep) => x.keep = keep,
            Err(e) => {
                x.keep = false;
                x.reason.get_or_insert_with(|| e.to_string());
            }
        }
        x
    }

    #[allow(clippy::too_many_arguments, reason = "one tarball request: the fetcher, its peer, the request, writer, drain and exchange log")]
    fn tarball(
        &self,
        fetch: &dyn Fetch,
        peer: Option<&Arc<dyn Peer>>,
        url: &str,
        head: &RequestHead,
        w: &mut dyn Write,
        turns: &dyn Turns,
        x: &mut Exchange,
    ) -> io::Result<bool> {
        let keep = || head.keep_alive() && !turns.closing();
        if let Some(hit) = self.store.lookup(url) {
            return answer_hit(hit, head, keep(), w, x);
        }
        let lead = match self.flights.join(url) {
            Role::Lead(lead) => lead,
            Role::Wait(flight) => {
                flight.wait();
                if let Some(hit) = self.store.lookup(url) {
                    return answer_hit(hit, head, keep(), w, x);
                }
                return self.fetch(fetch, url, head, turns, w, None, x);
            }
        };
        if let Some(hit) = self.store.lookup(url) {
            return answer_hit(hit, head, keep(), w, x);
        }
        if let Some(peer) = peer
            && self.peer_fill(peer, url).is_ok()
            && let Some(hit) = self.store.lookup(url)
        {
            let answered = answer_hit(hit, head, keep(), w, x);
            x.served = Served::Peer;
            return answered;
        }
        self.fetch(fetch, url, head, turns, w, Some(&lead), x)
    }

    fn peer_fill(&self, peer: &Arc<dyn Peer>, url: &str) -> Result<(), String> {
        let (tmp, file) = self.store.temp().map_err(|e| e.to_string())?;
        drop(file);
        let (tx, rx) = mpsc::channel();
        let slot = Arc::new(Mutex::new(Some(tx)));
        let (peer, key, dest, max, theirs) = (Arc::clone(peer), store::url_key(url), tmp.clone(), self.store.max(), Arc::clone(&slot));
        let spawned = std::thread::Builder::new().name("packages-peer".into()).spawn(move || {
            let got = peer.pull(&key, max, &dest).map_err(|e| format!("{e:#}"));
            let mut slot = theirs.lock().unwrap_or_else(|e| e.into_inner());
            match slot.take() {
                Some(tx) => {
                    let _ = tx.send(got);
                }
                None => {
                    let _ = std::fs::remove_file(&dest);
                }
            }
        });
        if let Err(e) = spawned {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.to_string());
        }
        let got = match rx.recv_timeout(self.peer_wait) {
            Ok(got) => got,
            Err(_) => match slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(_) => return Err(format!("no blob from the peer within {}s", self.peer_wait.as_secs_f32())),
                None => rx.try_recv().unwrap_or_else(|_| Err("the peer's pull ended without an answer".into())),
            },
        };
        let committed = got.and_then(|size| {
            let (n, sha256) = hash_file(&tmp).map_err(|e| e.to_string())?;
            if n != size {
                return Err(format!("pulled {size} bytes, {n} landed"));
            }
            let entry = Entry { url: url.to_string(), sha256, size, content_type: Some(PEER_CONTENT_TYPE.into()) };
            self.store.commit(&tmp, &entry).map_err(|e| e.to_string())
        });
        if committed.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        committed
    }

    #[allow(clippy::too_many_arguments, reason = "one upstream fetch: the fetcher, request, drain, writer, flight lead and exchange log")]
    fn fetch(
        &self,
        fetch: &dyn Fetch,
        url: &str,
        head: &RequestHead,
        turns: &dyn Turns,
        w: &mut dyn Write,
        lead: Option<&Lead<'_>>,
        x: &mut Exchange,
    ) -> io::Result<bool> {
        x.served = Served::Missed;
        let headers = upstream_headers(&head.headers);
        let sent = fetch.send(Request { method: &head.method, url, headers: &headers, body: Body::Empty, private: false, passthrough: None });
        let keep = head.keep_alive() && !turns.closing();
        let mut resp = match sent {
            Ok(resp) => resp,
            Err(e) => return failed(url, &e, keep, w, x),
        };
        x.status = resp.status;
        let http10 = head.version == Version::Http10;
        if lead.is_none() || !fillable(&resp, self.store.max()) {
            return respond(resp, http10, keep, w, x);
        }
        let Ok((tmp, file)) = self.store.temp() else { return respond(resp, http10, keep, w, x) };
        let content_type = head::header(&resp.headers, "content-type").map(|v| String::from_utf8_lossy(v).into_owned());
        let expected = match resp.length {
            Length::Exact(n) => Some(n),
            _ => None,
        };
        let fill = Arc::new(Mutex::new(Fill {
            body: std::mem::replace(&mut resp.body, Box::new(io::empty())),
            file: Some(BufWriter::new(file)),
            hash: Sha256::new(),
            size: 0,
            max: self.store.max(),
            end: End::Open,
        }));
        resp.body = Box::new(Tee(fill.clone()));
        let answered = respond(resp, http10, keep, w, x);
        let mut fill = fill.lock().unwrap_or_else(|e| e.into_inner());
        fill.drain();
        let stored = fill.finish(url, expected, content_type).map(|entry| self.store.commit(&tmp, &entry));
        match stored {
            Some(Ok(())) => x.served = Served::Stored,
            Some(Err(e)) => {
                x.reason = Some(format!("not kept: {e}"));
                let _ = std::fs::remove_file(&tmp);
            }
            None => {
                let _ = std::fs::remove_file(&tmp);
            }
        }
        answered
    }
}

fn hash_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut size = 0u64;
    loop {
        match file.read(&mut buf)? {
            0 => return Ok((size, hex::encode(&hash.finalize()[..]))),
            n => {
                hash.update(&buf[..n]);
                size += n as u64;
            }
        }
    }
}

pub fn pass_through<S: Read + Write>(fetch: &dyn Fetch, host: &str, conn: &mut BufReader<S>, turns: &dyn Turns, log: &mut dyn FnMut(&Exchange)) {
    serve_each(conn, turns, log, |head, conn| {
        let path = head.target.path().to_string();
        let url = format!("https://{host}{path}");
        let mut x = Exchange::new(head, path);
        match pass(fetch, &url, head, conn, turns, &mut x) {
            Ok(keep) => x.keep = keep,
            Err(e) => {
                x.reason.get_or_insert_with(|| e.to_string());
            }
        }
        x
    });
}

fn serve_each<S: Read + Write>(
    conn: &mut BufReader<S>,
    turns: &dyn Turns,
    log: &mut dyn FnMut(&Exchange),
    mut one: impl FnMut(&RequestHead, &mut BufReader<S>) -> Exchange,
) {
    let mut first = true;
    loop {
        if !std::mem::take(&mut first) && !turns.next(conn) {
            return;
        }
        let mut head = match head::read_head(conn) {
            Ok(Some(head)) => head,
            Ok(None) => return,
            Err(e) => {
                if let Some(why) = super::refusal(&e) {
                    let r = Refusal::new(why.status(), "refused", why.to_string());
                    let _ = conn.get_mut().write_all(&r.response(None, true));
                    let _ = conn.get_mut().flush();
                    log(&Exchange {
                        method: String::new(),
                        path: String::new(),
                        status: r.status,
                        served: Served::Passed,
                        reason: Some(r.reason),
                        keep: false,
                        ms: 0,
                        bytes: 0,
                    });
                }
                return;
            }
        };
        if turns.closing() {
            head.headers.push(Header { name: "Connection".into(), value: b"close".to_vec() });
        }
        let start = Instant::now();
        let mut x = one(&head, conn);
        x.ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        log(&x);
        if !x.keep || conn.get_mut().flush().is_err() || turns.closing() {
            return;
        }
    }
}

pub fn keepable(host: &str, head: &RequestHead) -> bool {
    head.method == "GET"
        && head.framing == Framing::Empty
        && head::header_count(&head.headers, "authorization") == 0
        && head::header_count(&head.headers, "cookie") == 0
        && tarball::is_tarball(host, head.target.path())
}

fn fillable(resp: &Response, max: u64) -> bool {
    resp.status == 200
        && resp.decoded.is_none()
        && match resp.length {
            Length::Exact(n) => n <= max,
            Length::Unframed => head::header_count(&resp.headers, "transfer-encoding") > 0,
            Length::Empty => false,
        }
}

fn pass<S: Read + Write>(
    fetch: &dyn Fetch,
    url: &str,
    head: &RequestHead,
    conn: &mut BufReader<S>,
    turns: &dyn Turns,
    x: &mut Exchange,
) -> io::Result<bool> {
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let headers = upstream_headers(&head.headers);
    let accept_encoding = head::list_elements(&head.headers, "accept-encoding").collect::<Vec<_>>().join(&b", "[..]);
    let mut body = BodyReader::new(&mut *conn, head.framing);
    let req_body = match head.framing {
        Framing::Empty => Body::Empty,
        Framing::Length(n) => Body::Length(n, &mut body),
        Framing::Chunked => Body::Chunked(&mut body),
    };
    let sent = fetch.send(Request { method: &head.method, url, headers: &headers, body: req_body, private: false, passthrough: Some(&accept_encoding) });
    let keep = head.keep_alive() && body.is_done() && !turns.closing();
    let w = conn.get_mut();
    match sent {
        Ok(resp) => {
            x.status = resp.status;
            respond(resp, head.version == Version::Http10, keep, w, x)
        }
        Err(e) => failed(url, &e, keep, w, x),
    }
}

fn answer_hit(hit: Hit, head: &RequestHead, keep: bool, w: &mut dyn Write, x: &mut Exchange) -> io::Result<bool> {
    x.served = Served::Hit;
    x.status = 200;
    let headers = match &hit.entry.content_type {
        Some(t) => vec![Header { name: "Content-Type".into(), value: t.as_bytes().to_vec() }],
        None => Vec::new(),
    };
    let size = hit.entry.size;
    let resp = Response {
        status: 200,
        reason: "OK".into(),
        headers,
        length: Length::Exact(size),
        decoded: None,
        body: Box::new(hit.file.take(size)),
        upgraded: None,
    };
    respond(resp, head.version == Version::Http10, keep, w, x)
}

fn respond(resp: Response, http10: bool, keep: bool, w: &mut dyn Write, x: &mut Exchange) -> io::Result<bool> {
    let mut counted = Counted { w, n: 0 };
    let answered = Respond::plain(http10, keep).write(resp, &mut counted, &mut Line::default());
    x.bytes += counted.n;
    answered
}

struct Counted<'a> {
    w: &'a mut dyn Write,
    n: u64,
}

impl Write for Counted<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.w.write(buf)?;
        self.n += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

fn failed(url: &str, e: &io::Error, keep: bool, w: &mut dyn Write, x: &mut Exchange) -> io::Result<bool> {
    let status = super::refusal(e)
        .map(|h| h.status())
        .or_else(|| upstream::upstream_error(e).map(|u| u.status()))
        .unwrap_or(502);
    let r = Refusal::new(status, "error", format!("calling `{url}`: {e}"));
    let answer = r.response(None, !keep);
    w.write_all(&answer)?;
    x.bytes += answer.len() as u64;
    x.status = status;
    x.reason = Some(r.reason);
    Ok(keep)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Open,
    Complete,
    Broken,
}

struct Fill {
    body: Box<dyn Read + Send>,
    file: Option<BufWriter<std::fs::File>>,
    hash: Sha256,
    size: u64,
    max: u64,
    end: End,
}

impl Fill {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = match self.body.read(buf) {
            Ok(n) => n,
            Err(e) => {
                if e.kind() != io::ErrorKind::Interrupted {
                    self.end = End::Broken;
                }
                return Err(e);
            }
        };
        if n == 0 {
            if !buf.is_empty() {
                self.end = End::Complete;
            }
            return Ok(0);
        }
        self.size += n as u64;
        let kept = self.size <= self.max && self.file.as_mut().is_some_and(|f| f.write_all(&buf[..n]).is_ok());
        match kept {
            true => self.hash.update(&buf[..n]),
            false => self.file = None,
        }
        Ok(n)
    }

    fn drain(&mut self) {
        let mut buf = vec![0u8; 16 * 1024];
        while self.end == End::Open && self.file.is_some() {
            match self.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
    }

    fn finish(&mut self, url: &str, expected: Option<u64>, content_type: Option<String>) -> Option<Entry> {
        if self.end != End::Complete || expected.is_some_and(|n| n != self.size) {
            return None;
        }
        let file = self.file.take()?.into_inner().ok()?;
        file.sync_all().ok()?;
        Some(Entry {
            url: url.to_string(),
            sha256: hex::encode(&self.hash.clone().finalize()[..]),
            size: self.size,
            content_type,
        })
    }
}

struct Tee(Arc<Mutex<Fill>>);

impl Read for Tee {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).read(buf)
    }
}

#[derive(Default)]
struct Flights(Mutex<HashMap<String, Arc<Flight>>>);

#[derive(Default)]
struct Flight {
    done: Mutex<bool>,
    ended: Condvar,
}

enum Role<'a> {
    Lead(Lead<'a>),
    Wait(Arc<Flight>),
}

struct Lead<'a> {
    flights: &'a Flights,
    url: String,
    flight: Arc<Flight>,
}

impl Flights {
    fn join(&self, url: &str) -> Role<'_> {
        let mut map = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = map.get(url) {
            return Role::Wait(flight.clone());
        }
        let flight = Arc::new(Flight::default());
        map.insert(url.to_string(), flight.clone());
        Role::Lead(Lead { flights: self, url: url.to_string(), flight })
    }
}

impl Flight {
    fn wait(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        while !*done {
            done = self.ended.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }
}

impl Drop for Lead<'_> {
    fn drop(&mut self) {
        self.flights.0.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.url);
        *self.flight.done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.flight.ended.notify_all();
    }
}
