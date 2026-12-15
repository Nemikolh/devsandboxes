//! The Devices tab (docs/architecture/dashboard/tabs-and-actions.md,
//! *Tabs*): open pairing requests first, they want an answer, then the
//! paired web devices. A revoke asks first, a rename goes through the `:`
//! prompt's `device-rename`.
//!
//! I/O-free: the lists come in through [`App::set_web_devices`] and
//! [`App::set_pairings`], a revoke goes out through
//! [`App::take_pending_device_revoke`], a rename as a `pending_action`.

use crate::serve::api::{PairingRequest, WebDevice};
use crate::tui::prompt::Prompt;

use super::view::{ConfirmModal, Confirmed};
use super::{App, Modal, Tab};

pub enum DeviceRow<'a> {
    Pairing(&'a PairingRequest),
    Device(&'a WebDevice),
}

impl App {
    pub fn set_web_devices(&mut self, devices: Vec<WebDevice>) {
        self.web_devices = devices;
        self.clamp_selection();
    }

    pub fn set_pairings(&mut self, pairings: Vec<PairingRequest>) {
        self.pairings = pairings;
        self.clamp_selection();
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
            Some(DeviceRow::Pairing(_)) => {
                self.status = Some("approve it with `devsandbox web approve <code>`".into());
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

    pub fn pairing_note(&self) -> Option<String> {
        match self.pairings.len() {
            0 => None,
            1 => Some("1 device asking to pair (Devices tab)".into()),
            n => Some(format!("{n} devices asking to pair (Devices tab)")),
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
        app.set_web_devices(vec![device("D-1", "Mac · Firefox"), device("D-2", "iPad")]);
        app.on_key(key(KeyCode::Char('6')));
        app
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
    fn d_on_a_request_only_says_how_to_approve_it() {
        let mut app = devices_app();
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_device_revoke(), None);
        assert_eq!(app.status.as_deref(), Some("approve it with `devsandbox web approve <code>`"));
        app.on_key(key(KeyCode::Char('r')));
        assert!(app.prompt.is_none(), "a request has no name to change");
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
        assert_eq!(app.attention_note().as_deref(), Some("1 device asking to pair (Devices tab)"));
        app.set_pairings(vec![pairing("P-1"), pairing("P-2")]);
        assert_eq!(app.attention_note().as_deref(), Some("2 devices asking to pair (Devices tab)"));
        app.access = vec![serde_json::from_value(serde_json::json!({
            "id": "R-1", "instance": "web-1", "instance_id": "i1", "sandbox": "web", "credential": "c",
            "kind": "github", "scope": "pr.write", "repo": null, "method": "POST", "route": "/x",
            "opened_at": 1, "held": true, "waiting": 1,
        }))
        .unwrap()];
        assert_eq!(
            app.attention_note().as_deref(),
            Some("1 permission request (:access) · 2 devices asking to pair (Devices tab)")
        );
    }
}
