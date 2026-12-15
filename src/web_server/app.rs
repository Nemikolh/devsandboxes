//! `serve-web`'s routes, the Node server's `web/server/http.ts` ported with
//! the same status codes, cookies and JSON shapes, so the page works
//! unchanged. The page and its assets need no cookie; under `/api/`, only
//! the door does: `GET /api/me` (is this browser a paired device),
//! `POST /api/pair` (open a pairing request: its code in the body, its id
//! and secret in a cookie scoped to `/api/pair`) and `POST /api/pair/wait`
//! (the device cookie once approved; never the token in a body). Every
//! other route needs a device cookie the daemon verifies ([`Devices`]);
//! writes also need the page's own `Origin`, and every request a `Host`
//! naming this machine. An unreachable daemon answers 503, never 401: a
//! browser isn't unpaired because the daemon is away. A path is routed as
//! Node's URL parsing leaves it, its `.` and `..` segments (`%2e` too)
//! resolved, and with empty segments dropped, so `/x/../api/me` is
//! `/api/me` and no spelling reaches the API past the device check.
//!
//! A pairing wait has its own daemon connection, waited on in one-second
//! slices so a browser that hangs up has it closed within one, up to the
//! daemon's own 25 s; a `pending` answered well before its slice ends (a
//! draining daemon answers every wait at once) is passed on, not asked
//! again in a loop. One address waits on at most [`MAX_WAITS_PER_ADDRESS`]
//! at once.

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;

use super::assets::{self, Asset};
use super::daemon::{Daemon, DaemonError};
use super::devices::{DeviceError, Devices};
use super::http::{Conn, Handler, Request, Response};
use super::security::{
    COOKIE, PAIR_COOKIE, clear_pair_cookie, client_address, cookie, device_cookie, host_allowed, pair_cookie,
    parse_pair_cookie, same_origin,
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

pub struct App {
    daemon: Arc<dyn Daemon>,
    devices: Devices,
    hosts: Hosts,
    address: Address,
    assets: &'static [Asset],
    pair_wait: Duration,
    wait_tick: Duration,
    waits: Mutex<HashMap<String, usize>>,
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
    pub fn new(daemon: Arc<dyn Daemon>, devices: Devices, hosts: Hosts, address: Address, assets: &'static [Asset]) -> App {
        App {
            daemon,
            devices,
            hosts,
            address,
            assets,
            pair_wait: PAIR_WAIT,
            wait_tick: WAIT_TICK,
            waits: Mutex::new(HashMap::new()),
        }
    }

    pub fn handler(self: Arc<Self>) -> Handler {
        Arc::new(move |request, conn| {
            let _ = self.answer(request, conn);
        })
    }

    fn answer(&self, mut request: Request, conn: Conn) -> io::Result<()> {
        request.path = normalize_path(&request.path);
        if !host_allowed(request.header("host"), &(self.hosts)()) {
            return Response::text(421, "devsandbox web answers on this machine's own addresses only").send(conn);
        }
        if !request.path.starts_with("/api/") {
            return assets::answer(self.assets, &request).send(conn);
        }
        let write = WRITES.iter().find(|(path, _)| *path == request.path).map(|(_, write)| *write);
        if write.is_some() {
            if request.method != "POST" {
                return error(405, "POST only").send(conn);
            }
            if !same_origin(request.header("origin"), request.header("host")) {
                return error(403, "cross-origin request refused").send(conn);
            }
        }
        match write {
            Some(Write::Pair) => return self.pair(&request).send(conn),
            Some(Write::Wait) => return self.wait(&request, conn),
            _ => {}
        }

        let token = cookie(request.header("cookie"), COOKIE);
        let verified = match self.devices.device(token, &client_address(request.peer)) {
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
        if verified.device.is_none() {
            return error(401, "this browser is not paired").send(conn);
        }
        let not_yet = matches!(write, Some(Write::Action | Write::End))
            || (get && matches!(request.path.as_str(), "/api/events" | "/api/terminal"));
        if request.path == "/api/address" && get {
            Response::json(200, &json!({ "url": (self.address)() })).send(conn)
        } else if not_yet {
            error(501, "not yet").send(conn)
        } else {
            error(404, "no such route").send(conn)
        }
    }

    fn pair(&self, request: &Request) -> Response {
        let name = super::devices::device_name(request.header("user-agent"));
        match self.daemon.open(&name, &client_address(request.peer)) {
            Ok(opened) => {
                Response::json(200, &json!({ "code": opened.code, "name": name })).cookie(&pair_cookie(&opened.id, &opened.secret))
            }
            Err(e) => daemon_error(e),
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
        let Some((id, secret)) = parse_pair_cookie(cookie(request.header("cookie"), PAIR_COOKIE)) else {
            return Response::json(200, &json!({ "state": "unknown" })).cookie(&clear_pair_cookie()).send(conn);
        };
        let Some(_slot) = self.wait_slot(&client_address(request.peer)) else {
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
                .cookie(&device_cookie(token))
                .cookie(&clear_pair_cookie())
                .send(conn);
        }
        let state = if waited.state == "approved" { "unknown" } else { waited.state.as_str() };
        let answer = Response::json(200, &json!({ "state": state }));
        if state == "pending" { answer } else { answer.cookie(&clear_pair_cookie()) }.send(conn)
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
