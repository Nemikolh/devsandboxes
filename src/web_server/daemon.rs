//! `serve-web`'s side of the daemon: the calls the door makes ([`Daemon`],
//! a trait so tests answer with a fake; [`Socket`] over the daemon's
//! socket, a connection per call as the Node server's `using`), and
//! [`watch`], one long-lived connection subscribed to topic `web` that
//! hands every `webDevices.changed` to [`Devices::changed`], and calls it
//! on every (re)connect too, since changes made while it was away were
//! missed. It reconnects after [`RETRY`], as the Node server's `Watcher`.
//!
//! A pairing wait has a connection of its own ([`Daemon::waiter`]), which
//! the route drops when the browser hangs up. Under `--in-process` no call
//! starts a daemon.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::devices::Devices;
use crate::serve::api::{PairingOpened, PairingWaited};
use crate::serve::client::{self, Conn};
use crate::serve::endpoint;
use crate::serve::proto::Version;

pub const RETRY: [Duration; 4] =
    [Duration::from_millis(500), Duration::from_millis(1000), Duration::from_millis(2000), Duration::from_millis(5000)];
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

pub trait Daemon: Send + Sync {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError>;
    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError>;
    fn verify(&self, token: &str) -> Result<Option<String>, DaemonError>;
    fn subscribe(&self) -> Result<Box<dyn Notifications>, DaemonError>;
}

pub trait Waiter: Send {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError>;
}

pub trait Notifications: Send {
    fn next(&mut self, within: Duration) -> Result<Option<String>, DaemonError>;
}

pub fn watch(daemon: Arc<dyn Daemon>, devices: Devices, stop: Arc<AtomicBool>) {
    let mut attempt = 0;
    while !stop.load(Ordering::SeqCst) {
        if let Ok(mut notes) = daemon.subscribe() {
            attempt = 0;
            devices.changed();
            loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                match notes.next(TICK) {
                    Ok(Some(method)) if method == "webDevices.changed" => devices.changed(),
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        }
        thread::sleep(RETRY[attempt.min(RETRY.len() - 1)]);
        attempt += 1;
    }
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
}

impl Daemon for Socket {
    fn open(&self, name: &str, address: &str) -> Result<PairingOpened, DaemonError> {
        call(&mut connect()?, "webPairing.open", json!({ "name": name, "address": address }))
    }

    fn waiter(&self) -> Result<Box<dyn Waiter>, DaemonError> {
        Ok(Box::new(SocketWaiter(connect()?)))
    }

    fn verify(&self, token: &str) -> Result<Option<String>, DaemonError> {
        let verified: DeviceVerified = call(&mut connect()?, "webDevices.verify", json!({ "token": token }))?;
        Ok(verified.device)
    }

    fn subscribe(&self) -> Result<Box<dyn Notifications>, DaemonError> {
        let mut conn = connect()?;
        let _: Value = call(&mut conn, "subscribe", json!({ "topics": ["web"] }))?;
        Ok(Box::new(SocketNotifications(conn)))
    }
}

struct SocketWaiter(Conn);

impl Waiter for SocketWaiter {
    fn wait(&mut self, id: &str, secret: &str, within: Duration) -> Result<PairingWaited, DaemonError> {
        let timeout_ms = within.as_millis() as u64;
        call(&mut self.0, "webPairing.wait", json!({ "id": id, "secret": secret, "timeoutMs": timeout_ms }))
    }
}

struct SocketNotifications(Conn);

impl Notifications for SocketNotifications {
    fn next(&mut self, within: Duration) -> Result<Option<String>, DaemonError> {
        match self.0.next_notification(within) {
            Ok(note) => Ok(note.map(|n| n.method)),
            Err(e) => Err(DaemonError::Unreachable(format!("{e:#}"))),
        }
    }
}
