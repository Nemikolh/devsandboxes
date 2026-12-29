//! Which device a browser's cookie belongs to: `webDevices.verify`, its
//! answer cached per token until the daemon says the devices changed
//! ([`Devices::changed`]). The event streams and terminals open under a
//! token follow it ([`Devices::follow`]), so a revoked device's are closed
//! at once, not at their next request, and so are its terminals on this
//! host when it loses them ([`Known`]). A verify that fails (no daemon) is
//! an error: an unreachable daemon is not an unpaired browser; a failed
//! re-check of an open stream or terminal is tried again every `recheck`,
//! so a revocation the daemon couldn't confirm still closes it.
//!
//! Anyone on the network can send cookies, so only one shaped like a device
//! token reaches the daemon, at most [`MAX_VERIFIES_PER_ADDRESS`] at once
//! per address, and only devices are cached. Concurrent requests with one
//! token share one verify; a verify that fails in any way, a panic
//! included, answers its waiters an error and frees its slot (`Flight`).
//!
//! Re-checks run on one worker thread, a token at a time, so a change
//! never blocks the daemon watcher nor spawns a thread per open token; a
//! change during a pass schedules one more pass, and the tokens a pass
//! couldn't check are tried again after `recheck`, or at the next pass.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

pub const MAX_CACHED: usize = 1000;
pub const MAX_VERIFIES_PER_ADDRESS: usize = 4;
pub const RECHECK: Duration = Duration::from_secs(5);
pub const NODE_NAME_CHARS: usize = 40;

pub type Verify = Arc<dyn Fn(&str) -> Result<Option<Known>, String> + Send + Sync>;
type Follower = Arc<dyn Fn(Option<&Known>) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub id: String,
    pub host_terminals: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verified {
    pub device: Option<Known>,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceError {
    TooManyVerifies,
    Unreachable(String),
}

impl std::fmt::Display for DeviceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceError::TooManyVerifies => f.write_str("too many device checks from this address at once"),
            DeviceError::Unreachable(why) => f.write_str(why),
        }
    }
}

#[derive(Default)]
struct Answer {
    value: Mutex<Option<Result<Option<Known>, String>>>,
    ready: Condvar,
}

impl Answer {
    fn set(&self, value: Result<Option<Known>, String>) {
        *self.value.lock().unwrap_or_else(|e| e.into_inner()) = Some(value);
        self.ready.notify_all();
    }

    fn get(&self) -> Result<Option<Known>, String> {
        let mut value = self.value.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(v) = value.as_ref() {
                return v.clone();
            }
            value = self.ready.wait(value).unwrap_or_else(|e| e.into_inner());
        }
    }
}

struct Entry {
    answer: Arc<Answer>,
    generation: u64,
    used: u64,
}

#[derive(Default)]
struct Inner {
    cache: HashMap<String, Entry>,
    open: HashMap<String, HashMap<u64, Follower>>,
    in_flight: HashMap<String, usize>,
    generation: u64,
    clock: u64,
    pass_running: bool,
    pass_again: bool,
}

struct Shared {
    verify: Verify,
    recheck: Duration,
    inner: Mutex<Inner>,
    wake: Condvar,
}

struct Flight<'a> {
    devices: &'a Devices,
    token: &'a str,
    address: &'a str,
    answer: Arc<Answer>,
    verified: Option<Result<Option<Known>, String>>,
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let verified = self.verified.take().unwrap_or_else(|| Err("the device check failed".into()));
        let kept = matches!(verified, Ok(Some(_)));
        self.answer.set(verified);
        let mut inner = self.devices.lock();
        if !kept && inner.cache.get(self.token).is_some_and(|e| Arc::ptr_eq(&e.answer, &self.answer)) {
            inner.cache.remove(self.token);
        }
        match inner.in_flight.get_mut(self.address) {
            Some(n) if *n > 1 => *n -= 1,
            _ => {
                inner.in_flight.remove(self.address);
            }
        }
    }
}

#[derive(Clone)]
pub struct Devices(Arc<Shared>);

pub struct Tracked {
    devices: Devices,
    token: String,
    id: u64,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut inner = self.devices.lock();
        if let Some(followers) = inner.open.get_mut(&self.token) {
            followers.remove(&self.id);
            if followers.is_empty() {
                inner.open.remove(&self.token);
            }
        }
    }
}

struct Passing<'a>(&'a Devices);

impl Drop for Passing<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.lock().pass_running = false;
        }
    }
}

pub fn is_device_token(token: &str) -> bool {
    token.len() == 64 && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Devices {
    pub fn new(verify: Verify) -> Devices {
        Devices::with_recheck(verify, RECHECK)
    }

    pub fn with_recheck(verify: Verify, recheck: Duration) -> Devices {
        Devices(Arc::new(Shared { verify, recheck, inner: Mutex::new(Inner::default()), wake: Condvar::new() }))
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.0.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn device(&self, token: Option<&str>, address: &str) -> Result<Verified, DeviceError> {
        let mut inner = self.lock();
        let generation = inner.generation;
        let Some(token) = token.filter(|t| is_device_token(t)) else { return Ok(Verified { device: None, generation }) };
        inner.clock += 1;
        let now = inner.clock;
        if let Some(cached) = inner.cache.get_mut(token) {
            cached.used = now;
            let (answer, generation) = (cached.answer.clone(), cached.generation);
            drop(inner);
            return answer.get().map(|device| Verified { device, generation }).map_err(DeviceError::Unreachable);
        }
        let flying = inner.in_flight.get(address).copied().unwrap_or(0);
        if flying >= MAX_VERIFIES_PER_ADDRESS {
            return Err(DeviceError::TooManyVerifies);
        }
        inner.in_flight.insert(address.to_string(), flying + 1);
        if inner.cache.len() >= MAX_CACHED
            && let Some(oldest) = inner.cache.iter().min_by_key(|(_, e)| e.used).map(|(t, _)| t.clone())
        {
            inner.cache.remove(&oldest);
        }
        let answer = Arc::new(Answer::default());
        inner.cache.insert(token.to_string(), Entry { answer: answer.clone(), generation, used: now });
        drop(inner);

        let mut flight = Flight { devices: self, token, address, answer, verified: None };
        let verified = (self.0.verify)(token);
        flight.verified = Some(verified.clone());
        drop(flight);
        verified.map(|device| Verified { device, generation }).map_err(DeviceError::Unreachable)
    }

    pub fn follow(&self, token: &str, verified: u64, now: impl Fn(Option<&Known>) + Send + Sync + 'static) -> Tracked {
        let mut inner = self.lock();
        inner.clock += 1;
        let id = inner.clock;
        inner.open.entry(token.to_string()).or_default().insert(id, Arc::new(now));
        if verified != inner.generation {
            self.schedule_pass(&mut inner);
        }
        drop(inner);
        Tracked { devices: self.clone(), token: token.to_string(), id }
    }

    #[cfg(test)]
    pub fn track(&self, token: &str, verified: u64, close: impl Fn() + Send + Sync + 'static) -> Tracked {
        self.follow(token, verified, move |known| if known.is_none() { close() })
    }

    pub fn changed(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.cache.clear();
        self.schedule_pass(&mut inner);
    }

    fn schedule_pass(&self, inner: &mut Inner) {
        inner.pass_again = true;
        if inner.pass_running {
            self.0.wake.notify_all();
            return;
        }
        inner.pass_running = true;
        let devices = self.clone();
        let spawned = thread::Builder::new().name("web-recheck".into()).spawn(move || devices.passes());
        if spawned.is_err() {
            inner.pass_running = false;
        }
    }

    fn passes(&self) {
        let _passing = Passing(self);
        let mut tokens: Vec<String> = Vec::new();
        loop {
            let mut failed: Vec<String> = tokens.into_iter().filter(|token| !self.recheck(token)).collect();
            let mut inner = self.lock();
            if !inner.pass_again && !failed.is_empty() {
                inner = self.0.wake.wait_timeout_while(inner, self.0.recheck, |i| !i.pass_again).unwrap_or_else(|e| e.into_inner()).0;
            }
            if inner.pass_again {
                inner.pass_again = false;
                tokens = inner.open.keys().cloned().collect();
                continue;
            }
            failed.retain(|token| inner.open.contains_key(token));
            if failed.is_empty() {
                inner.pass_running = false;
                return;
            }
            tokens = failed;
        }
    }

    fn recheck(&self, token: &str) -> bool {
        let verified = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (self.0.verify)(token)));
        let (known, followers) = match verified {
            Ok(Ok(Some(known))) => {
                let followers = self.lock().open.get(token).map(|f| f.values().cloned().collect());
                (Some(known), followers.unwrap_or_default())
            }
            Ok(Ok(None)) => (None, self.lock().open.remove(token).map(|f| f.into_values().collect()).unwrap_or_default()),
            Ok(Err(_)) | Err(_) => return false,
        };
        let followers: Vec<Follower> = followers;
        for tell in followers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tell(known.as_ref())));
        }
        true
    }
}

const SYSTEMS: &[(&[&str], &str)] = &[
    (&["iPhone", "iPod"], "iPhone"),
    (&["iPad"], "iPad"),
    (&["Android"], "Android"),
    (&["Windows"], "Windows"),
    (&["CrOS"], "ChromeOS"),
    (&["Macintosh", "Mac OS X"], "Mac"),
    (&["Linux"], "Linux"),
];

const BROWSERS: &[(&[&str], &str)] = &[
    (&["Edg/", "Edge/", "EdgA/", "EdgiOS/"], "Edge"),
    (&["OPR/", "Opera"], "Opera"),
    (&["SamsungBrowser/"], "Samsung Internet"),
    (&["Firefox/", "FxiOS/"], "Firefox"),
    (&["Chrome/", "CriOS/"], "Chrome"),
    (&["Safari/"], "Safari"),
];

fn find(table: &[(&[&str], &'static str)], ua: Option<&str>) -> Option<&'static str> {
    let ua = ua.unwrap_or("");
    table.iter().find(|(marks, _)| marks.iter().any(|m| ua.contains(m))).map(|(_, name)| *name)
}

pub fn device_name(ua: Option<&str>) -> String {
    let parts: Vec<&str> = [find(SYSTEMS, ua), find(BROWSERS, ua)].into_iter().flatten().collect();
    if parts.is_empty() { "Browser".into() } else { parts.join(" · ") }
}

pub fn clean_node_name(node: &str) -> Option<String> {
    let kept: String = node.chars().filter(|c| !crate::web_devices::devices::hidden(*c)).collect();
    let kept: String = kept.trim().chars().take(NODE_NAME_CHARS).collect();
    let kept = kept.trim_end();
    (!kept.is_empty()).then(|| kept.to_string())
}

pub fn node_device_name(node: &str, ua: Option<&str>) -> String {
    format!("{node} · {}", find(BROWSERS, ua).unwrap_or("Browser"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    #[test]
    fn device_name_names_the_system_and_the_browser_from_the_user_agent() {
        let cases = [
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1", "iPhone · Safari"),
            ("Mozilla/5.0 (iPad; CPU OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1", "iPad · Safari"),
            ("Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) CriOS/131.0.6778.73 Mobile/15E148 Safari/604.1", "iPhone · Chrome"),
            ("Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Mobile Safari/537.36", "Android · Chrome"),
            ("Mozilla/5.0 (Linux; Android 14; SM-S918B) AppleWebKit/537.36 (KHTML, like Gecko) SamsungBrowser/26.0 Chrome/122.0.0.0 Mobile Safari/537.36", "Android · Samsung Internet"),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 14.5; rv:133.0) Gecko/20100101 Firefox/133.0", "Mac · Firefox"),
            ("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Safari/605.1.15", "Mac · Safari"),
            ("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0", "Windows · Edge"),
            ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36", "Linux · Chrome"),
            ("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 OPR/115.0.0.0", "Linux · Opera"),
            ("curl/8.7.1", "Browser"),
            ("", "Browser"),
        ];
        for (ua, name) in cases {
            assert_eq!(device_name(Some(ua)), name, "{ua}");
        }
        assert_eq!(device_name(None), "Browser");
    }

    #[test]
    fn a_tailnet_device_is_named_by_its_node_then_the_user_agent_s_browser_and_fits_a_device_name() {
        let iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_1 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.1 Mobile/15E148 Safari/604.1";
        assert_eq!(node_device_name("Sam’s iPhone", Some(iphone)), "Sam’s iPhone · Safari");
        assert_eq!(node_device_name("Sam’s iPhone", Some("curl/8.7.1")), "Sam’s iPhone · Browser");
        assert_eq!(node_device_name("Sam’s iPhone", None), "Sam’s iPhone · Browser");
        let node = "n".repeat(NODE_NAME_CHARS);
        for (marks, browser) in BROWSERS {
            let name = node_device_name(&node, Some(marks[0]));
            assert!(name.ends_with(browser), "{name}");
            assert!(crate::web_devices::devices::device_name(&name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_node_name_from_the_sidecar_is_cleaned_and_capped() {
        assert_eq!(clean_node_name("  Sam’s iPhone ").as_deref(), Some("Sam’s iPhone"));
        assert_eq!(clean_node_name("Sam\u{202e}s\u{7}\u{200b} iPhone").as_deref(), Some("Sams iPhone"));
        assert_eq!(clean_node_name(&"é".repeat(NODE_NAME_CHARS + 5)), Some("é".repeat(NODE_NAME_CHARS)));
        let spaced = format!("{} b", "a".repeat(NODE_NAME_CHARS - 1));
        assert_eq!(clean_node_name(&spaced), Some("a".repeat(NODE_NAME_CHARS - 1)), "no trailing space after the cut");
        for junk in ["", "   ", "\u{200b}\u{7}"] {
            assert_eq!(clean_node_name(junk), None, "{junk:?}");
        }
    }

    const IP: &str = "192.168.1.23";

    fn token(i: usize) -> String {
        format!("{i:064x}")
    }

    fn a() -> String {
        "a".repeat(64)
    }

    fn b() -> String {
        "b".repeat(64)
    }

    #[derive(Default)]
    struct Daemon {
        known: Mutex<HashMap<String, Known>>,
        asked: Mutex<Vec<String>>,
        down: AtomicBool,
        hold: Mutex<bool>,
        held: Mutex<usize>,
        released: Condvar,
    }

    impl Daemon {
        fn new(known: &[(String, &str)]) -> Arc<Daemon> {
            let d = Daemon::default();
            *d.known.lock().unwrap() = known.iter().map(|(t, id)| (t.clone(), Known { id: id.to_string(), host_terminals: false })).collect();
            Arc::new(d)
        }

        fn devices(self: &Arc<Self>, recheck: Duration) -> Devices {
            let d = self.clone();
            Devices::with_recheck(Arc::new(move |token: &str| d.verify(token)), recheck)
        }

        fn verify(&self, token: &str) -> Result<Option<Known>, String> {
            self.asked.lock().unwrap().push(token.to_string());
            let mut hold = self.hold.lock().unwrap();
            if *hold {
                *self.held.lock().unwrap() += 1;
                while *hold {
                    hold = self.released.wait(hold).unwrap();
                }
            }
            drop(hold);
            if self.down.load(Ordering::SeqCst) {
                return Err("no daemon".into());
            }
            Ok(self.known.lock().unwrap().get(token).cloned())
        }

        fn release(&self) {
            *self.hold.lock().unwrap() = false;
            self.released.notify_all();
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }

        fn forget(&self, token: &str) {
            self.known.lock().unwrap().remove(token);
        }
    }

    fn device(d: &Devices, token: &str) -> Option<String> {
        d.device(Some(token), IP).unwrap().device.map(|k| k.id)
    }

    fn eventually(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    type Log = Arc<Mutex<Vec<&'static str>>>;

    fn closed_log() -> (Log, impl Fn(&'static str) -> Box<dyn Fn() + Send + Sync>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        (log, move |name| {
            let l = l.clone();
            Box::new(move || l.lock().unwrap().push(name))
        })
    }

    #[test]
    fn it_asks_the_daemon_once_per_device_token_until_the_devices_change() {
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(RECHECK);
        *daemon.hold.lock().unwrap() = true;
        let both = [d.clone(), d.clone()].map(|d| thread::spawn(move || device(&d, &a())));
        eventually("the verify", || *daemon.held.lock().unwrap() == 1);
        thread::sleep(Duration::from_millis(50));
        daemon.release();
        assert_eq!(both.map(|t| t.join().unwrap()), [Some("D-1".to_string()), Some("D-1".to_string())]);
        assert_eq!(d.device(None, IP).unwrap().device, None);
        assert_eq!(daemon.asked(), [a()]);
        d.changed();
        device(&d, &a());
        assert_eq!(daemon.asked(), [a(), a()]);
    }

    #[test]
    fn it_doesnt_ask_the_daemon_about_a_cookie_not_shaped_like_a_device_token() {
        let daemon = Daemon::new(&[]);
        let d = daemon.devices(RECHECK);
        for junk in ["nope".to_string(), "A".repeat(64), "a".repeat(63), "a".repeat(65), format!("{}g", "a".repeat(63))] {
            assert_eq!(device(&d, &junk), None, "{junk}");
        }
        assert!(daemon.asked().is_empty());
    }

    #[test]
    fn it_caches_devices_only_so_unknown_tokens_never_push_one_out() {
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(RECHECK);
        device(&d, &a());
        for i in 0..MAX_CACHED + 5 {
            assert_eq!(device(&d, &token(i)), None);
        }
        device(&d, &b());
        device(&d, &b());
        daemon.asked.lock().unwrap().clear();
        assert_eq!(device(&d, &a()).as_deref(), Some("D-1"));
        assert!(daemon.asked().is_empty());
    }

    #[test]
    fn it_evicts_the_least_recently_used_device_when_full() {
        let tokens: Vec<String> = (0..=MAX_CACHED).map(token).collect();
        let known = tokens.iter().enumerate().map(|(i, t)| (t.clone(), Known { id: format!("D-{i}"), host_terminals: false }));
        let daemon = Daemon::default();
        *daemon.known.lock().unwrap() = known.collect();
        let daemon = Arc::new(daemon);
        let d = daemon.devices(RECHECK);
        for t in &tokens[..MAX_CACHED] {
            device(&d, t);
        }
        device(&d, &tokens[0]);
        device(&d, &tokens[MAX_CACHED]);
        daemon.asked.lock().unwrap().clear();
        device(&d, &tokens[0]);
        device(&d, &tokens[1]);
        assert_eq!(daemon.asked(), [tokens[1].clone()]);
    }

    #[test]
    fn one_address_has_at_most_its_verifies_in_flight() {
        let daemon = Daemon::new(&[]);
        let d = daemon.devices(RECHECK);
        *daemon.hold.lock().unwrap() = true;
        let flying: Vec<_> = (0..MAX_VERIFIES_PER_ADDRESS)
            .map(|i| {
                let d = d.clone();
                thread::spawn(move || d.device(Some(&token(i)), IP))
            })
            .collect();
        eventually("the verifies", || *daemon.held.lock().unwrap() == MAX_VERIFIES_PER_ADDRESS);
        assert_eq!(d.device(Some(&b()), IP), Err(DeviceError::TooManyVerifies));
        let other = {
            let d = d.clone();
            thread::spawn(move || d.device(Some(&b()), "192.168.1.24"))
        };
        let same = {
            let d = d.clone();
            thread::spawn(move || d.device(Some(&token(0)), IP))
        };
        eventually("the other address's verify", || *daemon.held.lock().unwrap() == MAX_VERIFIES_PER_ADDRESS + 1);
        daemon.release();
        for t in flying.into_iter().chain([other, same]) {
            assert_eq!(t.join().unwrap().unwrap().device, None);
        }
        assert_eq!(device(&d, &b()), None);
    }

    #[test]
    fn it_errs_when_the_daemon_cant_be_asked_and_asks_again_next_time() {
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(RECHECK);
        daemon.down.store(true, Ordering::SeqCst);
        assert_eq!(d.device(Some(&a()), IP), Err(DeviceError::Unreachable("no daemon".into())));
        daemon.down.store(false, Ordering::SeqCst);
        assert_eq!(device(&d, &a()).as_deref(), Some("D-1"));
    }

    #[test]
    fn it_closes_what_a_revoked_device_has_open_and_keeps_the_rest() {
        let daemon = Daemon::new(&[(a(), "D-1"), (b(), "D-2")]);
        let d = daemon.devices(RECHECK);
        let (closed, closer) = closed_log();
        let generation = d.device(Some(&a()), IP).unwrap().generation;
        let _a1 = d.track(&a(), generation, closer("a1"));
        let _a2 = d.track(&a(), generation, closer("a2"));
        let tracked_b = d.track(&b(), generation, closer("b"));
        daemon.forget(&a());
        d.changed();
        eventually("the pass", || !d.lock().pass_running);
        let mut seen = closed.lock().unwrap().clone();
        seen.sort();
        assert_eq!(seen, ["a1", "a2"]);
        drop(tracked_b);
        daemon.forget(&b());
        d.changed();
        eventually("the pass", || !d.lock().pass_running);
        assert_eq!(closed.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_change_returns_at_once_and_one_during_a_pass_schedules_one_more() {
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(RECHECK);
        let (_, closer) = closed_log();
        let _a = d.track(&a(), d.device(Some(&a()), IP).unwrap().generation, closer("a"));
        *daemon.hold.lock().unwrap() = true;
        let started = Instant::now();
        d.changed();
        eventually("the pass's verify", || *daemon.held.lock().unwrap() == 1);
        d.changed();
        d.changed();
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        daemon.release();
        eventually("the passes", || !d.lock().pass_running);
        assert_eq!(daemon.asked(), [a(), a(), a()], "the first verify, the held pass, one more pass");
    }

    #[test]
    fn a_verify_that_panics_frees_its_slot_and_answers_whoever_shared_it() {
        let held = Arc::new((Mutex::new(false), Condvar::new()));
        let gate = held.clone();
        let d = Devices::new(Arc::new(move |_: &str| {
            let (open, cv) = &*gate;
            let mut open = open.lock().unwrap();
            while !*open {
                open = cv.wait(open).unwrap();
            }
            panic!("verify blew up")
        }));
        let first = {
            let d = d.clone();
            thread::spawn(move || d.device(Some(&a()), IP))
        };
        eventually("the verify in flight", || d.lock().in_flight.get(IP) == Some(&1));
        let sharing = {
            let d = d.clone();
            thread::spawn(move || d.device(Some(&a()), IP))
        };
        eventually("the second request waiting on the first's answer", || {
            d.lock().cache.get(&a()).is_some_and(|e| Arc::strong_count(&e.answer) >= 3)
        });
        *held.0.lock().unwrap() = true;
        held.1.notify_all();
        assert!(first.join().is_err(), "the panic reaches its caller");
        assert_eq!(sharing.join().unwrap(), Err(DeviceError::Unreachable("the device check failed".into())));
        assert!(d.lock().in_flight.is_empty());
        assert!(d.lock().cache.is_empty());
    }

    #[test]
    fn a_recheck_that_panics_is_retried_and_still_closes_a_revoked_stream() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let d = Devices::with_recheck(
            Arc::new(move |_: &str| match counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                0 => Ok(Some(Known { id: "D-1".into(), host_terminals: false })),
                1 => panic!("verify blew up"),
                _ => Ok(None),
            }),
            Duration::from_millis(20),
        );
        let v = d.device(Some(&a()), IP).unwrap();
        let (closed, closer) = closed_log();
        let _a = d.track(&a(), v.generation, closer("a"));
        d.changed();
        eventually("a closed after the retry", || *closed.lock().unwrap() == ["a"]);
    }

    #[test]
    fn a_follower_hears_what_its_device_may_now_do_until_it_is_dropped() {
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(RECHECK);
        let heard = Arc::new(Mutex::new(Vec::new()));
        let log = heard.clone();
        let following = d.follow(&a(), d.device(Some(&a()), IP).unwrap().generation, move |known| {
            log.lock().unwrap().push(known.map(|k| k.host_terminals));
        });
        for (at, on) in [true, false].into_iter().enumerate() {
            daemon.known.lock().unwrap().get_mut(&a()).unwrap().host_terminals = on;
            d.changed();
            eventually("the change", || heard.lock().unwrap().len() == at + 1);
            assert_eq!(d.device(Some(&a()), IP).unwrap().device.unwrap().host_terminals, on);
        }
        assert_eq!(*heard.lock().unwrap(), [Some(true), Some(false)]);
        drop(following);
        assert!(d.lock().open.is_empty());
    }

    #[test]
    fn it_closes_what_opens_after_a_revocation_it_was_verified_before() {
        let daemon = Daemon::new(&[(a(), "D-1"), (b(), "D-2")]);
        let d = daemon.devices(RECHECK);
        let (va, vb) = (d.device(Some(&a()), IP).unwrap(), d.device(Some(&b()), IP).unwrap());
        daemon.forget(&a());
        d.changed();
        let (closed, closer) = closed_log();
        let _a = d.track(&a(), va.generation, closer("a"));
        let _b = d.track(&b(), vb.generation, closer("b"));
        eventually("a closed", || *closed.lock().unwrap() == ["a"]);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(*closed.lock().unwrap(), ["a"]);
    }

    #[test]
    fn it_keeps_streams_open_while_the_daemon_cant_say_and_closes_them_once_it_says_revoked() {
        let recheck = Duration::from_millis(100);
        let daemon = Daemon::new(&[(a(), "D-1")]);
        let d = daemon.devices(recheck);
        let (closed, closer) = closed_log();
        let _a = d.track(&a(), d.device(Some(&a()), IP).unwrap().generation, closer("a"));
        daemon.down.store(true, Ordering::SeqCst);
        daemon.forget(&a());
        d.changed();
        assert!(closed.lock().unwrap().is_empty());
        thread::sleep(recheck * 3);
        assert!(closed.lock().unwrap().is_empty());
        daemon.down.store(false, Ordering::SeqCst);
        eventually("a closed", || *closed.lock().unwrap() == ["a"]);
    }

    #[test]
    fn a_verify_that_fails_at_once_counts_as_ended() {
        let d = Devices::new(Arc::new(|_: &str| Err("no daemon".to_string())));
        for _ in 0..=MAX_VERIFIES_PER_ADDRESS {
            assert_eq!(d.device(Some(&a()), IP), Err(DeviceError::Unreachable("no daemon".into())));
        }
    }
}
