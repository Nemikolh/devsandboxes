//! Permission requests (docs/architecture/credentials/broker.md,
//! *Permission requests*): a call policy answers with
//! [`Action::Ask`](super::policy::Action::Ask) is held on its connection's
//! thread while a request waits in the daemon's one [`Registry`].
//!
//! A call with the key ([`AskKey`]) of an unanswered request joins it, so
//! a retry never opens a second one; an instance with
//! [`MAX_OPEN_SCOPE_ASKS`] scope or [`MAX_OPEN_PRESENCE_ASKS`] presence
//! requests still held is refused at once, so volume can't wear an
//! approver down. A presence request is never answered *always*; a login
//! request ([`Ask::login`]) only *once* or *deny*, never kept, never
//! joined. A kept answer (*this instance* and deny in `access.json`,
//! *always* as a rule in `credentials.toml`) is written before the
//! waiters wake; a failed write leaves the request unanswered.
//!
//! Open requests and late grants outlive the daemon in `asks.json`, login
//! requests aside (they stand for tokens held in memory). Held calls never
//! move between processes: a draining registry ([`Registry::drain`])
//! releases each for a retry and opens nothing, so the retries reach the
//! successor.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::refusal::Refusal;
use crate::credentials::answers::{self, Kind, Remembered};
use crate::credentials::home::{self, Rule};
use crate::credentials::open_asks::{self, LateGrant, OpenAsks, OpenRequest};
use super::fresh_id;
use crate::devsbd::control::{self, Op, Response, Status};

pub const DEFAULT_HOLD: Duration = Duration::from_secs(120);
pub const LATE_GRANT: Duration = Duration::from_secs(300);
pub const MAX_OPEN_SCOPE_ASKS: usize = 3;
pub const MAX_OPEN_PRESENCE_ASKS: usize = 1;
pub const DRAIN_RETRY_AFTER_SECS: u16 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AskKey {
    pub instance_id: String,
    pub credential: String,
    pub scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceAt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresenceAt {
    pub route: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginAsk {
    pub account: Option<String>,
    pub new: bool,
    pub profile: Option<String>,
    pub note: Option<String>,
    pub replaces: Option<String>,
}

impl LoginAsk {
    pub fn adds(&self) -> bool {
        crate::credentials::tokens::login_adds(self.new, self.profile.as_deref(), self.replaces.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginAnswer {
    Once { name: Option<String> },
    Deny,
}

#[derive(Debug)]
pub struct BadAnswer(pub String);

impl std::fmt::Display for BadAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BadAnswer {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ask {
    pub key: AskKey,
    pub instance: String,
    pub sandbox: String,
    pub kind: String,
    pub method: String,
    pub route: String,
    pub hold: Duration,
    pub login: Option<LoginAsk>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Once,
    Instance,
    Always,
    Deny,
    DenyOnce,
}

impl Answer {
    pub fn marker(self) -> &'static str {
        match self {
            Answer::Once => "once",
            Answer::Instance => "instance",
            Answer::Always => "always",
            Answer::Deny => "deny",
            Answer::DenyOnce => "deny-once",
        }
    }

    pub fn allows(self) -> bool {
        !matches!(self, Answer::Deny | Answer::DenyOnce)
    }

    pub fn parse(s: &str) -> Option<Answer> {
        [Answer::Once, Answer::Instance, Answer::Always, Answer::Deny].into_iter().find(|a| a.marker() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub id: String,
    pub instance: String,
    pub sandbox: String,
    pub key: AskKey,
    pub kind: String,
    pub method: String,
    pub route: String,
    pub opened_at: Instant,
    pub opened_unix: u64,
    pub held_until: Instant,
    pub waiting: usize,
    pub login: Option<LoginAsk>,
}

#[derive(Debug)]
pub struct Ticket {
    id: String,
    deadline: Instant,
    opened: bool,
}

impl Ticket {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn opened(&self) -> bool {
        self.opened
    }
}

struct Entry {
    request: Request,
    answer: Option<Answer>,
    name: Option<String>,
}

impl Entry {
    fn live(&self, now: Instant) -> bool {
        let late = self.request.login.is_none() && now < self.request.held_until + LATE_GRANT;
        self.answer.is_some() || self.request.waiting > 0 || late
    }

    fn login_for(&self, credential: &str) -> bool {
        let open = self.answer.is_none() || self.request.waiting > 0;
        let target = self.request.key.credential == credential || self.name.as_deref() == Some(credential);
        self.request.login.is_some() && open && target
    }

    fn joined_by(&self, ask: &Ask) -> bool {
        self.answer.is_none() && self.request.login.is_none() && ask.login.is_none() && self.request.key == ask.key
    }
}

struct Decided {
    id: String,
    instance_id: String,
    answer: Answer,
    until: Instant,
}

struct Late {
    id: String,
    key: AskKey,
    until: Instant,
}

#[derive(Default)]
struct Inner {
    entries: Vec<Entry>,
    late: Vec<Late>,
    decided: Vec<Decided>,
    draining: bool,
}

#[derive(Clone, Copy)]
struct Wall {
    now: Instant,
    unix_ms: u64,
}

impl Wall {
    fn at(now: Instant) -> Wall {
        let unix_ms = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        Wall { now, unix_ms }
    }

    fn ms(self, at: Instant) -> u64 {
        if at >= self.now {
            self.unix_ms.saturating_add((at - self.now).as_millis() as u64)
        } else {
            self.unix_ms.saturating_sub((self.now - at).as_millis() as u64)
        }
    }

    fn instant(self, ms: u64) -> Instant {
        if ms >= self.unix_ms {
            self.now + Duration::from_millis(ms - self.unix_ms)
        } else {
            self.now.checked_sub(Duration::from_millis(self.unix_ms - ms)).unwrap_or(self.now)
        }
    }

    fn saved(self, r: &Request) -> OpenRequest {
        OpenRequest {
            id: r.id.clone(),
            instance: r.instance.clone(),
            sandbox: r.sandbox.clone(),
            key: r.key.clone(),
            kind: r.kind.clone(),
            method: r.method.clone(),
            route: r.route.clone(),
            opened: r.opened_unix,
            held_until_ms: self.ms(r.held_until),
        }
    }

    fn restored(self, r: OpenRequest) -> Request {
        Request {
            opened_at: self.instant(r.opened.saturating_mul(1000)),
            held_until: self.instant(r.held_until_ms),
            id: r.id,
            instance: r.instance,
            sandbox: r.sandbox,
            key: r.key,
            kind: r.kind,
            method: r.method,
            route: r.route,
            opened_unix: r.opened,
            waiting: 0,
            login: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Answered(Answer),
    Pending,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub pending: Vec<Request>,
    pub decided: Vec<(String, Answer)>,
}

type Hook = Box<dyn Fn() + Send + Sync>;

pub struct Registry {
    inner: Mutex<Inner>,
    answered: Condvar,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    on_change: RwLock<Hook>,
    log: RwLock<fn(&str)>,
    data: PathBuf,
}

impl Registry {
    pub fn new(data: PathBuf) -> Registry {
        Registry::with_clock(data, Box::new(Instant::now))
    }

    pub fn with_clock(data: PathBuf, clock: Box<dyn Fn() -> Instant + Send + Sync>) -> Registry {
        Registry {
            inner: Mutex::default(),
            answered: Condvar::new(),
            clock,
            on_change: RwLock::new(Box::new(|| {})),
            log: RwLock::new(|_| {}),
            data,
        }
    }

    pub fn data(&self) -> &Path {
        &self.data
    }

    pub fn log_to(&self, log: fn(&str)) {
        *self.log.write().unwrap_or_else(|e| e.into_inner()) = log;
    }

    fn log(&self, line: &str) {
        (self.log.read().unwrap_or_else(|e| e.into_inner()))(line);
    }

    pub fn load(&self) {
        let path = open_asks::path(&self.data);
        let saved = match open_asks::load(&path) {
            Ok(saved) => saved,
            Err(e) => {
                self.log(&format!("broker: {e:#}: starting with no open permission requests"));
                self.changed();
                return;
            }
        };
        let now = (self.clock)();
        let wall = Wall::at(now);
        let (mut g, _) = self.lock(now);
        for r in saved.requests {
            let entry = Entry { request: wall.restored(r), answer: None, name: None };
            if entry.live(now) && !g.entries.iter().any(|e| e.request.id == entry.request.id) {
                g.entries.push(entry);
            }
        }
        for grant in saved.grants {
            let until = wall.instant(grant.until_ms);
            if now < until && !g.late.iter().any(|l| l.id == grant.id) {
                g.late.push(Late { id: grant.id, key: grant.key, until });
            }
        }
        drop(g);
        self.changed();
    }

    pub fn drain(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.draining = true;
        self.answered.notify_all();
    }

    pub fn draining(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).draining
    }

    fn save<T>(&self, wall: Wall, f: impl FnOnce(&mut OpenAsks) -> T) -> Option<T> {
        let saved = open_asks::update(&open_asks::path(&self.data), |o| {
            o.prune(wall.unix_ms);
            f(o)
        });
        saved.map_err(|e| self.log(&format!("broker: open permission requests not saved: {e:#}"))).ok()
    }

    pub fn on_change(&self, hook: Hook) {
        *self.on_change.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    fn changed(&self) {
        (self.on_change.read().unwrap_or_else(|e| e.into_inner()))();
    }

    fn lock(&self, now: Instant) -> (MutexGuard<'_, Inner>, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let listed = g.entries.len();
        g.entries.retain(|e| e.live(now));
        g.late.retain(|l| now < l.until);
        g.decided.retain(|d| now < d.until);
        let dropped = g.entries.len() < listed;
        (g, dropped)
    }

    fn changed_if(&self, dropped: bool) {
        if dropped {
            self.changed();
        }
    }

    pub fn prune(&self) {
        let (g, dropped) = self.lock((self.clock)());
        drop(g);
        self.changed_if(dropped);
    }

    pub fn ask(&self, ask: &Ask) -> Result<Ticket, Refusal> {
        let now = (self.clock)();
        let wall = Wall::at(now);
        let (mut g, dropped) = self.lock(now);
        if g.draining {
            let found = g.entries.iter_mut().find(|e| e.joined_by(ask));
            let joined = found.map(|e| {
                e.request.waiting += 1;
                e.request.id.clone()
            });
            drop(g);
            self.changed_if(dropped);
            return match joined {
                Some(id) => Ok(Ticket { id, deadline: now, opened: false }),
                None => Err(restarting()),
            };
        }
        let deadline = now + ask.hold;
        if let Some(e) = g.entries.iter_mut().find(|e| e.joined_by(ask)) {
            e.request.waiting += 1;
            e.request.held_until = e.request.held_until.max(deadline);
            let id = e.request.id.clone();
            let saved = wall.saved(&e.request);
            self.save(wall, |o| o.put_request(saved));
            drop(g);
            self.changed();
            return Ok(Ticket { id, deadline, opened: false });
        }
        let refusal = match &ask.login {
            Some(_) => g.entries.iter().find(|e| e.login_for(&ask.key.credential)).map(|e| {
                let (id, credential) = (&e.request.id, &ask.key.credential);
                if e.request.key.instance_id == ask.key.instance_id {
                    pending(id, format!("another login pending for credential `{credential}`: {id}"))
                } else {
                    Refusal::new(
                        403,
                        "pending",
                        format!("another sandbox's login for credential `{credential}` is pending: retry once it's answered"),
                    )
                }
            }),
            None => {
                let presence = ask.key.presence.is_some();
                let held: Vec<&Entry> = g
                    .entries
                    .iter()
                    .filter(|e| {
                        e.answer.is_none()
                            && e.request.login.is_none()
                            && e.request.key.instance_id == ask.key.instance_id
                            && e.request.key.presence.is_some() == presence
                            && now < e.request.held_until
                    })
                    .collect();
                let cap = if presence { MAX_OPEN_PRESENCE_ASKS } else { MAX_OPEN_SCOPE_ASKS };
                held.first().filter(|_| held.len() >= cap).map(|e| {
                    let id = &e.request.id;
                    pending(id, format!("another request pending for this instance: {id}"))
                })
            }
        };
        if let Some(refusal) = refusal {
            drop(g);
            self.changed_if(dropped);
            return Err(refusal);
        }
        let id = loop {
            let id = fresh_id("R-").map_err(|why| Refusal::new(500, "error", why))?;
            if !g.entries.iter().any(|e| e.request.id == id) {
                break id;
            }
        };
        g.entries.push(Entry {
            request: Request {
                id: id.clone(),
                instance: ask.instance.clone(),
                sandbox: ask.sandbox.clone(),
                key: ask.key.clone(),
                kind: ask.kind.clone(),
                method: ask.method.clone(),
                route: ask.route.clone(),
                opened_at: now,
                opened_unix: crate::state::Instance::now(),
                held_until: deadline,
                waiting: 1,
                login: ask.login.clone(),
            },
            answer: None,
            name: None,
        });
        if ask.login.is_none() {
            let saved = wall.saved(&g.entries[g.entries.len() - 1].request);
            self.save(wall, |o| o.put_request(saved));
        }
        drop(g);
        self.changed();
        Ok(Ticket { id, deadline, opened: true })
    }

    pub fn wait(&self, ticket: Ticket) -> Option<Answer> {
        self.wait_named(ticket).map(|(a, _)| a)
    }

    pub fn wait_login(&self, ticket: Ticket) -> Option<LoginAnswer> {
        self.wait_named(ticket).map(|(a, name)| match a {
            Answer::Once => LoginAnswer::Once { name },
            _ => LoginAnswer::Deny,
        })
    }

    fn wait_named(&self, ticket: Ticket) -> Option<(Answer, Option<String>)> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let answer = loop {
            let e = g.entries.iter().find(|e| e.request.id == ticket.id)?;
            if let Some(a) = e.answer {
                break Some((a, e.name.clone()));
            }
            let now = (self.clock)();
            if now >= ticket.deadline || g.draining {
                break None;
            }
            g = self.answered.wait_timeout(g, ticket.deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        };
        if let Some(i) = g.entries.iter().position(|e| e.request.id == ticket.id) {
            let e = &mut g.entries[i];
            e.request.waiting -= 1;
            if (e.answer.is_some() || e.request.login.is_some()) && e.request.waiting == 0 {
                g.entries.remove(i);
            }
        }
        drop(g);
        self.changed();
        answer
    }

    #[cfg(test)]
    pub fn answer(&self, id: &str, answer: Answer) -> Result<Option<Request>> {
        self.decide(id, answer, None)
    }

    pub fn decide(&self, id: &str, answer: Answer, name: Option<&str>) -> Result<Option<Request>> {
        let now = (self.clock)();
        let (mut g, dropped) = self.lock(now);
        let Some(i) = g.entries.iter().position(|e| e.request.id == id && e.answer.is_none()) else {
            drop(g);
            self.changed_if(dropped);
            return Ok(None);
        };
        let request = g.entries[i].request.clone();
        let unused = || match name {
            Some(name) => self.name_unused(&g.entries, id, name),
            None => Ok(()),
        };
        if let Err(e) = answerable(&request, answer, name).and_then(|()| unused()) {
            drop(g);
            self.changed_if(dropped);
            return Err(e.into());
        }
        if let Err(e) = remember(&self.data, &request, answer) {
            drop(g);
            self.changed_if(dropped);
            return Err(e);
        }
        g.decided.push(Decided {
            id: request.id.clone(),
            instance_id: request.key.instance_id.clone(),
            answer,
            until: now + LATE_GRANT,
        });
        self.answered.notify_all();
        let wall = Wall::at(now);
        let mut grant = None;
        if request.waiting > 0 {
            g.entries[i].answer = Some(answer);
            g.entries[i].name = name.map(str::to_string);
        } else {
            g.entries.remove(i);
            if answer == Answer::Once && request.login.is_none() {
                let until = now + LATE_GRANT;
                grant = Some(LateGrant { id: request.id.clone(), key: request.key.clone(), until_ms: wall.ms(until) });
                g.late.push(Late { id: request.id.clone(), key: request.key.clone(), until });
            }
        }
        if request.login.is_none() {
            self.save(wall, |o| {
                o.remove_request(id);
                if let Some(grant) = grant {
                    o.put_grant(grant);
                }
            });
        }
        drop(g);
        self.changed();
        Ok(Some(request))
    }

    #[cfg_attr(not(any(test, target_os = "linux")), expect(dead_code, reason = "only the Linux notifier's popups carry buttons"))]
    pub fn answer_from_popup(&self, id: &str, action: &str) {
        let answer = match action {
            POPUP_APPROVE => Answer::Once,
            POPUP_DENY => Answer::DenyOnce,
            _ => return,
        };
        let marker = answer.marker();
        match self.decide(id, answer, None) {
            Ok(Some(_)) => self.log(&format!("broker: request {id} answered `{marker}` from its popup")),
            Ok(None) => self.log(&format!("broker: request {id}: `{marker}` from its popup, but it is no longer pending")),
            Err(e) => self.log(&format!("broker: request {id}: `{marker}` from its popup failed: {e:#}")),
        }
    }

    fn name_unused(&self, entries: &[Entry], id: &str, name: &str) -> Result<(), BadAnswer> {
        let path = home::path(&self.data);
        let home = home::load(&path).map_err(|e| BadAnswer(format!("request {id}: cannot check the name `{name}`: {e:#}")))?;
        if home.contains_key(name) {
            return Err(BadAnswer(format!("request {id}: credential `{name}` exists: pick a new name")));
        }
        match entries.iter().find(|e| e.request.id != id && e.login_for(name)) {
            Some(e) => Err(BadAnswer(format!("request {id}: login request {} is for credential `{name}`: pick another name", e.request.id))),
            None => Ok(()),
        }
    }

    pub fn wait_answer(&self, id: &str, instance_id: &str, deadline: Instant) -> Outcome {
        let (mut g, dropped) = self.lock((self.clock)());
        let outcome = loop {
            if let Some(d) = g.decided.iter().find(|d| d.id == id && d.instance_id == instance_id) {
                break Outcome::Answered(d.answer);
            }
            let now = (self.clock)();
            let found = g.entries.iter().find(|e| e.request.id == id && e.request.key.instance_id == instance_id);
            match found.filter(|e| e.live(now)) {
                None => break Outcome::Unknown,
                Some(Entry { answer: Some(a), .. }) => break Outcome::Answered(*a),
                Some(_) if now >= deadline || g.draining => break Outcome::Pending,
                Some(_) => {}
            }
            g = self.answered.wait_timeout(g, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        };
        drop(g);
        self.changed_if(dropped);
        outcome
    }

    pub fn now(&self) -> Instant {
        (self.clock)()
    }

    pub fn granted(&self, key: &AskKey) -> bool {
        let now = (self.clock)();
        let (mut g, dropped) = self.lock(now);
        let late = g.late.iter().position(|l| l.key == *key).map(|i| g.late.remove(i));
        let taken = late.is_some_and(|late| {
            self.save(Wall::at(now), |o| {
                let held = o.grants.iter().any(|g| g.id == late.id);
                o.remove_grant(&late.id);
                held
            }) == Some(true)
        });
        drop(g);
        self.changed_if(dropped);
        taken
    }

    pub fn pending(&self) -> Vec<Request> {
        let (g, dropped) = self.lock((self.clock)());
        let listed = g.entries.iter().filter(|e| e.answer.is_none()).map(|e| e.request.clone()).collect();
        drop(g);
        self.changed_if(dropped);
        listed
    }

    pub fn listing(&self) -> Option<Listing> {
        let (g, dropped) = self.lock((self.clock)());
        let listing = (!g.draining).then(|| Listing {
            pending: g.entries.iter().filter(|e| e.answer.is_none()).map(|e| e.request.clone()).collect(),
            decided: g.decided.iter().map(|d| (d.id.clone(), d.answer)).collect(),
        });
        drop(g);
        self.changed_if(dropped);
        listing
    }
}

pub struct Grants<'a> {
    registry: &'a Registry,
    held: RefCell<Vec<AskKey>>,
}

impl<'a> Grants<'a> {
    pub fn new(registry: &'a Registry) -> Grants<'a> {
        Grants { registry, held: RefCell::default() }
    }

    pub fn allow(&self, key: AskKey) {
        self.held.borrow_mut().push(key);
    }

    pub fn granted(&self, key: &AskKey) -> bool {
        if self.held.borrow().contains(key) {
            return true;
        }
        let late = self.registry.granted(key);
        if late {
            self.allow(key.clone());
        }
        late
    }
}

fn answerable(request: &Request, answer: Answer, name: Option<&str>) -> Result<(), BadAnswer> {
    let id = &request.id;
    let bad = |why: String| Err(BadAnswer(why));
    match &request.login {
        Some(_) if matches!(answer, Answer::Instance | Answer::Always) => {
            return bad(format!(
                "request {id} is a login request (a sandbox's login brought back tokens for credential `{}`): \
                 confirm it once or deny it, never for this instance or always",
                request.key.credential
            ));
        }
        None if answer == Answer::Always && request.key.presence.is_some() => {
            return bad(format!(
                "request {id} is a presence request (a call the claim has a person approve on each target): \
                 answer it once or for this instance, never always"
            ));
        }
        _ => {}
    }
    let Some(name) = name else { return Ok(()) };
    match &request.login {
        None => bad(format!("request {id} isn't a login request: a name picks a new credential's name")),
        Some(login) if login.adds() => {
            let credential = crate::credentials::SecretKey::parse(&request.key.credential).map_or_else(|_| request.key.credential.clone(), |k| k.name);
            let profile = login.profile.as_deref().unwrap_or_default();
            bad(format!("request {id} adds profile `{profile}`'s secret to credential `{credential}`: it takes no name"))
        }
        Some(login) if !login.new => {
            bad(format!("request {id} replaces the token of credential `{}`: it takes no name", request.key.credential))
        }
        Some(_) if answer != Answer::Once => bad(format!("request {id}: a name goes with confirming it once")),
        Some(_) => crate::credentials::check_name(name).map_err(|e| BadAnswer(format!("request {id}: {e:#}"))),
    }
}

fn remember(data: &Path, request: &Request, answer: Answer) -> Result<()> {
    if request.login.is_some() {
        return Ok(());
    }
    let key = &request.key;
    let kind = match answer {
        Answer::Once | Answer::DenyOnce => return Ok(()),
        Answer::Always => {
            return home::update(&home::path(data), |h| {
                let (name, profile) = match crate::credentials::SecretKey::parse(&key.credential) {
                    Ok(k) => (k.name, k.profile),
                    Err(_) => (key.credential.clone(), None),
                };
                let entry = h.get_mut(&name).with_context(|| format!("credential `{name}` is gone"))?;
                entry.rules.push(Rule {
                    scope: key.scope.clone(),
                    repo: key.repo.clone(),
                    sandbox: Some(request.sandbox.clone()),
                    profile,
                    id: Some(request.id.clone()),
                });
                Ok(())
            });
        }
        Answer::Instance => Kind::Instance,
        Answer::Deny => Kind::Deny,
    };
    let kept = Remembered {
        id: request.id.clone(),
        instance_id: key.instance_id.clone(),
        instance: request.instance.clone(),
        credential: key.credential.clone(),
        scope: key.scope.clone(),
        repo: key.repo.clone(),
        presence: key.presence.clone(),
        answer: kind,
        at: crate::inbox::rfc3339(crate::state::Instance::now()),
    };
    answers::update(&answers::path(data), |a| answers::record(a, kept))
}

pub const POPUP_ANSWER: &str = "Answer it in devsandbox's Inbox";

const POPUP_APPROVE: &str = "once";

const POPUP_DENY: &str = "deny";

pub const POPUP_OPEN: &str = "default";

pub fn popup_actions(approve: bool, open_inbox: bool) -> Vec<(String, String)> {
    let approve = approve.then_some((POPUP_APPROVE, "Approve once"));
    let open = open_inbox.then_some((POPUP_OPEN, "Open Inbox"));
    approve.into_iter().chain([(POPUP_DENY, "Deny")]).chain(open).map(|(key, label)| (key.to_string(), label.to_string())).collect()
}

pub fn denied(id: &str) -> Refusal {
    Refusal { request: Some(id.to_string()), ..Refusal::new(403, "denied", format!("denied for this instance (request {id})")) }
        .todo(format!("devsandbox access revoke {id}"))
}

pub fn denied_once(id: &str) -> Refusal {
    let reason = format!("denied from its popup, for this request only (request {id}): a retry asks again");
    Refusal { request: Some(id.to_string()), ..Refusal::new(403, "denied", reason) }
}

pub fn pending(id: &str, reason: String) -> Refusal {
    Refusal { request: Some(id.to_string()), ..Refusal::new(403, "pending", reason) }
        .todo(format!("devsbd access wait {id}, then retry; on the host: devsandbox access approve {id}"))
}

pub fn released(id: &str, reason: String) -> Refusal {
    Refusal { retry_after_secs: Some(DRAIN_RETRY_AFTER_SECS), ..pending(id, reason) }
}

pub fn restarting() -> Refusal {
    Refusal {
        retry_after_secs: Some(DRAIN_RETRY_AFTER_SECS),
        ..Refusal::new(403, "pending", "devsandbox's daemon is restarting: retry this call")
    }
}

pub fn serve_wait(asks: Option<&Registry>, instance_id: &str, req: &control::Request, out: &mut dyn Write, ping: Duration) {
    let resp = match wait_params(req) {
        Err(why) => Response::new(Status::Usage, why),
        Ok((id, timeout)) => {
            let outcome = match asks {
                None => Outcome::Unknown,
                Some(asks) => {
                    let deadline = asks.now() + timeout;
                    loop {
                        let step = deadline.min(asks.now() + ping);
                        match asks.wait_answer(id, instance_id, step) {
                            Outcome::Pending if step < deadline && !asks.draining() => {
                                let line = format!("{}\n", control::FOLLOW_PING_LINE);
                                if out.write_all(line.as_bytes()).and_then(|()| out.flush()).is_err() {
                                    return;
                                }
                            }
                            outcome => break outcome,
                        }
                    }
                }
            };
            let body = match outcome {
                Outcome::Answered(Answer::DenyOnce) => Answer::Deny.marker(),
                Outcome::Answered(a) => a.marker(),
                Outcome::Pending => control::ACCESS_PENDING,
                Outcome::Unknown => control::ACCESS_UNKNOWN,
            };
            Response::new(Status::Ok, body)
        }
    };
    let _ = out.write_all(control::encode_response(&resp).as_bytes());
}

pub fn wait_params(req: &control::Request) -> Result<(&str, Duration), String> {
    let Some(id) = req.id.as_deref() else { return Err("`access-wait` needs `id`".into()) };
    if !control::valid_request_id(id) {
        return Err(format!("bad request id `{id}`"));
    }
    let bare = control::Request { id: req.id.clone(), timeout: req.timeout, ..control::Request::new(Op::AccessWait) };
    if *req != bare {
        return Err("`access-wait` takes only `id` and `timeout`".into());
    }
    let secs = req.timeout.unwrap_or(control::MAX_WAIT).min(control::MAX_WAIT);
    Ok((id, Duration::from_secs(secs)))
}

pub fn is_request_id(s: &str) -> bool {
    control::valid_request_id(s)
}

#[cfg(test)]
mod tests;
