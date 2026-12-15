//! The Devices tab and the pairing modal
//! (docs/architecture/dashboard/tabs-and-actions.md, *Tabs* and *Pairing
//! requests*): open pairing requests first, they want an answer, then the
//! paired web devices. A revoke asks first, a rename goes through the `:`
//! prompt's `device-rename`.
//!
//! A pairing request opens its modal by itself the way a permission
//! request does (`App::open_access`, which tries permission requests
//! first: they hold a sandbox's call), one at a time, oldest first. Keys
//! typed within [`super::access::ANSWER_GUARD`] of it opening are dropped,
//! so a keystroke meant for something else never lands in the code field.
//! Approving takes the 6 digits the device shows, never a yes.
//!
//! At most one answer per request is in flight (`pairing_in_flight`, kept
//! apart from the modal so a reopened one still waits for it). A lost
//! daemon ([`App::pairings_lost`]) empties the list without saying requests
//! ended and keeps the put-off ones put off for after the reconnect.
//!
//! I/O-free: the lists come in through [`App::set_web_devices`] and
//! [`App::set_pairings`], a revoke goes out through
//! [`App::take_pending_device_revoke`], a pairing answer through
//! [`App::take_pending_pairing`] and back through [`App::pairing_answered`],
//! a rename as a `pending_action`.

use crossterm::event::{KeyCode, KeyEvent};

use crate::serve::api::{PairingRequest, WebDevice};
use crate::tui::prompt::Prompt;

use super::access::ANSWER_GUARD;
use super::view::{ConfirmModal, Confirmed};
use super::{App, Modal, Tab};

pub const CODE_LEN: usize = 6;

pub enum DeviceRow<'a> {
    Pairing(&'a PairingRequest),
    Device(&'a WebDevice),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingAnswer {
    Approve(String),
    Deny,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairingOutcome {
    Decided(String),
    WrongCode(String),
    Gone,
    Failed(String),
}

pub struct PairingModal {
    pub id: String,
    pub name: String,
    pub address: String,
    pub digits: String,
    pub error: Option<String>,
    pub checking: bool,
}

impl App {
    pub fn set_web_devices(&mut self, devices: Vec<WebDevice>) {
        self.web_devices = devices;
        self.clamp_selection();
    }

    pub fn set_pairings(&mut self, pairings: Vec<PairingRequest>) {
        self.pairing_quiet.retain(|id| pairings.iter().any(|p| &p.id == id));
        self.pairing_in_flight.retain(|id| pairings.iter().any(|p| &p.id == id));
        self.pairings = pairings;
        self.clamp_selection();
        if let Modal::Pairing(m) = &self.modal
            && !self.pairings.iter().any(|p| p.id == m.id)
        {
            if !m.checking {
                self.status = Some(format!("pairing request from {} ended", m.name));
            }
            self.modal = Modal::None;
        }
        self.open_access();
    }

    pub fn device_rows(&self) -> Vec<DeviceRow<'_>> {
        self.pairings.iter().map(DeviceRow::Pairing).chain(self.web_devices.iter().map(DeviceRow::Device)).collect()
    }

    fn selected_device_row(&self) -> Option<DeviceRow<'_>> {
        self.device_rows().into_iter().nth(self.selected[Tab::Devices.index()])
    }

    pub(super) fn revoke_selected_device(&mut self) {
        let modal = match self.selected_device_row() {
            Some(DeviceRow::Device(d)) => {
                let question = format!("Revoke {}? Its browser is let in no more.", d.name);
                let action = Confirmed::DeviceRevoke { id: d.id.clone(), name: d.name.clone() };
                ConfirmModal::new(question, vec![format!("  device  {}", d.id)], action)
            }
            Some(DeviceRow::Pairing(p)) => {
                let (id, name) = (p.id.clone(), p.name.clone());
                self.deny_pairing(id, name);
                return;
            }
            None => return,
        };
        self.modal = Modal::Confirm(modal);
    }

    pub(super) fn device_revoke_confirmed(&mut self, id: String, name: String) {
        self.status = Some(format!("revoking {name}…"));
        self.pending_device_revoke = Some((id, name));
    }

    pub fn take_pending_device_revoke(&mut self) -> Option<(String, String)> {
        self.pending_device_revoke.take()
    }

    pub(super) fn open_device_rename_prompt(&mut self) {
        let Some(DeviceRow::Device(d)) = self.selected_device_row() else {
            return;
        };
        let line = format!("device-rename {} ", d.id);
        self.status = None;
        self.prompt = Some(Prompt::with_input(crate::tui::prompt::load_history(), line));
    }

    pub(super) fn pair_selected_request(&mut self) {
        if let Some(DeviceRow::Pairing(p)) = self.selected_device_row() {
            let p = p.clone();
            self.pairing_quiet.remove(&p.id);
            self.show_pairing(&p);
        }
    }

    fn oldest_pairing(&self, quiet_too: bool) -> Option<PairingRequest> {
        self.pairings
            .iter()
            .filter(|p| quiet_too || !self.pairing_quiet.contains(&p.id))
            .min_by_key(|p| std::cmp::Reverse(p.age))
            .cloned()
    }

    pub(super) fn open_pairing(&mut self) {
        if let Some(p) = self.oldest_pairing(false) {
            self.show_pairing(&p);
            self.pairing_guard = self.clock.map(|now| now + ANSWER_GUARD);
        }
    }

    pub(super) fn reopen_pairing(&mut self) {
        match self.oldest_pairing(true) {
            Some(p) => {
                self.pairing_quiet.remove(&p.id);
                self.show_pairing(&p);
            }
            None => self.status = Some("no device is asking to pair".into()),
        }
    }

    fn show_pairing(&mut self, p: &PairingRequest) {
        self.pairing_guard = None;
        self.modal = Modal::Pairing(PairingModal {
            id: p.id.clone(),
            name: p.name.clone(),
            address: p.address.clone(),
            digits: String::new(),
            error: None,
            checking: self.pairing_in_flight.contains(&p.id),
        });
    }

    fn pairing_guarded(&self) -> bool {
        matches!((self.pairing_guard, self.clock), (Some(until), Some(now)) if now < until)
    }

    pub(super) fn on_key_pairing(&mut self, key: KeyEvent) {
        let guarded = self.pairing_guarded();
        let Modal::Pairing(m) = &mut self.modal else { return };
        if key.code == KeyCode::Esc {
            let (id, name) = (m.id.clone(), m.name.clone());
            self.modal = Modal::None;
            self.pairing_quiet.insert(id);
            self.status = Some(format!("{name} put off: :pair reopens it"));
            self.open_access();
            return;
        }
        if m.checking || guarded {
            return;
        }
        match key.code {
            KeyCode::Char(c) if c.is_ascii_digit() => {
                if m.digits.len() < CODE_LEN {
                    m.digits.push(c);
                }
                m.error = None;
            }
            KeyCode::Backspace => {
                m.digits.pop();
            }
            KeyCode::Enter if m.digits.len() == CODE_LEN => {
                m.checking = true;
                m.error = None;
                self.pairing_quiet.insert(m.id.clone());
                self.pairing_in_flight.insert(m.id.clone());
                self.pending_pairing = Some((m.id.clone(), m.name.clone(), PairingAnswer::Approve(m.digits.clone())));
            }
            KeyCode::Enter => m.error = Some(format!("type the {CODE_LEN} digits the device shows")),
            KeyCode::Char('d') => {
                let (id, name) = (m.id.clone(), m.name.clone());
                self.modal = Modal::None;
                self.deny_pairing(id, name);
                self.open_access();
            }
            _ => {}
        }
    }

    fn deny_pairing(&mut self, id: String, name: String) {
        if self.pairing_in_flight.contains(&id) {
            self.status = Some(format!("{name}: already being answered"));
            return;
        }
        self.status = Some(format!("denying {name}…"));
        self.pairing_quiet.insert(id.clone());
        self.pairing_in_flight.insert(id.clone());
        self.pending_pairing = Some((id, name, PairingAnswer::Deny));
    }

    pub fn pairings_lost(&mut self) {
        self.pairings.clear();
        self.pairing_in_flight.clear();
        if matches!(self.modal, Modal::Pairing(_)) {
            self.modal = Modal::None;
        }
        self.clamp_selection();
    }

    pub fn take_pending_pairing(&mut self) -> Option<(String, String, PairingAnswer)> {
        self.pending_pairing.take()
    }

    pub fn pairing_answered(&mut self, id: &str, outcome: PairingOutcome) {
        self.pairing_in_flight.remove(id);
        let open = match &mut self.modal {
            Modal::Pairing(m) if m.id == id => Some(m),
            _ => None,
        };
        match (outcome, open) {
            (PairingOutcome::WrongCode(why), Some(m)) => {
                m.checking = false;
                m.digits.clear();
                m.error = Some(why);
                self.pairing_quiet.remove(id);
                return;
            }
            (PairingOutcome::Failed(why), Some(m)) => {
                m.checking = false;
                m.error = Some(why);
                return;
            }
            (PairingOutcome::WrongCode(why), None) => self.status = Some(format!("{why}: :pair to try again")),
            (PairingOutcome::Failed(line), _) => self.status = Some(line),
            (PairingOutcome::Decided(line), _) => {
                self.pairing_quiet.insert(id.to_string());
                self.status = Some(line);
            }
            (PairingOutcome::Gone, _) => {
                self.pairing_quiet.insert(id.to_string());
                self.status = Some("that pairing request ended".into());
            }
        }
        if matches!(&self.modal, Modal::Pairing(m) if m.id == id) {
            self.modal = Modal::None;
        }
        self.open_access();
    }

    pub fn pairing_note(&self) -> Option<String> {
        match self.pairings.len() {
            0 => None,
            1 => Some("1 device asking to pair (:pair)".into()),
            n => Some(format!("{n} devices asking to pair (:pair)")),
        }
    }

    pub fn attention_note(&self) -> Option<String> {
        match (self.access_note(), self.pairing_note()) {
            (Some(a), Some(p)) => Some(format!("{a} · {p}")),
            (a, p) => a.or(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::serve::api::{PairingRequest, WebDevice};
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;
    use crate::tui::prompt::PromptAction;

    fn device(id: &str, name: &str) -> WebDevice {
        WebDevice { id: id.into(), name: name.into(), paired: 1, last_seen: 2 }
    }

    fn pairing(id: &str) -> PairingRequest {
        PairingRequest { id: id.into(), name: "iPhone · Safari".into(), address: "10.0.0.2".into(), age: 5 }
    }

    fn devices_app() -> App {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        app.on_key(key(KeyCode::Esc));
        app.set_web_devices(vec![device("D-1", "Mac · Firefox"), device("D-2", "iPad")]);
        app.on_key(key(KeyCode::Char('6')));
        app
    }

    fn asking(id: &str, name: &str, age: u64) -> PairingRequest {
        PairingRequest { id: id.into(), name: name.into(), address: "10.0.0.2".into(), age }
    }

    fn modal(app: &App) -> &PairingModal {
        match &app.modal {
            Modal::Pairing(m) => m,
            _ => panic!("no pairing modal"),
        }
    }

    fn pairing_open(app: &App) -> Option<&str> {
        match &app.modal {
            Modal::Pairing(m) => Some(m.id.as_str()),
            _ => None,
        }
    }

    fn access_request(id: &str) -> crate::serve::api::AccessRequest {
        serde_json::from_value(serde_json::json!({
            "id": id, "instance": "web-1", "instance_id": "i1", "sandbox": "web", "credential": "c",
            "kind": "github", "scope": "pr.write", "repo": null, "method": "POST", "route": "/x",
            "opened_at": 1, "held": true, "waiting": 1,
        }))
        .unwrap()
    }

    fn type_line(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    #[test]
    fn the_devices_tab_is_always_listed_and_on_6() {
        let mut app = new_app();
        assert!(app.tabs().contains(&Tab::Devices));
        app.on_key(key(KeyCode::Char('6')));
        assert_eq!(app.tab, Tab::Devices);
        assert_eq!(Tab::Devices.title(), "Devices");
    }

    #[test]
    fn requests_come_first_and_the_lists_clamp_the_selection() {
        let mut app = devices_app();
        let ids = |app: &App| {
            app.device_rows()
                .iter()
                .map(|r| match r {
                    DeviceRow::Pairing(p) => p.id.clone(),
                    DeviceRow::Device(d) => d.id.clone(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&app), ["P-1", "D-1", "D-2"]);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 2);
        app.set_web_devices(vec![device("D-1", "Mac · Firefox")]);
        assert_eq!(app.selected(), 1);
        app.set_pairings(Vec::new());
        assert_eq!(app.selected(), 0);
        app.set_web_devices(Vec::new());
        assert_eq!(app.selected(), 0);
        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Char('r')));
        assert!(matches!(app.modal, Modal::None) && app.prompt.is_none(), "nothing to act on");
    }

    #[test]
    fn d_on_a_device_asks_and_y_queues_the_revoke() {
        let mut app = devices_app();
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('d')));
        let Modal::Confirm(view) = &app.modal else { panic!("no confirm") };
        assert_eq!(view.question, "Revoke Mac · Firefox? Its browser is let in no more.");
        app.on_key(key(KeyCode::Char('n')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_device_revoke(), None);

        app.on_key(key(KeyCode::Char('d')));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.take_pending_device_revoke(), None);

        app.on_key(key(KeyCode::Char('d')));
        app.set_pairings(vec![]);
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(
            app.take_pending_device_revoke(),
            Some(("D-1".into(), "Mac · Firefox".into())),
            "the device asked about, though the rows moved under the confirm"
        );
        assert_eq!(app.take_pending_device_revoke(), None, "taken once");
    }

    #[test]
    fn d_on_a_request_denies_it_and_enter_opens_its_modal() {
        let mut app = devices_app();
        app.on_key(key(KeyCode::Char('r')));
        assert!(app.prompt.is_none(), "a request has no name to change");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(pairing_open(&app), Some("P-1"), "enter opens it, put off or not");
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_device_revoke(), None);
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone · Safari".into(), PairingAnswer::Deny)));
        assert_eq!(app.status.as_deref(), Some("denying iPhone · Safari…"));
    }

    #[test]
    fn a_request_opens_its_modal_when_idle_only() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        assert_eq!(pairing_open(&app), Some("P-1"));

        let mut app = new_app();
        app.on_key(key(KeyCode::Char(':')));
        app.set_pairings(vec![pairing("P-1")]);
        assert!(matches!(app.modal, Modal::None), "not over the prompt");
        app.on_key(key(KeyCode::Esc));
        assert_eq!(pairing_open(&app), Some("P-1"), "once the prompt closes");

        let mut app = new_app();
        app.on_key(key(KeyCode::Char('?')));
        app.set_pairings(vec![pairing("P-1")]);
        assert!(matches!(app.modal, Modal::Help(_)), "not over another modal");

        let mut app = new_app();
        open_test_term(&mut app, "t", "devsandbox-t");
        app.set_pairings(vec![pairing("P-1")]);
        assert!(matches!(app.modal, Modal::None), "not over a focused terminal");
    }

    #[test]
    fn keys_right_after_it_opens_by_itself_are_dropped() {
        let mut app = new_app();
        let t0 = std::time::Instant::now();
        app.set_clock(t0);
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "12d");
        assert_eq!(app.take_pending_pairing(), None);
        assert_eq!(modal(&app).digits, "");
        app.set_clock(t0 + super::ANSWER_GUARD);
        type_line(&mut app, "12");
        assert_eq!(modal(&app).digits, "12");
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        type_line(&mut app, "3");
        assert_eq!(modal(&app).digits, "3", ":pair isn't guarded");
    }

    #[test]
    fn the_field_takes_six_digits_only() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "48 2-9x");
        assert_eq!(modal(&app).digits, "4829");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_pairing(), None, "fewer than 6: nothing sent");
        assert_eq!(modal(&app).error.as_deref(), Some("type the 6 digits the device shows"));
        app.on_key(key(KeyCode::Backspace));
        type_line(&mut app, "91378");
        assert_eq!(modal(&app).digits, "482913", "capped at 6");
        assert_eq!(modal(&app).error, None);
    }

    #[test]
    fn enter_approves_with_the_code_and_a_wrong_one_keeps_the_modal() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        let sent = ("P-1".to_string(), "iPhone · Safari".to_string(), PairingAnswer::Approve("482913".into()));
        assert_eq!(app.take_pending_pairing(), Some(sent));
        assert!(modal(&app).checking);
        type_line(&mut app, "1d");
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(app.take_pending_pairing(), None, "keys wait for the answer");
        assert_eq!(modal(&app).digits, "482913");

        app.pairing_answered("P-1", PairingOutcome::WrongCode("the code doesn't match".into()));
        let m = modal(&app);
        assert_eq!((m.checking, m.digits.as_str(), m.error.as_deref()), (false, "", Some("the code doesn't match")));

        type_line(&mut app, "111111");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.pairing_answered("P-1", PairingOutcome::Decided("paired iPhone · Safari as D-1".into()));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("paired iPhone · Safari as D-1"));
        app.set_pairings(vec![pairing("P-1")]);
        assert!(matches!(app.modal, Modal::None), "answered: not reopened before the list drops it");
    }

    #[test]
    fn a_request_gone_or_vanishing_closes_the_modal() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        app.pairing_answered("P-1", PairingOutcome::Gone);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("that pairing request ended"));

        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        app.set_pairings(Vec::new());
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("pairing request from iPhone · Safari ended"));
    }

    #[test]
    fn d_denies_from_the_modal_and_the_next_one_opens() {
        let mut app = new_app();
        app.set_pairings(vec![asking("P-2", "iPad", 3), asking("P-1", "iPhone", 9)]);
        assert_eq!(pairing_open(&app), Some("P-1"), "oldest first");
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone".into(), PairingAnswer::Deny)));
        assert_eq!(pairing_open(&app), Some("P-2"), "one at a time");
        app.pairing_answered("P-1", PairingOutcome::Decided("denied iPhone".into()));
        assert_eq!((pairing_open(&app), app.status.as_deref()), (Some("P-2"), Some("denied iPhone")));
    }

    #[test]
    fn esc_puts_it_off_until_pair() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("iPhone · Safari put off: :pair reopens it"));
        app.set_pairings(vec![pairing("P-1")]);
        app.on_key(key(KeyCode::Char('j')));
        assert!(matches!(app.modal, Modal::None), "stays put off");

        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(pairing_open(&app), Some("P-1"));
        app.on_key(key(KeyCode::Esc));

        app.set_pairings(Vec::new());
        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("no device is asking to pair"));
    }

    #[test]
    fn a_reopened_request_still_waits_for_its_answer_and_sends_no_second() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        assert!(modal(&app).checking, "reopened while its answer is out");
        type_line(&mut app, "111111d");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_pairing(), None);
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('6')));
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_pairing(), None, "no deny either");
        assert_eq!(app.status.as_deref(), Some("iPhone · Safari: already being answered"));

        app.on_key(key(KeyCode::Enter));
        app.pairing_answered("P-1", PairingOutcome::WrongCode("the code doesn't match".into()));
        assert!(!modal(&app).checking);
        type_line(&mut app, "111111");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some(), "answered: free to send again");
    }

    #[test]
    fn a_request_answered_while_reopened_doesnt_come_back_before_the_refetch() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        app.pairing_answered("P-1", PairingOutcome::Decided("paired iPhone · Safari as D-1".into()));
        assert!(matches!(app.modal, Modal::None), "not reopened while P-1 is still listed");
        app.set_pairings(vec![]);
        assert_eq!(app.status.as_deref(), Some("paired iPhone · Safari as D-1"));
    }

    #[test]
    fn a_lost_daemon_closes_quietly_and_keeps_put_off_requests_put_off() {
        let mut app = new_app();
        app.set_pairings(vec![asking("P-1", "iPhone", 9), asking("P-2", "iPad", 3)]);
        app.on_key(key(KeyCode::Esc));
        assert_eq!(pairing_open(&app), Some("P-2"));
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.status = None;

        app.pairings_lost();
        assert!(matches!(app.modal, Modal::None) && app.pairings.is_empty());
        assert_eq!(app.status, None, "no request ended: the connection did");

        app.set_pairings(vec![asking("P-1", "iPhone", 20), asking("P-2", "iPad", 14)]);
        assert_eq!(pairing_open(&app), None, "P-1 stays put off, P-2 was answered here");
        app.on_key(key(KeyCode::Char(':')));
        type_line(&mut app, "pair");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(pairing_open(&app), Some("P-1"));
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('6')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Enter));
        assert!(!modal(&app).checking, "the lost answer isn't waited for");
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
    }

    #[test]
    fn permission_requests_open_before_pairing_requests() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char(':')));
        app.set_pairings(vec![pairing("P-1"), pairing("P-2")]);
        app.set_access(vec![access_request("R-1")]);
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(&app.modal, Modal::Confirm(m) if m.access_id() == Some("R-1")), "the access one first");
        app.on_key(key(KeyCode::Esc));
        assert_eq!(pairing_open(&app), Some("P-2"), "then the pairing one not put off");
    }

    #[test]
    fn r_prefills_device_rename_and_enter_queues_a_multi_word_name() {
        let mut app = devices_app();
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('r')));
        assert_eq!(prompt(&app).input(), "device-rename D-2 ");
        type_line(&mut app, "my  old iPad");
        app.on_key(key(KeyCode::Enter));
        assert!(app.prompt.is_none());
        assert_eq!(app.take_pending_action(), Some(PromptAction::DeviceRename { id: "D-2".into(), name: "my old iPad".into() }));
    }

    #[test]
    fn the_bar_counts_pairing_requests_after_permission_ones() {
        let mut app = new_app();
        assert_eq!(app.attention_note(), None);
        app.set_pairings(vec![pairing("P-1")]);
        assert_eq!(app.attention_note().as_deref(), Some("1 device asking to pair (:pair)"));
        app.set_pairings(vec![pairing("P-1"), pairing("P-2")]);
        assert_eq!(app.attention_note().as_deref(), Some("2 devices asking to pair (:pair)"));
        app.access = vec![access_request("R-1")];
        assert_eq!(
            app.attention_note().as_deref(),
            Some("1 permission request (:access) · 2 devices asking to pair (:pair)")
        );
    }
}
