//! The notifier's thread (docs/architecture/daemon/notifications.md): it
//! owns the one session-bus connection and the popups shown on it, keyed by
//! the caller's key. Callers only queue commands, so none ever waits on the
//! bus, and a daemon that raises no popup never connects. A lost connection
//! or a new server owner leaves the shown popups dead, since their signals
//! go to our old name or the old server: they're closed where they may
//! linger (same server, new connection) and the still-wanted ones shown
//! again. Only the current server's signals count, as an id it hands out
//! may be one the old server used.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::{Popup, desktop};
use crate::dbus::wire::{self, Message, Value};
use crate::dbus::{self, BUS, BUS_PATH, Conn, Error, Event};

const NOTIFICATIONS: &str = "org.freedesktop.Notifications";

const PATH: &str = "/org/freedesktop/Notifications";

const APP_NAME: &str = "devsandbox";

const CALL_TIMEOUT: Duration = Duration::from_secs(5);

const STOP_WAIT: Duration = Duration::from_secs(2);

const NO_REPLY_EXPECTED: u8 = 1;

const OWNER_RULE: &str = "type='signal',sender='org.freedesktop.DBus',interface='org.freedesktop.DBus',\
                          member='NameOwnerChanged',arg0='org.freedesktop.Notifications'";

const SIGNAL_RULE: &str = "type='signal',interface='org.freedesktop.Notifications',path='/org/freedesktop/Notifications'";

pub type OnAction = Box<dyn Fn(&str, &str) + Send>;

type Dial = Box<dyn FnMut() -> io::Result<UnixStream> + Send>;

type Fallback = Box<dyn Fn(&Popup) + Send>;

type Pending = Box<dyn FnOnce() -> Vec<String> + Send>;

enum Command {
    Show(Option<String>, Popup),
    Retain(Pending),
    Bus(u64, Event),
    Stop(Option<mpsc::Sender<()>>),
}

struct Handle(mpsc::Sender<Command>);

impl Drop for Handle {
    fn drop(&mut self) {
        let _ = self.0.send(Command::Stop(None));
    }
}

#[derive(Clone)]
pub struct Notifier(Arc<Handle>);

impl Notifier {
    pub fn spawn(on_action: OnAction) -> Notifier {
        let dial = Box::new(|| match dbus::address(|k| std::env::var(k).ok()) {
            Some(addr) => addr.connect(),
            None => Err(io::Error::new(io::ErrorKind::NotFound, "no session bus address")),
        });
        Notifier::with(dial, unsafe { libc::getuid() }, Box::new(desktop), on_action)
    }

    #[cfg(test)]
    pub(crate) fn over(stream: UnixStream, on_action: OnAction) -> Notifier {
        let mut stream = Some(stream);
        let dial = Box::new(move || stream.take().ok_or_else(|| io::ErrorKind::NotFound.into()));
        Notifier::with(dial, 1000, Box::new(|_| {}), on_action)
    }

    fn with(dial: Dial, uid: u32, fallback: Fallback, on_action: OnAction) -> Notifier {
        let (tx, rx) = mpsc::channel();
        let owner = Owner {
            tx: tx.clone(),
            dial,
            uid,
            fallback,
            on_action,
            session: None,
            generation: 0,
            wanted: BTreeMap::new(),
            shown: BTreeMap::new(),
            stale: None,
        };
        std::thread::spawn(move || owner.run(rx));
        Notifier(Arc::new(Handle(tx)))
    }

    pub fn show(&self, key: Option<&str>, popup: Popup) {
        let _ = self.0.0.send(Command::Show(key.map(str::to_string), popup));
    }

    pub fn retain(&self, pending: impl FnOnce() -> Vec<String> + Send + 'static) {
        let _ = self.0.0.send(Command::Retain(Box::new(pending)));
    }

    pub fn stop(&self) {
        let (done, stopped) = mpsc::channel();
        if self.0.0.send(Command::Stop(Some(done))).is_ok() {
            let _ = stopped.recv_timeout(STOP_WAIT);
        }
    }
}

struct Session {
    conn: Conn,
    generation: u64,
    server: String,
    markup: bool,
}

struct Stale {
    server: String,
    ids: Vec<u32>,
}

struct Owner {
    tx: mpsc::Sender<Command>,
    dial: Dial,
    uid: u32,
    fallback: Fallback,
    on_action: OnAction,
    session: Option<Session>,
    generation: u64,
    wanted: BTreeMap<String, Popup>,
    shown: BTreeMap<String, u32>,
    stale: Option<Stale>,
}

impl Owner {
    fn run(mut self, rx: mpsc::Receiver<Command>) {
        while let Ok(command) = rx.recv() {
            match command {
                Command::Stop(done) => {
                    self.retain(Vec::new());
                    if let Some(done) = done {
                        let _ = done.send(());
                    }
                    break;
                }
                Command::Show(key, popup) => self.show(key, popup),
                Command::Retain(pending) => {
                    if !self.wanted.is_empty() || !self.shown.is_empty() {
                        self.retain(pending());
                    }
                }
                Command::Bus(generation, event) => {
                    if self.session.as_ref().is_some_and(|s| s.generation == generation) {
                        self.on_bus(event);
                    }
                }
            }
        }
    }

    fn show(&mut self, key: Option<String>, popup: Popup) {
        for _ in 0..2 {
            if !self.ensure() {
                break;
            }
            match self.notify(key.as_deref(), &popup) {
                Ok(()) => {
                    if let Some(key) = key {
                        self.wanted.insert(key, popup);
                    }
                    return;
                }
                Err(Error::Io(_)) => {}
                Err(Error::Reply(_)) => break,
            }
        }
        (self.fallback)(&popup);
    }

    fn retain(&mut self, pending: Vec<String>) {
        let connected = self.session.is_some();
        let keys: BTreeSet<String> = self.wanted.keys().chain(self.shown.keys()).cloned().collect();
        for key in keys.iter().filter(|k| !pending.contains(k)) {
            self.close(key);
        }
        let lost_while_closing = connected && self.session.is_none();
        if lost_while_closing && !self.wanted.is_empty() {
            self.ensure();
        }
    }

    fn close(&mut self, key: &str) {
        self.wanted.remove(key);
        let Some(id) = self.shown.remove(key) else { return };
        if let Err(Error::Io(_)) = self.call(close_call(id))
            && let Some(stale) = &mut self.stale
        {
            stale.ids.push(id);
        }
    }

    fn ensure(&mut self) -> bool {
        if self.session.is_none() {
            match self.connect() {
                Ok(session) => self.session = Some(session),
                Err(_) => return false,
            }
        }
        if self.session.as_ref().is_some_and(|s| !s.server.is_empty()) {
            return true;
        }
        if self.adopt().is_err() {
            return false;
        }
        self.revive();
        self.session.is_some()
    }

    fn connect(&mut self) -> Result<Session, Error> {
        let stream = (self.dial)()?;
        self.generation += 1;
        let generation = self.generation;
        let tx = self.tx.clone();
        let mut conn = Conn::open(stream, self.uid, CALL_TIMEOUT, move |event| {
            let _ = tx.send(Command::Bus(generation, event));
        })?;
        for rule in [OWNER_RULE, SIGNAL_RULE] {
            conn.call(bus_call("AddMatch", vec![Value::Str(rule.into())]), CALL_TIMEOUT)?;
        }
        Ok(Session { conn, generation, server: String::new(), markup: false })
    }

    fn adopt(&mut self) -> Result<(), Error> {
        let caps = self.call(server_call("GetCapabilities", Vec::new()))?;
        let named = self.call(bus_call("GetNameOwner", vec![Value::Str(NOTIFICATIONS.into())]))?;
        let server = named.first().and_then(Value::str).filter(|o| !o.is_empty());
        let server = server.ok_or_else(|| Error::Reply("GetNameOwner answered no name".into()))?.to_string();
        let Some(s) = self.session.as_mut() else { return Err(Error::Io(io::ErrorKind::NotConnected.into())) };
        s.markup = caps.first().and_then(Value::strs).is_some_and(|c| c.contains(&"body-markup"));
        s.conn.accept_from(Some(&server));
        s.server = server;
        Ok(())
    }

    fn revive(&mut self) {
        let Some(server) = self.session.as_ref().map(|s| s.server.clone()) else { return };
        while let Some(id) = self.stale.as_ref().filter(|st| st.server == server).and_then(|st| st.ids.last().copied()) {
            if let Err(Error::Io(_)) = self.call(close_call(id)) {
                return;
            }
            if let Some(stale) = &mut self.stale {
                stale.ids.pop();
            }
        }
        self.stale = None;
        for (key, popup) in self.wanted.clone() {
            if let Err(Error::Io(_)) = self.notify(Some(&key), &popup) {
                return;
            }
        }
    }

    fn lost(&mut self) {
        if let Some(s) = self.session.take() {
            let mut ids: Vec<u32> = self.shown.values().copied().collect();
            if let Some(stale) = self.stale.take().filter(|st| st.server == s.server) {
                ids.extend(stale.ids);
            }
            if !s.server.is_empty() {
                self.stale = Some(Stale { server: s.server, ids });
            }
        }
        self.shown.clear();
    }

    fn call(&mut self, msg: Message) -> Result<Vec<Value>, Error> {
        let Some(s) = self.session.as_mut() else { return Err(Error::Io(io::ErrorKind::NotConnected.into())) };
        let reply = s.conn.call(msg, CALL_TIMEOUT);
        if let Err(Error::Io(_)) = reply {
            self.lost();
        }
        reply
    }

    fn notify(&mut self, key: Option<&str>, popup: &Popup) -> Result<(), Error> {
        let markup = self.session.as_ref().is_some_and(|s| s.markup);
        let replaces = key.and_then(|k| self.shown.get(k)).copied().unwrap_or(0);
        let reply = self.call(notify_call(replaces, popup, markup))?;
        let id = reply.first().and_then(Value::u32).ok_or_else(|| Error::Reply("Notify answered no id".into()))?;
        if let Some(key) = key {
            self.shown.insert(key.to_string(), id);
        }
        Ok(())
    }

    fn on_bus(&mut self, event: Event) {
        match event {
            Event::Closed => {
                self.lost();
                if !self.wanted.is_empty() {
                    self.ensure();
                }
            }
            Event::Call(m) => {
                if m.flags & NO_REPLY_EXPECTED == 0
                    && let Some(s) = self.session.as_mut()
                {
                    let _ = s.conn.send(Message::error(&m, "org.freedesktop.DBus.Error.UnknownMethod", "no method here"));
                }
            }
            Event::Signal(m) => self.on_signal(m),
        }
    }

    fn on_signal(&mut self, m: Message) {
        let key_of = |id: u32| self.shown.iter().find(|(_, shown)| **shown == id).map(|(k, _)| k.clone());
        let current = self.session.as_ref().is_some_and(|s| !s.server.is_empty() && m.sender.as_deref() == Some(s.server.as_str()));
        if m.interface.as_deref() == Some(NOTIFICATIONS) && !current {
            return;
        }
        match (m.interface.as_deref(), m.member.as_deref(), m.body.as_slice()) {
            (Some(NOTIFICATIONS), Some("ActionInvoked"), [Value::U32(id), Value::Str(action)]) => {
                let offered = |key: &String| self.wanted.get(key).is_some_and(|p| p.actions.iter().any(|(k, _)| k == action));
                if let Some(key) = key_of(*id).filter(offered) {
                    (self.on_action)(&key, action);
                }
            }
            (Some(NOTIFICATIONS), Some("NotificationClosed"), [Value::U32(id), ..]) => {
                if let Some(key) = key_of(*id) {
                    self.shown.remove(&key);
                    self.wanted.remove(&key);
                }
            }
            (Some(BUS), Some("NameOwnerChanged"), [Value::Str(name), _, Value::Str(new)]) if name == NOTIFICATIONS && m.sender.as_deref() == Some(BUS) => {
                let Some(s) = self.session.as_mut() else { return };
                if *new == s.server {
                    return;
                }
                s.server.clear();
                s.conn.accept_from(None);
                self.shown.clear();
                self.stale = None;
                if !new.is_empty() && !self.wanted.is_empty() {
                    self.ensure();
                }
            }
            _ => {}
        }
    }
}

fn bus_call(member: &str, body: Vec<Value>) -> Message {
    Message::call(BUS, BUS_PATH, BUS, member, body)
}

fn server_call(member: &str, body: Vec<Value>) -> Message {
    Message::call(NOTIFICATIONS, PATH, NOTIFICATIONS, member, body)
}

fn close_call(id: u32) -> Message {
    server_call("CloseNotification", vec![Value::U32(id)])
}

fn notify_call(replaces: u32, popup: &Popup, markup: bool) -> Message {
    let body = if markup { escape(&popup.body) } else { popup.body.clone() };
    let actions: Vec<&str> = popup.actions.iter().flat_map(|(key, label)| [key.as_str(), label.as_str()]).collect();
    let urgency = if crate::devsbd::desktop::critical(popup.level) { 2 } else { 1 };
    server_call(
        "Notify",
        vec![
            Value::Str(APP_NAME.into()),
            Value::U32(replaces),
            Value::Str(String::new()),
            Value::Str(popup.title.clone()),
            Value::Str(body),
            wire::strs(&actions),
            wire::dict(vec![("urgency", Value::Byte(urgency))]),
            Value::I32(-1),
        ],
    )
}

fn escape(body: &str) -> String {
    body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(test)]
mod tests;
