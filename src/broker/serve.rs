//! The broker as `serve` runs it (docs/architecture/credentials/broker.md):
//! [`Service`] is the [`Broker`] the daemon's bridges hand every
//! `HTTP_PROXY` connection to (a claim's calls, an LFS listener's
//! transfers, a cache host's registry requests), and on the member that
//! placed an instance the end serving its relayed calls
//! ([`Service::serve_placed`]).
//!
//! A claim's call goes upstream only as [`policy::decide`] lets it, but a
//! placed instance's request to an auth upstream (not a `pass` probe),
//! relayed to its placer before policy. An LFS transfer goes only to the
//! `href` behind a handle the broker issued ([`super::lfs`]), a cache
//! host's request only to the package cache ([`super::packages`]): neither
//! is decided by policy. Each request leaves one `access.log` line. The
//! real credential exists only on the way out: injected into the claim's
//! slot, masked wherever it comes back; an upstream 401 to an injected call
//! never reaches the tool. A login's code exchange is the broker's own
//! call; a refresh grant is answered here, the home renewing the real token
//! behind it, never forwarded. Nothing is cached but GitHub's and orgs'
//! answers: `state.toml` is read per request, the home and the instance's
//! config per call carrying its phantom, so edits apply to the next call.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context as _, Result, bail};
use rustls::{ServerConnection, StreamOwned};

use super::asks::{self, Answer, Ask, AskKey, Grants, LoginAnswer, LoginAsk, Registry};
use super::device;
use super::exchange;
use super::register;
use super::logins::{self, DeviceFlow, Issued, Logins, Missing};
use super::audit::{Audit, Line};
use super::body::{BodyReader, ChunkedWriter, Rest};
use super::head::{self, Framing, Header, RequestHead, Version};
use super::policy::{self, Action, Call, Context, Injection, Sources};
use super::redact::Secrets;
use super::refusal::{Refusal, reason_phrase};
use super::upstream::{self, Body, Length, Request, Response, Upstream, UpstreamError};
use super::packages::{self, Cache, Exchange, Fetch, Peers};
use super::placed::{self, Placement, Relay, Unrelayed};
use super::{github, graphql, guard, intercept, lfs, orgs, presence, receive_pack, rewrite, route, websocket};
use crate::config::{Access, Config};
use crate::credentials::SecretKey;
use crate::credentials::answers;
use crate::credentials::ca::{Leaf, MemberCa};
use crate::credentials::claim::{self, Endpoint, Refusal as Shape, Slot};
use crate::credentials::home::{self, Home};
use crate::credentials::instance;
use crate::credentials::oauth::{self, Http};
use crate::credentials::oauth::refresh::{self, Failure, Fresh, Refreshed, Renewer};
use crate::credentials::tokens::{self, Notices};
use crate::credentials::store::{OAuthToken, Record, Secret, Store};
use crate::devsbd::bridge::{Broker, Caller};
use crate::devsbd::proto::ProxyHeader;
use crate::notifier::Popup;
use crate::state::{Instance, State};

const HOP_BY_HOP: &[&str] =
    &["connection", "keep-alive", "proxy-connection", "te", "trailer", "transfer-encoding", "upgrade"];

pub const MAX_REPLAY: u64 = 1024 * 1024;

const FENCE_HEADER: &str = "devsandbox-fence";

const PUBLIC_ONLY: &str = "search made public-only (`is:public` appended)";

const TOKEN_ENDPOINT_RETRY_AFTER_SECS: u16 = 30;

const PACKAGES_KIND: &str = "packages";

const MAX_PUSH_PREFIX: u64 = receive_pack::MAX_COMMAND_LIST + 64 * 1024;

const MAX_PUSH_DRAIN: u64 = 128 * 1024 * 1024;

pub struct Service {
    state: PathBuf,
    data: PathBuf,
    upstream: std::result::Result<Upstream, String>,
    tokens: std::result::Result<Http, String>,
    renewer: Renewer,
    audit: Audit,
    authorities: HashMap<String, String>,
    private_hosts: BTreeSet<String>,
    lfs: Mutex<lfs::Store>,
    github: Mutex<github::Cache>,
    orgs: Mutex<orgs::Cache>,
    ca: Mutex<Option<Arc<RwLock<MemberCa>>>>,
    packages: Mutex<Option<Arc<Cache>>>,
    peers: Option<Peers>,
    relay: Option<Relay>,
    log: fn(&str),
    notices: Mutex<Notices>,
    notify: Notify,
    open_inbox: bool,
    popups: Mutex<crate::devsbd::desktop::RateLimit>,
    asks: Arc<Registry>,
    logins: Arc<Logins>,
    lulls: Mutex<Lulls>,
    max_session: std::time::Duration,
    relays: placed::Slots,
    max_relays: usize,
    lfs_body: BodyBounds,
    waits: placed::Slots,
    max_push_drain: u64,
    answer_wait: std::time::Duration,
    replaced: Mutex<BTreeSet<(String, String)>>,
}

struct Lull<'a> {
    service: &'a Service,
    socket: Option<&'a Arc<UnixStream>>,
}

impl packages::Turns for Lull<'_> {
    fn next(&self, conn: &mut dyn BufRead) -> bool {
        self.service.next_request(conn, self.socket)
    }

    fn closing(&self) -> bool {
        self.service.draining()
    }
}

#[derive(Default)]
struct Lulls {
    draining: bool,
    idle: HashMap<u64, Arc<UnixStream>>,
    next: u64,
}

enum Wire {
    Plain(UnixStream),
    Tls(Box<StreamOwned<ServerConnection, UnixStream>>),
    Placed(UnixStream, Option<placed::Budget>),
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) | Wire::Placed(s, None) => s.read(buf),
            Wire::Tls(s) => s.read(buf),
            Wire::Placed(s, Some(budget)) => budget.read(s, || (&*s).read(buf)),
        }
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Wire::Plain(s) | Wire::Placed(s, _) => s.write(buf),
            Wire::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Wire::Plain(s) | Wire::Placed(s, _) => s.flush(),
            Wire::Tls(s) => s.flush(),
        }
    }
}

impl Wire {
    fn socket(&self) -> &UnixStream {
        match self {
            Wire::Plain(s) | Wire::Placed(s, _) => s,
            Wire::Tls(s) => &s.sock,
        }
    }

    fn arm(&mut self, bounds: BodyBounds) {
        if let Wire::Placed(_, budget @ None) = self {
            *budget = Some(placed::Budget::new(bounds.deadline, bounds.idle));
        }
    }

    fn close(self) {
        if let Wire::Tls(mut s) = self {
            s.conn.send_close_notify();
            let _ = s.flush();
        }
    }
}

type Conn = BufReader<Wire>;

#[derive(Clone, Copy)]
enum At<'a> {
    Local,
    Placed(&'a dyn Placement),
}

type Notify = Box<dyn Fn(Option<&str>, Popup) + Send + Sync>;

impl Service {
    pub fn new(state: PathBuf, upstream: std::result::Result<Upstream, String>) -> Result<Service> {
        let data = state.parent().context("state path has no parent")?.to_path_buf();
        let tokens = upstream.as_ref().map(|u| Http::new(u.clone())).map_err(Clone::clone);
        Ok(Service {
            audit: Audit::in_data(&data),
            renewer: Renewer::new(data.clone()),
            asks: Arc::new(Registry::new(data.clone())),
            logins: Arc::default(),
            state,
            data,
            upstream,
            tokens,
            authorities: HashMap::new(),
            private_hosts: BTreeSet::new(),
            lfs: Mutex::new(lfs::Store::new(lfs::MAX_PER_INSTANCE)),
            ca: Mutex::default(),
            packages: Mutex::default(),
            peers: None,
            relay: None,
            github: Mutex::default(),
            orgs: Mutex::default(),
            log: |_| {},
            notices: Mutex::default(),
            notify: Box::new(|_, popup| crate::notifier::desktop(&popup)),
            open_inbox: false,
            popups: Mutex::default(),
            lulls: Mutex::default(),
            max_session: websocket::MAX_SESSION,
            relays: placed::Slots::default(),
            max_relays: placed::MAX_RELAYS_PER_INSTANCE,
            lfs_body: BodyBounds { deadline: placed::LFS_BODY_DEADLINE, idle: Some(placed::PLACER_WAIT) },
            waits: placed::Slots::default(),
            max_push_drain: MAX_PUSH_DRAIN,
            answer_wait: placed::ANSWER_WAIT,
            replaced: Mutex::default(),
        })
    }

    pub fn from_host(log: fn(&str), asks: Arc<Registry>, logins: Arc<Logins>) -> Result<Service> {
        let upstream = Upstream::from_host().map_err(|e| {
            let why = format!("{e:#}");
            log(&format!("broker: {why}: brokered calls answer 502"));
            why
        });
        Ok(Service { log, asks, logins, ..Service::new(State::path()?, upstream)? })
    }

    pub fn with_peers(mut self, peers: Peers) -> Service {
        self.peers = Some(peers);
        self
    }

    pub fn with_relay(mut self, relay: Relay) -> Service {
        self.relay = Some(relay);
        self
    }

    pub fn logins(&self) -> &Logins {
        &self.logins
    }

    fn load(&self, at: At<'_>) -> Result<State> {
        let mut state = State::load_at(&self.state)?;
        if let At::Placed(p) = at {
            for (key, record) in p.records()? {
                if state.instances.contains_key(&key) {
                    (self.log)(&format!("broker: placement `{}` isn't served: `{key}` names an instance of this host", record.instance_id));
                    continue;
                }
                state.instances.insert(key, record);
            }
        }
        Ok(state)
    }

    pub fn asks(&self) -> &Arc<Registry> {
        &self.asks
    }

    pub fn wait_slot(&self, placement: &str, max: usize) -> Option<placed::Slot<'_>> {
        self.waits.take(placement, max)
    }

    #[cfg(test)]
    pub fn with_authority(mut self, host: &str, authority: &str) -> Service {
        self.authorities.insert(host.to_string(), authority.to_string());
        self
    }

    #[cfg(test)]
    pub fn with_private_host(mut self, host: &str, authority: &str) -> Service {
        self.private_hosts.insert(host.to_string());
        self.with_authority(host, authority)
    }

    #[cfg(test)]
    pub fn with_packages(self, dir: &Path, max: u64) -> Service {
        *self.packages.lock().unwrap() = Some(Arc::new(Cache::open(dir, max).unwrap()));
        self
    }

    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code, reason = "only the Linux daemon replaces the desktop popup"))]
    pub fn with_notify(mut self, notify: impl Fn(Option<&str>, Popup) + Send + Sync + 'static) -> Service {
        self.notify = Box::new(notify);
        self
    }

    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code, reason = "only the Linux daemon opens the Inbox from a popup"))]
    pub fn with_open_inbox(mut self) -> Service {
        self.open_inbox = true;
        self
    }

    #[cfg(test)]
    pub fn with_max_session(mut self, max: std::time::Duration) -> Service {
        self.max_session = max;
        self
    }

    #[cfg(test)]
    pub fn with_lfs_body(mut self, deadline: std::time::Duration, idle: std::time::Duration) -> Service {
        self.lfs_body = BodyBounds { deadline, idle: Some(idle) };
        self
    }

    #[cfg(test)]
    pub fn with_answer_wait(mut self, wait: std::time::Duration) -> Service {
        self.answer_wait = wait;
        self
    }

    #[cfg(test)]
    pub fn with_max_push_drain(mut self, max: u64) -> Service {
        self.max_push_drain = max;
        self
    }

    #[cfg(test)]
    pub fn with_max_relays(mut self, max: usize) -> Service {
        self.max_relays = max;
        self
    }

    #[cfg(test)]
    pub fn with_tokens(mut self, http: Http) -> Service {
        self.tokens = Ok(http);
        self
    }

    fn refresher(&self, now: u64) -> impl Fn(&OAuthToken) -> Refreshed + '_ {
        move |t| match &self.tokens {
            Ok(http) => refresh::refresh(http, t, now),
            Err(why) => Refreshed::Unavailable(why.clone()),
        }
    }

    fn leaf(&self, host: &str) -> Result<Leaf> {
        let ca = {
            let mut slot = self.ca.lock().unwrap_or_else(|e| e.into_inner());
            match &*slot {
                Some(ca) => ca.clone(),
                None => slot.insert(Arc::new(RwLock::new(MemberCa::load_or_create(&self.data)?))).clone(),
            }
        };
        {
            let ca = ca.read().unwrap_or_else(|e| e.into_inner());
            if ca.hosts().contains(host) {
                return ca.leaf(host);
            }
        }
        let mut ca = ca.write().unwrap_or_else(|e| e.into_inner());
        if ca.ensure_hosts(&BTreeSet::from([host.to_string()]))? {
            (self.log)(&format!(
                "broker: the member CA now covers `{host}`: containers trust it once the CA is reinstalled in them"
            ));
        }
        ca.leaf(host)
    }

    fn packages(&self) -> std::result::Result<Arc<Cache>, String> {
        let mut slot = self.packages.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = &*slot {
            return Ok(cache.clone());
        }
        let open = || -> Result<Cache> {
            let max = crate::daemon_config::load()?.packages.max_bytes();
            let dir = crate::daemon_config::package_store()?;
            Cache::open(&dir, max).with_context(|| format!("the package store {}", dir.display()))
        };
        let cache = Arc::new(open().map_err(|e| format!("{e:#}"))?);
        Ok(slot.insert(cache).clone())
    }

    fn open_intercept(&self, caller: &Caller, host: &str, port: u16, stream: UnixStream) -> Option<(Wire, bool)> {
        let mut line = self.line(caller);
        let admitted = match State::load_at(&self.state) {
            Ok(state) => policy::admit_connect(&state, caller, host, port).map(|i| match i {
                policy::Intercepted::Claim(c) => (c.kind.clone(), false),
                policy::Intercepted::Cache => (PACKAGES_KIND.to_string(), true),
            }),
            Err(e) => Err(Refusal::new(503, "error", format!("{e:#}"))),
        };
        let closed = |line: &mut Line, verdict: &str, reason: String| {
            line.verdict = verdict.into();
            line.reason = Some(reason);
            self.audit.write(line);
        };
        let (kind, cache) = match admitted {
            Ok(admitted) => admitted,
            Err(r) => {
                closed(&mut line, r.verdict, r.reason);
                return None;
            }
        };
        line.kind = Some(kind);
        let config = self.leaf(host).and_then(|leaf| intercept::server_config(host, leaf));
        let conn = config.and_then(|c| ServerConnection::new(c).context("the TLS server"));
        let mut tls = match conn {
            Ok(conn) => StreamOwned::new(conn, stream.try_clone().ok()?),
            Err(e) => {
                closed(&mut line, "error", format!("no TLS for `{host}`: {e:#}"));
                return None;
            }
        };
        while tls.conn.is_handshaking() {
            if let Err(e) = tls.conn.complete_io(&mut tls.sock) {
                if e.kind() == io::ErrorKind::InvalidData {
                    closed(&mut line, "refused", format!("TLS handshake for `{host}`: {e}"));
                }
                return None;
            }
        }
        Some((Wire::Tls(Box::new(tls)), cache))
    }

    fn serve_packages(&self, caller: &Caller, host: &str, wire: Wire, socket: Option<&Arc<UnixStream>>) {
        let mut conn = BufReader::new(wire);
        let lull = Lull { service: self, socket };
        let fetch = Dial { upstream: &self.upstream, authorities: &self.authorities, private_hosts: &self.private_hosts };
        match self.packages() {
            Ok(cache) => {
                let peer = self.peers.as_ref().and_then(|peers| {
                    let state = State::load_at(&self.state).ok()?;
                    peers(state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id)?)
                });
                cache.serve(&fetch, peer.as_ref(), host, &mut conn, &lull, &mut |x| self.log_exchange(caller, x, None))
            }
            Err(why) => {
                let why = format!("uncached, no package store: {why}");
                packages::pass_through(&fetch, host, &mut conn, &lull, &mut |x| self.log_exchange(caller, x, Some(&why)))
            }
        }
        let _ = conn.get_mut().flush();
        conn.into_inner().close();
    }

    fn log_exchange(&self, caller: &Caller, x: &Exchange, why: Option<&str>) {
        let line = Line {
            kind: Some(PACKAGES_KIND.into()),
            method: x.method.clone(),
            route: route::path_only(&x.path).to_string(),
            verdict: x.served.marker().into(),
            reason: x.reason.clone().or_else(|| why.map(str::to_string)),
            status: x.status,
            ms: Some(x.ms),
            bytes: Some(x.bytes),
            ..self.line(caller)
        };
        self.audit.write(&line);
    }

    fn line(&self, caller: &Caller) -> Line {
        Line {
            time: crate::inbox::rfc3339(crate::state::Instance::now()),
            instance: caller.instance.clone(),
            instance_id: caller.instance_id.clone(),
            ..Line::default()
        }
    }

    fn draining(&self) -> bool {
        self.lulls.lock().unwrap_or_else(|e| e.into_inner()).draining
    }

    fn read_head(&self, conn: &mut Conn, upgradable: bool) -> io::Result<Option<RequestHead>> {
        let mut read = match upgradable {
            true => head::read_upgradable_head(conn),
            false => head::read_head(conn),
        };
        if self.draining()
            && let Ok(Some(head)) = &mut read
        {
            head.headers.push(Header { name: "Connection".into(), value: b"close".to_vec() });
        }
        read
    }

    fn next_request(&self, conn: &mut dyn BufRead, socket: Option<&Arc<UnixStream>>) -> bool {
        let id = {
            let mut lulls = self.lulls.lock().unwrap_or_else(|e| e.into_inner());
            if lulls.draining {
                return false;
            }
            lulls.next += 1;
            let id = lulls.next;
            if let Some(socket) = socket {
                lulls.idle.insert(id, Arc::clone(socket));
            }
            id
        };
        let more = conn.fill_buf().is_ok_and(|b| !b.is_empty());
        self.lulls.lock().unwrap_or_else(|e| e.into_inner()).idle.remove(&id);
        more
    }

    fn request(&self, at: At<'_>, caller: &Caller, header: &ProxyHeader, conn: &mut Conn) -> io::Result<bool> {
        let read = self.read_head(conn, matches!(header, ProxyHeader::Intercept { .. }));
        let state = self.load(at);
        let own = state.as_ref().ok().and_then(|s| instance_claim(s, caller, header));
        let placed_claim = state.as_ref().ok().is_some_and(|s| placed_claim(s, caller, header));
        let auth = own.as_ref().is_some_and(|c| policy::is_auth_host(c, header));
        let shape = match auth {
            true => Some(Shape::Oauth {}),
            false => own.as_ref().and_then(|c| c.refusal.clone()),
        };
        let mut line = self.line(caller);
        let head = match read {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(false),
            Err(e) => {
                let Some(why) = super::refusal(&e) else { return Err(e) };
                let r = Refusal::new(why.status(), "refused", why.to_string());
                self.refuse(conn.get_mut(), &r, shape.as_ref(), true, &mut line)?;
                return Ok(false);
            }
        };
        conn.get_mut().arm(BodyBounds { deadline: placed::BODY_DEADLINE, idle: Some(placed::PLACER_WAIT) });
        line.method = head.method.clone();
        line.route = route::path_only(head.target.path()).to_string();
        let upgrades = |c: &claim::Pinned| !auth && route::upgrades(c, &head.method, head.target.path());
        if head.websocket && state.is_ok() && !own.as_ref().is_some_and(upgrades) {
            let why = super::HttpError::Upgrade;
            let r = Refusal::new(why.status(), "refused", why.to_string());
            self.refuse(conn.get_mut(), &r, shape.as_ref(), true, &mut line)?;
            return Ok(false);
        }
        let empty_body = matches!(head.framing, Framing::Empty | Framing::Length(0));
        let close_after_refusal = !empty_body || !head.keep_alive();

        let guarded = guard::refuse_browser(&head.headers).and_then(|()| match header {
            ProxyHeader::BaseUrl { listener, .. } => guard::check_host(&head, &format!("127.0.0.1:{listener}"), 80),
            ProxyHeader::Intercept { host, .. } => guard::check_host(&head, host, 443),
            ProxyHeader::Lfs { listener } => guard::check_host(&head, &format!("127.0.0.1:{listener}"), 80),
        });
        if let Err(why) = guarded {
            let r = Refusal::new(why.status(), "refused", why.to_string());
            self.refuse(conn.get_mut(), &r, shape.as_ref(), close_after_refusal, &mut line)?;
            return Ok(!close_after_refusal);
        }
        let state = match state {
            Ok(s) => s,
            Err(e) => {
                let r = Refusal::new(503, "error", format!("{e:#}"));
                self.refuse(conn.get_mut(), &r, None, close_after_refusal, &mut line)?;
                return Ok(!close_after_refusal);
            }
        };
        let probe = |c: &claim::Pinned| match header {
            ProxyHeader::Intercept { host, .. } => policy::pass_route(c, host, &head).is_some(),
            _ => false,
        };
        let registers = |c: &claim::Pinned| match header {
            ProxyHeader::Intercept { host, .. } => policy::registers(c, host, &head),
            _ => false,
        };
        let exchanges = |c: &claim::Pinned| match header {
            ProxyHeader::Intercept { host, .. } => policy::exchanges(c, host, &head),
            _ => false,
        };
        let registration = own.as_ref().is_some_and(registers);
        let exchange_route = own.as_ref().is_some_and(exchanges);
        let relayed = auth && !own.as_ref().is_some_and(probe);
        match at {
            At::Local => {
                let placed = state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id);
                if let Some(inst) = placed.filter(|_| (relayed || registration || exchange_route) && placed_claim) {
                    if matches!(head.framing, Framing::Length(n) if n > exchange::MAX_BODY) {
                        let to = match (relayed, registration) {
                            (true, _) => "an auth host",
                            (false, true) => "a client registration endpoint",
                            (false, false) => "a token endpoint",
                        };
                        let r = Refusal::new(413, "refused", format!("a body over {} bytes to {to}", exchange::MAX_BODY));
                        self.refuse(conn.get_mut(), &r, shape.as_ref(), true, &mut line)?;
                        return Ok(false);
                    }
                    return self.relay(header, &head, inst, conn, &mut line, shape.as_ref(), placed::LOGIN);
                }
            }
            At::Placed(_) => {
                if auth && !relayed {
                    let r = Refusal::new(400, "refused", "a pass probe of a claim's auth host goes from the placed instance's worker, never from the member that placed it");
                    self.refuse(conn.get_mut(), &r, shape.as_ref(), close_after_refusal, &mut line)?;
                    return Ok(!close_after_refusal);
                }
            }
        }

        let mut batch = None;
        if !auth && !placed_claim && route::lfs_batch(&head.method, head.target.path()) {
            match batch_body(&head, conn)? {
                Ok(read) => batch = Some(read),
                Err((r, close)) => {
                    self.refuse(conn.get_mut(), &r, shape.as_ref(), close, &mut line)?;
                    return Ok(!close);
                }
            }
        }
        let mut gql = None;
        let mut marked = None;
        let mut json = None;
        let mut pushed = None;
        let mut token_read = None;
        let own = own.filter(|_| !auth && !placed_claim);
        let path = head.target.path();
        if own.as_ref().is_some_and(exchanges) {
            token_read = Some(token_body(&head, conn, "a token endpoint request")?);
        } else if route::graphql(&head.method, path) && own.as_ref().is_some_and(|c| c.graphql()) {
            let to_api = match header {
                ProxyHeader::BaseUrl { upstream, .. } => upstream == github::API,
                ProxyHeader::Intercept { host, .. } => host == github::API,
                ProxyHeader::Lfs { .. } => false,
            };
            let read_fenced = to_api && own.as_ref().is_some_and(|c| c.fenced());
            match graphql_body(&head, conn, read_fenced)? {
                Ok((body, op, m)) => {
                    gql = Some((body, op));
                    marked = m;
                }
                Err((r, close)) => {
                    self.refuse(conn.get_mut(), &r, shape.as_ref(), close, &mut line)?;
                    return Ok(!close);
                }
            }
        } else if own
            .as_ref()
            .is_some_and(|c| presence::reads_body(c, &head.method, path) || policy::reads_placed_body(c, &head.method, path))
        {
            let empty_is_object = own.as_ref().is_some_and(|c| policy::creates_fork(c, &head.method, path));
            match presence_body(&head, conn, empty_is_object)? {
                Ok(read) => json = Some(read),
                Err((r, close)) => {
                    self.refuse(conn.get_mut(), &r, shape.as_ref(), close, &mut line)?;
                    return Ok(!close);
                }
            }
        } else if own.as_ref().is_some_and(|c| presence::reads_push(c, &head.method, path)) {
            match push_body(&head, conn)? {
                Ok(read) => pushed = Some(read),
                Err((r, Some(read))) => return self.refuse_push(conn, &head, &r, &read, None, &mut line),
                Err((r, None)) => {
                    self.refuse(conn.get_mut(), &r, Some(&Shape::Git {}), true, &mut line)?;
                    return Ok(false);
                }
            }
        }
        let close_after_refusal = match &token_read {
            Some(Ok(_)) => !head.keep_alive() || self.draining(),
            _ => close_after_refusal,
        };
        let call = Call {
            caller,
            header,
            head: &head,
            lfs: batch.as_ref().map(|(_, op)| *op),
            graphql: gql.as_ref().map(|(_, op)| op),
            body: json.as_ref().map(|(_, v)| v),
            push: pushed.as_ref().map(|p: &Pushed| p.push.commands.as_slice()),
            revocation: matches!(&token_read, Some(Ok(b)) if exchange::revocation(head::header(&head.headers, "content-type"), b)),
        };
        let token = |credential: &str| {
            let now = Instance::now();
            self.renewer.token(credential, now, &self.refresher(now)).ok().map(|f| f.token)
        };
        let https = self.upstream.as_ref().ok().map(|upstream| github::Https {
            upstream,
            authority: self.authorities.get(github::API).map_or(github::API, String::as_str),
            token: &token,
        });
        let live = https.as_ref().map(|t| github::Live {
            cache: &self.github,
            transport: t,
            state: &self.state,
            now: Instance::now(),
        });
        let org_https = self.upstream.as_ref().ok().map(|upstream| self.org_https(upstream, &token));
        let org_live = org_https.as_ref().map(|t| orgs::Live { cache: &self.orgs, transport: t, now: Instance::now() });
        let grants = Grants::new(&self.asks);
        let files = Files { data: &self.data, github: live, orgs: org_live, grants: &grants, placement: matches!(at, At::Placed(_)) };
        let mut outcome = policy::decide(&call, &state, &files);
        let mut refused_ref = None;
        while let Action::Ask(ask) = &outcome.action {
            let ask = ask.clone();
            let asked_ref = ask.key.presence.as_ref().filter(|_| pushed.is_some()).map(|p| p.target.clone());
            line.refs.extend(asked_ref.clone());
            let held = self
                .hold(&ask, &mut line)
                .and_then(|()| self.load(at).map_err(|e| Refusal::new(503, "error", format!("{e:#}"))));
            outcome = match held {
                Ok(state) => {
                    grants.allow(ask.key);
                    policy::decide(&call, &state, &files)
                }
                Err(r) => {
                    refused_ref = asked_ref;
                    let on_placer = outcome.context.on_placer;
                    policy::Outcome { action: Action::Refuse(policy::on_placer_todo(r, on_placer)), context: outcome.context }
                }
            };
        }
        let whole = batch.map(|(body, _)| body).or(gql.map(|(body, _)| body)).or(json.map(|(body, _)| body));
        let pre = whole.map(Pre::Whole).or(pushed.map(Pre::Push));
        let cx = outcome.context;
        line.incarnation = cx.incarnation.clone();
        line.kind = cx.kind.clone();
        line.credential = cx.credential.clone();
        line.scope = cx.scope.clone();
        line.phantom = cx.phantom.map(policy::Phantom::marker);
        match outcome.action {
            Action::Refuse(r) => {
                if line.request.is_none() {
                    line.request = r.request.clone();
                }
                if let Some(Pre::Push(p)) = &pre {
                    return self.refuse_push(conn, &head, &r, p, refused_ref.as_deref(), &mut line);
                }
                self.refuse(conn.get_mut(), &r, cx.shape.as_ref(), close_after_refusal, &mut line)?;
                Ok(!close_after_refusal)
            }
            Action::Uninjected { private: true } => {
                let close = close_after_refusal;
                let mut out = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n".to_vec();
                if matches!(cx.shape, Some(Shape::Git {})) {
                    out.extend_from_slice(b"WWW-Authenticate: Basic realm=\"devsandbox\"\r\n");
                }
                if close {
                    out.extend_from_slice(b"Connection: close\r\n");
                }
                out.extend_from_slice(b"\r\n");
                conn.get_mut().write_all(&out)?;
                line.verdict = "uninjected".into();
                line.reason = Some("a private upstream isn't dialed without the phantom".into());
                line.status = 401;
                self.audit.write(&line);
                Ok(!close)
            }
            Action::Uninjected { private: false } => {
                line.verdict = "uninjected".into();
                self.forward(&head, header, Via::Uninjected, &cx, pre, conn, &mut line)
            }
            Action::Outside { slot, private } => {
                line.verdict = "outside".into();
                self.forward(&head, header, Via::Stripped(&slot, private), &cx, pre, conn, &mut line)
            }
            Action::Ask(_) => unreachable!("a held call is decided again until it isn't an ask"),
            Action::Exchange(x) => self.exchange(at, caller, &head, &x, &state, &cx, conn, &mut line, token_read),
            Action::Register(x) => self.register(at, caller, &head, &x, &cx, conn, &mut line),
            Action::Relay => {
                let Some(inst) = state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id) else {
                    unreachable!("policy relays only a call of a recorded instance")
                };
                self.relay(header, &head, inst, conn, &mut line, cx.shape.as_ref(), placed::CREDENTIALED)
            }
            Action::Inject(inj) => {
                let (pre, introspection) = match (&inj.read_fence, marked) {
                    (None, _) => (pre, None),
                    (Some(_), Some(m)) => {
                        let names = inj.fence_names.clone().unwrap_or_default();
                        if let Some(q) = m.searches.iter().find(|q| !github::search::scoped(q, &names)) {
                            let r = Refusal {
                                credential: Some(inj.credential.clone()),
                                scope: cx.scope.clone(),
                                ..Refusal::refused(format!(
                                    "a GraphQL `search` for `{q}` isn't scoped to the instance's repo fence: a search names \
                                     only its repos, by `repo:` qualifiers, and nothing widening them"
                                ))
                            };
                            self.refuse(conn.get_mut(), &r, cx.shape.as_ref(), close_after_refusal, &mut line)?;
                            return Ok(!close_after_refusal);
                        }
                        (Some(Pre::Whole(m.body)), Some(m.introspection))
                    }
                    (Some(_), None) => {
                        let r = Refusal {
                            credential: Some(inj.credential.clone()),
                            scope: cx.scope.clone(),
                            ..Refusal::new(500, "error", "a GraphQL call under the read fence reached the upstream unmarked")
                        };
                        self.refuse(conn.get_mut(), &r, cx.shape.as_ref(), close_after_refusal, &mut line)?;
                        return Ok(!close_after_refusal);
                    }
                };
                let now = Instance::now();
                match self.renewer.token(&inj.credential, now, &self.refresher(now)) {
                    Ok(fresh) => {
                        line.verdict = "allow".into();
                        line.refreshed = fresh.refreshed;
                        if cx.public_only {
                            line.reason = Some(PUBLIC_ONLY.into());
                        }
                        let via = Via::Inject(&inj, fresh, introspection.as_ref());
                        self.forward(&head, header, via, &cx, pre, conn, &mut line)
                    }
                    Err(f) => {
                        let r = policy::on_placer_todo(failure_refusal(f, &inj.credential, cx.scope.clone()), cx.on_placer);
                        if let Some(Pre::Push(p)) = &pre {
                            return self.refuse_push(conn, &head, &r, p, None, &mut line);
                        }
                        self.refuse(conn.get_mut(), &r, cx.shape.as_ref(), close_after_refusal, &mut line)?;
                        Ok(!close_after_refusal)
                    }
                }
            }
        }
    }

    fn record_replaced(&self, line: &Line, cx: &Context) {
        let (Some(incarnation), Some(kind)) = (cx.incarnation.clone(), cx.kind.clone()) else { return };
        let claimed = self.replaced.lock().unwrap_or_else(|e| e.into_inner()).insert((incarnation.clone(), kind.clone()));
        if !claimed {
            return;
        }
        let (data, log, instance, instance_id) = (self.data.clone(), self.log, line.instance.clone(), line.instance_id.clone());
        std::thread::spawn(move || match crate::credentials::replaced::record(&data, &instance_id, &incarnation, &kind) {
            Ok(None) => {}
            Ok(Some(why)) => log(&format!("broker: {why}")),
            Err(e) => log(&format!("broker: cannot record `{instance}`'s replaced `{kind}` token: {e:#}")),
        });
    }

    fn hold(&self, ask: &Ask, line: &mut Line) -> Result<(), Refusal> {
        let named = |r: Refusal| Refusal { credential: Some(ask.key.credential.clone()), scope: Some(ask.key.scope.clone()), ..r };
        let ticket = self.asks.ask(ask).map_err(|r| {
            line.request = r.request.clone();
            named(r)
        })?;
        let id = ticket.id().to_string();
        line.request = Some(id.clone());
        if ticket.opened() {
            self.raise(&id, ask);
        }
        let answer = self.asks.wait(ticket);
        let released = answer.is_none() && self.asks.draining();
        line.decided = Some(match answer {
            Some(a) => a.marker(),
            None if released => "drain",
            None => "timeout",
        });
        match answer {
            Some(a) if a.allows() => Ok(()),
            Some(Answer::DenyOnce) => Err(named(asks::denied_once(&id))),
            Some(_) => Err(named(asks::denied(&id))),
            None if released => Err(named(asks::released(&id, waiting(&id, &ask.key)))),
            None => Err(named(asks::pending(&id, waiting(&id, &ask.key)))),
        }
    }

    fn raise(&self, id: &str, ask: &Ask) {
        let now = std::time::Instant::now();
        let shown = self.popups.lock().unwrap_or_else(|e| e.into_inner()).allow(&ask.key.instance_id, None, now);
        if shown {
            (self.notify)(Some(id), request_popup(ask, self.open_inbox));
        }
    }

    #[allow(clippy::too_many_arguments, reason = "the request, its decision and the state it was decided on, the connection it answers on and its body if read already")]
    fn exchange(
        &self,
        at: At<'_>,
        caller: &Caller,
        head: &RequestHead,
        x: &policy::Exchange,
        state: &State,
        cx: &Context,
        conn: &mut Conn,
        line: &mut Line,
        read: Option<Result<Vec<u8>, Refusal>>,
    ) -> io::Result<bool> {
        let shape = cx.shape.as_ref();
        let named = |r: Refusal| Refusal { credential: cx.credential.clone(), scope: cx.scope.clone(), ..r };
        let content_type = head::header(&head.headers, "content-type");
        let (encoding, media, what) = match x.endpoint {
            Endpoint::Token => (exchange::token_encoding(content_type, &x.brokered), exchange::token_media(&x.brokered), "a token exchange"),
            Endpoint::DeviceCode | Endpoint::DevicePoll => {
                let json = claim::Body::Json;
                (exchange::typed(content_type, json).then_some(json), format!("`{}`", json.media_type()), "a device login request")
            }
        };
        let unread = if head::header(&head.headers, "content-encoding").is_some() {
            Some(format!("{what} with a `Content-Encoding`"))
        } else if encoding.is_none() {
            Some(format!("{what} that isn't {media}"))
        } else if matches!(head.framing, Framing::Length(n) if n > exchange::MAX_BODY) {
            Some(format!("{what} body over {} bytes", exchange::MAX_BODY))
        } else {
            None
        };
        if let Some(why) = unread {
            self.refuse(conn.get_mut(), &named(Refusal::new(400, "refused", why)), shape, true, line)?;
            return Ok(false);
        }
        let read = match read {
            Some(read) => read,
            None => token_body(head, conn, what)?,
        };
        let body = match read {
            Ok(body) => body,
            Err(r) => {
                self.refuse(conn.get_mut(), &named(r), shape, true, line)?;
                return Ok(false);
            }
        };
        let encoding = encoding.expect("an unread body was refused above");
        let redeemed = self.redeem(at, caller, head, x, state, cx, encoding, &body, line);
        let keep = head.keep_alive() && !self.draining();
        let w = conn.get_mut();
        let (status, out) = match redeemed {
            Ok(Redeemed::Tokens(out)) => (200, out),
            Ok(Redeemed::Provider(status, out)) => (status, out),
            Err(r) => {
                let r = Refusal { credential: r.credential.or_else(|| cx.credential.clone()), scope: cx.scope.clone(), ..r };
                let r = policy::on_placer_todo(r, cx.on_placer);
                if line.request.is_none() {
                    line.request = r.request.clone();
                }
                self.refuse(w, &r, shape, !keep, line)?;
                return Ok(keep);
            }
        };
        line.status = status;
        self.audit.write(line);
        let headers = [
            Header { name: "Content-Type".into(), value: b"application/json".to_vec() },
            Header { name: "Cache-Control".into(), value: b"no-store".to_vec() },
            Header { name: "Content-Length".into(), value: out.len().to_string().into_bytes() },
        ];
        w.write_all(&status_head(status, b"", &headers, keep, head.version == Version::Http10))?;
        w.write_all(&out)?;
        Ok(keep)
    }

    #[allow(clippy::too_many_arguments, reason = "the request, its decision and the state it was decided on, and its body and encoding")]
    fn redeem(
        &self,
        at: At<'_>,
        caller: &Caller,
        head: &RequestHead,
        x: &policy::Exchange,
        state: &State,
        cx: &Context,
        encoding: claim::Body,
        body: &[u8],
        line: &mut Line,
    ) -> Result<Redeemed, Refusal> {
        let kind = cx.kind.as_deref().unwrap_or_default();
        let b = &x.brokered;
        match x.endpoint {
            Endpoint::DeviceCode => return self.device_code(caller, x, kind, body, line),
            Endpoint::DevicePoll => return self.device_poll(caller, x, kind, body, line),
            Endpoint::Token => {}
        }
        let grant = match exchange::check(body, encoding, b, &x.clients, kind)? {
            exchange::Checked::Code(grant) => grant,
            exchange::Checked::Refresh(token) => {
                if x.refresh.is_some() {
                    line.credential = x.refresh.clone();
                }
                return self.refresh(caller, x, state, kind, &token, line).map_err(|r| Refusal { credential: r.credential.or_else(|| x.refresh.clone()), ..r });
            }
        };
        let by_device = b.device.as_ref().is_some_and(|d| grant.redirect_uri() == d.redirect_uri);
        let mut client = None;
        let (sent, secrets) = match by_device {
            true => {
                let flow = match self.logins.take_device(&caller.instance_id, kind, grant.code()) {
                    Ok(flow) => flow,
                    Err(missing) => return Err(self.unknown_device(missing, device::unknown_code(kind), line)),
                };
                let issued = flow.issued.expect("a device flow is taken by the code its poll issued");
                if grant.verifier() != issued.verifier {
                    return Err(Refusal::new(
                        400,
                        "refused",
                        format!("a device login's code exchange whose `code_verifier` isn't the one its poll gave: log in again, or `devsandbox login {kind}`"),
                    ));
                }
                let sent = grant.swapped_code(&issued.real_code, &issued.real_verifier);
                (sent, vec![issued.real_code, issued.real_verifier, flow.real_handle])
            }
            false => {
                let challenge = oauth::pkce_challenge(grant.verifier());
                let Some(flow) = self.logins.take(&caller.instance_id, kind, &challenge) else {
                    let why = exchange::no_flow(kind);
                    self.notice_login(caller, exchange::NO_FLOW, &why);
                    return Err(Refusal::new(400, "refused", why));
                };
                match (b.client_id.is_none(), flow.client) {
                    (false, _) => (grant.swapped(&flow.verifier), vec![flow.verifier]),
                    (true, None) => {
                        return Err(Refusal::new(
                            400,
                            "refused",
                            format!("a `{kind}` login whose flow registered no devsandbox client: log in again from the page the agent opens"),
                        ));
                    }
                    (true, Some(c)) => {
                        if grant.client_id() != c.agent_client_id {
                            return Err(Refusal::new(
                                400,
                                "refused",
                                format!(
                                    "a token exchange whose `client_id` isn't the one its `{kind}` login was opened with (`{}`): log in again",
                                    crate::open::printable(&c.agent_client_id)
                                ),
                            ));
                        }
                        if grant.redirect_uri() != c.redirect_uri {
                            return Err(Refusal::new(
                                400,
                                "refused",
                                format!(
                                    "a token exchange whose `redirect_uri` isn't the one its `{kind}` login was opened with (`{}`): log in again",
                                    crate::open::printable(&c.redirect_uri)
                                ),
                            ));
                        }
                        let secret = c.client_secret.as_ref().map(Secret::expose);
                        let sent = grant.swapped_client(&c.client_id, secret, &flow.verifier, c.resource.as_deref());
                        let secrets = [Some(flow.verifier), secret.map(str::to_string)].into_iter().flatten().collect();
                        client = Some(c);
                        (sent, secrets)
                    }
                }
            }
        };
        let secrets: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let (status, content_type, reply) = self.post_auth(&b.token, b.body, &sent, &format!("exchange the `{kind}` login's code"))?;
        let set = match oauth::parse_token_reply(status, content_type.as_deref(), &reply) {
            Err(e) => return Err(Refusal::new(502, "error", format!("the `{kind}` login's code exchange: {e:#}"))),
            Ok(oauth::Reply::Error(e)) => {
                let (status, out) = exchange::provider_error(status, &e, kind, &secrets, !by_device);
                line.verdict = "refused".into();
                line.reason = Some(match e.code.as_str() {
                    exchange::INVALID_GRANT if !by_device => {
                        let why = exchange::invalid_grant(kind);
                        self.notice_login(caller, exchange::INVALID_GRANT, &why);
                        why
                    }
                    code => format!("the `{kind}` token endpoint answered `{}`", crate::open::printable(code)),
                });
                return Ok(Redeemed::Provider(status, out));
            }
            Ok(oauth::Reply::Token(set)) => set,
        };
        let fields = oauth::fields(content_type.as_deref(), &reply).unwrap_or_default();
        let account = exchange::account(&fields, &b.account, &b.account_claims);
        let shown = account.as_deref();
        let ask = Ask {
            key: AskKey {
                instance_id: caller.instance_id.clone(),
                credential: x.credential.clone(),
                scope: exchange::LOGIN_SCOPE.to_string(),
                repo: None,
                presence: None,
            },
            instance: caller.instance.clone(),
            sandbox: x.sandbox.clone(),
            kind: kind.to_string(),
            method: head.method.clone(),
            route: route::path_only(head.target.path()).to_string(),
            hold: std::time::Duration::from_secs(b.hold.into()),
            login: Some(LoginAsk {
                account: account.clone(),
                new: x.expect == home::Expect::New,
                profile: SecretKey::parse(&x.credential).ok().and_then(|k| k.profile),
                note: x.note.clone(),
                replaces: x.replaces.clone(),
            }),
        };
        let ticket = self.asks.ask(&ask)?;
        let id = ticket.id().to_string();
        line.request = Some(id.clone());
        if ticket.opened() {
            let now = std::time::Instant::now();
            if self.popups.lock().unwrap_or_else(|e| e.into_inner()).allow(&caller.instance_id, None, now) {
                let popup = exchange::login_popup(&caller.instance, &x.credential, kind, shown, x.expect == home::Expect::New, x.replaces.as_deref(), self.open_inbox);
                (self.notify)(Some(&id), popup);
            }
        }
        let answer = self.asks.wait_login(ticket);
        let released = answer.is_none() && self.asks.draining();
        line.decided = Some(match &answer {
            Some(LoginAnswer::Once { .. }) => "once",
            Some(LoginAnswer::Deny) => "deny",
            None if released => "drain",
            None => "timeout",
        });
        let requested = |r: Refusal| Refusal { request: Some(id.clone()), ..r };
        let named = match answer {
            Some(LoginAnswer::Once { name }) => name,
            Some(LoginAnswer::Deny) => {
                return Err(requested(Refusal {
                    oauth_error: Some("access_denied"),
                    ..Refusal::new(400, "denied", format!("denied on the home (request {id})"))
                }));
            }
            None if released => {
                return Err(asks::released(
                    &id,
                    format!("the login wasn't confirmed before devsandbox's daemon restarted (request {id}): log in again"),
                ));
            }
            None => {
                return Err(requested(Refusal::new(
                    400,
                    "pending",
                    format!("the login wasn't confirmed within {} s (request {id}): log in again", b.hold),
                )));
            }
        };
        let refreshes = set.refresh_token.as_ref().is_some_and(|t| !t.expose().is_empty());
        let ids = exchange::issues_id_token(&fields);
        let tokens: Vec<String> =
            [Some(&set.access_token), set.refresh_token.as_ref()].into_iter().flatten().map(|t| t.expose().to_string()).collect();
        let agent_client = client.as_ref().map(|c| c.agent_client_id.clone()).filter(|c| logins::metadata_client(c));
        let record = Record::OAuth(match client {
            Some(c) => OAuthToken {
                body: b.refresh_encoding(),
                client_secret: c.client_secret,
                resource: c.resource,
                ..set.into_record(&b.token, &c.client_id, Instance::now())
            },
            None => OAuthToken { body: b.refresh_encoding(), ..set.into_record(&b.token, x.pinned_client(), Instance::now()) },
        });
        let login = home::Login {
            kind,
            fresh: home::Entry::new(kind, x.profiles.clone()),
            expect: x.expect,
            expires_at: None,
            approve: x.builtin.as_deref().map_or(home::Approve::Nothing, home::Approve::Builtin),
            confirmed: x.replaces.as_deref().map(|replaces| home::Confirmed { replaces, read_at: x.read_at }),
        };
        let key = match named {
            Some(name) => Ok(SecretKey::shared(&name)),
            None => SecretKey::parse(&x.credential),
        };
        let name = key.as_ref().map_or_else(|_| x.credential.clone(), ToString::to_string);
        let stored = key.as_ref().map_or_else(|_| format!("stored as credential `{name}`"), |k| exchange::stored_as(k, x.expect == home::Expect::Add));
        if let Err(e) = key.and_then(|key| home::store_login(&self.data, &key, &record, login)) {
            return Err(requested(Refusal {
                credential: Some(name),
                ..Refusal::refused(format!("the login wasn't stored, its tokens dropped: {e:#}"))
            }));
        }
        line.credential = Some(name.clone());
        line.verdict = "allow".into();
        line.reason = Some(stored.clone());
        if let Some(client) = &agent_client
            && let Err(e) = self.remember_client(at, caller, kind, x, client)
        {
            (self.log)(&format!("broker: cannot record `{}`'s `{kind}` login's agent client, its refreshes refused: {e:#}", caller.instance));
        }
        let (refresh, id) = match self.mint_login(at, caller, kind, x, refreshes, ids) {
            Ok(minted) => minted,
            Err(e) => {
                let why = format!("{e:#}");
                let what = match (refreshes, ids) {
                    (true, true) => "a refresh token or an id token, their phantoms",
                    (false, true) => "an id token, its phantom",
                    _ => "a refresh token, its phantom",
                };
                (self.log)(&format!("broker: cannot record `{}`'s `{kind}` login phantoms: {why}", caller.instance));
                line.reason = Some(format!("{stored}; answered without {what} not recorded: {why}"));
                (None, None)
            }
        };
        let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
        let minted = exchange::Minted { access: &x.phantom, refresh: refresh.as_deref(), id: id.as_deref() };
        Ok(Redeemed::Tokens(exchange::answer(fields, &minted, &tokens, &secrets, Instance::now())))
    }

    fn post_auth(&self, url: &str, encoding: claim::Body, body: &[u8], what: &str) -> Result<(u16, Option<String>, Vec<u8>), Refusal> {
        let http = self.tokens.as_ref().map_err(|why| Refusal::new(502, "error", why.clone()))?;
        let unavailable = |why: String| Refusal { retry_after_secs: Some(TOKEN_ENDPOINT_RETRY_AFTER_SECS), ..Refusal::new(503, "error", why) };
        http.post_encoded(&self.via_authority(url), encoding, body).map_err(|e| unavailable(format!("cannot {what}: {e:#}")))
    }

    fn unknown_device(&self, missing: Missing, why: String, line: &mut Line) -> Refusal {
        match missing {
            Missing::Foreign => {
                line.phantom = Some(policy::Phantom::Foreign.marker());
                Refusal::new(400, "leak", "another instance's device login phantom was sent from this one")
            }
            Missing::OtherClaim(other) => {
                line.phantom = Some(policy::Phantom::OtherClaim.marker());
                Refusal::new(400, "leak", format!("the `{other}` claim's device login phantom was sent to another claim's login"))
            }
            Missing::None => Refusal::new(400, "refused", why),
        }
    }

    fn device_code(&self, caller: &Caller, x: &policy::Exchange, kind: &str, body: &[u8], line: &mut Line) -> Result<Redeemed, Refusal> {
        let b = &x.brokered;
        let sent = device::check_code(body, x.pinned_client(), kind)?;
        if let Some(wait) = self.logins.device_full(&caller.instance_id) {
            return Err(Refusal::new(400, "refused", device::full(kind, wait)));
        }
        let url = b.url(Endpoint::DeviceCode);
        let (status, content_type, reply) = self.post_auth(url, claim::Body::Json, &sent, &format!("request the `{kind}` login's device code"))?;
        let handle = instance::mint_brokered(kind, x.prefix.as_ref()).map_err(|e| Refusal::new(500, "error", format!("{e:#}")))?;
        match device::code_answer(status, content_type.as_deref(), &reply, &handle, kind)? {
            device::Coded::Issued { real, user_code, out } => {
                let flow = DeviceFlow {
                    instance_id: caller.instance_id.clone(),
                    kind: kind.to_string(),
                    handle,
                    real_handle: real,
                    user_code,
                    issued: None,
                    recorded_at: self.logins.now(),
                };
                if !self.logins.record_device(flow) {
                    let wait = self.logins.device_full(&caller.instance_id).unwrap_or_default();
                    return Err(Refusal::new(400, "refused", device::full(kind, wait)));
                }
                line.verdict = "allow".into();
                line.reason = Some("a device login's user code, answered with a phantom handle".into());
                Ok(Redeemed::Provider(status, out))
            }
            device::Coded::Passed(status, out) => {
                line.verdict = "refused".into();
                line.reason = Some(format!("the `{kind}` device login's user-code request was answered {status}"));
                Ok(Redeemed::Provider(status, out))
            }
        }
    }

    fn device_poll(&self, caller: &Caller, x: &policy::Exchange, kind: &str, body: &[u8], line: &mut Line) -> Result<Redeemed, Refusal> {
        let b = &x.brokered;
        let poll = device::check_poll(body)?;
        let flow = match self.logins.device(&caller.instance_id, kind, &poll.handle) {
            Ok(flow) => flow,
            Err(missing) => return Err(self.unknown_device(missing, device::unknown_handle(kind), line)),
        };
        if flow.user_code != poll.user_code {
            return Err(Refusal::new(400, "refused", "a device login poll whose `user_code` isn't its login's"));
        }
        let sent = device::poll_body(&flow.real_handle, &flow.user_code);
        let url = b.url(Endpoint::DevicePoll);
        let (status, content_type, reply) = self.post_auth(url, claim::Body::Json, &sent, &format!("poll the `{kind}` device login"))?;
        let mint = || instance::mint_brokered(kind, x.prefix.as_ref()).map_err(|e| Refusal::new(500, "error", format!("{e:#}")));
        let (code, verifier) = (mint()?, mint()?);
        match device::poll_answer(status, content_type.as_deref(), &reply, &flow.real_handle, &code, &verifier, kind)? {
            device::Polled::Issued { real_code, real_verifier, out } => {
                let issued = Issued { code: code.clone(), verifier, real_code, real_verifier };
                let Some(kept) = self.logins.issue(&caller.instance_id, &flow.handle, issued) else {
                    return Err(Refusal::new(400, "refused", device::unknown_handle(kind)));
                };
                let out = match kept.code == code {
                    true => out,
                    false => {
                        let again = device::poll_answer(status, content_type.as_deref(), &reply, &flow.real_handle, &kept.code, &kept.verifier, kind)?;
                        let device::Polled::Issued { out, .. } = again else {
                            return Err(Refusal::new(502, "error", format!("the `{kind}` device login's poll answer changed")));
                        };
                        out
                    }
                };
                line.verdict = "allow".into();
                line.reason = Some("a device login's poll, its code and verifier answered as phantoms".into());
                Ok(Redeemed::Provider(status, out))
            }
            device::Polled::Passed(status, out) => {
                let pending = matches!(status, 403 | 404);
                line.verdict = if pending { "allow" } else { "refused" }.into();
                line.reason = Some(match pending {
                    true => format!("a device login's poll, still pending ({status})"),
                    false => format!("the `{kind}` device login's poll was answered {status}"),
                });
                Ok(Redeemed::Provider(status, out))
            }
        }
    }

    fn refresh(
        &self,
        caller: &Caller,
        x: &policy::Exchange,
        state: &State,
        kind: &str,
        token: &str,
        line: &mut Line,
    ) -> Result<Redeemed, Refusal> {
        let login = x.credential.as_str();
        let (phantom, held) = policy::refresh_holder(state, caller, kind, &x.phantom, login, token);
        line.phantom = phantom.map(policy::Phantom::marker);
        held?;
        let lost = |why: String| exchange::refresh_refused(login, why);
        let Some(name) = &x.refresh else {
            return Err(lost(format!("no `{kind}` credential is granted to this instance any more: log in again")));
        };
        let now = Instance::now();
        let (record, refreshed) = self.renewer.current(name, now, &self.refresher(now)).map_err(|f| match f {
            Failure::Missing => lost(format!("credential `{name}` holds no secret any more: log in again")),
            Failure::Refused(why) => lost(format!("renewing credential `{name}`'s token was refused: {why}; log in again")),
            f => failure_refusal(f, name, None),
        })?;
        line.refreshed = refreshed;
        let this_login = |t: &OAuthToken| match x.brokered.client_id {
            Some(_) => t.client_id == x.pinned_client(),
            None => t.token_url == x.brokered.token,
        };
        let t = match record {
            Record::OAuth(t) if t.refresh_token.is_some() && this_login(&t) => t,
            _ => {
                return Err(lost(format!(
                    "credential `{name}` no longer holds the `{kind}` login this refresh phantom was minted for: log in again"
                )));
            }
        };
        line.verdict = "allow".into();
        line.reason = Some("a refresh, answered with the instance's phantoms".into());
        let id = state
            .instances
            .get(&caller.instance)
            .filter(|i| i.instance_id == caller.instance_id)
            .and_then(|i| i.claims.iter().find(|c| c.kind == kind && c.phantom == x.phantom))
            .and_then(|c| c.minted.get(instance::ID_TOKEN));
        let minted = exchange::Minted { access: &x.phantom, refresh: Some(token), id: id.map(String::as_str) };
        Ok(Redeemed::Tokens(exchange::refreshed(&t, &minted, now)))
    }

    fn mint_login(
        &self,
        at: At<'_>,
        caller: &Caller,
        kind: &str,
        x: &policy::Exchange,
        refresh: bool,
        id: bool,
    ) -> anyhow::Result<(Option<String>, Option<String>)> {
        if !refresh && !id {
            return Ok((None, None));
        }
        let mint = |wanted: bool| wanted.then(|| instance::mint_brokered(kind, x.prefix.as_ref())).transpose();
        let (refresh, id) = (mint(refresh)?, mint(id)?);
        if let At::Placed(p) = at {
            let minted: Vec<(&str, &str)> = [(instance::REFRESH_TOKEN, &refresh), (instance::ID_TOKEN, &id)]
                .into_iter()
                .filter_map(|(token, phantom)| Some((token, phantom.as_deref()?)))
                .collect();
            p.mint(kind, &x.phantom, &minted)?;
            return Ok((refresh, id));
        }
        State::update_at(&self.state, |s| {
            let inst = s
                .instances
                .get_mut(&caller.instance)
                .filter(|i| i.instance_id == caller.instance_id)
                .with_context(|| format!("instance `{}` has no record on this host", caller.instance))?;
            let claim = inst
                .claims
                .iter_mut()
                .find(|c| c.kind == kind && c.phantom == x.phantom)
                .with_context(|| format!("instance `{}` no longer holds this `{kind}` claim", caller.instance))?;
            for (token, phantom) in [(instance::REFRESH_TOKEN, &refresh), (instance::ID_TOKEN, &id)] {
                if let Some(p) = phantom {
                    claim.minted.insert(token.to_string(), p.clone());
                }
            }
            claim.drop_login_files();
            Ok(())
        })?;
        Ok((refresh, id))
    }

    fn remember_client(&self, at: At<'_>, caller: &Caller, kind: &str, x: &policy::Exchange, client: &str) -> anyhow::Result<()> {
        if let At::Placed(p) = at {
            return p.remember_client(kind, &x.phantom, client);
        }
        State::update_at(&self.state, |s| {
            let inst = s
                .instances
                .get_mut(&caller.instance)
                .filter(|i| i.instance_id == caller.instance_id)
                .with_context(|| format!("instance `{}` has no record on this host", caller.instance))?;
            let claim = inst
                .claims
                .iter_mut()
                .find(|c| c.kind == kind && c.phantom == x.phantom)
                .with_context(|| format!("instance `{}` no longer holds this `{kind}` claim", caller.instance))?;
            instance::remember_client(&mut claim.agent_clients, client);
            Ok(())
        })
    }

    #[allow(clippy::too_many_arguments, reason = "the request, its decision and the connection it answers on")]
    fn register(
        &self,
        at: At<'_>,
        caller: &Caller,
        head: &RequestHead,
        x: &policy::Register,
        cx: &Context,
        conn: &mut Conn,
        line: &mut Line,
    ) -> io::Result<bool> {
        let shape = cx.shape.as_ref();
        let kind = cx.kind.as_deref().unwrap_or_default();
        let json = claim::Body::Json;
        let what = "a client registration";
        let unread = if head::header(&head.headers, "content-encoding").is_some() {
            Some(format!("{what} with a `Content-Encoding`"))
        } else if !exchange::typed(head::header(&head.headers, "content-type"), json) {
            Some(format!("{what} that isn't `{}`", json.media_type()))
        } else if matches!(head.framing, Framing::Length(n) if n > exchange::MAX_BODY) {
            Some(format!("{what} body over {} bytes", exchange::MAX_BODY))
        } else {
            None
        };
        if let Some(why) = unread {
            self.refuse(conn.get_mut(), &register::refused(register::INVALID_CLIENT_METADATA, why), shape, true, line)?;
            return Ok(false);
        }
        if head.expect_continue {
            conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            conn.get_mut().flush()?;
        }
        let mut body = Vec::new();
        let mut reader = BodyReader::new(&mut *conn, head.framing);
        if let Err(e) = (&mut reader).take(exchange::MAX_BODY + 1).read_to_end(&mut body) {
            let Some(why) = super::refusal(&e) else { return Err(e) };
            self.refuse(conn.get_mut(), &Refusal::new(why.status(), "refused", why.to_string()), shape, true, line)?;
            return Ok(false);
        }
        if body.len() as u64 > exchange::MAX_BODY {
            let r = register::refused(register::INVALID_CLIENT_METADATA, format!("{what} body over {} bytes", exchange::MAX_BODY));
            self.refuse(conn.get_mut(), &r, shape, true, line)?;
            return Ok(false);
        }
        let keep = head.keep_alive() && !self.draining();
        let answered = register::check(&body).and_then(|reg| {
            let id = self.mint_client(at, caller, kind, x).map_err(|e| {
                Refusal::new(500, "error", format!("cannot record the `{kind}` claim's phantom client: {e:#}"))
            })?;
            Ok(register::answer(&reg, &id, Instance::now()))
        });
        let w = conn.get_mut();
        let out = match answered {
            Ok(out) => out,
            Err(r) => {
                self.refuse(w, &r, shape, !keep, line)?;
                return Ok(keep);
            }
        };
        line.verdict = "allow".into();
        line.reason = Some("a client registration, answered by the broker with a phantom client".into());
        line.status = 201;
        self.audit.write(line);
        let headers = [
            Header { name: "Content-Type".into(), value: b"application/json".to_vec() },
            Header { name: "Cache-Control".into(), value: b"no-store".to_vec() },
            Header { name: "Content-Length".into(), value: out.len().to_string().into_bytes() },
        ];
        w.write_all(&status_head(201, b"", &headers, keep, head.version == Version::Http10))?;
        w.write_all(&out)?;
        Ok(keep)
    }

    fn mint_client(&self, at: At<'_>, caller: &Caller, kind: &str, x: &policy::Register) -> anyhow::Result<String> {
        let id = instance::mint_brokered(kind, x.prefix.as_ref())?;
        if let At::Placed(p) = at {
            p.mint(kind, &x.phantom, &[(instance::CLIENT_ID, &id)])?;
            return Ok(id);
        }
        State::update_at(&self.state, |s| {
            let inst = s
                .instances
                .get_mut(&caller.instance)
                .filter(|i| i.instance_id == caller.instance_id)
                .with_context(|| format!("instance `{}` has no record on this host", caller.instance))?;
            let claim = inst
                .claims
                .iter_mut()
                .find(|c| c.kind == kind && c.phantom == x.phantom)
                .with_context(|| format!("instance `{}` no longer holds this `{kind}` claim", caller.instance))?;
            claim.minted.insert(instance::CLIENT_ID.to_string(), id.clone());
            Ok(())
        })?;
        Ok(id)
    }

    fn notice_login(&self, caller: &Caller, key: &str, why: &str) {
        let now = std::time::Instant::now();
        let shown = self.popups.lock().unwrap_or_else(|e| e.into_inner()).allow(&caller.instance_id, Some(key), now);
        if shown {
            let instance = crate::open::printable(&caller.instance);
            (self.notify)(None, Popup::new("credentials", format!("{instance}: {why}")));
        }
    }

    fn via_authority(&self, url: &str) -> String {
        let rest = url.strip_prefix("https://").unwrap_or(url);
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        match self.authorities.get(host) {
            Some(authority) => format!("https://{authority}{path}"),
            None => url.to_string(),
        }
    }

    fn org_https<'a>(
        &'a self,
        upstream: &'a Upstream,
        token: &'a dyn Fn(&str) -> Option<crate::credentials::store::Secret>,
    ) -> orgs::Https<'a> {
        orgs::Https { upstream, authorities: &self.authorities, private_hosts: &self.private_hosts, token }
    }

    fn refuse(
        &self,
        w: &mut dyn Write,
        r: &Refusal,
        shape: Option<&Shape>,
        close: bool,
        line: &mut Line,
    ) -> io::Result<()> {
        line.verdict = r.verdict.to_string();
        line.reason = Some(r.reason.clone());
        line.status = r.status;
        self.audit.write(line);
        w.write_all(&r.response(shape, close))
    }

    fn refuse_push(
        &self,
        conn: &mut Conn,
        head: &RequestHead,
        r: &Refusal,
        pushed: &Pushed,
        refused: Option<&str>,
        line: &mut Line,
    ) -> io::Result<bool> {
        let git = Some(&Shape::Git {});
        let push = &pushed.push;
        let Some(report) = receive_pack::report(&push.caps, &push.commands, refused, &r.reason, r.todo.as_deref()) else {
            let close = !pushed.rest.is_done() || !head.keep_alive();
            self.refuse(conn.get_mut(), r, git, close, line)?;
            return Ok(!close);
        };
        let mut body = BodyReader::resume(&mut *conn, pushed.rest);
        let drained = io::copy(&mut (&mut body).take(self.max_push_drain), &mut io::sink());
        let done = body.is_done();
        if let Err(e) = drained {
            let Some(why) = super::refusal(&e) else {
                line.verdict = r.verdict.to_string();
                line.reason = Some(format!("{}; unanswered, its pack's drain failed: {e}", r.reason));
                line.status = 0;
                self.audit.write(line);
                return Err(e);
            };
            self.refuse(conn.get_mut(), &Refusal::new(why.status(), "refused", why.to_string()), git, true, line)?;
            return Ok(false);
        }
        if !done {
            self.refuse(conn.get_mut(), r, git, true, line)?;
            return Ok(false);
        }
        let close = !head.keep_alive() || self.draining();
        line.verdict = r.verdict.to_string();
        line.reason = Some(r.reason.clone());
        line.status = 200;
        self.audit.write(line);
        conn.get_mut().write_all(&receive_pack::response(&report, close))?;
        Ok(!close)
    }

    #[allow(clippy::too_many_arguments, reason = "the request, its route and context, a body already read for policy, and the connection it answers on")]
    fn forward(
        &self,
        head: &RequestHead,
        header: &ProxyHeader,
        via: Via<'_>,
        cx: &Context,
        pre: Option<Pre>,
        conn: &mut Conn,
        line: &mut Line,
    ) -> io::Result<bool> {
        let (inject, strip, introspection) = match via {
            Via::Uninjected => (None, None, None),
            Via::Inject(inj, fresh, introspection) => (Some((inj, fresh)), None, introspection),
            Via::Stripped(slot, private) => (None, Some((slot, private)), None),
        };
        let upstream_host = match header {
            ProxyHeader::BaseUrl { upstream, .. } => upstream.as_str(),
            ProxyHeader::Intercept { host, .. } => host.as_str(),
            ProxyHeader::Lfs { .. } => unreachable!("policy refuses an LFS listener's request"),
        };
        let keep = head.keep_alive();
        let upstream = match &self.upstream {
            Ok(u) => u,
            Err(why) => {
                let r = Refusal::new(502, "error", why.clone());
                let close = !keep || !matches!(head.framing, Framing::Empty | Framing::Length(0));
                self.refuse(conn.get_mut(), &r, cx.shape.as_ref(), close, line)?;
                return Ok(!close);
            }
        };
        let authority = self.authorities.get(upstream_host).map_or(upstream_host, String::as_str);
        if head.expect_continue && pre.is_none() {
            conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            conn.get_mut().flush()?;
        }
        let (whole, mut prefix, rest) = match pre {
            Some(Pre::Whole(body)) => (Some(body), Vec::new(), None),
            Some(Pre::Push(p)) => (None, p.prefix, Some(p.rest)),
            None => (None, Vec::new(), None),
        };
        let read_ahead = whole.is_some();

        let mut body = match rest {
            Some(rest) => BodyReader::resume(&mut *conn, rest),
            None => BodyReader::new(&mut *conn, head.framing),
        };
        let replayable = inject.as_ref().is_some_and(|(_, f)| f.renewable && !f.refreshed);
        let held = match head.framing {
            _ if read_ahead => whole,
            _ if !replayable => None,
            Framing::Empty => Some(Vec::new()),
            Framing::Length(n) if n <= MAX_REPLAY => {
                let mut buf = std::mem::take(&mut prefix);
                if let Err(e) = body.read_to_end(&mut buf) {
                    return self.failed(conn.get_mut(), upstream_host, &e, cx, false, line);
                }
                Some(buf)
            }
            _ => None,
        };
        let inj = inject.as_ref().map(|(i, _)| *i);
        let mut token = inject.as_ref().map(|(_, f)| f.token.clone());
        let private = self.private_hosts.contains(upstream_host);
        let to = Target { upstream, authority, head, strip, private, marked: introspection.is_some() };
        let (sent, mut path) = {
            let mut streamed = (&prefix[..]).chain(&mut body);
            to.send(inj.zip(token.as_ref().map(|t| t.expose())), held.as_deref(), &mut streamed)
        };
        let keep = keep && (read_ahead || body.is_done());
        let w = conn.get_mut();
        let mut resp = match sent {
            Ok(resp) => resp,
            Err(e) => return self.failed(w, upstream_host, &e, cx, keep, line),
        };
        if inject.is_some() && cx.phantom == Some(policy::Phantom::Replaced) && !cx.on_placer {
            self.record_replaced(line, cx);
        }

        if strip.is_some() && resp.status == 401 {
            let repo = cx.outside.as_deref().unwrap_or_default();
            let kind = cx.kind.as_deref().unwrap_or_default();
            let why = match cx.search {
                true => Refusal::refused(format!(
                    "a search neither scoped to the instance's repo fence (`repo:` qualifiers naming only its repos) \
                     nor made public-only goes without a credential, and `{upstream_host}` answered 401 to it"
                )),
                false => Refusal::refused(format!(
                    "`{repo}` is outside the instance's repo fence, and `{upstream_host}` answered 401 to the call \
                     sent without a credential"
                ))
                .todo(policy::repos_todo(repo, kind)),
            };
            let r = policy::on_placer_todo(Refusal { credential: cx.credential.clone(), scope: cx.scope.clone(), ..why }, cx.on_placer);
            self.refuse(w, &r, cx.shape.as_ref(), !keep, line)?;
            return Ok(keep);
        }

        if let Some((inj, fresh)) = &inject
            && resp.status == 401
        {
            let now = Instance::now();
            let renewed = match replayable {
                true => self.renewer.after_401(&inj.credential, &fresh.token, now, &self.refresher(now)),
                false => Ok(None),
            };
            let answered = format!("`{upstream_host}` answered 401 to credential `{}`", inj.credential);
            let (new, held) = match (renewed, &held) {
                (Err(f), _) => {
                    let r = policy::on_placer_todo(failure_refusal(f, &inj.credential, cx.scope.clone()), cx.on_placer);
                    self.refuse(w, &r, cx.shape.as_ref(), !keep, line)?;
                    return Ok(keep);
                }
                (Ok(None), _) => {
                    let why = match fresh.refreshed {
                        true => format!("{answered}'s token renewed for this call: it's revoked or lacks the permission"),
                        false => format!("{answered}: it's expired, revoked or lacks the permission"),
                    };
                    return self.unauthorized(w, &to, inj, &fresh.token, why, cx, keep, line);
                }
                (Ok(Some(new)), None) => {
                    line.refreshed |= new.refreshed;
                    let why = format!(
                        "{answered} and the request's body streamed past {MAX_REPLAY} bytes, so it couldn't be \
                         replayed with a renewed token: send it again"
                    );
                    return self.unauthorized(w, &to, inj, &new.token, why, cx, keep, line);
                }
                (Ok(Some(new)), Some(held)) => (new, held),
            };
            line.refreshed |= new.refreshed;
            let (sent, p) = to.send(Some((inj, new.token.expose())), Some(held), &mut io::empty());
            path = p;
            resp = match sent {
                Ok(resp) => resp,
                Err(e) => return self.failed(w, upstream_host, &e, cx, keep, line),
            };
            if resp.status == 401 {
                let why = format!("{answered}'s renewed token too: it's revoked or lacks the permission");
                return self.unauthorized(w, &to, inj, &new.token, why, cx, keep, line);
            }
            token = Some(new.token);
        }

        if let Some((inj, _)) = &inject
            && resp.status == 403
            && let Some(asked) = head::insufficient_scope(&resp.headers)
        {
            let answered = format!("`{upstream_host}` answered 403 to credential `{}`", inj.credential);
            let why = match asked {
                Some(asked) => format!("{answered}: its token lacks the OAuth scope `{}` the server asked for", receive_pack::printable(asked.as_bytes())),
                None => format!("{answered}: its token lacks an OAuth scope the server needs"),
            };
            let r = Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::refused(why).todo(format!("devsandbox login {}", inj.credential))
            };
            let r = policy::on_placer_todo(r, cx.on_placer);
            self.refuse(w, &r, cx.shape.as_ref(), !keep, line)?;
            return Ok(keep);
        }

        if let Some((inj, fresh)) = &inject {
            self.track_expiry(inj, fresh, &resp.headers);
        }
        let secrets = inj.zip(token.as_ref()).map(|(inj, token)| policy::secrets(&inj.claim, token.expose()));
        if let Some(up) = resp.upgraded.take() {
            line.status = resp.status;
            return self.switched(&resp, up, secrets.as_ref(), conn, line);
        }
        let w = conn.get_mut();
        let fields = inj.filter(|_| matches!(header, ProxyHeader::BaseUrl { .. })).and_then(|inj| {
            inj.claim.rewrite.iter().find(|r| route::is(&r.route, &head.method, &path)).map(|r| r.fields.clone())
        });
        let lfs = inj.and_then(|i| i.lfs).filter(|_| resp.status == 200).map(|port| LfsRewrite {
            store: &self.lfs,
            owner: lfs::Owner {
                instance: line.instance.clone(),
                instance_id: line.instance_id.clone(),
                incarnation: cx.incarnation.clone(),
            },
            port,
            kind: cx.kind.as_deref(),
            credential: cx.credential.as_deref(),
        });
        let list_token = |_: &str| token.clone();
        let org_https = self.org_https(upstream, &list_token);
        let org_live = orgs::Live { cache: &self.orgs, transport: &org_https, now: Instance::now() };
        let org_list = inj.and_then(|i| i.orgs.as_ref().zip(i.claim.orgs.as_ref()).map(|o| (i, o)));
        let org_list = org_list.filter(|_| (200..300).contains(&resp.status));
        let org_ids = |slug: &str| {
            let (inj, (_, fence)) = org_list?;
            let private = inj.private;
            let via = orgs::Via { credential: &inj.credential, upstream: upstream_host, private, slot: &inj.slot };
            orgs::Lookup::id_of(&org_live, &via, fence, slug)
        };
        let org_filter = org_list.map(|(inj, (list, _))| OrgFilter {
            fields: &list.fields,
            allowed: &list.allowed,
            id_of: &org_ids,
            shape: cx.shape.as_ref(),
            too_large: Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::new(
                    502,
                    "refused",
                    format!("`{upstream_host}`'s list of orgs is over {} bytes: too large to filter", rewrite::MAX_REWRITE),
                )
            },
            not_a_list: Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::new(502, "refused", format!("`{upstream_host}`'s list of orgs isn't a JSON array: nothing to filter"))
            },
        });
        let read_fence = inj.and_then(|i| i.read_fence.as_ref().zip(introspection).map(|f| (i, f)));
        let read_fence = read_fence.map(|(inj, (ids, introspection))| {
            let refusal = |why: String| Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::new(502, "refused", why)
            };
            ReadFence {
                ids,
                introspection,
                strict: (200..300).contains(&resp.status),
                shape: cx.shape.as_ref(),
                too_large: refusal(format!(
                    "`{upstream_host}`'s GraphQL answer is over {} bytes: too large to check against the repo fence",
                    rewrite::MAX_REWRITE
                )),
                unreadable: refusal(format!(
                    "`{upstream_host}`'s GraphQL answer isn't a JSON object: it can't be checked against the repo fence"
                )),
            }
        });
        let gh_https = github::Https {
            upstream,
            authority: self.authorities.get(github::API).map_or(github::API, String::as_str),
            token: &list_token,
        };
        let gh_live = github::Live { cache: &self.github, transport: &gh_https, state: &self.state, now: Instance::now() };
        let repo_list = inj.and_then(|i| i.repo_list.as_ref().map(|l| (i, l))).filter(|_| (200..300).contains(&resp.status));
        let visibility = |repos: &[String]| {
            let Some(inj) = inj else { return Default::default() };
            let via = github::Via { credential: &inj.credential, private: inj.private };
            github::Lookup::visibility(&gh_live, &via, repos)
        };
        let repo_filter = repo_list.map(|(inj, list)| {
            let refusal = |why: String| Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::new(502, "refused", why)
            };
            RepoFilter {
                list,
                visibility: &visibility,
                shape: cx.shape.as_ref(),
                too_large: refusal(format!(
                    "`{upstream_host}`'s list is over {} bytes: too large to cut to the repo fence",
                    rewrite::MAX_REWRITE
                )),
                unreadable: refusal(format!("`{upstream_host}`'s list isn't the JSON it answers: it can't be cut to the repo fence")),
            }
        });
        let scrub = inj.and_then(|i| i.scrub.as_ref().map(|ids| (i, ids))).map(|(inj, ids)| {
            let refusal = |why: String| Refusal {
                credential: Some(inj.credential.clone()),
                scope: cx.scope.clone(),
                ..Refusal::new(502, "refused", why)
            };
            Scrub {
                ids,
                visibility: &visibility,
                strict: (200..300).contains(&resp.status),
                shape: cx.shape.as_ref(),
                too_large: refusal(format!(
                    "`{upstream_host}`'s answer is over {} bytes: too large to check against the repo fence",
                    rewrite::MAX_REWRITE
                )),
                unreadable: refusal(format!(
                    "`{upstream_host}`'s answer says it's JSON but isn't: it can't be checked against the repo fence"
                )),
                not_json: refusal(match media_type(&resp.headers) {
                    Some(media) => format!(
                        "`{upstream_host}`'s answer is `{media}`, neither JSON nor raw content: it can't be checked against the repo fence"
                    ),
                    None => format!("`{upstream_host}`'s answer has a body and no type: it can't be checked against the repo fence"),
                }),
            }
        });
        line.status = resp.status;
        let respond = Respond {
            http10: head.version == Version::Http10,
            keep: keep && !self.draining(),
            outside: strip.is_some(),
            secrets: secrets.as_ref(),
            listeners: &cx.listeners,
            fields: fields.as_deref(),
            lfs,
            orgs: org_filter,
            read_fence,
            repos: repo_filter,
            scrub,
            max_rewrite: rewrite::MAX_REWRITE,
        };
        let result = respond.write(resp, w, line);
        self.audit.write(line);
        result
    }

    fn switched(
        &self,
        resp: &Response,
        mut up: upstream::Upgraded,
        secrets: Option<&Secrets>,
        conn: &mut Conn,
        line: &mut Line,
    ) -> io::Result<bool> {
        self.audit.write(line);
        let w = conn.get_mut();
        w.write_all(&switching_head(resp, secrets))?;
        w.flush()?;
        let early = std::mem::take(&mut up.early);
        let upstream = websocket::Side { tls: &mut *up.tls.conn, sock: &mut up.tls.sock, early };
        session(conn, upstream, websocket::Bounds { idle: up.idle, max: self.max_session });
        Ok(false)
    }

    fn track_expiry(&self, inj: &Injection, fresh: &Fresh, headers: &[Header]) {
        let mut end = if fresh.pasted { inj.expires_at } else { fresh.ends };
        if fresh.pasted {
            let pairs = headers.iter().map(|h| (h.name.as_str(), h.value.as_slice()));
            if let Some(at) = tokens::captured(inj.claim.tokens.as_ref(), pairs, inj.expires_at) {
                let set = SecretKey::parse(&inj.credential).and_then(|key| home::set_expires_at(&home::path(&self.data), &key, at));
                if let Err(e) = set {
                    (self.log)(&format!("broker: cannot record credential `{}`'s expiry: {e:#}", inj.credential));
                }
                end = Some(at);
            }
        }
        let Some(end) = end else { return };
        let due = self.notices.lock().unwrap_or_else(|e| e.into_inner()).due(&inj.credential, end, Instance::now());
        if let Some(body) = due {
            (self.notify)(None, Popup::new("credentials", body));
        }
    }

    fn failed(
        &self,
        w: &mut dyn Write,
        upstream_host: &str,
        e: &io::Error,
        cx: &Context,
        keep: bool,
        line: &mut Line,
    ) -> io::Result<bool> {
        let status = super::refusal(e)
            .map(|h| h.status())
            .or_else(|| upstream::upstream_error(e).map(|u| u.status()))
            .unwrap_or(502);
        let r = Refusal::new(status, "error", format!("calling `{upstream_host}`: {e}"));
        self.refuse(w, &r, cx.shape.as_ref(), !keep, line)?;
        Ok(keep)
    }

    #[allow(clippy::too_many_arguments, reason = "a 401 answer needs the target, injection, token, reason, context and connection state")]
    fn unauthorized(
        &self,
        w: &mut dyn Write,
        to: &Target,
        inj: &Injection,
        token: &crate::credentials::store::Secret,
        why: String,
        cx: &Context,
        keep: bool,
        line: &mut Line,
    ) -> io::Result<bool> {
        if let Some(route) = to.check_401(inj, token.expose()) {
            let reason = format!("its `check` route `{route}` answered 401");
            self.renewer.mark_broken(&inj.credential, reason, Instance::now());
        }
        let r = Refusal {
            credential: Some(inj.credential.clone()),
            scope: cx.scope.clone(),
            ..Refusal::refused(why).todo(format!("devsandbox login {}", inj.credential))
        };
        let r = policy::on_placer_todo(r, cx.on_placer);
        self.refuse(w, &r, cx.shape.as_ref(), !keep, line)?;
        Ok(keep)
    }
}

impl Service {
    #[allow(clippy::too_many_arguments, reason = "the request, its record and connection, and how a refusal reads")]
    fn relay(
        &self,
        header: &ProxyHeader,
        head: &RequestHead,
        inst: &Instance,
        conn: &mut Conn,
        line: &mut Line,
        shape: Option<&Shape>,
        what: &str,
    ) -> io::Result<bool> {
        let (to, bounds) = match header {
            ProxyHeader::Intercept { host, port } => {
                line.kind = policy::intercept_claim(inst, host, *port).map(|c| c.kind.clone());
                (placed::To::Call(host), BodyBounds { deadline: placed::BODY_DEADLINE, idle: None })
            }
            ProxyHeader::Lfs { listener } => (placed::To::Lfs(*listener), self.lfs_body),
            ProxyHeader::BaseUrl { .. } => unreachable!("a base-URL call is never relayed"),
        };
        line.incarnation = inst.incarnation.clone();
        let close = placed::has_body(head.framing) || !head.keep_alive() || self.draining();
        let retry = |r: Refusal| Refusal { retry_after_secs: Some(placed::RETRY_AFTER_SECS), ..r };
        let unreached =
            |why: String| retry(Refusal::new(503, "error", format!("{why}: {what} goes through the member that placed this sandbox")));
        let relayed = placed::head(head);
        if let Err(why) = placed::fits(&relayed) {
            self.refuse(conn.get_mut(), &Refusal::new(431, "refused", why), shape, close, line)?;
            return Ok(!close);
        }
        let Some(_slot) = self.relays.take(&inst.instance_id, self.max_relays) else {
            let why = format!(
                "this sandbox already has {} calls in flight to the member that placed it: send it again once one ends",
                self.max_relays
            );
            self.refuse(conn.get_mut(), &retry(Refusal::new(503, "refused", why)), shape, close, line)?;
            return Ok(!close);
        };
        let sent = match &self.relay {
            Some(relay) => relay(inst, to),
            None => Err(Unrelayed::Unreachable("this daemon reaches no fleet member".into())),
        };
        let stream = match sent {
            Ok(stream) => stream,
            Err(Unrelayed::Unreachable(why)) => {
                self.refuse(conn.get_mut(), &unreached(why), shape, close, line)?;
                return Ok(!close);
            }
            Err(Unrelayed::Refused(why)) => {
                let r = Refusal::refused(format!("the member that placed this sandbox refused the call: {why}"));
                self.refuse(conn.get_mut(), &r, shape, close, line)?;
                return Ok(!close);
            }
        };
        let _ = stream.set_write_timeout(Some(self.answer_wait));
        match relayed_call(head, &relayed, &stream, conn, bounds, self.answer_wait) {
            Relayed::Switched { answer, early } => {
                line.verdict = "relayed".into();
                line.status = 101;
                line.reason = Some("answered by the member that placed this sandbox".into());
                self.audit.write(line);
                let w = conn.get_mut();
                w.write_all(&answer)?;
                w.flush()?;
                let mut stream = stream;
                let placer = websocket::Side { tls: &mut websocket::Plain::default(), sock: &mut stream, early };
                let idle = self.upstream.as_ref().map_or(upstream::IDLE, Upstream::idle);
                session(conn, placer, websocket::Bounds { idle, max: self.max_session });
            }
            Relayed::Answered { status, cut } => {
                line.verdict = "relayed".into();
                line.status = status;
                line.reason = Some(match cut {
                    None => "answered by the member that placed this sandbox".to_string(),
                    Some(e) => format!("the answer of the member that placed this sandbox was cut: {e}"),
                });
                self.audit.write(line);
            }
            Relayed::Unanswered(why) => self.refuse(conn.get_mut(), &unreached(why), shape, true, line)?,
            Relayed::Refused(r) => self.refuse(conn.get_mut(), &r, shape, true, line)?,
            Relayed::Sandbox(e) => {
                line.verdict = "error".into();
                line.reason = Some(format!("the sandbox's end of the call failed: {e}"));
                self.audit.write(line);
            }
        }
        Ok(false)
    }

    pub fn serve_placed(&self, placement: &dyn Placement, to: placed::To<'_>, stream: UnixStream) {
        let _ = stream.set_read_timeout(Some(placed::PLACER_WAIT));
        let _ = stream.set_write_timeout(Some(placed::BODY_DEADLINE));
        let mut conn = BufReader::new(Wire::Placed(stream, None));
        let (at, caller) = (At::Placed(placement), placement.caller());
        let _ = match to {
            placed::To::Call(upstream) => {
                let header = ProxyHeader::Intercept { host: upstream.to_string(), port: 443 };
                self.request(at, caller, &header, &mut conn)
            }
            placed::To::Lfs(listener) => self.lfs_request(at, caller, listener, &mut conn),
        };
        let _ = conn.get_mut().flush();
        let _ = conn.get_ref().socket().shutdown(std::net::Shutdown::Write);
        let _ = io::copy(&mut (&mut conn).take(placed::DRAIN_LIMIT), &mut io::sink());
    }

    pub fn lfs_caller(&self, handle: &str) -> Option<Caller> {
        let store = self.lfs.lock().unwrap_or_else(|e| e.into_inner());
        let owner = store.owner(handle, Instance::now())?;
        Some(Caller { instance: owner.instance.clone(), instance_id: owner.instance_id.clone() })
    }

    fn lfs_request(&self, at: At<'_>, caller: &Caller, listener: u16, conn: &mut Conn) -> io::Result<bool> {
        let read = self.read_head(conn, false);
        let mut line = Line { route: "lfs".into(), ..self.line(caller) };
        let head = match read {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(false),
            Err(e) => {
                let Some(why) = super::refusal(&e) else { return Err(e) };
                let r = Refusal::new(why.status(), "refused", why.to_string());
                self.refuse(conn.get_mut(), &r, None, true, &mut line)?;
                return Ok(false);
            }
        };
        conn.get_mut().arm(self.lfs_body);
        line.method = head.method.clone();
        let close = !matches!(head.framing, Framing::Empty | Framing::Length(0)) || !head.keep_alive();
        match self.lfs_entry(at, caller, listener, &head, &mut line) {
            Ok(LfsAt::Here(entry)) => {
                line.verdict = "allow".into();
                self.transfer(&head, &entry, conn, &mut line)
            }
            Ok(LfsAt::Placer(inst)) => {
                self.relay(&ProxyHeader::Lfs { listener }, &head, &inst, conn, &mut line, None, placed::LFS)
            }
            Err(r) => {
                self.refuse(conn.get_mut(), &r, None, close, &mut line)?;
                Ok(!close)
            }
        }
    }

    fn lfs_entry(&self, at: At<'_>, caller: &Caller, listener: u16, head: &RequestHead, line: &mut Line) -> Result<LfsAt, Refusal> {
        guard::refuse_browser(&head.headers)
            .and_then(|()| guard::check_host(head, &format!("127.0.0.1:{listener}"), 80))
            .map_err(|why| Refusal::new(why.status(), "refused", why.to_string()))?;
        let state = self.load(at).map_err(|e| Refusal::new(503, "error", format!("{e:#}")))?;
        let key = &caller.instance;
        let inst = state
            .instances
            .get(key)
            .filter(|i| i.instance_id == caller.instance_id)
            .ok_or_else(|| Refusal::refused(format!("instance `{key}` has no record on this host")))?;
        line.incarnation = inst.incarnation.clone();
        if inst.intercept.as_ref().and_then(|i| i.lfs) != Some(listener) {
            return Err(Refusal::refused(format!("port {listener} is no LFS listener of instance `{key}`")));
        }
        if matches!(at, At::Local) && inst.placement.is_some() {
            return Ok(LfsAt::Placer(Box::new(inst.clone())));
        }
        let owner = lfs::Owner {
            instance: key.clone(),
            instance_id: caller.instance_id.clone(),
            incarnation: inst.incarnation.clone(),
        };
        let handle = head.target.path().strip_prefix('/').filter(|h| !h.is_empty() && h.bytes().all(|b| b.is_ascii_alphanumeric()));
        let store = self.lfs.lock().unwrap_or_else(|e| e.into_inner());
        match handle.map_or(lfs::Lookup::Missing, |h| store.get(h, &owner, Instance::now())) {
            lfs::Lookup::Missing => Err(Refusal::new(
                404,
                "refused",
                "no such LFS transfer: its handle is unknown or expired (run the git lfs command again)",
            )),
            lfs::Lookup::Foreign => {
                Err(Refusal::new(403, "leak", "another instance's LFS transfer handle was sent from this one"))
            }
            lfs::Lookup::Found(e) => {
                let action = e.action;
                line.route = format!("lfs {}", action.name());
                line.kind = e.kind.clone();
                line.credential = e.credential.clone();
                if head.method != action.method() {
                    return Err(Refusal::refused(format!(
                        "`{}` to an LFS {} transfer, which takes `{}`",
                        head.method,
                        action.name(),
                        action.method()
                    )));
                }
                Ok(LfsAt::Here(e.clone()))
            }
        }
    }

    fn transfer(&self, head: &RequestHead, e: &lfs::Entry, conn: &mut Conn, line: &mut Line) -> io::Result<bool> {
        let keep = head.keep_alive();
        let target = upstream::Target::parse(&e.href);
        let (upstream, target) = match (&self.upstream, target) {
            (Ok(u), Ok(t)) => (u, t),
            (Err(why), _) => {
                let close = !keep || !matches!(head.framing, Framing::Empty | Framing::Length(0));
                self.refuse(conn.get_mut(), &Refusal::new(502, "error", why.clone()), None, close, line)?;
                return Ok(!close);
            }
            (Ok(_), Err(_)) => {
                let r = Refusal::new(500, "error", "the stored LFS transfer has no https href");
                self.refuse(conn.get_mut(), &r, None, true, line)?;
                return Ok(false);
            }
        };
        let authority = self.authorities.get(&target.host).cloned().unwrap_or_else(|| target.authority());
        let url = format!("https://{authority}{}", target.path);
        let headers = transfer_headers(&head.headers, &e.headers);
        if head.expect_continue {
            conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
            conn.get_mut().flush()?;
        }
        let mut body = BodyReader::new(&mut *conn, head.framing);
        let req_body = match head.framing {
            Framing::Empty => Body::Empty,
            Framing::Length(n) => Body::Length(n, &mut body),
            Framing::Chunked => Body::Chunked(&mut body),
        };
        let private = self.private_hosts.contains(&target.host);
        let sent = upstream.send(Request { method: &head.method, url: &url, headers: &headers, body: req_body, private, passthrough: None });
        let keep = keep && body.is_done();
        let w = conn.get_mut();
        let resp = match sent {
            Ok(resp) => resp,
            Err(err) => {
                let status = super::refusal(&err)
                    .map(|h| h.status())
                    .or_else(|| upstream::upstream_error(&err).map(|u| u.status()))
                    .unwrap_or(502);
                let why = match upstream::upstream_error(&err) {
                    Some(UpstreamError::Invalid(_)) => "the stored LFS transfer isn't a valid request".to_string(),
                    _ => err.to_string(),
                };
                let r = Refusal::new(status, "error", format!("calling `{}`: {why}", target.host));
                self.refuse(w, &r, None, !keep, line)?;
                return Ok(keep);
            }
        };
        line.status = resp.status;
        let secrets = transfer_secrets(e);
        let respond = Respond {
            http10: head.version == Version::Http10,
            keep: keep && !self.draining(),
            outside: false,
            secrets: Some(&secrets),
            listeners: &[],
            fields: None,
            lfs: None,
            orgs: None,
            read_fence: None,
            repos: None,
            scrub: None,
            max_rewrite: 0,
        };
        let result = respond.write(resp, w, line);
        self.audit.write(line);
        result
    }
}

enum LfsAt {
    Here(lfs::Entry),
    Placer(Box<Instance>),
}

enum Relayed {
    Switched { answer: Vec<u8>, early: Vec<u8> },
    Answered { status: u16, cut: Option<io::Error> },
    Unanswered(String),
    Refused(Refusal),
    Sandbox(io::Error),
}

#[derive(Clone, Copy)]
struct BodyBounds {
    deadline: std::time::Duration,
    idle: Option<std::time::Duration>,
}

fn relayed_call(
    head: &RequestHead,
    relayed: &[u8],
    stream: &UnixStream,
    conn: &mut Conn,
    bounds: BodyBounds,
    wait: std::time::Duration,
) -> Relayed {
    let mut answer = BufReader::new(stream);
    if let Err(e) = (&*stream).write_all(relayed) {
        return Relayed::Unanswered(format!("the member that placed this sandbox didn't take the call: {e}"));
    }
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(None);
    let body = placed::has_body(head.framing);
    let mut first = Vec::new();
    if head.websocket {
        match head::read_raw_head(&mut answer) {
            Ok(Some(answered)) if placed::status_of(&answered) == Some(101) => {
                return Relayed::Switched { answer: answered, early: answer.buffer().to_vec() };
            }
            Ok(Some(answered)) => first = answered,
            Ok(None) => return Relayed::Unanswered("the member that placed this sandbox closed the call unanswered".into()),
            Err(e) => return Relayed::Unanswered(format!("the member that placed this sandbox didn't answer the call: {e}")),
        }
    } else if body && head.expect_continue {
        match head::read_raw_head(&mut answer) {
            Ok(Some(interim)) if placed::status_of(&interim) == Some(100) => {
                let w = conn.get_mut();
                if let Err(e) = w.write_all(&interim).and_then(|()| w.flush()) {
                    let _ = stream.shutdown(std::net::Shutdown::Both);
                    return Relayed::Sandbox(e);
                }
            }
            Ok(Some(answered)) => first = answered,
            Ok(None) => return Relayed::Unanswered("the member that placed this sandbox closed the call unanswered".into()),
            Err(e) => return Relayed::Unanswered(format!("the member that placed this sandbox didn't answer the call: {e}")),
        }
    }
    let mut cut = None;
    if body && first.is_empty() {
        let socket = match conn.get_ref().socket().try_clone() {
            Ok(socket) => socket,
            Err(e) => return Relayed::Sandbox(e),
        };
        let mut reader = BodyReader::new(&mut *conn, head.framing);
        let mut bounded = placed::Bounded::new(&mut reader, socket, placed::Budget::new(bounds.deadline, bounds.idle));
        match placed::send_body(&mut bounded, head.framing, &mut &*stream) {
            Ok(()) => {}
            Err(placed::Cut::Placer(e)) => cut = Some(e),
            Err(placed::Cut::Body(e)) => {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                if placed::spent(&e) {
                    let why = format!("the request's body took over {} s to arrive", bounds.deadline.as_secs());
                    return Relayed::Refused(Refusal::new(408, "refused", why));
                }
                if let Some(idle) = bounds.idle.filter(|_| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)) {
                    let why = format!("the request's body stalled for {} s", idle.as_secs());
                    return Relayed::Refused(Refusal::new(408, "refused", why));
                }
                return match super::refusal(&e) {
                    Some(why) => Relayed::Refused(Refusal::new(why.status(), "refused", why.to_string())),
                    None => Relayed::Sandbox(e),
                };
            }
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let mut status = first.clone();
    let mut copied = match first.is_empty() {
        true => Ok(()),
        false => conn.get_mut().write_all(&first),
    };
    let mut buf = vec![0u8; 16 * 1024];
    let mut answering = !first.is_empty();
    if answering {
        let _ = stream.set_read_timeout(Some(wait));
    }
    while copied.is_ok() {
        let n = match answer.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                copied = Err(e);
                break;
            }
        };
        if !std::mem::replace(&mut answering, true) {
            let _ = stream.set_read_timeout(Some(wait));
        }
        if status.len() < 12 {
            status.extend_from_slice(&buf[..n.min(12 - status.len())]);
        }
        copied = conn.get_mut().write_all(&buf[..n]);
    }
    if status.is_empty() {
        return Relayed::Unanswered(match (copied, cut) {
            (_, Some(e)) => format!("the member that placed this sandbox cut the call while it was sent: {e}"),
            (Ok(()), None) => "the member that placed this sandbox closed the call unanswered".to_string(),
            (Err(e), None) => format!("the member that placed this sandbox didn't answer the call: {e}"),
        });
    }
    Relayed::Answered { status: placed::status_of(&status).unwrap_or_default(), cut: copied.err() }
}

fn session(conn: &mut Conn, other: websocket::Side<'_>, bounds: websocket::Bounds) {
    let early = conn.buffer().to_vec();
    conn.consume(early.len());
    let mut plain = websocket::Plain::default();
    let client = match conn.get_mut() {
        Wire::Tls(s) => websocket::Side { tls: &mut *s.conn, sock: &mut s.sock, early },
        Wire::Placed(s, _) => websocket::Side { tls: &mut plain, sock: s, early },
        Wire::Plain(_) => return,
    };
    let other = websocket::Side { tls: &mut *other.tls, sock: &mut *other.sock, early: other.early };
    let _ = websocket::pump(client, other, bounds);
}

const PLAIN_FIELDS: &[&str] = &["accept", "content-type"];

fn transfer_headers(client: &[Header], stored: &[(String, String)]) -> Vec<Header> {
    let mut out: Vec<Header> = upstream_headers(client)
        .into_iter()
        .filter(|h| {
            !["authorization", "cookie"].iter().any(|n| h.name.eq_ignore_ascii_case(n))
                && !stored.iter().any(|(name, _)| name.eq_ignore_ascii_case(&h.name))
        })
        .collect();
    out.extend(stored.iter().map(|(name, value)| Header { name: name.clone(), value: value.as_bytes().to_vec() }));
    out
}

fn transfer_secrets(e: &lfs::Entry) -> Secrets {
    let values = e.headers.iter().filter(|(name, _)| !PLAIN_FIELDS.iter().any(|p| name.eq_ignore_ascii_case(p)));
    let query = e.href.split_once('?').map(|(_, q)| q.as_bytes().to_vec());
    Secrets::new(values.map(|(_, v)| v.as_bytes().to_vec()).chain(query))
}

enum Redeemed {
    Tokens(Vec<u8>),
    Provider(u16, Vec<u8>),
}

enum Via<'a> {
    Uninjected,
    Inject(&'a Injection, Fresh, Option<&'a BTreeSet<String>>),
    Stripped(&'a Slot, bool),
}

struct Target<'a> {
    upstream: &'a Upstream,
    authority: &'a str,
    head: &'a RequestHead,
    strip: Option<(&'a Slot, bool)>,
    private: bool,
    marked: bool,
}

impl Target<'_> {
    fn send(
        &self,
        inject: Option<(&Injection, &str)>,
        held: Option<&[u8]>,
        body: &mut dyn Read,
    ) -> (io::Result<Response>, String) {
        let head = self.head;
        let mut headers = upstream_headers(&head.headers);
        if self.marked {
            headers.retain(|h| {
                !h.name.eq_ignore_ascii_case("content-encoding") && !h.name.eq_ignore_ascii_case("content-type")
            });
            headers.push(Header { name: "Content-Type".into(), value: b"application/json".to_vec() });
        }
        let renamed = inject.and_then(|(inj, _)| inj.path.clone());
        let mut path = renamed.unwrap_or_else(|| head.target.path().to_string());
        if let Some((inj, token)) = inject {
            policy::inject(&mut headers, &mut path, &inj.slot, token);
        }
        if let Some((slot, _)) = self.strip {
            policy::strip(&mut headers, &mut path, slot);
        }
        let url = format!("https://{}{path}", self.authority);
        let mut held_body = held.unwrap_or_default();
        let req_body = match (held, head.framing) {
            (_, Framing::Empty) => Body::Empty,
            (Some(b), _) => Body::Length(b.len() as u64, &mut held_body),
            (None, Framing::Length(n)) => Body::Length(n, body),
            (None, Framing::Chunked) => Body::Chunked(body),
        };
        let private = self.private || inject.is_some_and(|(i, _)| i.private) || self.strip.is_some_and(|(_, p)| p);
        let req = Request { method: &head.method, url: &url, headers: &headers, body: req_body, private, passthrough: None };
        let sent = match head.websocket {
            true => self.upstream.upgrade(req),
            false => self.upstream.send(req),
        };
        (sent, path)
    }

    fn check_401<'c>(&self, inj: &'c Injection, token: &str) -> Option<&'c claim::Route> {
        let route = inj.claim.check.as_ref()?;
        let claim::Route::Http { method, path } = route else { return None };
        let mut path = path.clone();
        let mut headers = Vec::new();
        match &inj.slot {
            Slot::Header { .. } => {}
            Slot::Basic { .. } => headers.push(Header { name: "Authorization".into(), value: Vec::new() }),
            Slot::Query { param } => {
                path.push(if path.contains('?') { '&' } else { '?' });
                path.push_str(param);
                path.push('=');
            }
        }
        policy::inject(&mut headers, &mut path, &inj.slot, token);
        let url = format!("https://{}{path}", self.authority);
        let req = Request { method: method.as_str(), url: &url, headers: &headers, body: Body::Empty, private: inj.private, passthrough: None };
        self.upstream.send(req).is_ok_and(|r| r.status == 401).then_some(route)
    }
}

impl Broker for Service {
    fn serve(&self, caller: &Caller, header: ProxyHeader, stream: UnixStream) {
        let socket = stream.try_clone().ok().map(Arc::new);
        let (header, wire) = match header {
            ProxyHeader::Intercept { host, port } => {
                let host = intercept::fold(&host);
                let Some((wire, cache)) = self.open_intercept(caller, &host, port, stream) else { return };
                if cache {
                    return self.serve_packages(caller, &host, wire, socket.as_ref());
                }
                (ProxyHeader::Intercept { host, port }, wire)
            }
            base => (base, Wire::Plain(stream)),
        };
        let mut conn = BufReader::new(wire);
        let mut first = true;
        while std::mem::take(&mut first) || self.next_request(&mut conn, socket.as_ref()) {
            let keep = match header {
                ProxyHeader::Lfs { listener } => self.lfs_request(At::Local, caller, listener, &mut conn),
                _ => self.request(At::Local, caller, &header, &mut conn),
            };
            if conn.get_mut().flush().is_err() || !matches!(keep, Ok(true)) || self.draining() {
                break;
            }
        }
        conn.into_inner().close();
    }

    fn drain(&self) {
        let mut lulls = self.lulls.lock().unwrap_or_else(|e| e.into_inner());
        lulls.draining = true;
        for socket in lulls.idle.values() {
            let _ = socket.shutdown(std::net::Shutdown::Read);
        }
    }
}

struct Dial<'a> {
    upstream: &'a std::result::Result<Upstream, String>,
    authorities: &'a HashMap<String, String>,
    private_hosts: &'a BTreeSet<String>,
}

impl Fetch for Dial<'_> {
    fn send(&self, req: Request<'_>) -> io::Result<Response> {
        let upstream = self.upstream.as_ref().map_err(|why| io::Error::other(why.clone()))?;
        let rest = req.url.strip_prefix("https://").unwrap_or(req.url);
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let url = match self.authorities.get(host) {
            Some(authority) => format!("https://{authority}{path}"),
            None => req.url.to_string(),
        };
        let private = req.private || self.private_hosts.contains(host);
        #[allow(
            clippy::needless_match,
            reason = "rebuilt, not moved: `Body` is invariant over its reader, and the request it goes in lives only as long as `url`"
        )]
        let body = match req.body {
            Body::Empty => Body::Empty,
            Body::Length(n, r) => Body::Length(n, r),
            Body::Chunked(r) => Body::Chunked(r),
        };
        upstream.send(Request { method: req.method, url: &url, headers: req.headers, body, private, passthrough: req.passthrough })
    }
}

fn held_claim<'s>(state: &'s State, caller: &Caller, header: &ProxyHeader) -> Option<&'s instance::InstanceClaim> {
    let inst = state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id)?;
    match header {
        ProxyHeader::BaseUrl { listener, .. } => Some(instance::by_port(&inst.claims, *listener)?.0),
        ProxyHeader::Intercept { host, port } => policy::intercept_claim(inst, host, *port),
        ProxyHeader::Lfs { .. } => None,
    }
}

fn placed_claim(state: &State, caller: &Caller, header: &ProxyHeader) -> bool {
    let inst = state.instances.get(&caller.instance).filter(|i| i.instance_id == caller.instance_id);
    inst.zip(held_claim(state, caller, header)).is_some_and(|(i, c)| policy::placed(i, c).is_some())
}

fn instance_claim(state: &State, caller: &Caller, header: &ProxyHeader) -> Option<claim::Pinned> {
    Some(claim::from_canonical(&held_claim(state, caller, header)?.claim).ok()?.1)
}

type BatchBody = Result<(Vec<u8>, route::LfsOp), (Refusal, bool)>;

fn batch_body(head: &RequestHead, conn: &mut Conn) -> io::Result<BatchBody> {
    let too_large = || Refusal::new(413, "refused", format!("an LFS batch body over {} bytes", route::MAX_LFS_BATCH));
    if head::header(&head.headers, "content-encoding").is_some() {
        return Ok(Err((Refusal::new(400, "refused", "an LFS batch body with a `Content-Encoding`"), true)));
    }
    if matches!(head.framing, Framing::Length(n) if n > route::MAX_LFS_BATCH) {
        return Ok(Err((too_large(), true)));
    }
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let mut body = Vec::new();
    let mut reader = BodyReader::new(&mut *conn, head.framing);
    if let Err(e) = (&mut reader).take(route::MAX_LFS_BATCH + 1).read_to_end(&mut body) {
        let Some(why) = super::refusal(&e) else { return Err(e) };
        return Ok(Err((Refusal::new(why.status(), "refused", why.to_string()), true)));
    }
    if body.len() as u64 > route::MAX_LFS_BATCH {
        return Ok(Err((too_large(), true)));
    }
    match route::lfs_operation(&body) {
        Ok(op) => Ok(Ok((body, op))),
        Err(why) => Ok(Err((Refusal::new(400, "refused", why), !head.keep_alive()))),
    }
}

type GraphqlBody = Result<(Vec<u8>, graphql::Operation, Option<graphql::MarkedBody>), (Refusal, bool)>;

fn graphql_body(head: &RequestHead, conn: &mut Conn, mark: bool) -> io::Result<GraphqlBody> {
    let too_large = || Refusal::new(413, "refused", format!("a GraphQL body over {} bytes", graphql::MAX_BODY));
    if matches!(head.framing, Framing::Length(n) if n > graphql::MAX_BODY) {
        return Ok(Err((too_large(), true)));
    }
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let mut body = Vec::new();
    let mut reader = BodyReader::new(&mut *conn, head.framing);
    if let Err(e) = (&mut reader).take(graphql::MAX_BODY + 1).read_to_end(&mut body) {
        let Some(why) = super::refusal(&e) else { return Err(e) };
        return Ok(Err((Refusal::new(why.status(), "refused", why.to_string()), true)));
    }
    if body.len() as u64 > graphql::MAX_BODY {
        return Ok(Err((too_large(), true)));
    }
    let close = !head.keep_alive();
    let read = graphql::decode(&body, head::header(&head.headers, "content-encoding")).and_then(|d| {
        let op = graphql::parse(&d)?;
        let marked = match mark {
            true => Some(graphql::mark_body(&d)?),
            false => None,
        };
        Ok((op, marked))
    });
    match read {
        Ok((op, marked)) => Ok(Ok((body, op, marked))),
        Err(bad) => Ok(Err((Refusal::new(bad.status, "refused", bad.why), close))),
    }
}

enum Pre {
    Whole(Vec<u8>),
    Push(Pushed),
}

struct Pushed {
    prefix: Vec<u8>,
    rest: Rest,
    push: receive_pack::Push,
}

struct Kept<'a, R> {
    inner: R,
    into: &'a mut Vec<u8>,
    over: bool,
}

impl<R: Read> Read for Kept<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if (self.into.len() + n) as u64 > MAX_PUSH_PREFIX {
            self.over = true;
            return Err(io::Error::other("over the push prefix bound"));
        }
        self.into.extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

type PushBody = Result<Pushed, (Refusal, Option<Pushed>)>;

fn push_body(head: &RequestHead, conn: &mut Conn) -> io::Result<PushBody> {
    let encoding = head::header(&head.headers, "content-encoding").map(|e| String::from_utf8_lossy(e).trim().to_ascii_lowercase());
    let gzip = match encoding.as_deref() {
        None | Some("identity") => false,
        Some("gzip" | "x-gzip") => true,
        Some(other) => {
            let why = format!("a push body in `Content-Encoding: {}`: only gzip", crate::open::printable(other));
            return Ok(Err((Refusal::new(400, "refused", why), None)));
        }
    };
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let mut prefix = Vec::new();
    let mut reader = BodyReader::new(&mut *conn, head.framing);
    let mut kept = Kept { inner: &mut reader, into: &mut prefix, over: false };
    let parsed = match gzip {
        true => receive_pack::parse(&mut flate2::read::GzDecoder::new(&mut kept)),
        false => receive_pack::parse(&mut kept),
    };
    let over = kept.over;
    let rest = reader.rest();
    let (r, push) = match parsed {
        Ok(receive_pack::Request::Probe) => return Ok(Ok(Pushed { prefix, rest, push: receive_pack::Push::default() })),
        Ok(receive_pack::Request::Push(push)) if push.push_cert => {
            (Refusal::refused("a signed push (`push-cert`) doesn't go through the broker: push without `--signed`"), push)
        }
        Ok(receive_pack::Request::Push(push)) => return Ok(Ok(Pushed { prefix, rest, push })),
        Err(receive_pack::Error::Malformed { why, seen }) => {
            (Refusal::new(400, "refused", format!("a push whose command list doesn't parse: {why}")), seen)
        }
        Err(receive_pack::Error::Io(_)) if over => {
            return Ok(Err((Refusal::new(413, "refused", format!("a push whose command list takes over {MAX_PUSH_PREFIX} bytes")), None)));
        }
        Err(receive_pack::Error::Io(e)) => {
            let r = match super::refusal(&e) {
                Some(why) => Refusal::new(why.status(), "refused", why.to_string()),
                None if gzip && matches!(e.kind(), io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData) => {
                    Refusal::new(400, "refused", "a push body that doesn't decode as gzip")
                }
                None => return Err(e),
            };
            return Ok(Err((r, None)));
        }
    };
    Ok(Err((r, Some(Pushed { prefix, rest, push }))))
}

fn token_body(head: &RequestHead, conn: &mut Conn, what: &str) -> io::Result<Result<Vec<u8>, Refusal>> {
    let too_large = || Refusal::new(400, "refused", format!("{what} body over {} bytes", exchange::MAX_BODY));
    if head::header(&head.headers, "content-encoding").is_some() {
        return Ok(Err(Refusal::new(400, "refused", format!("{what} with a `Content-Encoding`"))));
    }
    if matches!(head.framing, Framing::Length(n) if n > exchange::MAX_BODY) {
        return Ok(Err(too_large()));
    }
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let mut body = Vec::new();
    let mut reader = BodyReader::new(&mut *conn, head.framing);
    if let Err(e) = (&mut reader).take(exchange::MAX_BODY + 1).read_to_end(&mut body) {
        let Some(why) = super::refusal(&e) else { return Err(e) };
        return Ok(Err(Refusal::new(why.status(), "refused", why.to_string())));
    }
    if body.len() as u64 > exchange::MAX_BODY {
        return Ok(Err(too_large()));
    }
    Ok(Ok(body))
}

type PresenceBody = Result<(Vec<u8>, serde_json::Value), (Refusal, bool)>;

fn presence_body(head: &RequestHead, conn: &mut Conn, empty_is_object: bool) -> io::Result<PresenceBody> {
    let too_large = || {
        Refusal::new(413, "refused", format!("a body over {} bytes to a route whose body the broker reads", presence::MAX_BODY))
    };
    if head::header(&head.headers, "content-encoding").is_some() {
        return Ok(Err((
            Refusal::new(400, "refused", "a body with a `Content-Encoding` to a route whose body the broker reads"),
            true,
        )));
    }
    if matches!(head.framing, Framing::Length(n) if n > presence::MAX_BODY) {
        return Ok(Err((too_large(), true)));
    }
    if head.expect_continue {
        conn.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
        conn.get_mut().flush()?;
    }
    let mut body = Vec::new();
    let mut reader = BodyReader::new(&mut *conn, head.framing);
    if let Err(e) = (&mut reader).take(presence::MAX_BODY + 1).read_to_end(&mut body) {
        let Some(why) = super::refusal(&e) else { return Err(e) };
        return Ok(Err((Refusal::new(why.status(), "refused", why.to_string()), true)));
    }
    if body.len() as u64 > presence::MAX_BODY {
        return Ok(Err((too_large(), true)));
    }
    if empty_is_object && body.is_empty() {
        return Ok(Ok((body, serde_json::Value::Object(Default::default()))));
    }
    match graphql::strict_json(&body) {
        Ok(v) => Ok(Ok((body, v))),
        Err(why) => Ok(Err((Refusal::new(400, "refused", format!("a body that isn't strict JSON: {why}")), !head.keep_alive()))),
    }
}

struct LfsRewrite<'a> {
    store: &'a Mutex<lfs::Store>,
    owner: lfs::Owner,
    port: u16,
    kind: Option<&'a str>,
    credential: Option<&'a str>,
}

impl LfsRewrite<'_> {
    fn rewrite(&self, body: &[u8]) -> Option<Vec<u8>> {
        let to = lfs::Batch {
            owner: &self.owner,
            kind: self.kind,
            credential: self.credential,
            port: self.port,
            now: Instance::now(),
        };
        lfs::rewrite_batch(body, &to, &mut self.store.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

fn failure_refusal(f: Failure, credential: &str, scope: Option<String>) -> Refusal {
    let login = format!("devsandbox login {credential}");
    let r = match f {
        Failure::Missing => Refusal::refused(format!("no secret is stored for credential `{credential}`")).todo(login),
        Failure::Store(why) => Refusal::new(503, "error", why),
        Failure::Refused(why) => {
            Refusal::refused(format!("renewing credential `{credential}`'s token was refused: {why}")).todo(login)
        }
        Failure::Unavailable(why) => Refusal {
            retry_after_secs: Some(TOKEN_ENDPOINT_RETRY_AFTER_SECS),
            ..Refusal::new(503, "error", format!("cannot renew credential `{credential}`'s token: {why}"))
        },
    };
    Refusal { credential: Some(credential.to_string()), scope, ..r }
}

pub(super) fn upstream_headers(headers: &[Header]) -> Vec<Header> {
    let named: Vec<String> = head::list_elements(headers, "connection")
        .map(|t| String::from_utf8_lossy(t).to_ascii_lowercase())
        .collect();
    headers
        .iter()
        .filter(|h| {
            let name = h.name.to_ascii_lowercase();
            !upstream::RESERVED.contains(&name.as_str()) && !named.contains(&name)
        })
        .cloned()
        .collect()
}

pub(super) struct Respond<'a> {
    http10: bool,
    keep: bool,
    outside: bool,
    secrets: Option<&'a Secrets>,
    listeners: &'a [(String, u16)],
    fields: Option<&'a [String]>,
    lfs: Option<LfsRewrite<'a>>,
    orgs: Option<OrgFilter<'a>>,
    read_fence: Option<ReadFence<'a>>,
    repos: Option<RepoFilter<'a>>,
    scrub: Option<Scrub<'a>>,
    max_rewrite: usize,
}

struct OrgFilter<'a> {
    fields: &'a [String],
    allowed: &'a [String],
    id_of: &'a dyn Fn(&str) -> Option<String>,
    shape: Option<&'a Shape>,
    too_large: Refusal,
    not_a_list: Refusal,
}

impl OrgFilter<'_> {
    fn refuse(&self, r: &Refusal, w: &mut dyn Write, line: &mut Line, keep: bool) -> io::Result<bool> {
        refuse_answer(r, self.shape, w, line, keep)
    }
}

struct ReadFence<'a> {
    ids: &'a BTreeSet<u64>,
    introspection: &'a BTreeSet<String>,
    strict: bool,
    shape: Option<&'a Shape>,
    too_large: Refusal,
    unreadable: Refusal,
}

struct RepoFilter<'a> {
    list: &'a policy::RepoList,
    visibility: &'a dyn Fn(&[String]) -> std::collections::BTreeMap<String, github::lists::Visible>,
    shape: Option<&'a Shape>,
    too_large: Refusal,
    unreadable: Refusal,
}

struct Scrub<'a> {
    ids: &'a BTreeSet<u64>,
    visibility: &'a dyn Fn(&[String]) -> std::collections::BTreeMap<String, github::lists::Visible>,
    strict: bool,
    shape: Option<&'a Shape>,
    too_large: Refusal,
    unreadable: Refusal,
    not_json: Refusal,
}

const RAW_TYPES: &[&str] = &[
    "application/vnd.github.raw",
    "application/vnd.github.v3.raw",
    "application/vnd.github.diff",
    "application/vnd.github.v3.diff",
    "application/vnd.github.patch",
    "application/vnd.github.v3.patch",
    "application/vnd.github.html",
    "application/vnd.github.v3.html",
    "application/vnd.github.sha",
    "text/plain",
    "text/html",
    "application/octet-stream",
    "application/zip",
    "application/gzip",
    "application/x-gzip",
    "application/x-tar",
    "image/*",
];

fn media_type(headers: &[Header]) -> Option<String> {
    let h = headers.iter().find(|h| h.name.eq_ignore_ascii_case("content-type"))?;
    let value = String::from_utf8_lossy(&h.value).to_ascii_lowercase();
    Some(value.split(';').next().unwrap_or_default().trim().to_string())
}

fn json_type(headers: &[Header]) -> bool {
    let Some(media) = media_type(headers) else { return false };
    media == "application/json" || media.strip_prefix("application/").is_some_and(|s| s.ends_with("+json"))
}

fn raw_type(media: &str) -> bool {
    RAW_TYPES.iter().any(|t| match t.strip_suffix("/*") {
        Some(family) => media.strip_prefix(family).is_some_and(|s| s.len() > 1 && s.starts_with('/')),
        None => media == *t,
    })
}

fn refuse_answer(r: &Refusal, shape: Option<&Shape>, w: &mut dyn Write, line: &mut Line, keep: bool) -> io::Result<bool> {
    line.verdict = r.verdict.to_string();
    line.reason = Some(r.reason.clone());
    line.status = r.status;
    w.write_all(&r.response(shape, !keep))?;
    Ok(keep)
}

impl Respond<'static> {
    pub(super) fn plain(http10: bool, keep: bool) -> Respond<'static> {
        Respond {
            http10,
            keep,
            outside: false,
            secrets: None,
            listeners: &[],
            fields: None,
            lfs: None,
            orgs: None,
            read_fence: None,
            repos: None,
            scrub: None,
            max_rewrite: rewrite::MAX_REWRITE,
        }
    }
}

impl Respond<'_> {
    pub(super) fn write(&self, resp: Response, w: &mut dyn Write, line: &mut Line) -> io::Result<bool> {
        let mut keep = self.keep;
        let named: Vec<String> = head::list_elements(&resp.headers, "connection")
            .map(|t| String::from_utf8_lossy(t).to_ascii_lowercase())
            .collect();
        let mut headers = Vec::new();
        let mut lengths = Vec::new();
        for h in &resp.headers {
            let name = h.name.to_ascii_lowercase();
            if HOP_BY_HOP.contains(&name.as_str()) || named.contains(&name) {
                continue;
            }
            if (name == "content-encoding" && resp.decoded.is_some()) || name == FENCE_HEADER {
                continue;
            }
            let mut value = h.value.clone();
            if let Some(s) = self.secrets {
                s.mask(&mut value);
            }
            if name == "location"
                && let Some(v) = rewrite::location(&value, self.listeners)
            {
                value = v;
            }
            if name == "content-length" {
                lengths.push(Header { name: h.name.clone(), value });
            } else {
                headers.push(Header { name: h.name.clone(), value });
            }
        }
        if self.outside {
            headers.push(Header { name: FENCE_HEADER.into(), value: b"outside".to_vec() });
        }
        let mut reason = resp.reason.clone().into_bytes();
        if let Some(s) = self.secrets {
            s.mask(&mut reason);
        }

        let mut body = resp.body;
        let mut prefix = Vec::new();
        if let Some(f) = self.scrub.as_ref().filter(|f| f.strict && !json_type(&resp.headers)) {
            let passes = match (media_type(&resp.headers), resp.length) {
                (_, Length::Empty) => true,
                (Some(media), _) => raw_type(&media),
                (None, Length::Exact(n)) => n == 0,
                (None, Length::Unframed) => {
                    (&mut body).take(1).read_to_end(&mut prefix)?;
                    prefix.is_empty()
                }
            };
            if !passes {
                return refuse_answer(&f.not_json, f.shape, w, line, keep);
            }
        }
        let scrub = self.scrub.as_ref().filter(|_| json_type(&resp.headers));
        let rewrites = self.fields.is_some()
            || self.lfs.is_some()
            || self.orgs.is_some()
            || self.read_fence.is_some()
            || self.repos.is_some()
            || scrub.is_some();
        if rewrites && resp.length != Length::Empty {
            (&mut body).take(self.max_rewrite as u64 + 1).read_to_end(&mut prefix)?;
            if let Some(o) = &self.orgs
                && prefix.len() > self.max_rewrite
            {
                return o.refuse(&o.too_large, w, line, keep);
            }
            if let Some(f) = &self.read_fence
                && prefix.len() > self.max_rewrite
            {
                return refuse_answer(&f.too_large, f.shape, w, line, keep);
            }
            if let Some(f) = &self.repos
                && prefix.len() > self.max_rewrite
            {
                return refuse_answer(&f.too_large, f.shape, w, line, keep);
            }
            if let Some(f) = scrub
                && prefix.len() > self.max_rewrite
            {
                return refuse_answer(&f.too_large, f.shape, w, line, keep);
            }
            if prefix.len() <= self.max_rewrite {
                let mut out = match &self.lfs {
                    Some(lfs) => lfs.rewrite(&prefix).unwrap_or(prefix),
                    None => prefix,
                };
                if let Some(s) = self.secrets {
                    s.mask(&mut out);
                }
                if let Some(o) = &self.orgs {
                    match rewrite::org_list(&out, o.fields, o.allowed, o.id_of) {
                        Some(kept) => out = kept,
                        None => return o.refuse(&o.not_a_list, w, line, keep),
                    }
                }
                let mut pruned_by = Vec::new();
                let count = |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
                let pruned = self.read_fence.as_ref().map(|f| (f, github::prune::prune(&out, f.ids, f.introspection)));
                match pruned {
                    Some((f, Err(_))) if f.strict => return refuse_answer(&f.unreadable, f.shape, w, line, keep),
                    Some((_, Ok(p))) => {
                        out = p.body;
                        if p.pruned > 0 {
                            pruned_by.push(count(p.pruned, "object", "objects"));
                        }
                    }
                    _ => {}
                }
                if let Some(f) = &self.repos {
                    let l = f.list;
                    match github::lists::filter(l.list, &out, &l.ids, &l.names, f.visibility) {
                        Err(_) => return refuse_answer(&f.unreadable, f.shape, w, line, keep),
                        Ok(cut) => {
                            out = cut.body;
                            if cut.removed > 0 {
                                pruned_by.push(count(cut.removed, "item", "items"));
                            }
                        }
                    }
                }
                if let Some(f) = scrub {
                    match github::scrub::scrub(&out, f.ids, f.visibility) {
                        Err(_) if f.strict => return refuse_answer(&f.unreadable, f.shape, w, line, keep),
                        Err(_) => {}
                        Ok(s) => {
                            out = s.body;
                            if s.nulled > 0 {
                                pruned_by.push(count(s.nulled, "object", "objects"));
                            }
                        }
                    }
                }
                if !pruned_by.is_empty() {
                    headers.push(Header { name: FENCE_HEADER.into(), value: b"pruned".to_vec() });
                    let pruned = format!("pruned {} outside the repo fence", pruned_by.join(" and "));
                    line.reason = Some(match line.reason.take() {
                        Some(r) => format!("{r}; {pruned}"),
                        None => pruned,
                    });
                }
                let out = match self.fields {
                    Some(fields) => rewrite::json_fields(&out, fields, self.listeners).unwrap_or(out),
                    None => out,
                };
                headers.push(Header { name: "Content-Length".into(), value: out.len().to_string().into_bytes() });
                w.write_all(&status_head(resp.status, &reason, &headers, keep, self.http10))?;
                w.write_all(&out)?;
                return Ok(keep);
            }
            line.reason = Some(format!("not rewritten: the body is over {} bytes", self.max_rewrite));
        }

        let redactor = self.secrets.map(Secrets::stream);
        match resp.length {
            Length::Empty => {
                headers.extend(lengths);
                w.write_all(&status_head(resp.status, &reason, &headers, keep, self.http10))?;
            }
            Length::Exact(n) => {
                headers.push(Header { name: "Content-Length".into(), value: n.to_string().into_bytes() });
                w.write_all(&status_head(resp.status, &reason, &headers, keep, self.http10))?;
                pump(&prefix, &mut body, redactor, w)?;
            }
            Length::Unframed if self.http10 => {
                keep = false;
                w.write_all(&status_head(resp.status, &reason, &headers, keep, self.http10))?;
                pump(&prefix, &mut body, redactor, w)?;
            }
            Length::Unframed => {
                headers.push(Header { name: "Transfer-Encoding".into(), value: b"chunked".to_vec() });
                w.write_all(&status_head(resp.status, &reason, &headers, keep, self.http10))?;
                let mut chunked = ChunkedWriter::new(&mut *w);
                pump(&prefix, &mut body, redactor, &mut chunked)?;
                chunked.finish()?;
            }
        }
        Ok(keep)
    }
}

fn switching_head(resp: &Response, secrets: Option<&Secrets>) -> Vec<u8> {
    let named: Vec<String> =
        head::list_elements(&resp.headers, "connection").map(|t| String::from_utf8_lossy(t).to_ascii_lowercase()).collect();
    let mut headers = Vec::new();
    for h in &resp.headers {
        let name = h.name.to_ascii_lowercase();
        if HOP_BY_HOP.contains(&name.as_str()) || named.contains(&name) || name == "content-length" || name == FENCE_HEADER {
            continue;
        }
        let mut value = h.value.clone();
        if let Some(s) = secrets {
            s.mask(&mut value);
        }
        headers.push(Header { name: h.name.clone(), value });
    }
    headers.push(Header { name: "Connection".into(), value: b"Upgrade".to_vec() });
    headers.push(Header { name: "Upgrade".into(), value: b"websocket".to_vec() });
    let mut reason = resp.reason.clone().into_bytes();
    if let Some(s) = secrets {
        s.mask(&mut reason);
    }
    status_head(resp.status, &reason, &headers, true, false)
}

fn status_head(status: u16, reason: &[u8], headers: &[Header], keep: bool, http10: bool) -> Vec<u8> {
    let mut out = format!("HTTP/1.1 {status} ").into_bytes();
    if reason.is_empty() {
        out.extend_from_slice(reason_phrase(status).as_bytes());
    } else {
        out.extend_from_slice(reason);
    }
    out.extend_from_slice(b"\r\n");
    for h in headers {
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(&h.value);
        out.extend_from_slice(b"\r\n");
    }
    match (keep, http10) {
        (false, _) => out.extend_from_slice(b"Connection: close\r\n"),
        (true, true) => out.extend_from_slice(b"Connection: keep-alive\r\n"),
        (true, false) => {}
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn pump(
    prefix: &[u8],
    body: &mut dyn Read,
    mut redactor: Option<super::redact::Redactor>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let mut send = |chunk: &[u8], out: &mut dyn Write| -> io::Result<()> {
        match &mut redactor {
            Some(r) => out.write_all(&r.feed(chunk))?,
            None => out.write_all(chunk)?,
        }
        out.flush()
    };
    if !prefix.is_empty() {
        send(prefix, out)?;
    }
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        send(&buf[..n], out)?;
    }
    if let Some(r) = redactor {
        out.write_all(&r.finish())?;
    }
    out.flush()
}

struct Files<'a> {
    data: &'a Path,
    github: Option<github::Live<'a>>,
    orgs: Option<orgs::Live<'a>>,
    grants: &'a Grants<'a>,
    placement: bool,
}

impl Sources for Files<'_> {
    fn home(&self) -> Result<Home> {
        home::load(&home::path(self.data))
    }

    fn access(&self, inst: &Instance, kind: &str) -> Result<Option<Access>> {
        if let Some(received) = placer_access(inst, kind) {
            return Ok(received);
        }
        let Some(dir) = &inst.config_dir else {
            bail!("the instance was recorded without its config root: rebuild it");
        };
        let resolved = Config::load(dir)?.resolve_sandbox(&inst.sandbox)?;
        Ok(resolved.properties.access.and_then(|mut a| a.remove(kind)))
    }

    fn declared_profiles(&self, inst: &Instance) -> Vec<String> {
        match (&inst.placer_access, &inst.config_dir) {
            (None, Some(dir)) => Config::load(dir).map(|c| c.profiles.into_keys().collect()).unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    fn known(&self, state: &State) -> home::Known {
        home::Known::of_host(self.data, state)
    }

    fn github(&self) -> Option<&dyn github::Lookup> {
        self.github.as_ref().map(|l| l as &dyn github::Lookup)
    }

    fn orgs(&self) -> Option<&dyn orgs::Lookup> {
        self.orgs.as_ref().map(|l| l as &dyn orgs::Lookup)
    }

    fn granted(&self, key: &AskKey) -> bool {
        self.grants.granted(key)
    }

    fn remembered(&self, key: &AskKey) -> Result<Option<answers::Remembered>> {
        let kept = answers::load(&answers::path(self.data))?;
        Ok(answers::lookup(&kept, key).cloned())
    }

    fn secret(&self, name: &str) -> Result<Option<Record>> {
        Store::in_data(self.data).get(name)
    }

    fn for_placement(&self) -> bool {
        self.placement
    }
}

fn placer_access(inst: &Instance, kind: &str) -> Option<Option<Access>> {
    inst.placer_access.as_ref().map(|table| table.get(kind).cloned())
}

fn waiting(id: &str, key: &AskKey) -> String {
    let on = key.repo.as_ref().map(|r| format!(" on `{r}`")).unwrap_or_default();
    match &key.presence {
        Some(p) => format!(
            "`{}` on `{}` (scope `{}`{on} of credential `{}`) needs a person's permission each time: request {id} is pending",
            p.route, p.target, key.scope, key.credential
        ),
        None => {
            format!("scope `{}`{on} of credential `{}` needs permission: request {id} is pending", key.scope, key.credential)
        }
    }
}

fn request_popup(ask: &Ask, open_inbox: bool) -> Popup {
    let p = |s: &str| exchange::visible(&crate::open::printable(s));
    let title = format!("{} asks for {} · {}", p(&ask.instance), p(&ask.key.credential), p(&ask.key.scope));
    let on = ask.key.repo.as_deref().map(|r| format!("on {}", p(r)));
    let target = ask.key.presence.as_ref().map(|t| format!("for {}", p(&t.target)));
    let what = [on, target].into_iter().flatten().collect::<Vec<_>>().join(", ");
    let body = if what.is_empty() { asks::POPUP_ANSWER.to_string() } else { format!("{what}\n{}", asks::POPUP_ANSWER) };
    Popup { actions: asks::popup_actions(true, open_inbox), ..Popup::new(title, body) }
}

#[cfg(test)]
pub(crate) mod tests;
