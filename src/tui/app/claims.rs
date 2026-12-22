//! Pending claim versions (docs/architecture/dashboard/inbox-tab.md,
//! *Thread actions*), answered in the Inbox: the host mirrors each pending
//! version in `credentials.toml` as an ask thread whose `1` approves it
//! and `2` drops it, after a confirm (dropping deletes the version), both
//! through the daemon's `access.claimDecide`. At most one answer per
//! version is in flight.
//!
//! I/O-free: an answer goes out through [`App::take_pending_claim`] and its
//! outcome comes back through [`App::claim_answered`].

use crate::commands::access::ClaimAnswer;
use crate::inbox::ask::short_version;
use crate::inbox::{HostAsk, Thread};

use super::view::{ConfirmModal, Confirmed};
use super::{App, Modal};

impl App {
    pub(super) fn answer_claim_ask(&mut self, t: &Thread, n: usize) {
        let Some(HostAsk::Claim { credential, version }) = t.ask.clone() else { return };
        let short = short_version(&version);
        if !t.awaits_answer() {
            self.status = Some(format!("claim version {short} of `{credential}`: no longer pending"));
            return;
        }
        let Some(answer) = super::inbox::ask_answers(t).get(n).and_then(|(marker, _)| ClaimAnswer::parse(marker)) else {
            self.status = Some(format!("no action {}", n + 1));
            return;
        };
        if self.claim_in_flight.contains(&claim_key(&credential, &version)) {
            self.status = Some(format!("still answering claim version {short} of `{credential}`…"));
            return;
        }
        match answer {
            ClaimAnswer::Approve => self.send_claim(credential, version, answer),
            ClaimAnswer::Drop => {
                let question = format!("Drop pending claim version {short} of {credential}?");
                let body = vec!["  it is deleted: a sandbox asking for it records it pending again".to_string()];
                self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::ClaimDrop { credential, version }));
            }
        }
    }

    pub(super) fn claim_drop_confirmed(&mut self, credential: String, version: String) {
        if self.claim_in_flight.contains(&claim_key(&credential, &version)) {
            self.status = Some(format!("still answering claim version {} of `{credential}`…", short_version(&version)));
            return;
        }
        self.send_claim(credential, version, ClaimAnswer::Drop);
    }

    fn send_claim(&mut self, credential: String, version: String, answer: ClaimAnswer) {
        let doing = match answer {
            ClaimAnswer::Approve => "approving",
            ClaimAnswer::Drop => "dropping",
        };
        self.status = Some(format!("{doing} claim version {} of `{credential}`…", short_version(&version)));
        self.claim_in_flight.insert(claim_key(&credential, &version));
        self.pending_claim = Some((credential, version, answer));
    }

    pub fn take_pending_claim(&mut self) -> Option<(String, String, ClaimAnswer)> {
        self.pending_claim.take()
    }

    pub fn claim_answered(&mut self, key: &str, line: String) {
        self.claim_in_flight.remove(key);
        self.status = Some(line);
    }
}

pub fn claim_key(credential: &str, version: &str) -> String {
    format!("{credential}:{version}")
}

#[cfg(test)]
mod tests {
    use crate::commands::access::ClaimAnswer;
    use crate::inbox::{ask::Source, AskEnd, AskPut, Inbox};
    use crate::tui::app::inbox::{pane_header, HeaderRow, InboxFocus};
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    const VERSION: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn key_of(credential: &str) -> String {
        format!("{credential}:{VERSION}")
    }

    fn claim(credential: &str) -> AskPut {
        AskPut {
            key: key_of(credential),
            owner: crate::inbox::HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: format!("`{credential}` has a new claim version to approve (sentry)"),
            message: Vec::new(),
            ask: crate::inbox::HostAsk::Claim { credential: credential.into(), version: VERSION.into() },
        }
    }

    fn open_one(app: &mut App) -> Inbox {
        let mut inbox = Inbox::default();
        inbox.ask_sync(Source::Claim, 10, &[claim("s")], &|_| AskEnd::Expired);
        app.set_inbox(inbox.clone());
        app.on_key(key(KeyCode::Char('4')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        app.take_pending_inbox();
        inbox
    }

    fn buttons(app: &App) -> Vec<String> {
        pane_header(app.selected_inbox_thread().unwrap(), None, false, 0)
            .into_iter()
            .filter_map(|row| match row {
                HeaderRow::Buttons(b) => Some(b),
                _ => None,
            })
            .flatten()
            .map(|b| b.into_iter().map(|(_, s)| s).collect())
            .collect()
    }

    fn press(app: &mut App, c: char) -> Option<(String, String, ClaimAnswer)> {
        app.on_key(key(KeyCode::Char(c)));
        app.take_pending_claim()
    }

    fn sent(answer: ClaimAnswer) -> Option<(String, String, ClaimAnswer)> {
        Some(("s".into(), VERSION.into(), answer))
    }

    #[test]
    fn one_approves_at_once_and_its_reply_is_the_status_line() {
        let mut app = new_app();
        open_one(&mut app);
        assert_eq!(buttons(&app), ["[1] Approve ⌂", "[2] Drop: revoke this pending version ⌂"]);
        assert_eq!(press(&mut app, '1'), sent(ClaimAnswer::Approve));
        assert_eq!(app.status.as_deref(), Some("approving claim version 0123456789ab of `s`…"));
        assert!(matches!(app.modal, Modal::None), "approving asks nothing more");
        assert_eq!(app.take_pending_inbox(), [], "no op on the thread");
        assert_eq!(app.take_pending_decide(), None, "not a permission request's answer");
        app.claim_answered(&key_of("s"), "approved claim version 0123456789ab for `s`".into());
        assert_eq!(app.status.as_deref(), Some("approved claim version 0123456789ab for `s`"));
        assert_eq!(press(&mut app, '3'), None);
        assert_eq!(app.status.as_deref(), Some("no action 3"));
    }

    #[test]
    fn two_drops_only_after_a_confirm() {
        let mut app = new_app();
        open_one(&mut app);
        assert_eq!(press(&mut app, '2'), None, "nothing sent yet");
        let Modal::Confirm(view) = &app.modal else { panic!("a confirm") };
        assert_eq!(view.question, "Drop pending claim version 0123456789ab of s?");
        for no in [KeyCode::Char('n'), KeyCode::Esc] {
            app.on_key(key(no));
            assert!(matches!(app.modal, Modal::None));
            assert_eq!(app.take_pending_claim(), None, "{no:?}: kept");
            app.on_key(key(KeyCode::Char('2')));
        }
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_claim(), sent(ClaimAnswer::Drop));
        assert_eq!(app.status.as_deref(), Some("dropping claim version 0123456789ab of `s`…"));
    }

    #[test]
    fn one_answer_in_flight_per_version_whatever_its_outcome() {
        let mut app = new_app();
        open_one(&mut app);
        assert_eq!(press(&mut app, '1'), sent(ClaimAnswer::Approve));
        assert_eq!(press(&mut app, '1'), None, "a second press while it is answered is ignored");
        assert_eq!(press(&mut app, '2'), None, "nor does a drop ask");
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("still answering claim version 0123456789ab of `s`…"));
        app.claim_answered(&key_of("s"), "claim: needs devsandbox serve (down)".into());
        assert_eq!(app.status.as_deref(), Some("claim: needs devsandbox serve (down)"), "the unreachable line");
        assert_eq!(press(&mut app, '2'), None);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_claim(), sent(ClaimAnswer::Drop), "answerable again once it came back");
        app.claim_answered(&key_of("s"), "no pending claim version 0123456789ab of `s`".into());
        assert_eq!(press(&mut app, '1'), sent(ClaimAnswer::Approve), "a refusal clears it too");
    }

    #[test]
    fn a_version_answered_elsewhere_closes_and_loses_its_buttons() {
        let mut app = new_app();
        let mut inbox = open_one(&mut app);
        app.on_key(key(KeyCode::Char('2')));
        inbox.ask_sync(Source::Claim, 20, &[], &|_| AskEnd::Answered("approve".into()));
        app.set_inbox(inbox);
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_claim(), sent(ClaimAnswer::Drop), "a confirm already shown still sends: the daemon says it's gone");
        app.claim_answered(&key_of("s"), "no pending claim version 0123456789ab of `s`".into());
        assert!(buttons(&app).is_empty(), "{:?}", buttons(&app));
        assert_eq!(press(&mut app, '1'), None);
        assert_eq!(app.status.as_deref(), Some("claim version 0123456789ab of `s`: no longer pending"));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.status.as_deref(), Some("nothing left to answer"));
    }

    #[test]
    fn enter_neither_approves_nor_drops() {
        let mut app = new_app();
        open_one(&mut app);
        for code in [KeyCode::Enter, KeyCode::Char('d')] {
            app.on_key(key(code));
            assert_eq!(app.status.as_deref(), Some("answer it with [1] or [2]"), "{code:?}");
        }
        assert_eq!(app.take_pending_claim(), None);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_inbox(), []);
    }
}
