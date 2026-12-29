//! `serve-web`'s side of the daemon, behind [`Daemon`], a trait so tests
//! answer with a fake; [`Socket`] is the daemon's socket, a connection per
//! use. The door's calls (`open`, `verify`), a pairing wait on a connection
//! of its own ([`Daemon::waiter`]), which the route drops when the browser
//! hangs up, a [`Link`] (a connection to call on and read notifications
//! from: the watcher's, a sessions poll's), and a verb run on its own
//! connection with its `output` and `progress` handed over as they come
//! ([`Daemon::run_verb`]), failing with the verb's message as the npm
//! client words it (`devsandbox <verb>: …`) and the exit its error's `data`
//! carries. Under `--in-process` no call starts a daemon.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::devices::Known;
use crate::serve::api::{PairingOpened, PairingWaited};
use crate::serve::client::{self, Conn, Streamed};
use crate::serve::endpoint;
use crate::serve::proto::Version;

const TICK: Duration = Duration::from_millis(250);
const CLIENT: &str = "web";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonError {
    Refused { code: String, message: String },
    Unreachable(String),
}

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DaemonError::Refused { message, .. } | DaemonError::Unreachable(message) => f.write_str(message),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerbFailed {
    pub error: String,
    pub exit: Option<i64>,
}

pub type OnNote<'a> = dyn FnMut(&str, &Value) + 'a;

pub trait Daemon: Send + Sync {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError>;
    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError>;
    fn verify(&self, token: &str) -> Result<Option<Known>, DaemonError>;
    fn link(&self) -> Result<Box<dyn Link>, DaemonError>;
    fn run_verb(&self, verb: &str, params: Value, on: &mut OnNote) -> Result<(), VerbFailed>;
}

pub trait Waiter: Send {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError>;
}

pub trait Link: Send {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, DaemonError>;
    fn next(&mut self, within: Duration) -> Result<Option<(String, Value)>, DaemonError>;
}

pub struct Socket;

fn connect() -> Result<Conn, DaemonError> {
    let unreachable = |e: anyhow::Error| DaemonError::Unreachable(format!("{e:#}"));
    let dir = endpoint::socket_dir().map_err(unreachable)?;
    if client::in_process() {
        client::connect_running(&dir, CLIENT, &Version::current(), client::START_TIMEOUT)
            .map_err(unreachable)?
            .ok_or_else(|| DaemonError::Unreachable("devsandbox serve isn't running".into()))
    } else {
        client::connect(&dir, CLIENT).map_err(unreachable)
    }
}

fn call<T: DeserializeOwned>(conn: &mut Conn, method: &str, params: Value) -> Result<T, DaemonError> {
    let r = conn.call(method, params).map_err(|e| DaemonError::Unreachable(format!("{e:#}")))?;
    if let Some(e) = r.error {
        return Err(DaemonError::Refused { code: e.code, message: e.message });
    }
    serde_json::from_value(r.result.unwrap_or(Value::Null))
        .map_err(|e| DaemonError::Unreachable(format!("unexpected {method} answer: {e}")))
}

#[derive(Deserialize)]
struct DeviceVerified {
    device: Option<String>,
    host_terminals: bool,
}

impl Daemon for Socket {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError> {
        call(&mut connect()?, "webPairing.open", json!({ "name": name, "address": address }))
    }

    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
        Ok(Box::new(SocketWaiter(connect()?)))
    }

    fn verify(&self, token: &str) -> Result<Option<Known>, DaemonError> {
        let verified: DeviceVerified = call(&mut connect()?, "webDevices.verify", json!({ "token": token }))?;
        Ok(verified.device.map(|id| Known { id, host_terminals: verified.host_terminals }))
    }

    fn link(&self) -> Result<Box<dyn Link>, DaemonError> {
        Ok(Box::new(SocketLink(connect()?)))
    }

    fn run_verb(&self, verb: &str, params: Value, on: &mut OnNote) -> Result<(), VerbFailed> {
        let failed = |error: String, exit: Option<i64>| Err(VerbFailed { error, exit });
        let mut conn = match connect() {
            Ok(conn) => conn,
            Err(e) => return failed(e.to_string(), None),
        };
        let streamed = conn.call_streaming(verb, params, TICK, &mut |note| {
            if let Some(note) = note {
                on(&note.method, &note.params);
            }
            true
        });
        match streamed {
            Ok(Streamed::Answer(r)) => match r.error {
                Some(e) => failed(format!("devsandbox {verb}: {}", e.message), e.data.and_then(|d| d["exit"].as_i64())),
                None => Ok(()),
            },
            Ok(Streamed::Lost | Streamed::HungUp) => failed(format!("devsandbox {verb}: the daemon closed the connection"), None),
            Err(e) => failed(format!("devsandbox {verb}: {e:#}"), None),
        }
    }
}

struct SocketWaiter(Conn);

impl Waiter for SocketWaiter {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError> {
        let timeout_ms = within.as_millis() as u64;
        call(&mut self.0, "webPairing.wait", json!({ "id": id, "secret": secret, "timeoutMs": timeout_ms }))
    }
}

struct SocketLink(Conn);

impl Link for SocketLink {
    fn call(&mut self, method: &str, params: Value) -> Result<Value, DaemonError> {
        call(&mut self.0, method, params)
    }

    fn next(&mut self, within: Duration) -> Result<Option<(String, Value)>, DaemonError> {
        match self.0.next_notification(within) {
            Ok(note) => Ok(note.map(|n| (n.method, n.params))),
            Err(e) => Err(DaemonError::Unreachable(format!("{e:#}"))),
        }
    }
}
