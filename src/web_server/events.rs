//! `GET /api/events`: the dashboard's state as Server-Sent Events, as the
//! Node server's `events` sends it. A stream gets `state` (the whole
//! `State`) at once, then each job's output so far (`output`,
//! `{job, data}`), then live: every output chunk as it comes, and `state`
//! again after a change, at most one per [`COALESCE`] burst; `: ping` every
//! [`HEARTBEAT`].
//!
//! [`Hub`] fans changes and output out to the open streams. Each has a
//! queue of its own; one that falls more than [`MAX_QUEUED`] bytes behind
//! is ended (the page reconnects and gets the state and output whole). A
//! stream ends when its client hangs up (checked at least every second),
//! a write fails, or [`Hub::close`] is called for it (its device revoked:
//! the caller shuts its socket too).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::http::EventStream;

pub const COALESCE: Duration = Duration::from_millis(50);
pub const HEARTBEAT: Duration = Duration::from_secs(25);
pub const MAX_QUEUED: usize = 4 * 1024 * 1024;
const POLL: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Sub {
    outputs: VecDeque<Value>,
    queued: usize,
    changed_at: Option<Instant>,
    closed: bool,
}

#[derive(Default)]
struct Inner {
    next: u64,
    subs: HashMap<u64, Sub>,
}

#[derive(Default)]
pub struct Hub {
    inner: Mutex<Inner>,
    wake: Condvar,
}

pub struct Subscription<'a> {
    hub: &'a Hub,
    pub id: u64,
}

impl Drop for Subscription<'_> {
    fn drop(&mut self) {
        self.hub.lock().subs.remove(&self.id);
    }
}

enum Next {
    Send { outputs: Vec<Value>, state: bool },
    Closed,
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn changed(&self) {
        let now = Instant::now();
        for sub in self.lock().subs.values_mut() {
            sub.changed_at.get_or_insert(now);
        }
        self.wake.notify_all();
    }

    pub fn output(&self, job: u64, data: &str) {
        for sub in self.lock().subs.values_mut() {
            sub.queued += data.len();
            sub.closed |= sub.queued > MAX_QUEUED;
            sub.outputs.push_back(json!({ "job": job, "data": data }));
        }
        self.wake.notify_all();
    }

    pub fn subscribe(&self) -> Subscription<'_> {
        let mut inner = self.lock();
        inner.next += 1;
        let id = inner.next;
        inner.subs.insert(id, Sub::default());
        Subscription { hub: self, id }
    }

    pub fn close(&self, id: u64) {
        if let Some(sub) = self.lock().subs.get_mut(&id) {
            sub.closed = true;
        }
        self.wake.notify_all();
    }

    fn next(&self, id: u64, within: Duration) -> Next {
        let deadline = Instant::now() + within;
        let mut inner = self.lock();
        loop {
            let now = Instant::now();
            let Some(sub) = inner.subs.get_mut(&id) else { return Next::Closed };
            if sub.closed {
                return Next::Closed;
            }
            let state_due = sub.changed_at.is_some_and(|at| now >= at + COALESCE);
            if state_due || !sub.outputs.is_empty() || now >= deadline {
                if state_due {
                    sub.changed_at = None;
                }
                sub.queued = 0;
                return Next::Send { outputs: sub.outputs.drain(..).collect(), state: state_due };
            }
            let until = sub.changed_at.map_or(deadline, |at| (at + COALESCE).min(deadline));
            inner = self.wake.wait_timeout(inner, until.saturating_duration_since(now)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

#[cfg(test)]
impl Hub {
    pub(super) fn queued_change(&self, id: u64) -> bool {
        self.lock().subs.get_mut(&id).and_then(|s| s.changed_at.take()).is_some()
    }

    pub(super) fn queued(&self, id: u64) -> Vec<Value> {
        self.lock().subs.get(&id).map(|s| s.outputs.iter().cloned().collect()).unwrap_or_default()
    }
}

pub fn stream(mut events: EventStream, hub: &Hub, id: u64, state: impl Fn() -> Value, outputs: Vec<Value>) -> io::Result<()> {
    events.event("state", &state())?;
    for output in &outputs {
        events.event("output", output)?;
    }
    let mut pinged = Instant::now();
    loop {
        match hub.next(id, POLL.min(HEARTBEAT.saturating_sub(pinged.elapsed()))) {
            Next::Closed => return Ok(()),
            Next::Send { outputs, state: state_due } => {
                for output in &outputs {
                    events.event("output", output)?;
                }
                if state_due {
                    events.event("state", &state())?;
                }
            }
        }
        if pinged.elapsed() >= HEARTBEAT {
            events.comment("ping")?;
            pinged = Instant::now();
        }
        if events.hung_up() {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_changes_is_one_state_after_the_coalescing_delay() {
        let hub = Hub::default();
        let sub = hub.subscribe();
        hub.changed();
        hub.changed();
        let started = Instant::now();
        match hub.next(sub.id, Duration::from_secs(1)) {
            Next::Send { outputs, state } => assert!(state && outputs.is_empty()),
            Next::Closed => panic!("closed"),
        }
        assert!(started.elapsed() >= COALESCE - Duration::from_millis(5), "{:?}", started.elapsed());
        match hub.next(sub.id, Duration::from_millis(100)) {
            Next::Send { outputs, state } => assert!(!state && outputs.is_empty(), "nothing more"),
            Next::Closed => panic!("closed"),
        }
    }

    #[test]
    fn output_goes_out_at_once_in_order_to_every_stream() {
        let hub = Hub::default();
        let (a, b) = (hub.subscribe(), hub.subscribe());
        hub.output(1, "one");
        hub.output(2, "two");
        for sub in [&a, &b] {
            match hub.next(sub.id, Duration::from_secs(1)) {
                Next::Send { outputs, state } => {
                    assert!(!state);
                    assert_eq!(outputs, [json!({"job": 1, "data": "one"}), json!({"job": 2, "data": "two"})]);
                }
                Next::Closed => panic!("closed"),
            }
        }
    }

    #[test]
    fn a_stream_too_far_behind_or_closed_ends_and_a_dropped_one_is_forgotten() {
        let hub = Hub::default();
        let (slow, closed) = (hub.subscribe(), hub.subscribe());
        hub.output(1, &"x".repeat(MAX_QUEUED + 1));
        assert!(matches!(hub.next(slow.id, Duration::ZERO), Next::Closed));
        let closed_id = closed.id;
        hub.close(closed_id);
        assert!(matches!(hub.next(closed_id, Duration::ZERO), Next::Closed));
        drop((slow, closed));
        assert!(hub.lock().subs.is_empty());
    }
}
