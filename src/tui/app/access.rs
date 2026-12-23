//! Permission requests (docs/architecture/dashboard/tabs-and-actions.md,
//! *Permission requests*), answered in the Inbox: the host mirrors each
//! pending request as an ask thread, whose numbered buttons come from its
//! `HostAsk`, never from anything a container wrote, and answer through
//! the registry's own decide (`access.decide`). At most one answer per
//! request is in flight. The Inbox is the one source: the tab bar counts
//! and `:access` opens its live access ask threads, so nothing opens by
//! itself over what the user is doing. The one exception is asked for: a
//! dashboard a popup's Open Inbox started opens on that request when its
//! Inbox first loads, and never later ([`App::open_request`]).
//!
//! I/O-free: an answer goes out through [`App::take_pending_decide`] and
//! its outcome comes back through [`App::access_answered`].

use crate::broker::asks::Answer;
use crate::inbox::ask::Source;
use crate::inbox::Thread;

use super::App;

fn pending_access(t: &Thread) -> bool {
    t.asks_from(Source::Access) && t.needs_you()
}

impl App {
    pub(super) fn answer_ask(&mut self, t: &Thread, n: usize) {
        let id = t.key.clone().unwrap_or_default();
        if !t.awaits_answer() {
            self.status = Some(format!("permission request {id}: no longer pending"));
            return;
        }
        let answer = super::inbox::ask_answers(t).get(n).and_then(|(marker, _)| Answer::parse(marker));
        let Some(answer) = answer.filter(|_| !id.is_empty()) else {
            self.status = Some(format!("no action {}", n + 1));
            return;
        };
        if !self.access_in_flight.insert(id.clone()) {
            self.status = Some(format!("still answering {id}…"));
            return;
        }
        self.status = Some(format!("answering {id}…"));
        self.pending_decide = Some((id, answer));
    }

    pub fn take_pending_decide(&mut self) -> Option<(String, Answer)> {
        self.pending_decide.take()
    }

    pub fn access_answered(&mut self, id: &str, line: String) {
        self.access_in_flight.remove(id);
        self.status = Some(line);
    }

    pub fn open_request(&mut self, id: String) {
        self.opening_request = Some(id);
    }

    pub fn inbox_not_loaded(&mut self, why: String) {
        self.opening_request = None;
        self.status = Some(why);
    }

    pub(super) fn open_requested(&mut self) {
        let Some(id) = self.opening_request.take() else { return };
        let keyed = self.inbox.threads().iter().find(|t| pending_access(t) && t.key.as_deref() == Some(id.as_str())).map(|t| t.id);
        match keyed {
            Some(thread) => self.open_inbox_thread(thread),
            None => self.open_oldest_access(),
        }
    }

    pub(super) fn open_oldest_access(&mut self) {
        match self.inbox.threads().iter().filter(|t| pending_access(t)).map(|t| t.id).min() {
            Some(id) => self.open_inbox_thread(id),
            None => self.status = Some("no pending permission requests".into()),
        }
    }

    pub fn access_note(&self) -> Option<String> {
        match self.inbox.threads().iter().filter(|t| pending_access(t)).count() {
            0 => None,
            1 => Some("1 permission request (Inbox)".into()),
            n => Some(format!("{n} permission requests (Inbox)")),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::broker::asks::Answer;
    use crate::inbox::{ask::Source, AccessAnswers, AskEnd, AskPut, Inbox, View};
    use crate::tui::app::inbox::{pane_header, HeaderRow, InboxFocus};
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    fn synced(live: &[AskPut], end: AskEnd) -> Inbox {
        let mut inbox = Inbox::default();
        inbox.ask_sync(Source::Access, 10, live, &|_| end.clone());
        inbox
    }

    fn open_one(app: &mut App, answers: AccessAnswers) -> Inbox {
        let inbox = synced(&[access_ask("R-1", answers)], AskEnd::Expired);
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

    fn press(app: &mut App, c: char) -> Option<(String, Answer)> {
        app.on_key(key(KeyCode::Char(c)));
        app.take_pending_decide()
    }

    fn type_command(app: &mut App, line: &str) {
        app.on_key(key(KeyCode::Char(':')));
        for c in line.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
        app.on_key(key(KeyCode::Enter));
    }

    #[test]
    fn an_open_request_shows_its_answers_and_a_number_answers_it() {
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Scope);
        assert_eq!(buttons(&app), ["[1] Once ⌂", "[2] This instance ⌂", "[3] Always ⌂", "[4] Deny ⌂"]);
        for (c, answer) in [('1', Answer::Once), ('2', Answer::Instance), ('3', Answer::Always), ('4', Answer::Deny)] {
            let mut app = new_app();
            open_one(&mut app, AccessAnswers::Scope);
            assert_eq!(press(&mut app, c), Some(("R-1".to_string(), answer)), "{c}");
            assert_eq!(app.status.as_deref(), Some("answering R-1…"));
            assert_eq!(app.take_pending_inbox(), [], "no op on the thread");
        }
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Scope);
        assert_eq!(press(&mut app, '5'), None);
        assert_eq!(app.status.as_deref(), Some("no action 5"));
    }

    #[test]
    fn neither_enter_nor_d_answers_it() {
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Scope);
        for code in [KeyCode::Enter, KeyCode::Char('d')] {
            app.status = None;
            app.on_key(key(code));
            assert_eq!(app.status.as_deref(), Some("answer it with [1]-[4]"), "{code:?}");
        }
        assert_eq!(app.take_pending_decide(), None);
        assert_eq!(app.take_pending_inbox(), []);
    }

    #[test]
    fn a_presence_request_takes_no_always() {
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Presence);
        assert_eq!(buttons(&app), ["[1] Once ⌂", "[2] This instance (this target) ⌂", "[3] Deny ⌂"]);
        assert_eq!(press(&mut app, '4'), None);
        assert_eq!(app.status.as_deref(), Some("no action 4"));
        assert_eq!(press(&mut app, '3'), Some(("R-1".to_string(), Answer::Deny)), "3 is deny, not always");
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Presence);
        assert_eq!(press(&mut app, '2'), Some(("R-1".to_string(), Answer::Instance)));
    }

    #[test]
    fn a_login_request_takes_confirm_or_deny_only() {
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Login);
        assert_eq!(buttons(&app), ["[1] Confirm (store the tokens) ⌂", "[2] Deny ⌂"]);
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.status.as_deref(), Some("answer it with [1] or [2]"));
        assert_eq!(press(&mut app, '3'), None);
        assert_eq!(app.status.as_deref(), Some("no action 3"));
        assert_eq!(press(&mut app, '1'), Some(("R-1".to_string(), Answer::Once)), "confirm is once, no name");
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Login);
        assert_eq!(press(&mut app, '2'), Some(("R-1".to_string(), Answer::Deny)));
    }

    #[test]
    fn one_answer_in_flight_per_request() {
        let mut app = new_app();
        open_one(&mut app, AccessAnswers::Scope);
        assert_eq!(press(&mut app, '1'), Some(("R-1".to_string(), Answer::Once)));
        assert_eq!(press(&mut app, '1'), None, "a second press while R-1 is answered is ignored");
        assert_eq!(press(&mut app, '4'), None);
        assert_eq!(app.status.as_deref(), Some("still answering R-1…"));
        app.access_answered("R-1", "R-1: no pending request `R-1`".into());
        assert_eq!(app.status.as_deref(), Some("R-1: no pending request `R-1`"), "the reply's line");
        assert_eq!(press(&mut app, '4'), Some(("R-1".to_string(), Answer::Deny)), "answerable again once it came back");
    }

    #[test]
    fn a_request_answered_elsewhere_closes_and_loses_its_buttons() {
        let mut app = new_app();
        let mut inbox = open_one(&mut app, AccessAnswers::Scope);
        assert_eq!(app.access_note().as_deref(), Some("1 permission request (Inbox)"));
        inbox.ask_sync(Source::Access, 20, &[], &|_| AskEnd::Answered("once".into()));
        app.set_inbox(inbox);
        app.take_pending_inbox();
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("R-1"), "still shown");
        assert!(buttons(&app).is_empty(), "{:?}", buttons(&app));
        assert_eq!(app.access_note(), None);
        assert_eq!(press(&mut app, '1'), None);
        assert_eq!(app.status.as_deref(), Some("permission request R-1: no longer pending"));
        for code in [KeyCode::Enter, KeyCode::Char('d')] {
            app.on_key(key(code));
            assert_eq!(app.status.as_deref(), Some("nothing left to answer"), "{code:?}");
        }
        assert_eq!(app.take_pending_decide(), None);
        assert_eq!(app.take_pending_inbox(), []);
    }

    #[test]
    fn the_bar_counts_the_inboxs_pending_requests() {
        let mut app = new_app();
        assert_eq!(app.access_note(), None);
        let mut inbox = access_asks(&["R-1", "R-2"]);
        app.set_inbox(inbox.clone());
        assert_eq!(app.access_note().as_deref(), Some("2 permission requests (Inbox)"));
        inbox.archive_owner("d-id");
        app.set_inbox(inbox);
        assert_eq!(app.access_note(), None, "an archived one asks for nothing: its sandbox is gone");
    }

    #[test]
    fn access_opens_the_oldest_pending_request_in_the_inbox() {
        let mut app = new_app();
        type_command(&mut app, "access");
        assert_eq!(app.status.as_deref(), Some("no pending permission requests"));
        assert_eq!(app.tab, Tab::Instances);

        let mut inbox = access_asks(&["R-1", "R-2", "R-3"]);
        inbox.ask_sync(Source::Access, 20, &[access_ask("R-2", AccessAnswers::Scope), access_ask("R-3", AccessAnswers::Scope)], &|_| {
            AskEnd::Expired
        });
        app.set_inbox(inbox);
        app.inbox.view = View::Done;
        type_command(&mut app, "access");
        assert_eq!(app.tab, Tab::Inbox);
        assert_eq!(app.inbox.view, View::NeedsYou, "a view that hides it gives way");
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("R-2"), "the oldest still pending");
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        assert!(!app.selected_inbox_thread().unwrap().unread, "read as any opened thread");
        let opened = app.selected_inbox_thread().unwrap().id;
        let read: Vec<u64> = app.take_pending_inbox().into_iter().filter_map(|op| if let crate::inbox::Op::MarkRead(id) = op { Some(id) } else { None }).collect();
        assert_eq!(read, [opened], "no other thread is marked read on the way");
        assert_eq!(press(&mut app, '2'), Some(("R-2".to_string(), Answer::Instance)));

        app.inbox.view = View::All;
        app.on_key(key(KeyCode::Esc));
        type_command(&mut app, "access");
        assert_eq!(app.inbox.view, View::All, "a view that shows it stays");
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("R-2"));
    }

    #[test]
    fn a_request_from_a_popup_opens_once_its_inbox_arrives() {
        let mut app = new_app();
        app.open_request("R-2".into());
        assert_eq!(app.tab, Tab::Instances, "no inbox yet");
        let inbox = access_asks(&["R-1", "R-2", "R-3"]);
        app.set_inbox(inbox.clone());
        assert_eq!(app.tab, Tab::Inbox);
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("R-2"));
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        assert_eq!(app.status, None);
        app.set_tab(Tab::Instances);
        app.set_inbox(inbox);
        assert_eq!(app.tab, Tab::Instances, "once");
    }

    #[test]
    fn a_request_gone_from_a_popup_opens_the_oldest_pending_one_or_says_none_is() {
        let mut app = new_app();
        app.open_request("R-9".into());
        app.set_inbox(access_asks(&["R-1", "R-2"]));
        assert_eq!((app.tab, app.selected_inbox_thread().unwrap().key.as_deref()), (Tab::Inbox, Some("R-1")), "not found");

        let mut app = new_app();
        app.open_request("R-1".into());
        let mut inbox = access_asks(&["R-1", "R-2"]);
        inbox.ask_sync(Source::Access, 20, &[access_ask("R-2", AccessAnswers::Scope)], &|_| AskEnd::Answered("once".into()));
        app.set_inbox(inbox);
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("R-2"), "answered since");

        let mut app = new_app();
        app.open_request("R-1".into());
        app.set_inbox(Inbox::default());
        assert_eq!((app.tab, app.status.as_deref()), (Tab::Instances, Some("no pending permission requests")));
    }

    #[test]
    fn a_request_from_a_popup_is_dropped_when_the_first_inbox_load_fails() {
        let mut app = new_app();
        app.open_request("R-1".into());
        app.inbox_not_loaded("inbox not loaded: bad".into());
        assert_eq!(app.status.as_deref(), Some("inbox not loaded: bad"));
        app.set_inbox(access_asks(&["R-1"]));
        assert_eq!(app.tab, Tab::Instances, "never later, over what the user is doing");
    }

    #[test]
    fn nothing_opens_by_itself() {
        let mut app = new_app();
        app.set_inbox(access_asks(&["R-1"]));
        app.on_key(key(KeyCode::Down));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.tab, Tab::Instances);
        assert_eq!(app.take_pending_decide(), None);
    }
}
