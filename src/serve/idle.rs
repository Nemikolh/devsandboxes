//! The idle exit (docs/architecture/daemon/role.md "Holders and idle exit"):
//! the daemon exits after [`IDLE_TIMEOUT`] with no holder; a new holder
//! cancels the countdown. Pure, so the daemon loop only snapshots [`Holders`]
//! and acts on the [`Decision`].

use std::time::{Duration, Instant};

pub const IDLE_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Holders {
    pub clients: usize,
    pub forwards: usize,
    pub live_instances: usize,
    pub control: usize,
    pub autostart: usize,
    pub updates: usize,
    pub verbs: usize,
    pub links: usize,
    pub web: usize,
    pub host_logins: usize,
}

impl Holders {
    pub fn any(&self) -> bool {
        let Holders { clients, forwards, live_instances, control, autostart, updates, verbs, links, web, host_logins } = *self;
        clients + forwards + live_instances + control + autostart + updates + verbs + links + web + host_logins > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Hold,
    Wait(Duration),
    Exit,
}

pub fn decide(holders: &Holders, idle_since: Instant, now: Instant, keep_alive: bool, timeout: Duration) -> Decision {
    if keep_alive || holders.any() {
        return Decision::Hold;
    }
    let idle = now.saturating_duration_since(idle_since);
    match timeout.checked_sub(idle) {
        Some(left) if !left.is_zero() => Decision::Wait(left),
        _ => Decision::Exit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = IDLE_TIMEOUT;

    #[test]
    fn counts_down_then_exits_with_no_holder() {
        let start = Instant::now();
        let none = Holders::default();
        assert_eq!(decide(&none, start, start, false, T), Decision::Wait(T));
        let at = |s| start + Duration::from_secs(s);
        assert_eq!(decide(&none, start, at(60), false, T), Decision::Wait(T - Duration::from_secs(60)));
        assert_eq!(decide(&none, start, at(599), false, T), Decision::Wait(Duration::from_secs(1)));
        assert_eq!(decide(&none, start, at(600), false, T), Decision::Exit);
        assert_eq!(decide(&none, start, at(3600), false, T), Decision::Exit);
    }

    #[test]
    fn any_holder_row_holds() {
        let start = Instant::now();
        let late = start + T * 2;
        let rows = [
            Holders { clients: 1, ..Default::default() },
            Holders { forwards: 1, ..Default::default() },
            Holders { live_instances: 1, ..Default::default() },
            Holders { control: 1, ..Default::default() },
            Holders { autostart: 1, ..Default::default() },
            Holders { updates: 1, ..Default::default() },
            Holders { verbs: 1, ..Default::default() },
            Holders { links: 1, ..Default::default() },
            Holders { web: 1, ..Default::default() },
            Holders { host_logins: 1, ..Default::default() },
        ];
        for h in rows {
            assert_eq!(decide(&h, start, late, false, T), Decision::Hold, "{h:?}");
        }
    }

    #[test]
    fn keep_alive_never_exits() {
        let start = Instant::now();
        assert_eq!(decide(&Holders::default(), start, start + T * 10, true, T), Decision::Hold);
    }

    #[test]
    fn a_new_idle_since_restarts_the_countdown() {
        let start = Instant::now();
        let left = start + Duration::from_secs(590);
        assert_eq!(decide(&Holders::default(), left, left, false, T), Decision::Wait(T));
    }

    #[test]
    fn a_clock_reading_before_idle_since_is_not_negative_idle() {
        let start = Instant::now();
        let left = start + Duration::from_secs(590);
        assert_eq!(decide(&Holders::default(), left, start, false, T), Decision::Wait(T));
    }
}
