//! Which threads a list shows: the Inbox views (docs/architecture/inbox/views-and-wire.md,
//! *Views*). Pure, and here rather than in the TUI because every client
//! filters with it: the dashboard's view strip and the daemon API's
//! `inbox.threads.list` (src/serve/api.rs) must never disagree on what
//! "Needs you" holds. The dashboard adds its own display bits (titles,
//! stepping) in `src/tui/app/inbox.rs`.

use super::{State, Thread};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum View {
    #[default]
    NeedsYou,
    Active,
    Done,
    All,
}

impl View {
    pub const ALL: [View; 4] = [View::NeedsYou, View::Active, View::Done, View::All];

    pub fn shows(self, t: &Thread) -> bool {
        match self {
            View::NeedsYou => t.needs_you(),
            View::Active => !t.archived && t.state == Some(State::Active),
            View::Done => !t.archived && t.state == Some(State::Done),
            View::All => true,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            View::NeedsYou => "needs-you",
            View::Active => "active",
            View::Done => "done",
            View::All => "all",
        }
    }

    pub fn parse(s: &str) -> Option<View> {
        View::ALL.into_iter().find(|v| v.as_str() == s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inbox::Kind;

    #[test]
    fn wire_names_round_trip() {
        for v in View::ALL {
            assert_eq!(View::parse(v.as_str()), Some(v));
        }
        assert_eq!(View::parse("needs_you"), None);
    }

    #[test]
    fn archived_threads_and_read_notify_records_show_only_in_all() {
        let thread = |state, archived| Thread { kind: Kind::Thread, state: Some(state), archived, ..Thread::default() };
        let shown_in = |t: &Thread| View::ALL.into_iter().filter(|v| v.shows(t)).collect::<Vec<_>>();

        assert_eq!(shown_in(&thread(State::Active, true)), [View::All]);
        assert_eq!(shown_in(&thread(State::Done, true)), [View::All]);
        assert_eq!(shown_in(&thread(State::NeedsYou, true)), [View::All]);
        assert_eq!(shown_in(&thread(State::Active, false)), [View::Active, View::All]);

        let notify = |unread| Thread { kind: Kind::Notify, unread, ..Thread::default() };
        assert_eq!(shown_in(&notify(false)), [View::All]);
        assert_eq!(shown_in(&notify(true)), [View::NeedsYou, View::All]);
    }
}
