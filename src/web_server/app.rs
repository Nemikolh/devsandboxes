//! `serve-web`'s routes, with the status codes, cookies and JSON shapes the
//! page's `web/shared/wire.ts` types. The page and its assets need no
//! cookie; under `/api/`, only the door does: `GET /api/me` (is this
//! browser a paired device), `POST /api/pair` (open a pairing request: its
//! code in the body, its id and secret in a cookie scoped to `/api/pair`)
//! and `POST /api/pair/wait` (the device cookie once approved; never the
//! token in a body). Every other route needs a device cookie the daemon
//! verifies ([`Devices`]); writes also need the page's own `Origin`, and
//! every request a `Host` naming this machine (its tailnet name included,
//! behind `tailscale serve`: [`super::security`]). An unreachable daemon
//! answers 503, never 401: a browser isn't unpaired because the daemon is
//! away. A path is routed as a browser's URL parsing leaves it, its `.` and
//! `..` segments (`%2e` too) resolved, and with empty segments dropped, so
//! `/x/../api/me` is `/api/me` and no spelling reaches the API past the
//! device check.
//!
//! Past the device check: `GET /api/events` streams the state
//! ([`super::events`], tracked, so a revoked device's stream is closed),
//! `POST /api/actions` starts a verb the instance's state offers
//! (`status::actions`, 409 otherwise or while it runs one), and
//! `POST /api/sessions/end` ends a terminal's helper session
//! (`sessions.rm`) and lists the sessions again at once; both bodies are
//! JSON of at most 4096 bytes.
//!
//! A WebSocket handshake on `/api/terminal` gets a write's checks, in this
//! order and as bare HTTP statuses before any upgrade:
//! `Host` (421), `Origin` (403), the device (401; 503 when it can't be
//! verified, too many verifies included), the query (400), an instance a
//! terminal can open in (409); then [`super::terminal`] runs it, tracked
//! under the device's token. A plain GET there is a 404 like any unknown
//! route.
//!
//! A pairing wait has its own daemon connection, waited on in one-second
//! slices so a browser that hangs up has it closed within one, up to the
//! daemon's own 25 s; a `pending` answered well before its slice ends (a
//! draining daemon answers every wait at once) is passed on, not asked
//! again in a loop. One address waits on at most [`MAX_WAITS_PER_ADDRESS`]
//! at once.

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::serve::tailscale::is_tailnet;

use super::assets::{self, Asset};
use super::daemon::{Daemon, DaemonError};
use super::devices::{DeviceError, Devices, device_name, node_device_name};
use super::events;
use super::http::{Conn, EventStream, Handler, Request, Response};
use super::jobs::VERBS;
use super::sessions::is_session_id;
use super::state::Dashboard;
use super::status;
use super::terminal::{self, ChildSlot, Exec, Spawn, parse_terminal};
use super::ws;
use super::security::{
    COOKIE, PAIR_COOKIE, clear_pair_cookie, client_address, cookie, device_cookie, host_allowed, pair_cookie,
    parse_pair_cookie, same_origin, through_serve,
};

pub const MAX_WAITS_PER_ADDRESS: usize = 2;
const BODY_LIMIT: usize = 4096;
const PAIR_WAIT: Duration = Duration::from_secs(25);
const WAIT_TICK: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Write {
    Action,
    End,
    Pair,
    Wait,
}

const WRITES: [(&str, Write); 4] =
    [("/api/actions", Write::Action), ("/api/sessions/end", Write::End), ("/api/pair", Write::Pair), ("/api/pair/wait", Write::Wait)];

pub type Hosts = Arc<dyn Fn() -> Arc<HashSet<String>> + Send + Sync>;
pub type Address = Arc<dyn Fn() -> Option<String> + Send + Sync>;
pub type Whois = Arc<dyn Fn(IpAddr) -> Option<String> + Send + Sync>;

pub struct App {
    daemon: Arc<dyn Daemon>,
    devices: Devices,
    dashboard: Arc<Dashboard>,
    hosts: Hosts,
    address: Address,
    tailnet: Option<String>,
    whois: Option<Whois>,
    whois_gate: Mutex<()>,
    assets: &'static [Asset],
    pair_wait: Duration,
    wait_tick: Duration,
    waits: Mutex<HashMap<String, usize>>,
    spawner: Arc<dyn Spawn>,
    terminal_grace: Duration,
}

struct WaitSlot<'a> {
    waits: &'a Mutex<HashMap<String, usize>>,
    address: String,
}

impl Drop for WaitSlot<'_> {
    fn drop(&mut self) {
        let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        match waits.get_mut(&self.address) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                waits.remove(&self.address);
            }
        }
    }
}

impl App {
    pub fn new(
        daemon: Arc<dyn Daemon>,
        devices: Devices,
        dashboard: Arc<Dashboard>,
        hosts: Hosts,
        address: Address,
        tailnet: Option<String>,
        assets: &'static [Asset],
    ) -> App {
        App {
            daemon,
            devices,
            dashboard,
            hosts,
            address,
            tailnet,
            whois: None,
            whois_gate: Mutex::new(()),
            assets,
            pair_wait: PAIR_WAIT,
            wait_tick: WAIT_TICK,
            waits: Mutex::new(HashMap::new()),
            spawner: Arc::new(Exec { binary: std::env::current_exe().unwrap_or_else(|_| "devsandbox".into()) }),
            terminal_grace: terminal::GRACE,
        }
    }

    pub fn with_whois(mut self, whois: Whois) -> App {
        self.whois = Some(whois);
        self
    }

    pub fn handler(self: Arc<Self>) -> Handler {
        Arc::new(move |request, conn| {
            let _ = self.answer(request, conn);
        })
    }

    fn through_serve(&self, request: &Request) -> bool {
        through_serve(request.header("host"), self.tailnet.as_deref())
    }

    fn same_origin(&self, request: &Request) -> bool {
        same_origin(request.header("origin"), request.header("host"), self.through_serve(request))
    }

    fn client(&self, request: &Request) -> String {
        client_address(request.peer, request.header("x-forwarded-for"), self.through_serve(request))
    }

    fn answer(&self, mut request: Request, conn: Conn) -> io::Result<()> {
        request.path = normalize_path(&request.path);
        if !host_allowed(request.header("host"), &(self.hosts)(), self.tailnet.as_deref()) {
            return Response::text(421, "devsandbox web answers on this machine's own addresses only").send(conn);
        }
        if !request.path.starts_with("/api/") {
            return assets::answer(self.assets, &request).send(conn);
        }
        if request.path == "/api/terminal" && request.websocket {
            return self.terminal(&request, conn);
        }
        let write = WRITES.iter().find(|(path, _)| *path == request.path).map(|(_, write)| *write);
        if write.is_some() {
            if request.method != "POST" {
                return error(405, "POST only").send(conn);
            }
            if !self.same_origin(&request) {
                return error(403, "cross-origin request refused").send(conn);
            }
        }
        match write {
            Some(Write::Pair) => return self.pair(&request).send(conn),
            Some(Write::Wait) => return self.wait(&request, conn),
            _ => {}
        }

        let token = cookie(request.header("cookie"), COOKIE);
        let verified = match self.devices.device(token, &self.client(&request)) {
            Ok(verified) => verified,
            Err(e @ DeviceError::TooManyVerifies) => return busy(&e.to_string(), Some(1)).send(conn),
            Err(DeviceError::Unreachable(why)) => return unreachable(&why).send(conn),
        };
        let get = request.method == "GET";
        if request.path == "/api/me" && get {
            return match verified.device {
                Some(device) => Response::json(200, &json!({ "device": device })),
                None => Response::json(401, &json!({ "paired": false, "stale": token.is_some() })),
            }
            .send(conn);
        }
        let (Some(_), Some(token)) = (verified.device, token) else {
            return error(401, "this browser is not paired").send(conn);
        };
        match (write, request.path.as_str()) {
            (Some(Write::Action), _) => self.action(conn),
            (Some(Write::End), _) => self.end(conn),
            (_, "/api/events") if get => self.events(conn, token, verified.generation),
            (_, "/api/address") if get => Response::json(200, &json!({ "url": (self.address)() })).send(conn),
            _ => error(404, "no such route").send(conn),
        }
    }

    fn terminal(&self, request: &Request, conn: Conn) -> io::Result<()> {
        if !self.same_origin(request) {
            return Response::new(403).send(conn);
        }
        let token = cookie(request.header("cookie"), COOKIE);
        let Ok(verified) = self.devices.device(token, &self.client(request)) else {
            return Response::new(503).send(conn);
        };
        let (Some(_), Some(token)) = (verified.device, token) else {
            return Response::new(401).send(conn);
        };
        let Ok(wanted) = parse_terminal(|name| request.param(name)) else {
            return Response::new(400).send(conn);
        };
        if !self.dashboard.instance(&wanted.instance).is_some_and(|row| status::terminal_ready(&row)) {
            return Response::new(409).send(conn);
        }
        let (reader, writer) = ws::accept(request, conn)?.split();
        let slot = ChildSlot::default();
        let (closing, hanging) = (writer.clone(), slot.clone());
        let _tracked = self.devices.track(token, verified.generation, move || {
            let _ = closing.close(ws::POLICY, "device revoked");
            hanging.signal(libc::SIGHUP);
        });
        terminal::attach(reader, writer, &*self.spawner, &wanted, slot, self.terminal_grace);
        Ok(())
    }

    fn events(&self, conn: Conn, token: &str, generation: u64) -> io::Result<()> {
        let stream = EventStream::open(conn)?;
        let shutter = stream.shutter()?;
        let hub = &self.dashboard.hub;
        let (subscription, outputs) = self.dashboard.jobs.subscribe(hub);
        let (closing, id) = (hub.clone(), subscription.id);
        let _tracked = self.devices.track(token, generation, move || {
            shutter.shut();
            closing.close(id);
        });
        events::stream(stream, hub, id, || self.dashboard.state(), outputs)
    }

    fn action(&self, mut conn: Conn) -> io::Result<()> {
        let (verb, instance) = match json_body(&mut conn).and_then(|body| parse_action(&body).map_err(|why| error(400, &why))) {
            Ok(request) => request,
            Err(refused) => return refused.send(conn),
        };
        let row = match self.known(&instance) {
            Ok(row) => row,
            Err(refused) => return refused.send(conn),
        };
        if !status::actions(&row).contains(&verb.as_str()) {
            let why = format!("can't {verb} `{instance}` while it's {}", status::status(&row).label);
            return error(409, &why).send(conn);
        }
        match self.dashboard.jobs.start(&verb, &instance, row["root"].as_str().unwrap_or_default()) {
            Ok(job) => Response::json(202, &json!({ "job": job })).send(conn),
            Err(busy) => error(409, &busy.0).send(conn),
        }
    }

    fn end(&self, mut conn: Conn) -> io::Result<()> {
        let (instance, session) = match json_body(&mut conn).and_then(|body| parse_end_session(&body).map_err(|why| error(400, &why))) {
            Ok(request) => request,
            Err(refused) => return refused.send(conn),
        };
        let row = match self.known(&instance) {
            Ok(row) => row,
            Err(refused) => return refused.send(conn),
        };
        let params = json!({ "root": row["root"], "instance": instance, "id": session });
        if let Err(e) = self.daemon.link().and_then(|mut link| link.call("sessions.rm", params)) {
            let why = match e {
                DaemonError::Refused { message, .. } => format!("devsandbox sessions.rm: {message}"),
                DaemonError::Unreachable(why) => why,
            };
            return error(500, &why).send(conn);
        }
        self.dashboard.sessions.refresh();
        Response::json(200, &json!({ "ok": true })).send(conn)
    }

    fn known(&self, instance: &str) -> Result<Value, Response> {
        match self.dashboard.instance(instance) {
            Some(row) if row["root"].is_string() => Ok(row),
            _ => Err(error(404, &format!("no instance `{instance}`"))),
        }
    }

    fn pair(&self, request: &Request) -> Response {
        let address = self.client(request);
        let name = self.pairing_name(request, &address);
        match self.daemon.open(&name, &address) {
            Ok(opened) => Response::json(200, &json!({ "code": opened.code, "name": name }))
                .cookie(&pair_cookie(&opened.id, &opened.secret, self.through_serve(request))),
            Err(e) => daemon_error(e),
        }
    }

    fn pairing_name(&self, request: &Request, address: &str) -> String {
        let ua = request.header("user-agent");
        let tailnet = address.parse::<IpAddr>().ok().filter(|ip| is_tailnet(*ip) && self.through_serve(request));
        let node = self.whois.as_ref().zip(tailnet).and_then(|(whois, ip)| {
            let _gate = match self.whois_gate.try_lock() {
                Ok(gate) => gate,
                Err(TryLockError::Poisoned(e)) => e.into_inner(),
                Err(TryLockError::WouldBlock) => return None,
            };
            whois(ip)
        });
        match node {
            Some(node) => node_device_name(&node, ua),
            None => device_name(ua),
        }
    }

    fn wait_slot(&self, address: &str) -> Option<WaitSlot<'_>> {
        let mut waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        let waiting = waits.entry(address.to_string()).or_insert(0);
        if *waiting >= MAX_WAITS_PER_ADDRESS {
            return None;
        }
        *waiting += 1;
        Some(WaitSlot { waits: &self.waits, address: address.to_string() })
    }

    fn wait(&self, request: &Request, mut conn: Conn) -> io::Result<()> {
        let secure = self.through_serve(request);
        let Some((id, secret)) = parse_pair_cookie(cookie(request.header("cookie"), PAIR_COOKIE)) else {
            return Response::json(200, &json!({ "state": "unknown" })).cookie(&clear_pair_cookie(secure)).send(conn);
        };
        let Some(_slot) = self.wait_slot(&self.client(request)) else {
            return busy("too many pairing waits from this address", Some(1)).send(conn);
        };
        if let Err(refused) = conn.read_body(BODY_LIMIT) {
            return refused.send(conn);
        }
        let mut waiter = match self.daemon.waiter() {
            Ok(waiter) => waiter,
            Err(e) => return daemon_error(e).send(conn),
        };
        let deadline = Instant::now() + self.pair_wait;
        let waited = loop {
            let slice = deadline.saturating_duration_since(Instant::now()).min(self.wait_tick);
            let asked = Instant::now();
            let waited = match waiter.wait(id, secret, slice) {
                Ok(waited) => waited,
                Err(_) if conn.hung_up() => return Ok(()),
                Err(e) => return daemon_error(e).send(conn),
            };
            let answered_early = asked.elapsed() < slice / 2;
            if waited.state != "pending" || answered_early || Instant::now() >= deadline {
                break waited;
            }
            if conn.hung_up() {
                return Ok(());
            }
        };
        drop(waiter);
        if waited.state == "approved"
            && let Some(token) = &waited.token
        {
            return Response::json(200, &json!({ "state": "approved" }))
                .cookie(&device_cookie(token, secure))
                .cookie(&clear_pair_cookie(secure))
                .send(conn);
        }
        let state = if waited.state == "approved" { "unknown" } else { waited.state.as_str() };
        let answer = Response::json(200, &json!({ "state": state }));
        if state == "pending" { answer } else { answer.cookie(&clear_pair_cookie(secure)) }.send(conn)
    }
}

fn json_body(conn: &mut Conn) -> Result<Value, Response> {
    let body = conn.read_body(BODY_LIMIT)?;
    serde_json::from_slice(&body).map_err(|_| error(400, "expected a JSON body"))
}

pub fn parse_action(body: &Value) -> Result<(String, String), String> {
    let Value::Object(body) = body else { return Err("expected an object".into()) };
    let verb = body.get("verb").and_then(Value::as_str).filter(|v| VERBS.contains(v));
    let Some(verb) = verb else { return Err(format!("verb must be one of {}", VERBS.join(", "))) };
    match body.get("instance").and_then(Value::as_str) {
        Some(instance) if !instance.is_empty() => Ok((verb.into(), instance.into())),
        _ => Err("instance must be a name".into()),
    }
}

pub fn parse_end_session(body: &Value) -> Result<(String, String), String> {
    let Value::Object(body) = body else { return Err("expected an object".into()) };
    let Some(instance) = body.get("instance").and_then(Value::as_str).filter(|i| !i.is_empty()) else {
        return Err("instance must be a name".into());
    };
    match body.get("session").and_then(Value::as_str) {
        Some(session) if is_session_id(session) => Ok((instance.into(), session.into())),
        _ => Err("session must be <unix secs:010>-<4 hex>".into()),
    }
}

fn normalize_path(raw: &str) -> String {
    let dot = |segment: &str| match segment.to_ascii_lowercase().replace("%2e", ".").as_str() {
        "." => Some(false),
        ".." => Some(true),
        _ => None,
    };
    let mut parts: Vec<&str> = Vec::new();
    let mut trailing = false;
    for segment in raw.split('/') {
        trailing = segment.is_empty();
        match dot(segment) {
            Some(up) => {
                trailing = true;
                if up {
                    parts.pop();
                }
            }
            None if segment.is_empty() => {}
            None => parts.push(segment),
        }
    }
    let mut path = format!("/{}", parts.join("/"));
    if trailing && !parts.is_empty() {
        path.push('/');
    }
    path
}

fn error(status: u16, why: &str) -> Response {
    Response::json(status, &json!({ "error": why }))
}

fn busy(why: &str, retry_after: Option<u64>) -> Response {
    Response::json(429, &json!({ "error": why, "retryAfter": retry_after }))
}

fn unreachable(why: &str) -> Response {
    error(503, &format!("the devsandbox daemon: {why}"))
}

fn daemon_error(e: DaemonError) -> Response {
    match e {
        DaemonError::Refused { code, message } if code == "busy" => busy(&message, retry_after(&message)),
        DaemonError::Refused { code, message } if code == "invalid" => error(400, &message),
        DaemonError::Refused { message, .. } | DaemonError::Unreachable(message) => unreachable(&message),
    }
}

pub fn retry_after(why: &str) -> Option<u64> {
    why.match_indices("retry in ").find_map(|(at, mark)| {
        let rest = &why[at + mark.len()..];
        let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let after = rest[digits..].trim_start().strip_prefix('s')?;
        let word_ends = !after.starts_with(|c: char| c.is_alphanumeric() || c == '_');
        (digits > 0 && word_ends).then(|| rest[..digits].parse().ok()).flatten()
    })
}

#[cfg(test)]
mod tests;
