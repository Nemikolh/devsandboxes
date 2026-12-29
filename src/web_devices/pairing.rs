//! The pending pairing requests, in memory only
//! (docs/architecture/web/devices.md, *Pairing requests*): a daemon restart
//! drops them and the page opens a new one. Approving takes the 6-digit
//! code typed where the device's owner sits, and the minted token goes only
//! to a [`Pairings::wait`] holding the request's secret, which only the
//! requesting browser has, so guessing a code gets nothing; a wrong secret
//! and an unknown id answer alike. Opening is reachable by anyone on the
//! network, so it is bounded ([`TTL`], [`MAX_PENDING`],
//! [`MAX_PENDING_PER_ADDRESS`], [`OPEN_EVERY`]).
//!
//! `decide` holds the registry's lock across the device's mint, so one
//! request can't mint twice. The [`Pairings::on_change`] hook runs with the
//! registry's lock released but under the hook's own read lock: it must not
//! call `on_change`. `Debug` never prints a request secret or a token.
//! [`Pairings::drain`] (the daemon exiting) answers every waiter `Pending`
//! and refuses every open: no wait holds the exit. [`Pairings::listing`]
//! gives the pending requests and, for [`KEEP_ENDED`], how each ended one
//! ended, even once its waiter took the outcome.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use super::devices::{Device, Devices, InvalidName, device_name};

pub const TTL: Duration = Duration::from_secs(5 * 60);
pub const MAX_PENDING: usize = 5;
pub const MAX_PENDING_PER_ADDRESS: usize = 2;
pub const OPEN_EVERY: Duration = Duration::from_secs(10);
pub const KEEP_ENDED: Duration = Duration::from_secs(60);

#[derive(Clone, PartialEq, Eq)]
pub struct Opened {
    pub id: String,
    pub code: String,
    pub secret: String,
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened").field("id", &self.id).field("code", &self.code).field("secret", &"…").finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Name(InvalidName),
    TooMany { retry_after: Duration },
    TooManyFromAddress { retry_after: Duration },
    TooSoon { retry_after: Duration },
    Draining,
    Random(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingView {
    pub id: String,
    pub name: String,
    pub address: String,
    pub age_secs: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    Approved,
    Denied,
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub pending: Vec<PendingView>,
    pub ended: Vec<(String, Ended)>,
    pub next_expiry: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Approve { code: String },
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecideOutcome {
    Approved(Device),
    Denied,
}

#[derive(Debug)]
pub enum DecideError {
    NotFound,
    WrongCode,
    Store(anyhow::Error),
}

#[derive(Clone, PartialEq, Eq)]
pub enum WaitOutcome {
    Approved { token: String, device_id: String },
    Denied,
    Expired,
    Pending,
    Unknown,
}

impl std::fmt::Debug for WaitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WaitOutcome::Approved { device_id, .. } => approved(f, device_id),
            WaitOutcome::Denied => f.write_str("Denied"),
            WaitOutcome::Expired => f.write_str("Expired"),
            WaitOutcome::Pending => f.write_str("Pending"),
            WaitOutcome::Unknown => f.write_str("Unknown"),
        }
    }
}

fn approved(f: &mut std::fmt::Formatter<'_>, device_id: &str) -> std::fmt::Result {
    f.debug_struct("Approved").field("token", &"…").field("device_id", &device_id).finish()
}

#[derive(Clone, PartialEq, Eq)]
enum State {
    Pending,
    Approved { token: String, device_id: String },
    Denied,
    Expired,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            State::Pending => f.write_str("Pending"),
            State::Approved { device_id, .. } => approved(f, device_id),
            State::Denied => f.write_str("Denied"),
            State::Expired => f.write_str("Expired"),
        }
    }
}

struct Request {
    id: String,
    name: String,
    address: String,
    code: String,
    secret: String,
    opened: Instant,
    until: Instant,
    state: State,
}

impl Request {
    fn view(&self, now: Instant) -> PendingView {
        PendingView {
            id: self.id.clone(),
            name: self.name.clone(),
            address: self.address.clone(),
            age_secs: now.saturating_duration_since(self.opened).as_secs(),
        }
    }
}

#[derive(Default)]
struct Inner {
    requests: Vec<Request>,
    ended: Vec<(String, Ended, Instant)>,
    last_open: Vec<(String, Instant)>,
    draining: bool,
}

type Hook = Box<dyn Fn() + Send + Sync>;
type CodeSource = Box<dyn Fn() -> Result<String, String> + Send + Sync>;

pub struct Pairings {
    inner: Mutex<Inner>,
    ended: Condvar,
    clock: Box<dyn Fn() -> Instant + Send + Sync>,
    codes: CodeSource,
    on_change: RwLock<Hook>,
    devices: Arc<Devices>,
}

fn fresh_code() -> Result<String, String> {
    const LIMIT: u32 = u32::MAX - u32::MAX % 1_000_000;
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).map_err(|e| format!("cannot read the OS random source: {e}"))?;
        let n = u32::from_le_bytes(bytes);
        if n < LIMIT {
            return Ok(format!("{:06}", n % 1_000_000));
        }
    }
}

fn first_end(requests: &[&Request], now: Instant) -> Duration {
    requests.iter().map(|r| r.until.saturating_duration_since(now)).min().unwrap_or_default()
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Pairings {
    pub fn new(devices: Arc<Devices>) -> Pairings {
        Pairings::with_clock(devices, Box::new(Instant::now))
    }

    pub fn with_clock(devices: Arc<Devices>, clock: Box<dyn Fn() -> Instant + Send + Sync>) -> Pairings {
        Pairings {
            inner: Mutex::default(),
            ended: Condvar::new(),
            clock,
            codes: Box::new(fresh_code),
            on_change: RwLock::new(Box::new(|| {})),
            devices,
        }
    }

    #[cfg(test)]
    fn with_codes(mut self, codes: CodeSource) -> Pairings {
        self.codes = codes;
        self
    }

    pub fn drain(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).draining = true;
        self.ended.notify_all();
    }

    pub fn on_change(&self, hook: Hook) {
        *self.on_change.write().unwrap_or_else(|e| e.into_inner()) = hook;
    }

    fn changed(&self) {
        (self.on_change.read().unwrap_or_else(|e| e.into_inner()))();
    }

    fn lock(&self, now: Instant) -> (MutexGuard<'_, Inner>, bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut expired = false;
        let inner = &mut *g;
        for r in inner.requests.iter_mut().filter(|r| r.state == State::Pending && now >= r.until) {
            r.state = State::Expired;
            r.until = now + KEEP_ENDED;
            inner.ended.push((r.id.clone(), Ended::Expired, r.until));
            expired = true;
        }
        g.requests.retain(|r| now < r.until);
        g.ended.retain(|(_, _, until)| now < *until);
        g.last_open.retain(|(_, at)| now < *at + OPEN_EVERY);
        if expired {
            self.ended.notify_all();
        }
        (g, expired)
    }

    fn changed_if(&self, changed: bool) {
        if changed {
            self.changed();
        }
    }

    pub fn open(&self, name: &str, address: &str) -> Result<Opened, Refused> {
        let name = device_name(name).map_err(Refused::Name)?;
        let now = (self.clock)();
        let (mut g, expired) = self.lock(now);
        let fresh = match Self::limit(&g, address, now) {
            Some(refused) => Err(refused),
            None => self.fresh(&g).map_err(Refused::Random),
        };
        let (id, code, secret) = match fresh {
            Ok(fresh) => fresh,
            Err(refused) => {
                drop(g);
                self.changed_if(expired);
                return Err(refused);
            }
        };
        g.last_open.push((address.to_string(), now));
        g.requests.push(Request {
            id: id.clone(),
            name,
            address: address.to_string(),
            code: code.clone(),
            secret: secret.clone(),
            opened: now,
            until: now + TTL,
            state: State::Pending,
        });
        drop(g);
        self.changed();
        Ok(Opened { id, code, secret })
    }

    fn limit(g: &Inner, address: &str, now: Instant) -> Option<Refused> {
        if g.draining {
            return Some(Refused::Draining);
        }
        if let Some((_, at)) = g.last_open.iter().find(|(a, _)| a == address) {
            return Some(Refused::TooSoon { retry_after: (*at + OPEN_EVERY).saturating_duration_since(now) });
        }
        let pending: Vec<&Request> = g.requests.iter().filter(|r| r.state == State::Pending).collect();
        let from: Vec<&Request> = pending.iter().copied().filter(|r| r.address == address).collect();
        if from.len() >= MAX_PENDING_PER_ADDRESS {
            return Some(Refused::TooManyFromAddress { retry_after: first_end(&from, now) });
        }
        if pending.len() >= MAX_PENDING {
            return Some(Refused::TooMany { retry_after: first_end(&pending, now) });
        }
        None
    }

    fn fresh(&self, g: &Inner) -> Result<(String, String, String), String> {
        let id = crate::broker::fresh_id("P-")?;
        let code = loop {
            let code = (self.codes)()?;
            if !g.requests.iter().any(|r| r.state == State::Pending && r.code == code) {
                break code;
            }
        };
        let secret = super::random_hex32().map_err(|e| format!("{e:#}"))?;
        Ok((id, code, secret))
    }

    pub fn pending(&self) -> Vec<PendingView> {
        let now = (self.clock)();
        let (g, expired) = self.lock(now);
        let views = g.requests.iter().filter(|r| r.state == State::Pending).map(|r| r.view(now)).collect();
        drop(g);
        self.changed_if(expired);
        views
    }

    pub fn listing(&self) -> Option<Listing> {
        let now = (self.clock)();
        let (g, expired) = self.lock(now);
        let listing = (!g.draining).then(|| {
            let pending: Vec<&Request> = g.requests.iter().filter(|r| r.state == State::Pending).collect();
            Listing {
                pending: pending.iter().map(|r| r.view(now)).collect(),
                ended: g.ended.iter().map(|(id, ended, _)| (id.clone(), *ended)).collect(),
                next_expiry: (!pending.is_empty()).then(|| first_end(&pending, now)),
            }
        });
        drop(g);
        self.changed_if(expired);
        listing
    }

    pub fn lookup_by_code(&self, code: &str) -> Option<String> {
        let (g, expired) = self.lock((self.clock)());
        let id = g.requests.iter().find(|r| r.state == State::Pending && r.code == code).map(|r| r.id.clone());
        drop(g);
        self.changed_if(expired);
        id
    }

    pub fn decide(&self, id: &str, decision: Decision) -> Result<DecideOutcome, DecideError> {
        let now = (self.clock)();
        let (mut g, expired) = self.lock(now);
        let decided = Self::decide_locked(&mut g, &self.devices, id, decision, now);
        let ended = decided.is_ok();
        drop(g);
        if ended {
            self.ended.notify_all();
        }
        self.changed_if(expired || ended);
        decided
    }

    fn decide_locked(g: &mut Inner, devices: &Devices, id: &str, decision: Decision, now: Instant) -> Result<DecideOutcome, DecideError> {
        if g.draining {
            return Err(DecideError::NotFound);
        }
        let request = g.requests.iter_mut().find(|r| r.id == id && r.state == State::Pending).ok_or(DecideError::NotFound)?;
        let (state, outcome, ended) = match decision {
            Decision::Deny => (State::Denied, DecideOutcome::Denied, Ended::Denied),
            Decision::Approve { code } if !same(&code, &request.code) => return Err(DecideError::WrongCode),
            Decision::Approve { .. } => {
                let (device, token) = devices.mint(&request.name, super::unix_now()).map_err(DecideError::Store)?;
                (State::Approved { token, device_id: device.id.clone() }, DecideOutcome::Approved(device), Ended::Approved)
            }
        };
        request.state = state;
        request.until = now + KEEP_ENDED;
        g.ended.push((id.to_string(), ended, now + KEEP_ENDED));
        Ok(outcome)
    }

    pub fn wait(&self, id: &str, secret: &str, timeout: Duration) -> WaitOutcome {
        let deadline = Instant::now() + timeout;
        let mut announce = false;
        let outcome = loop {
            let now = (self.clock)();
            let (mut g, expired) = self.lock(now);
            announce |= expired;
            let Some(at) = g.requests.iter().position(|r| r.id == id && same(&r.secret, secret)) else {
                break WaitOutcome::Unknown;
            };
            let outcome = match &g.requests[at].state {
                State::Pending => None,
                State::Approved { token, device_id } => {
                    Some(WaitOutcome::Approved { token: token.clone(), device_id: device_id.clone() })
                }
                State::Denied => Some(WaitOutcome::Denied),
                State::Expired => Some(WaitOutcome::Expired),
            };
            if let Some(outcome) = outcome {
                g.requests.remove(at);
                break outcome;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || g.draining {
                break WaitOutcome::Pending;
            }
            let until = g.requests[at].until.saturating_duration_since(now);
            drop(self.ended.wait_timeout(g, left.min(until)).unwrap_or_else(|e| e.into_inner()));
        };
        self.changed_if(announce);
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Rig {
        dir: std::path::PathBuf,
        devices: Arc<Devices>,
        pairings: Arc<Pairings>,
        offset_ms: Arc<AtomicU64>,
        changes: Arc<AtomicU64>,
    }

    impl Rig {
        fn new(name: &str) -> Rig {
            Rig::build(name, None)
        }

        fn build(name: &str, codes: Option<CodeSource>) -> Rig {
            let dir = std::env::temp_dir().join(format!("dsv-web-pairing-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let devices = Arc::new(Devices::new(&dir));
            let offset_ms = Arc::new(AtomicU64::new(0));
            let base = Instant::now();
            let offset = offset_ms.clone();
            let clock = Box::new(move || base + Duration::from_millis(offset.load(Ordering::SeqCst)));
            let mut pairings = Pairings::with_clock(devices.clone(), clock);
            if let Some(codes) = codes {
                pairings = pairings.with_codes(codes);
            }
            let pairings = Arc::new(pairings);
            let changes = Arc::new(AtomicU64::new(0));
            let counter = changes.clone();
            pairings.on_change(Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            }));
            Rig { dir, devices, pairings, offset_ms, changes }
        }

        fn advance(&self, by: Duration) {
            self.offset_ms.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }

        fn changes(&self) -> u64 {
            self.changes.load(Ordering::SeqCst)
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn approve(code: &str) -> Decision {
        Decision::Approve { code: code.to_string() }
    }

    fn within_5s(f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("deadlocked");
    }

    #[test]
    fn debug_never_prints_the_secret_or_the_token() {
        let rig = Rig::new("debug");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let shown = format!("{opened:?}");
        assert!(shown.contains(&opened.id) && !shown.contains(&opened.secret), "{shown}");
        rig.pairings.decide(&opened.id, approve(&opened.code)).unwrap();
        let outcome = rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO);
        let WaitOutcome::Approved { token, device_id } = &outcome else {
            panic!("not approved: {outcome:?}");
        };
        let shown = format!("{outcome:?}");
        assert!(shown.contains(device_id.as_str()) && !shown.contains(token.as_str()), "{shown}");
        let state = State::Approved { token: token.clone(), device_id: device_id.clone() };
        assert!(!format!("{state:?}").contains(token.as_str()));
    }

    #[test]
    fn open_gives_an_id_a_six_digit_code_and_a_secret() {
        let rig = Rig::new("open");
        let opened = rig.pairings.open(" iPhone · Safari ", "192.168.1.23").unwrap();
        assert!(opened.id.starts_with("P-") && opened.id.len() == 14, "{}", opened.id);
        assert!(opened.code.len() == 6 && opened.code.chars().all(|c| c.is_ascii_digit()), "{}", opened.code);
        assert!(opened.secret.len() == 64 && opened.secret.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(rig.changes(), 1);
        rig.advance(Duration::from_secs(7));
        assert_eq!(
            rig.pairings.pending(),
            [PendingView { id: opened.id.clone(), name: "iPhone · Safari".into(), address: "192.168.1.23".into(), age_secs: 7 }]
        );
        assert_eq!(rig.pairings.lookup_by_code(&opened.code), Some(opened.id));
        assert_eq!(rig.pairings.open("\n", "10.0.0.9"), Err(Refused::Name(InvalidName::Empty)));
    }

    #[test]
    fn codes_are_six_digits() {
        for _ in 0..1000 {
            let code = fresh_code().unwrap();
            assert!(code.len() == 6 && code.chars().all(|c| c.is_ascii_digit()), "{code}");
        }
    }

    #[test]
    fn a_code_already_pending_is_drawn_again() {
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(["111111", "111111", "222222"].map(String::from))));
        let source = queue.clone();
        let codes: CodeSource = Box::new(move || Ok(source.lock().unwrap().pop_front().expect("more codes than rigged")));
        let rig = Rig::build("codes-retry", Some(codes));
        assert_eq!(rig.pairings.open("d", "10.0.0.1").unwrap().code, "111111");
        assert_eq!(rig.pairings.open("d", "10.0.0.2").unwrap().code, "222222");
        assert!(queue.lock().unwrap().is_empty());
    }

    #[test]
    fn the_change_hook_runs_with_the_registry_unlocked() {
        let rig = Rig::new("hook");
        let weak = Arc::downgrade(&rig.pairings);
        let (tx, rx) = std::sync::mpsc::channel();
        rig.pairings.on_change(Box::new(move || {
            if let Some(pairings) = weak.upgrade() {
                let _ = tx.send(pairings.pending().len());
            }
        }));
        let pairings = rig.pairings.clone();
        within_5s(move || {
            let opened = pairings.open("d", "10.0.0.1").unwrap();
            pairings.decide(&opened.id, Decision::Deny).unwrap();
            pairings.open("d", "10.0.0.2").unwrap();
        });
        rig.advance(TTL);
        let pairings = rig.pairings.clone();
        within_5s(move || {
            pairings.pending();
        });
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 0, 1, 0]);
    }

    #[test]
    fn an_expiry_noticed_elsewhere_wakes_the_waiter() {
        let rig = Rig::new("expiry-wakes");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let waiter = {
            let pairings = rig.pairings.clone();
            let (id, secret) = (opened.id.clone(), opened.secret.clone());
            std::thread::spawn(move || {
                let started = Instant::now();
                (pairings.wait(&id, &secret, Duration::from_secs(10)), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        rig.advance(TTL);
        let pairings = rig.pairings.clone();
        std::thread::spawn(move || pairings.pending()).join().unwrap();
        let (outcome, took) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Expired);
        assert!(took < Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn one_open_per_address_every_ten_seconds_even_after_it_ends() {
        let rig = Rig::new("rate");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.advance(Duration::from_secs(3));
        assert_eq!(rig.pairings.open("d", "10.0.0.1"), Err(Refused::TooSoon { retry_after: Duration::from_secs(7) }));
        rig.pairings.decide(&opened.id, Decision::Deny).unwrap();
        assert!(matches!(rig.pairings.open("d", "10.0.0.1"), Err(Refused::TooSoon { .. })));
        assert!(rig.pairings.open("d", "10.0.0.2").is_ok(), "another address isn't held");
        rig.advance(Duration::from_secs(7));
        assert!(rig.pairings.open("d", "10.0.0.1").is_ok());
    }

    #[test]
    fn at_most_two_pending_per_address() {
        let rig = Rig::new("per-address");
        rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.advance(OPEN_EVERY);
        rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.advance(OPEN_EVERY);
        assert_eq!(
            rig.pairings.open("d", "10.0.0.1"),
            Err(Refused::TooManyFromAddress { retry_after: TTL - 2 * OPEN_EVERY })
        );
        assert!(rig.pairings.open("d", "10.0.0.2").is_ok());
    }

    #[test]
    fn at_most_five_pending_in_total() {
        let rig = Rig::new("total");
        for i in 0..MAX_PENDING {
            rig.pairings.open("d", &format!("10.0.0.{i}")).unwrap();
        }
        rig.advance(Duration::from_secs(60));
        assert_eq!(rig.pairings.open("d", "10.0.0.9"), Err(Refused::TooMany { retry_after: TTL - Duration::from_secs(60) }));
    }

    #[test]
    fn a_request_expires_after_the_ttl() {
        let rig = Rig::new("ttl");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.advance(TTL - Duration::from_millis(1));
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Pending);
        assert_eq!(rig.pairings.pending().len(), 1);
        let before = rig.changes();
        rig.advance(Duration::from_millis(1));
        assert_eq!(rig.pairings.pending(), []);
        assert_eq!(rig.changes(), before + 1, "the expiry is a change");
        assert_eq!(rig.pairings.lookup_by_code(&opened.code), None);
        assert!(matches!(rig.pairings.decide(&opened.id, approve(&opened.code)), Err(DecideError::NotFound)));
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Expired);
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Unknown);
        for i in 0..MAX_PENDING {
            rig.pairings.open("d", &format!("10.0.1.{i}")).unwrap();
        }
    }

    #[test]
    fn a_drain_ends_every_wait_pending_and_refuses_opens() {
        let rig = Rig::new("drain");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let waiter = {
            let pairings = rig.pairings.clone();
            let (id, secret) = (opened.id.clone(), opened.secret.clone());
            std::thread::spawn(move || {
                let started = Instant::now();
                (pairings.wait(&id, &secret, Duration::from_secs(10)), started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        rig.pairings.drain();
        let (outcome, took) = waiter.join().unwrap();
        assert_eq!(outcome, WaitOutcome::Pending);
        assert!(took < Duration::from_secs(2), "{took:?}");
        let started = Instant::now();
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::from_secs(10)), WaitOutcome::Pending);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(rig.pairings.open("d", "10.0.0.2"), Err(Refused::Draining));
    }

    #[test]
    fn a_wrong_code_doesnt_consume_the_request() {
        let rig = Rig::new("wrong-code");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let wrong = if opened.code == "000000" { "000001" } else { "000000" };
        assert!(matches!(rig.pairings.decide(&opened.id, approve(wrong)), Err(DecideError::WrongCode)));
        assert_eq!(rig.pairings.pending().len(), 1);
        assert_eq!(rig.devices.list().unwrap(), []);
        assert!(matches!(rig.pairings.decide(&opened.id, approve(&opened.code)), Ok(DecideOutcome::Approved(_))));
    }

    #[test]
    fn approve_mints_a_device_whose_token_goes_once_to_the_secret_holder() {
        let rig = Rig::new("approve");
        let opened = rig.pairings.open("iPhone · Safari", "10.0.0.1").unwrap();
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Pending);
        let waiter = {
            let pairings = rig.pairings.clone();
            let (id, secret) = (opened.id.clone(), opened.secret.clone());
            std::thread::spawn(move || pairings.wait(&id, &secret, Duration::from_secs(30)))
        };
        std::thread::sleep(Duration::from_millis(50));
        let Ok(DecideOutcome::Approved(device)) = rig.pairings.decide(&opened.id, approve(&opened.code)) else {
            panic!("not approved");
        };
        assert_eq!(device.name, "iPhone · Safari");
        assert_eq!(rig.pairings.pending(), []);
        let WaitOutcome::Approved { token, device_id } = waiter.join().unwrap() else {
            panic!("the waiter didn't get the token");
        };
        assert_eq!(device_id, device.id);
        assert_eq!(rig.devices.verify(&token, super::super::unix_now()).unwrap().map(|d| d.id), Some(device.id));
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Unknown);
        assert!(matches!(rig.pairings.decide(&opened.id, Decision::Deny), Err(DecideError::NotFound)));
    }

    #[test]
    fn a_wrong_secret_or_id_is_unknown() {
        let rig = Rig::new("secret");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let started = Instant::now();
        assert_eq!(rig.pairings.wait(&opened.id, &"0".repeat(64), Duration::from_secs(5)), WaitOutcome::Unknown);
        assert!(started.elapsed() < Duration::from_secs(1), "a wrong secret doesn't block");
        rig.pairings.decide(&opened.id, approve(&opened.code)).unwrap();
        assert_eq!(rig.pairings.wait(&opened.id, &"0".repeat(64), Duration::ZERO), WaitOutcome::Unknown);
        assert_eq!(rig.pairings.wait(&opened.id, "", Duration::ZERO), WaitOutcome::Unknown);
        assert_eq!(rig.pairings.wait("P-ZZZZZZZZZZZZ", &opened.secret, Duration::ZERO), WaitOutcome::Unknown);
        assert!(matches!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Approved { .. }));
    }

    #[test]
    fn deny_ends_the_wait_with_denied() {
        let rig = Rig::new("deny");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        let before = rig.changes();
        assert!(matches!(rig.pairings.decide(&opened.id, Decision::Deny), Ok(DecideOutcome::Denied)));
        assert_eq!(rig.changes(), before + 1);
        assert_eq!(rig.pairings.pending(), []);
        assert_eq!(rig.devices.list().unwrap(), []);
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Denied);
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Unknown);
    }

    #[test]
    fn an_unanswered_outcome_is_dropped_after_keep_ended() {
        let rig = Rig::new("keep-ended");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.pairings.decide(&opened.id, Decision::Deny).unwrap();
        rig.advance(KEEP_ENDED);
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Unknown);
    }

    #[test]
    fn the_listing_keeps_how_each_request_ended_even_once_its_waiter_took_it() {
        let rig = Rig::new("listing");
        let approved = rig.pairings.open("a", "10.0.0.1").unwrap();
        let denied = rig.pairings.open("b", "10.0.0.2").unwrap();
        rig.advance(Duration::from_secs(60));
        let expiring = rig.pairings.open("c", "10.0.0.3").unwrap();
        let listing = rig.pairings.listing().unwrap();
        assert_eq!(listing.pending.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), [&approved.id, &denied.id, &expiring.id]);
        assert_eq!((listing.ended, listing.next_expiry), (vec![], Some(TTL - Duration::from_secs(60))));

        rig.pairings.decide(&approved.id, approve(&approved.code)).unwrap();
        rig.pairings.decide(&denied.id, Decision::Deny).unwrap();
        assert!(matches!(rig.pairings.wait(&approved.id, &approved.secret, Duration::ZERO), WaitOutcome::Approved { .. }));
        let listing = rig.pairings.listing().unwrap();
        assert_eq!(listing.pending.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(), [&expiring.id]);
        assert_eq!(listing.ended, [(approved.id.clone(), Ended::Approved), (denied.id.clone(), Ended::Denied)], "the waiter took its outcome, the listing keeps it");
        assert_eq!(listing.next_expiry, Some(TTL));

        rig.advance(TTL);
        let before = rig.changes();
        let listing = rig.pairings.listing().unwrap();
        assert_eq!(rig.changes(), before + 1, "an expiry it notices is a change");
        assert_eq!((listing.pending, listing.next_expiry), (vec![], None));
        assert_eq!(listing.ended, [(expiring.id.clone(), Ended::Expired)], "the others ended more than KEEP_ENDED ago");
        rig.advance(KEEP_ENDED);
        assert_eq!(rig.pairings.listing().unwrap().ended, []);

        rig.pairings.drain();
        assert_eq!(rig.pairings.listing(), None, "a draining registry lists nothing to mirror");
    }

    #[test]
    fn a_draining_registry_mints_nothing() {
        let rig = Rig::new("drain-decide");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        rig.pairings.drain();
        assert!(matches!(rig.pairings.decide(&opened.id, approve(&opened.code)), Err(DecideError::NotFound)));
        assert!(rig.devices.list().unwrap().is_empty());
    }

    #[test]
    fn decide_on_an_unknown_id_is_not_found() {
        let rig = Rig::new("unknown");
        assert!(matches!(rig.pairings.decide("P-ZZZZZZZZZZZZ", Decision::Deny), Err(DecideError::NotFound)));
        assert_eq!(rig.changes(), 0);
        let pairings = Pairings::new(rig.devices.clone());
        assert!(matches!(pairings.decide("P-ZZZZZZZZZZZZ", Decision::Deny), Err(DecideError::NotFound)));
    }

    #[test]
    fn an_approval_the_store_refuses_leaves_the_request_pending() {
        let rig = Rig::new("store");
        let opened = rig.pairings.open("d", "10.0.0.1").unwrap();
        std::fs::create_dir_all(&rig.dir).unwrap();
        std::fs::write(rig.dir.join("web-devices.json"), "{").unwrap();
        let Err(DecideError::Store(e)) = rig.pairings.decide(&opened.id, approve(&opened.code)) else {
            panic!("the store's error isn't reported");
        };
        assert!(format!("{e:#}").contains("invalid"), "{e:#}");
        assert_eq!(rig.pairings.pending().len(), 1);
        assert_eq!(rig.pairings.wait(&opened.id, &opened.secret, Duration::ZERO), WaitOutcome::Pending);
    }
}
