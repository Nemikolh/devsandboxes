//! The broker's upstream client (docs/architecture/credentials/broker.md,
//! *The call*): one HTTPS request per connection, over rustls
//! with the host's native roots, through the host's proxy env.
//!
//! It owns the transport and nothing else: no redirects followed (a 3xx
//! comes back as is), no headers of its own beyond `Host`, the body's
//! framing, `Accept-Encoding: identity` and `Connection: close`, and every
//! address dialed passes [`addr::allowed`] first. A pass-through request
//! ([`Request::passthrough`], the package cache's uncached ones) sends the
//! client's `Accept-Encoding` instead and gets its body back as encoded;
//! a bodiless `GET`/`HEAD` one also keeps its connection alive for the
//! next ([`pool`]). [`Upstream::upgrade`]
//! sends a WebSocket handshake instead (`Connection: Upgrade`, `Upgrade:
//! websocket`, no body): its `101` (one naming any other protocol is a bad
//! response) comes back with the connection itself ([`Upgraded`]), the
//! bytes read past the head included. The idle timeout bounds one
//! read or write, never the call (a streamed response may run for hours);
//! its default is 5 min, as a non-streamed model call may think that long
//! before its first byte.
//!
//! Hand-rolled over rustls and the broker's own head and body parsers
//! rather than ureq: the check has to run on the address dialed, the proxy
//! tunnel has to be opened to that checked address, and the caller needs
//! the response headers raw and in order; ureq takes a name to its proxy
//! and hands back an `http::HeaderMap`.

pub mod addr;
pub mod pool;
pub mod proxy;
pub mod response;
pub mod url;

#[cfg(test)]
mod tests;

use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

pub use proxy::Proxy;
pub use response::{Encoding, Length};
pub use url::Target;

use super::head::{Framing, Header};

pub const RESERVED: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "accept-encoding",
    "keep-alive",
    "proxy-connection",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
    "expect",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    pub idle: Duration,
}

pub const IDLE: Duration = Duration::from_secs(300);

impl Default for Timeouts {
    fn default() -> Self {
        Timeouts {
            connect: Duration::from_secs(10),
            idle: IDLE,
        }
    }
}

pub enum Body<'a> {
    Empty,
    Length(u64, &'a mut dyn Read),
    Chunked(&'a mut dyn Read),
}

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [Header],
    pub body: Body<'a>,
    pub private: bool,
    pub passthrough: Option<&'a [u8]>,
}

pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<Header>,
    pub length: Length,
    pub decoded: Option<Encoding>,
    pub body: Box<dyn Read + Send>,
    pub upgraded: Option<Upgraded>,
}

pub struct Upgraded {
    pub tls: StreamOwned<ClientConnection, TcpStream>,
    pub early: Vec<u8>,
    pub idle: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamError {
    Invalid(String),
    Refused(IpAddr),
    Unresolved,
    Proxy(u16),
    BadResponse(String),
    Encoding(String),
}

impl UpstreamError {
    pub fn status(&self) -> u16 {
        match self {
            UpstreamError::Invalid(_) => 500,
            UpstreamError::Refused(_) => 403,
            _ => 502,
        }
    }
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UpstreamError::Invalid(what) => write!(f, "invalid upstream request: {what}"),
            UpstreamError::Refused(ip) => {
                write!(f, "upstream address {ip} is loopback, link-local, private or reserved")
            }
            UpstreamError::Unresolved => f.write_str("upstream host resolved to no address"),
            UpstreamError::Proxy(code) => write!(f, "proxy refused CONNECT with {code}"),
            UpstreamError::BadResponse(why) => write!(f, "bad upstream response: {why}"),
            UpstreamError::Encoding(enc) => write!(f, "unsupported upstream Content-Encoding {enc:?}"),
        }
    }
}

impl std::error::Error for UpstreamError {}

impl From<UpstreamError> for io::Error {
    fn from(e: UpstreamError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, e)
    }
}

pub fn upstream_error(e: &io::Error) -> Option<&UpstreamError> {
    e.get_ref()?.downcast_ref()
}

fn bad_response(e: io::Error, what: &str) -> io::Error {
    match super::refusal(&e) {
        Some(why) => UpstreamError::BadResponse(format!("{what}: {why}")).into(),
        None => e,
    }
}

#[derive(Clone)]
pub struct Upstream {
    tls: Arc<ClientConfig>,
    proxy: Option<Proxy>,
    timeouts: Timeouts,
    pool: Arc<pool::Pool>,
}

impl Upstream {
    #[cfg_attr(test, allow(dead_code, reason = "tests inject their roots"))]
    pub fn from_host() -> Result<Upstream> {
        Upstream::from_host_within(Timeouts::default())
    }

    #[cfg_attr(test, allow(dead_code, reason = "tests inject their roots"))]
    pub fn from_host_within(timeouts: Timeouts) -> Result<Upstream> {
        let found = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        let (added, _) = roots.add_parsable_certificates(found.certs);
        if added == 0 {
            match found.errors.first() {
                Some(e) => bail!("no usable TLS root certificates on this host: {e}"),
                None => bail!("no TLS root certificates on this host"),
            }
        }
        let proxy = Proxy::from_env().context("reading the host's proxy env")?;
        Upstream::new(roots, proxy, timeouts)
    }

    pub fn new(roots: RootCertStore, proxy: Option<Proxy>, timeouts: Timeouts) -> Result<Upstream> {
        let mut tls = ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .context("TLS protocol versions")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        tls.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Upstream {
            tls: Arc::new(tls),
            proxy,
            timeouts,
            pool: Arc::default(),
        })
    }

    pub fn idle(&self) -> Duration {
        self.timeouts.idle
    }

    pub fn send(&self, req: Request<'_>) -> io::Result<Response> {
        self.call(req, false)
    }

    pub fn upgrade(&self, req: Request<'_>) -> io::Result<Response> {
        self.call(req, true)
    }

    fn call(&self, req: Request<'_>, upgrade: bool) -> io::Result<Response> {
        let target = Target::parse(req.url)?;
        if upgrade && !matches!(req.body, Body::Empty) {
            return Err(UpstreamError::Invalid("a WebSocket handshake with a body".into()).into());
        }
        let reuse = !upgrade
            && req.passthrough.is_some()
            && matches!(req.body, Body::Empty)
            && (req.method.eq_ignore_ascii_case("GET") || req.method.eq_ignore_ascii_case("HEAD"));
        let head = request_head(req.method, &target, req.headers, &req.body, upgrade, req.passthrough, reuse)?;
        let pooled = reuse.then(|| (Arc::clone(&self.pool), target.authority()));
        if let Some((pool, authority)) = &pooled
            && let Some(tls) = pool.take(authority)
            && let Ok(resp) = self.exchange(tls, &head, Body::Empty, req.method, upgrade, req.passthrough.is_some(), pooled.clone())
        {
            return Ok(resp);
        }
        let tls = self.connect(&target, req.private)?;
        self.exchange(tls, &head, req.body, req.method, upgrade, req.passthrough.is_some(), pooled)
    }

    fn connect(&self, target: &Target, private: bool) -> io::Result<pool::Tls> {
        let addrs = addr::checked((target.host.as_str(), target.port).to_socket_addrs()?.collect(), private)?;
        let tcp = match &self.proxy {
            Some(proxy) if !proxy.bypass(&target.host) => first_ok(&addrs, |a| proxy.tunnel(*a, &self.timeouts))?,
            _ => dial(&addrs, &self.timeouts)?,
        };
        let name = ServerName::try_from(target.host.clone())
            .map_err(|_| UpstreamError::Invalid(format!("TLS server name {:?}", target.host)))?;
        let conn = ClientConnection::new(self.tls.clone(), name).map_err(io::Error::other)?;
        Ok(StreamOwned::new(conn, tcp))
    }

    #[allow(clippy::too_many_arguments, reason = "one exchange on a connection: the request's head, body and method, how to read the answer, and where the connection goes after")]
    fn exchange(
        &self,
        mut tls: pool::Tls,
        head: &[u8],
        body: Body<'_>,
        method: &str,
        upgrade: bool,
        passthrough: bool,
        pooled: Option<(Arc<pool::Pool>, String)>,
    ) -> io::Result<Response> {
        tls.write_all(head)?;
        match body {
            Body::Empty => {}
            Body::Length(n, body) => {
                let sent = io::copy(&mut body.take(n), &mut tls)?;
                if sent != n {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!("request body ended after {sent} of {n} bytes"),
                    ));
                }
            }
            Body::Chunked(body) => send_chunked(body, &mut tls)?,
        }
        tls.flush()?;

        let mut conn = BufReader::new(tls);
        let head = response::read_head(&mut conn, method.eq_ignore_ascii_case("HEAD"), upgrade)?;
        if head.status == 101 {
            let early = conn.buffer().to_vec();
            let upgraded = Upgraded { tls: conn.into_inner(), early, idle: self.timeouts.idle };
            return Ok(Response {
                status: head.status,
                reason: head.reason,
                headers: head.headers,
                length: Length::Empty,
                decoded: None,
                body: Box::new(io::empty()),
                upgraded: Some(upgraded),
            });
        }
        let encoding = match head.framing {
            Some(Framing::Empty) => None,
            _ if passthrough => None,
            _ => response::content_encoding(&head.headers)?,
        };
        let (body, length, decoded) = match (pooled, head.framing) {
            (Some((pool, authority)), Some(framing)) if head.keeps_alive() => {
                let length = match framing {
                    Framing::Empty => Length::Empty,
                    Framing::Length(n) => Length::Exact(n),
                    Framing::Chunked => Length::Unframed,
                };
                let body: Box<dyn Read + Send> = Box::new(pool::Returning::new(conn, framing, pool, authority));
                (body, length, None)
            }
            _ => response::body(conn, head.framing, encoding),
        };
        Ok(Response {
            status: head.status,
            reason: head.reason,
            headers: head.headers,
            length,
            decoded,
            body,
            upgraded: None,
        })
    }
}

fn send_chunked(body: &mut dyn Read, out: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0u8; 16 * 1024];
    let mut frame = Vec::with_capacity(buf.len() + 16);
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        frame.clear();
        write!(frame, "{n:x}\r\n")?;
        frame.extend_from_slice(&buf[..n]);
        frame.extend_from_slice(b"\r\n");
        out.write_all(&frame)?;
        out.flush()?;
    }
    out.write_all(b"0\r\n\r\n")
}

fn request_head(
    method: &str,
    target: &Target,
    headers: &[Header],
    body: &Body<'_>,
    upgrade: bool,
    accept_encoding: Option<&[u8]>,
    keep_alive: bool,
) -> Result<Vec<u8>, UpstreamError> {
    if method.is_empty() || !method.bytes().all(is_tchar) || method.eq_ignore_ascii_case("CONNECT") {
        return Err(UpstreamError::Invalid(format!("method {method:?}")));
    }
    for h in headers {
        if h.name.is_empty() || !h.name.bytes().all(is_tchar) {
            return Err(UpstreamError::Invalid(format!("field name {:?}", h.name)));
        }
        if RESERVED.iter().any(|r| h.name.eq_ignore_ascii_case(r)) {
            return Err(UpstreamError::Invalid(format!("reserved field {:?}", h.name)));
        }
        if h.value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
            return Err(UpstreamError::Invalid(format!("value of field {:?}", h.name)));
        }
    }
    let mut out = format!("{method} {} HTTP/1.1\r\nHost: {}\r\n", target.path, target.authority()).into_bytes();
    for h in headers {
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(&h.value);
        out.extend_from_slice(b"\r\n");
    }
    let accept_encoding = accept_encoding.filter(|v| !v.is_empty()).unwrap_or(b"identity");
    if accept_encoding.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(UpstreamError::Invalid("value of field \"Accept-Encoding\"".into()));
    }
    out.extend_from_slice(b"Accept-Encoding: ");
    out.extend_from_slice(accept_encoding);
    out.extend_from_slice(b"\r\n");
    match body {
        Body::Empty => {}
        Body::Length(n, _) => out.extend_from_slice(format!("Content-Length: {n}\r\n").as_bytes()),
        Body::Chunked(_) => out.extend_from_slice(b"Transfer-Encoding: chunked\r\n"),
    }
    out.extend_from_slice(match (upgrade, keep_alive) {
        (true, _) => &b"Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n"[..],
        (false, true) => &b"\r\n"[..],
        (false, false) => &b"Connection: close\r\n\r\n"[..],
    });
    Ok(out)
}

fn is_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

fn dial(addrs: &[SocketAddr], timeouts: &Timeouts) -> io::Result<TcpStream> {
    first_ok(addrs, |a| {
        let tcp = TcpStream::connect_timeout(a, timeouts.connect)?;
        tcp.set_read_timeout(Some(timeouts.idle))?;
        tcp.set_write_timeout(Some(timeouts.idle))?;
        Ok(tcp)
    })
}

fn first_ok<T>(addrs: &[SocketAddr], mut f: impl FnMut(&SocketAddr) -> io::Result<T>) -> io::Result<T> {
    let mut last = io::Error::from(UpstreamError::Unresolved);
    for a in addrs {
        match f(a) {
            Ok(t) => return Ok(t),
            Err(e) => last = e,
        }
    }
    Err(last)
}
