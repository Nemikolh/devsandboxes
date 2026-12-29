//! The Web UI tab and the pairing modal
//! (docs/architecture/dashboard/tabs-and-actions.md, *Tabs* and *Pairing
//! requests*): open pairing requests first, they want an answer, then the
//! paired web devices, under a panel for the web server the daemon runs.
//!
//! The host mirrors each pending request as an Inbox ask thread: its `1`
//! opens the request's modal, `2` denies it, and the tab bar counts and
//! `:pair` opens those threads, so nothing opens by itself over what the
//! user is doing. Approving takes the 6 digits the device shows, never a
//! yes, and at most one answer per request is in flight. A lost daemon
//! ([`App::pairings_lost`]) empties the list without saying requests ended.
//!
//! I/O-free: the lists and the web server's status come in through
//! [`App::set_web_devices`], [`App::set_pairings`] and
//! [`App::set_web_server`]; revokes, pairing answers and starts or stops go
//! out through [`App::take_pending_device_revoke`],
//! [`App::take_pending_pairing`] and [`App::take_pending_web`].

use crossterm::event::{KeyCode, KeyEvent};

use crate::daemon_config::{WebReach, WebReaches, reach_names};
use crate::inbox::ask::Source;
use crate::inbox::Thread;
use crate::serve::api::{PairingRequest, WebDevice, WebReachChoice, WebStatus};
use crate::tui::prompt::Prompt;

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebPower {
    Start(WebReaches),
    Stop,
}

pub const LAST_ERROR: &str = "last error: ";

pub const LOG_IN_NOTE: &str = "log in to add this machine's dashboard node to your tailnet";

pub const BOOT_NOTE: &str =
    "the web dashboard runs while the devsandbox daemon does; `devsandbox serve install` keeps it running after a reboot";

pub const NO_LAN: &str = "no network address a phone could reach";

pub const NODE_PENDING: &str = "on your tailnet once its node is ready";

fn pending_pairing(t: &Thread) -> bool {
    t.asks_from(Source::Pairing) && t.needs_you()
}

fn reach_label(reach: &str) -> Option<&'static str> {
    match reach.parse::<WebReach>().ok()? {
        WebReach::Local => Some("this machine only"),
        WebReach::Network => Some("plain HTTP on your network"),
        WebReach::Tailscale => Some("HTTPS on your tailnet"),
    }
}

fn reaches_shown(s: &WebStatus) -> String {
    s.reaches.join(", ")
}

fn reach_set(reaches: &[String]) -> WebReaches {
    reaches.iter().filter_map(|r| r.parse().ok()).collect()
}

fn reach_picker(s: &WebStatus, keep: Option<&str>, toggled: Option<(&[WebReachChoice], &[WebReachChoice])>) -> ConfirmModal {
    let mut choices = s.choices.clone();
    let changed = |reach: &str| {
        let (old, base) = toggled?;
        let was = old.iter().find(|o| o.reach == reach)?;
        base.iter().find(|b| b.reach == reach).filter(|b| b.on != was.on).map(|_| was.on)
    };
    for c in &mut choices {
        if let Some(on) = changed(&c.reach) {
            c.on = on;
        }
    }
    let at = |reach: &str| choices.iter().position(|c| c.reach == reach);
    let first_on = choices.iter().position(|c| c.on);
    let cursor = keep.and_then(at).or(first_on).unwrap_or(0);
    let question = match s.enabled {
        true => format!("Reach the web dashboard (on {} now) from:", reaches_shown(s)),
        false => "Start the web dashboard, reached from:".to_string(),
    };
    let body = reach_lines(&choices, cursor);
    ConfirmModal::new(question, body, Confirmed::WebReach { choices, base: s.choices.clone(), cursor })
}

pub(super) fn reach_lines(choices: &[WebReachChoice], cursor: usize) -> Vec<String> {
    let width = choices.iter().map(|c| c.reach.chars().count()).max().unwrap_or(0);
    choices
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mark = if i == cursor { '›' } else { ' ' };
            let check = if c.on { "[x]" } else { "[ ]" };
            let address = c.address.as_deref().unwrap_or("no address now");
            let mut line = format!("{mark} {check} {:<width$}  {address}", c.reach);
            match (c.available, c.why.as_deref()) {
                (true, None) => {}
                (true, Some(why)) => line.push_str(&format!(" · {why}")),
                (false, why) => line.push_str(&format!(" · {}", why.unwrap_or("not available now"))),
            }
            line
        })
        .collect()
}

pub(super) fn unavailable_why(c: &WebReachChoice) -> String {
    format!("{}: {}", c.reach, c.why.as_deref().unwrap_or("not available now"))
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
    }

    pub fn set_web_server(&mut self, status: Option<WebStatus>, boot_start: bool) {
        self.web_server = status;
        self.web_boot_start = boot_start;
        self.follow_web_qr();
        self.follow_web_reach();
    }

    pub fn web_server_lost(&mut self) {
        self.web_server = None;
        self.follow_web_qr();
        if let Modal::Confirm(view) = &self.modal
            && matches!(view.action, Confirmed::WebReach { .. } | Confirmed::WebStart { .. })
        {
            self.modal = Modal::None;
        }
    }

    fn web_running(&self) -> Option<WebReaches> {
        self.web_server.as_ref().filter(|s| s.enabled).map(|s| reach_set(&s.reaches))
    }

    fn follow_web_reach(&mut self) {
        let Modal::Confirm(view) = &self.modal else { return };
        let stale = match &view.action {
            Confirmed::WebReach { choices, base, cursor } => {
                let keep = choices.get(*cursor).map(|c| c.reach.clone());
                match self.web_server.as_ref().filter(|s| !s.choices.is_empty()) {
                    Some(s) => {
                        self.modal = Modal::Confirm(reach_picker(s, keep.as_deref(), Some((choices, base))));
                        return;
                    }
                    None => true,
                }
            }
            Confirmed::WebStart { running, .. } => *running != self.web_running(),
            _ => return,
        };
        if stale {
            self.modal = Modal::None;
            self.status = Some("the web dashboard changed: pick again".into());
        }
    }

    fn follow_web_qr(&mut self) {
        if let Modal::Qr(shown) = &self.modal {
            match self.web_qr_url().map(String::from) {
                Some(url) if &url != shown => self.modal = Modal::Qr(url),
                Some(_) => {}
                None => self.modal = Modal::None,
            }
        }
    }

    pub(super) fn show_web_qr(&mut self) {
        match self.web_qr_url().map(String::from) {
            Some(url) => self.modal = Modal::Qr(url),
            None if let Some(s) = self.web_server.as_ref().filter(|s| s.enabled) => {
                self.status = Some(match &s.error {
                    Some(e) => format!("no network address: no QR code ({LAST_ERROR}{e})"),
                    None => "no network address: no QR code".into(),
                });
            }
            None => self.status = Some("the web dashboard is off: s starts it".into()),
        }
    }

    pub(super) fn start_web_server(&mut self) {
        if self.web_server.as_ref().is_some_and(|s| s.enabled) {
            self.status = Some("the web dashboard is on already: e changes where it's reached, S stops it".into());
            return;
        }
        self.pick_web_reach();
    }

    pub(super) fn pick_web_reach(&mut self) {
        let Some(s) = self.web_server.as_ref().filter(|s| !s.choices.is_empty()) else {
            self.status = Some("the web dashboard's status isn't known yet".into());
            return;
        };
        self.modal = Modal::Confirm(reach_picker(s, None, None));
    }

    pub(super) fn web_reaches_picked(&mut self, choices: Vec<WebReachChoice>) {
        let on: Vec<&WebReachChoice> = choices.iter().filter(|c| c.on).collect();
        let reaches = match on.iter().map(|c| c.reach.parse::<WebReach>()).collect::<Result<WebReaches, _>>() {
            Ok(reaches) => reaches,
            Err(e) => {
                self.status = Some(format!("web start: {e}"));
                return;
            }
        };
        let running = self.web_running();
        if running.as_ref() == Some(&reaches) {
            self.modal = Modal::None;
            self.status = Some(format!("the web dashboard is reached from {} already", reach_names(&reaches)));
            return;
        }
        if let Some(c) = on.iter().find(|c| !c.available) {
            self.status = Some(unavailable_why(c));
            return;
        }
        if reaches.is_empty() {
            self.status = Some("at least one reach: space turns one on".into());
            return;
        }
        self.modal = Modal::None;
        self.status = None;
        let had_network = running.as_ref().is_some_and(|r| r.contains(&WebReach::Network));
        if !reaches.contains(&WebReach::Network) || had_network {
            self.web_start_confirmed(reaches);
            return;
        }
        let network = choices.iter().find(|c| c.reach == WebReach::Network.as_str());
        let mut body: Vec<String> = network.and_then(|c| c.address.as_deref()).map(|a| format!("  {a}")).into_iter().collect();
        body.push("  Plain HTTP: anyone who can watch the network can take a paired".into());
        body.push("  device's session, terminals included.".into());
        let question = match running {
            Some(_) => format!("Restart the web dashboard on {}?", reach_names(&reaches)),
            None => format!("Start the web dashboard on {}?", reach_names(&reaches)),
        };
        self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::WebStart { reaches, running }));
    }

    pub(super) fn web_start_confirmed(&mut self, reaches: WebReaches) {
        self.status = Some(format!("starting the web dashboard on {}…", reach_names(&reaches)));
        self.pending_web = Some(WebPower::Start(reaches));
    }

    pub(super) fn stop_web_server(&mut self) {
        let Some(s) = self.web_server.as_ref().filter(|s| s.enabled) else {
            self.status = Some("the web dashboard is off: s starts it".into());
            return;
        };
        let question = "Stop the web dashboard? Every browser loses it until it starts again.".to_string();
        let body = s.urls.iter().map(|url| format!("  {url}")).collect();
        self.modal = Modal::Confirm(ConfirmModal::new(question, body, Confirmed::WebStop));
    }

    pub(super) fn web_stop_confirmed(&mut self) {
        self.status = Some("stopping the web dashboard…".into());
        self.pending_web = Some(WebPower::Stop);
    }

    pub fn take_pending_web(&mut self) -> Option<WebPower> {
        self.pending_web.take()
    }

    pub fn web_qr_url(&self) -> Option<&str> {
        let s = self.web_server.as_ref().filter(|s| s.enabled)?;
        let at = |reach: WebReach| s.choices.iter().find(|c| c.on && c.reach == reach.as_str()).and_then(|c| c.address.as_deref());
        at(WebReach::Tailscale).or_else(|| at(WebReach::Network))
    }

    fn web_node(&self) -> Option<&WebReachChoice> {
        let s = self.web_server.as_ref().filter(|s| s.enabled)?;
        s.choices.iter().find(|c| c.on && c.reach == WebReach::Tailscale.as_str())
    }

    pub fn web_login_url(&self) -> Option<&str> {
        self.web_node()?.why.as_deref().and_then(crate::serve::web::login_url)
    }

    pub fn web_server_lines(&self) -> Vec<String> {
        let Some(s) = &self.web_server else { return Vec::new() };
        if !s.enabled {
            let shown = reaches_shown(s);
            let address = s.choices.iter().find(|c| c.reach == shown).and_then(|c| c.address.as_deref());
            let start = match (address, reach_label(&shown)) {
                (Some(address), Some(label)) => format!("off · s starts the web dashboard on {address} ({label})"),
                (Some(address), None) => format!("off · s starts the web dashboard on {address}"),
                (None, Some(label)) => format!("off · s starts the web dashboard ({label}, no address now)"),
                (None, None) if s.reaches.len() > 1 => format!("off · s starts the web dashboard ({shown})"),
                (None, None) => "off · s starts the web dashboard".to_string(),
            };
            return std::iter::once(start).chain(s.error.iter().map(|e| format!("last run failed: {e}"))).collect();
        }
        let state = match (s.running, &s.error) {
            (true, _) => "running".to_string(),
            (false, Some(e)) => format!("restarting ({}), {e}", s.restarts),
            (false, None) => "starting…".to_string(),
        };
        let mut lines = vec![format!("{state} · S stops it")];
        for c in s.choices.iter().filter(|c| c.on) {
            let Ok(reach) = c.reach.parse::<WebReach>() else { continue };
            let label = match reach {
                WebReach::Local => "this machine",
                WebReach::Network => "your network, plain HTTP",
                WebReach::Tailscale => "tailscale",
            };
            match (reach, c.address.as_deref(), c.why.as_deref()) {
                (_, Some(url), _) => lines.push(format!("{url}  {label}")),
                (WebReach::Network, None, _) => lines.push(NO_LAN.to_string()),
                (WebReach::Tailscale, None, Some(why)) => lines.push(match crate::serve::web::login_url(why) {
                    Some(url) => format!("{url}  {LOG_IN_NOTE}"),
                    None => why.to_string(),
                }),
                (WebReach::Tailscale, None, None) => lines.push(NODE_PENDING.to_string()),
                (WebReach::Local, None, _) => lines.push(format!("{label}: no address now")),
            }
        }
        if let (true, Some(e)) = (s.running, &s.error) {
            lines.push(format!("{LAST_ERROR}{e}"));
        }
        if !self.web_boot_start {
            lines.push(BOOT_NOTE.to_string());
        }
        lines
    }

    pub fn device_rows(&self) -> Vec<DeviceRow<'_>> {
        self.pairings.iter().map(DeviceRow::Pairing).chain(self.web_devices.iter().map(DeviceRow::Device)).collect()
    }

    fn selected_device_row(&self) -> Option<DeviceRow<'_>> {
        self.device_rows().into_iter().nth(self.selected[Tab::WebUi.index()])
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
            self.show_pairing(&p);
        }
    }

    pub(super) fn answer_pairing_ask(&mut self, t: &Thread, n: usize) {
        let id = t.key.clone().unwrap_or_default();
        if !t.awaits_answer() {
            self.status = Some(format!("pairing request {id}: no longer pending"));
            return;
        }
        let Some((answer, _)) = super::inbox::ask_answers(t).get(n).copied() else {
            self.status = Some(format!("no action {}", n + 1));
            return;
        };
        let Some(p) = self.pairings.iter().find(|p| p.id == id).cloned() else {
            self.status = Some(format!("pairing request {id} isn't listed: it ended, or the daemon is unreachable"));
            return;
        };
        match answer {
            "approve" => self.show_pairing(&p),
            _ => self.deny_pairing(p.id, p.name),
        }
    }

    pub(super) fn open_oldest_pairing(&mut self) {
        match self.inbox.threads().iter().filter(|t| pending_pairing(t)).map(|t| t.id).min() {
            Some(id) => self.open_inbox_thread(id),
            None => self.status = Some("no device is asking to pair".into()),
        }
    }

    fn show_pairing(&mut self, p: &PairingRequest) {
        self.modal = Modal::Pairing(PairingModal {
            id: p.id.clone(),
            name: p.name.clone(),
            address: p.address.clone(),
            digits: String::new(),
            error: None,
            checking: self.pairing_in_flight.contains(&p.id),
        });
    }

    pub(super) fn on_key_pairing(&mut self, key: KeyEvent) {
        let Modal::Pairing(m) = &mut self.modal else { return };
        if key.code == KeyCode::Esc {
            self.modal = Modal::None;
            return;
        }
        if m.checking {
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
                self.pairing_in_flight.insert(m.id.clone());
                self.pending_pairing = Some((m.id.clone(), m.name.clone(), PairingAnswer::Approve(m.digits.clone())));
            }
            KeyCode::Enter => m.error = Some(format!("type the {CODE_LEN} digits the device shows")),
            KeyCode::Char('d') => {
                let (id, name) = (m.id.clone(), m.name.clone());
                self.modal = Modal::None;
                self.deny_pairing(id, name);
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
                return;
            }
            (PairingOutcome::Failed(why), Some(m)) => {
                m.checking = false;
                m.error = Some(why);
                return;
            }
            (PairingOutcome::WrongCode(why), None) => self.status = Some(format!("{why}: its Inbox thread's [1] tries again")),
            (PairingOutcome::Failed(line) | PairingOutcome::Decided(line), _) => self.status = Some(line),
            (PairingOutcome::Gone, _) => self.status = Some("that pairing request ended".into()),
        }
        if matches!(&self.modal, Modal::Pairing(m) if m.id == id) {
            self.modal = Modal::None;
        }
    }

    pub fn pairing_note(&self) -> Option<String> {
        match self.inbox.threads().iter().filter(|t| pending_pairing(t)).count() {
            0 => None,
            1 => Some("1 device asking to pair (Inbox)".into()),
            n => Some(format!("{n} devices asking to pair (Inbox)")),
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
    use crate::daemon_config::{WebReach, WebReaches};
    use crate::inbox::Inbox;
    use crate::serve::api::{PairingRequest, WebDevice, WebReachChoice, WebStatus};
    use crate::tui::app::inbox::{pane_header, HeaderRow, InboxFocus};
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;
    use crate::tui::prompt::PromptAction;

    fn device(id: &str, name: &str) -> WebDevice {
        WebDevice { id: id.into(), name: name.into(), paired: 1, last_seen: 2, host_terminals: false }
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

    fn type_line(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn type_command(app: &mut App, line: &str) {
        app.on_key(key(KeyCode::Char(':')));
        type_line(app, line);
        app.on_key(key(KeyCode::Enter));
    }

    fn opened(pairings: Vec<PairingRequest>) -> App {
        let mut app = new_app();
        app.set_pairings(pairings);
        app.on_key(key(KeyCode::Char('6')));
        app.on_key(key(KeyCode::Enter));
        assert!(pairing_open(&app).is_some(), "enter on the first request opens its modal");
        app
    }

    fn with_pairing_threads(app: &mut App, keys: &[&str]) -> Inbox {
        let mut inbox = Inbox::default();
        pairing_asks(&mut inbox, keys);
        app.set_inbox(inbox.clone());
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

    #[test]
    fn the_web_ui_tab_is_always_listed_and_on_6() {
        let mut app = new_app();
        assert!(app.tabs().contains(&Tab::WebUi));
        app.on_key(key(KeyCode::Char('6')));
        assert_eq!(app.tab, Tab::WebUi);
        assert_eq!(Tab::WebUi.title(), "Web UI");
    }

    #[test]
    fn the_web_ui_tab_title_counts_the_paired_devices() {
        let mut app = new_app();
        assert_eq!(app.tab_title(Tab::WebUi), "Web UI", "none paired: no count");
        app.set_pairings(vec![pairing("P-1")]);
        assert_eq!(app.tab_title(Tab::WebUi), "Web UI", "a request isn't a device");
        app.set_web_devices(vec![device("D-1", "iPhone · Safari"), device("D-2", "Mac · Firefox")]);
        assert_eq!(app.tab_title(Tab::WebUi), "Web UI (2)");
        app.set_web_devices(Vec::new());
        assert_eq!(app.tab_title(Tab::WebUi), "Web UI");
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
        assert_eq!(pairing_open(&app), Some("P-1"));
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('d')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_device_revoke(), None);
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone · Safari".into(), PairingAnswer::Deny)));
        assert_eq!(app.status.as_deref(), Some("denying iPhone · Safari…"));
    }

    #[test]
    fn nothing_opens_by_itself() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        with_pairing_threads(&mut app, &["P-1"]);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('6')));
        app.on_key(key(KeyCode::Char('4')));
        app.set_pairings(vec![pairing("P-1"), pairing("P-2")]);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_pairing(), None);
    }

    #[test]
    fn the_field_takes_six_digits_only() {
        let mut app = opened(vec![pairing("P-1")]);
        type_line(&mut app, "48 2-9x");
        assert_eq!(modal(&app).digits, "4829", "no key is dropped: the user opened it");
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
        let mut app = opened(vec![pairing("P-1")]);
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
        assert!(matches!(app.modal, Modal::None), "nothing reopens it");
    }

    #[test]
    fn a_request_gone_or_vanishing_closes_the_modal() {
        let mut app = opened(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        app.pairing_answered("P-1", PairingOutcome::Gone);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("that pairing request ended"));

        let mut app = opened(vec![pairing("P-1")]);
        app.set_pairings(Vec::new());
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("pairing request from iPhone · Safari ended"));
    }

    #[test]
    fn d_denies_from_the_modal_and_nothing_else_opens() {
        let mut app = opened(vec![asking("P-1", "iPhone", 9), asking("P-2", "iPad", 3)]);
        assert_eq!(pairing_open(&app), Some("P-1"));
        app.on_key(key(KeyCode::Char('d')));
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone".into(), PairingAnswer::Deny)));
        assert_eq!(pairing_open(&app), None, "P-2 waits for the user");
        app.pairing_answered("P-1", PairingOutcome::Decided("denied iPhone".into()));
        assert_eq!((pairing_open(&app), app.status.as_deref()), (None, Some("denied iPhone")));
    }

    #[test]
    fn esc_closes_the_modal_and_the_request_stays_pending() {
        let mut app = opened(vec![pairing("P-1")]);
        type_line(&mut app, "48");
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_pairing(), None);
        assert_eq!(app.pairings.len(), 1, "still listed");
        app.set_pairings(vec![pairing("P-1")]);
        app.on_key(key(KeyCode::Char('j')));
        assert!(matches!(app.modal, Modal::None), "stays closed");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(modal(&app).digits, "", "reopened empty");
    }

    #[test]
    fn a_reopened_request_still_waits_for_its_answer_and_sends_no_second() {
        let mut app = opened(vec![pairing("P-1")]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Enter));
        assert!(modal(&app).checking, "reopened while its answer is out");
        type_line(&mut app, "111111d");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_pairing(), None);
        app.on_key(key(KeyCode::Esc));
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
    fn a_lost_daemon_closes_the_modal_quietly_and_forgets_the_answer_in_flight() {
        let mut app = opened(vec![asking("P-1", "iPhone", 9), asking("P-2", "iPad", 3)]);
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
        app.status = None;

        app.pairings_lost();
        assert!(matches!(app.modal, Modal::None) && app.pairings.is_empty());
        assert_eq!(app.status, None, "no request ended: the connection did");

        app.set_pairings(vec![asking("P-1", "iPhone", 20), asking("P-2", "iPad", 14)]);
        assert_eq!(pairing_open(&app), None, "nothing opens by itself after the reconnect");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(pairing_open(&app), Some("P-1"));
        assert!(!modal(&app).checking, "the lost answer isn't waited for");
        type_line(&mut app, "482913");
        app.on_key(key(KeyCode::Enter));
        assert!(app.take_pending_pairing().is_some());
    }

    #[test]
    fn a_pairing_threads_1_opens_its_modal_and_2_denies_it() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        with_pairing_threads(&mut app, &["P-1"]);
        type_command(&mut app, "pair");
        assert_eq!((app.tab, app.inbox.focus), (Tab::Inbox, InboxFocus::Thread));
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("P-1"));
        assert_eq!(buttons(&app), ["[1] Approve: type the code it shows ⌂", "[2] Deny ⌂"]);
        app.take_pending_inbox();

        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(pairing_open(&app), Some("P-1"));
        type_line(&mut app, "482913");
        assert_eq!(modal(&app).digits, "482913", "opened by the user: no key dropped");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone · Safari".into(), PairingAnswer::Approve("482913".into()))));
        app.on_key(key(KeyCode::Esc));
        assert_eq!((app.tab, app.inbox.focus), (Tab::Inbox, InboxFocus::Thread), "back on the thread");

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_pairing(), None);
        assert_eq!(app.status.as_deref(), Some("iPhone · Safari: already being answered"));
        app.pairing_answered("P-1", PairingOutcome::WrongCode("the code doesn't match".into()));
        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.take_pending_pairing(), Some(("P-1".into(), "iPhone · Safari".into(), PairingAnswer::Deny)));
        assert_eq!(app.status.as_deref(), Some("denying iPhone · Safari…"));
        assert_eq!(app.take_pending_inbox(), [], "no op on the thread");

        for (code, why) in [(KeyCode::Enter, "answer it with [1] or [2]"), (KeyCode::Char('o'), "devsandbox asks this: no instance to open")] {
            app.on_key(key(code));
            assert_eq!(app.status.as_deref(), Some(why), "{code:?}");
        }
        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.status.as_deref(), Some("no action 3"));
    }

    #[test]
    fn a_pairing_thread_the_daemon_no_longer_lists_or_closed_says_so() {
        let mut app = new_app();
        let mut inbox = with_pairing_threads(&mut app, &["P-1"]);
        type_command(&mut app, "pair");
        for c in ['1', '2'] {
            app.on_key(key(KeyCode::Char(c)));
            assert_eq!(app.status.as_deref(), Some("pairing request P-1 isn't listed: it ended, or the daemon is unreachable"));
        }
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_pairing(), None);

        app.set_pairings(vec![pairing("P-1")]);
        inbox.ask_sync(crate::inbox::ask::Source::Pairing, 20, &[], &|_| crate::inbox::AskEnd::Answered("deny".into()));
        app.set_inbox(inbox);
        assert!(buttons(&app).is_empty(), "{:?}", buttons(&app));
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.status.as_deref(), Some("pairing request P-1: no longer pending"));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.pairing_note(), None);
    }

    #[test]
    fn pair_opens_the_oldest_pending_pairing_thread_in_the_inbox() {
        let mut app = new_app();
        app.set_pairings(vec![pairing("P-1")]);
        type_command(&mut app, "pair");
        assert_eq!(app.status.as_deref(), Some("no device is asking to pair"), "the list isn't what it opens: the Inbox is");
        assert_eq!((app.tab, pairing_open(&app)), (Tab::Instances, None));

        let mut inbox = access_asks(&["R-1"]);
        pairing_asks(&mut inbox, &["P-1", "P-2", "P-3"]);
        inbox.ask_sync(crate::inbox::ask::Source::Pairing, 20, &[pairing_ask("P-2"), pairing_ask("P-3")], &|_| crate::inbox::AskEnd::Expired);
        app.set_inbox(inbox);
        type_command(&mut app, "pair");
        assert_eq!(app.tab, Tab::Inbox);
        assert_eq!(app.selected_inbox_thread().unwrap().key.as_deref(), Some("P-2"), "the oldest still pending, not an access ask");
        assert_eq!(app.inbox.focus, InboxFocus::Thread);
        assert!(matches!(app.modal, Modal::None), "the thread opens, not the modal");
        let read: Vec<u64> = app.take_pending_inbox().into_iter().filter_map(|op| if let crate::inbox::Op::MarkRead(id) = op { Some(id) } else { None }).collect();
        assert_eq!(read, [app.selected_inbox_thread().unwrap().id], "no other thread is marked read on the way");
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

    fn web(enabled: bool, running: bool, error: Option<&str>) -> WebStatus {
        WebStatus {
            enabled,
            running,
            pid: running.then_some(42),
            port: 7690,
            reaches: vec!["network".into()],
            choices: vec![
                choice("local", Some("http://127.0.0.1:7690/"), None),
                WebReachChoice { on: true, ..choice("network", Some("http://192.168.1.23:7690/"), None) },
            ],
            urls: vec!["http://192.168.1.23:7690/".into()],
            error: error.map(String::from),
            restarts: if error.is_some() { 3 } else { 0 },
        }
    }

    fn reach(s: &mut WebStatus, reaches: &[&str]) {
        s.reaches = reaches.iter().map(|r| r.to_string()).collect();
        for c in &mut s.choices {
            c.on = reaches.contains(&c.reach.as_str());
        }
        let on: Vec<String> = s.choices.iter().filter(|c| c.on).filter_map(|c| c.address.clone()).collect();
        s.urls = on;
    }

    fn choice(reach: &str, address: Option<&str>, why: Option<&str>) -> WebReachChoice {
        WebReachChoice { reach: reach.into(), on: false, available: why.is_none(), why: why.map(String::from), address: address.map(String::from) }
    }

    fn set(reaches: &[WebReach]) -> WebReaches {
        reaches.iter().copied().collect()
    }

    const PICKER_KEYS: &str = "↑↓ move · space on/off · enter apply · esc cancel";

    fn picker(app: &App) -> &ConfirmModal {
        match &app.modal {
            Modal::Confirm(view) if view.keys_hint() == PICKER_KEYS => view,
            _ => panic!("no reach picker"),
        }
    }

    fn confirm(app: &App) -> &ConfirmModal {
        match &app.modal {
            Modal::Confirm(view) if view.keys_hint() == "y/enter yes · n/esc no" => view,
            _ => panic!("no y/n"),
        }
    }

    fn on_devices(status: WebStatus) -> App {
        let mut app = new_app();
        app.on_key(key(KeyCode::Char('6')));
        app.set_web_server(Some(status), true);
        app
    }

    fn on_reaches(enabled: bool, reaches: &[&str]) -> WebStatus {
        let mut s = web(enabled, enabled, None);
        reach(&mut s, reaches);
        s
    }

    const TAILNET: &str = "https://devsandbox-mac.tail1.ts.net/";

    #[test]
    fn s_while_off_and_e_open_the_reach_picker_with_the_set_checked() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('s')));
        let view = picker(&app);
        assert_eq!(view.question, "Start the web dashboard, reached from:");
        assert_eq!(view.body, ["  [ ] local    http://127.0.0.1:7690/", "› [x] network  http://192.168.1.23:7690/"]);
        assert_eq!(view.choices(), "[space] on/off  [enter] apply  [esc] cancel");
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_web(), None);

        app.set_web_server(Some(on_reaches(false, &["local"])), true);
        app.on_key(key(KeyCode::Char('e')));
        assert_eq!(picker(&app).body[0], "› [x] local    http://127.0.0.1:7690/");
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(picker(&app).body[1], "› [ ] network  http://192.168.1.23:7690/");
        app.on_key(key(KeyCode::Char('q')));
        assert!(matches!(app.modal, Modal::None));

        let mut app = on_devices(on_reaches(true, &["local", "network"]));
        app.on_key(key(KeyCode::Char('s')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("the web dashboard is on already: e changes where it's reached, S stops it"));
        app.on_key(key(KeyCode::Char('e')));
        let view = picker(&app);
        assert_eq!(view.question, "Reach the web dashboard (on local, network now) from:");
        assert_eq!(view.body, ["› [x] local    http://127.0.0.1:7690/", "  [x] network  http://192.168.1.23:7690/"]);

        let mut app = new_app();
        app.on_key(key(KeyCode::Char('6')));
        app.on_key(key(KeyCode::Char('e')));
        assert!(matches!(app.modal, Modal::None), "not a config view");
        assert_eq!(app.status.as_deref(), Some("the web dashboard's status isn't known yet"));
    }

    #[test]
    fn space_toggles_and_enter_refuses_an_empty_set() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(picker(&app).body[1], "› [ ] network  http://192.168.1.23:7690/");
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), None);
        assert_eq!(app.status.as_deref(), Some("at least one reach: space turns one on"));
        picker(&app);

        app.on_key(key(KeyCode::Char('k')));
        assert_eq!(app.status, None, "a move clears the note");
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(picker(&app).body, ["› [x] local    http://127.0.0.1:7690/", "  [ ] network  http://192.168.1.23:7690/"]);
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None), "no network: no confirm");
        assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Local]))));
        assert_eq!(app.status.as_deref(), Some("starting the web dashboard on local…"));
        assert_eq!(app.take_pending_web(), None, "taken once");
    }

    #[test]
    fn an_unavailable_reach_is_greyed_and_cant_be_turned_on() {
        use crate::serve::web::CERTS_OFF;
        let mut status = web(false, false, None);
        status.choices.push(choice("tailscale", None, Some(CERTS_OFF)));
        let mut app = on_devices(status);
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Down));
        let view = picker(&app);
        assert_eq!(view.body[2], format!("› [ ] tailscale  no address now · {CERTS_OFF}"));
        assert_eq!((view.dimmed(1), view.dimmed(2)), (false, true));
        assert_eq!(view.hint(2), None, "dimmed whole");
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(picker(&app).body[2], format!("› [ ] tailscale  no address now · {CERTS_OFF}"), "still off");
        assert_eq!(app.status.as_deref(), Some(format!("tailscale: {CERTS_OFF}").as_str()));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.status, None);
        assert_eq!(picker(&app).body[0], "› [ ] local      http://127.0.0.1:7690/", "wraps around, aligned");

        let mut saved = web(false, false, None);
        saved.choices.push(choice("tailscale", None, Some(CERTS_OFF)));
        reach(&mut saved, &["tailscale"]);
        let mut app = on_devices(saved);
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), None, "on but unavailable: refused");
        assert_eq!(app.status.as_deref(), Some(format!("tailscale: {CERTS_OFF}").as_str()));
        app.on_key(key(KeyCode::Char(' ')));
        assert_eq!(picker(&app).body[2], format!("› [ ] tailscale  no address now · {CERTS_OFF}"), "turning it off is fine");
    }

    #[test]
    fn a_node_logging_in_or_connecting_is_still_a_reach_to_turn_on() {
        for why in ["log in at https://login.tailscale.com/a/1f2e3d", crate::serve::web::CONNECTING] {
            let mut status = web(false, false, None);
            status.choices.push(WebReachChoice { available: true, ..choice("tailscale", None, Some(why)) });
            reach(&mut status, &["local"]);
            let mut app = on_devices(status);
            app.on_key(key(KeyCode::Char('s')));
            app.on_key(key(KeyCode::Up));
            app.on_key(key(KeyCode::Char(' ')));
            let view = picker(&app);
            assert_eq!(view.body[2], format!("› [x] tailscale  no address now · {why}"));
            assert!(!view.dimmed(2), "{why}");
            assert_eq!(view.hint(2).map(|hint| &view.body[2][hint]), Some(format!(" · {why}").as_str()), "its why a hint");
            assert_eq!(view.hint(1), None);
            app.on_key(key(KeyCode::Enter));
            assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Local, WebReach::Tailscale]))), "{why}");
        }
    }

    #[test]
    fn network_confirms_plain_http_first() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Enter));
        let view = confirm(&app);
        assert_eq!(view.question, "Start the web dashboard on network?");
        assert_eq!(
            view.body,
            [
                "  http://192.168.1.23:7690/",
                "  Plain HTTP: anyone who can watch the network can take a paired",
                "  device's session, terminals included.",
            ]
        );
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.take_pending_web(), None);

        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Char('y')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Network]))));
        assert_eq!(app.status.as_deref(), Some("starting the web dashboard on network…"));
    }

    #[test]
    fn network_asks_only_when_newly_added() {
        let mut app = on_devices(web(true, true, None));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Char('k')));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None), "network on already: no confirm");
        assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Local, WebReach::Network]))));

        let mut app = on_devices(on_reaches(true, &["local"]));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        let view = confirm(&app);
        assert_eq!(view.question, "Restart the web dashboard on local, network?");
        assert_eq!(view.body.len(), 3, "the address and plain HTTP: {:?}", view.body);
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.take_pending_web(), None);
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Local, WebReach::Network]))));

        let mut app = on_devices(on_reaches(true, &["local", "network"]));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None), "dropping a reach: no confirm");
        assert_eq!(app.take_pending_web(), Some(WebPower::Start(set(&[WebReach::Network]))));
    }

    #[test]
    fn an_open_picker_follows_the_status_keeping_its_toggles_and_closes_with_the_daemon() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Char(' ')));
        let mut status = web(false, false, None);
        status.choices[0] = choice("local", Some("http://127.0.0.1:7690/"), Some("port 7690 is taken"));
        status.choices.insert(0, choice("tailscale", Some(TAILNET), None));
        app.set_web_server(Some(status), true);
        let view = picker(&app);
        assert_eq!(
            view.body,
            [
                format!("  [ ] tailscale  {TAILNET}"),
                "› [x] local      http://127.0.0.1:7690/ · port 7690 is taken".to_string(),
                "  [x] network    http://192.168.1.23:7690/".to_string(),
            ],
            "cursor and toggles kept"
        );
        assert!(view.dimmed(1));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), None, "now unavailable: refused");
        assert_eq!(app.status.as_deref(), Some("local: port 7690 is taken"));

        let mut gone = web(true, true, None);
        gone.choices[0] = choice("tailscale", Some(TAILNET), None);
        app.set_web_server(Some(gone), true);
        let view = picker(&app);
        assert_eq!(view.question, "Reach the web dashboard (on network now) from:");
        assert_eq!(view.body, [format!("  [ ] tailscale  {TAILNET}"), "› [x] network    http://192.168.1.23:7690/".to_string()], "local gone: on the first reach on");

        app.web_server_lost();
        assert!(matches!(app.modal, Modal::None));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), None);
    }

    #[test]
    fn a_rebuilt_picker_keeps_only_the_toggles_the_user_changed() {
        let mut status = web(false, false, None);
        status.choices.push(choice("tailscale", Some(TAILNET), None));
        let mut app = on_devices(status.clone());
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Char(' ')));
        reach(&mut status, &["tailscale"]);
        app.set_web_server(Some(status.clone()), true);
        let toggled = [
            "› [x] local      http://127.0.0.1:7690/".to_string(),
            "  [ ] network    http://192.168.1.23:7690/".to_string(),
            format!("  [x] tailscale  {TAILNET}"),
        ];
        assert_eq!(picker(&app).body, toggled, "local the user's, network and tailscale the new status's");

        reach(&mut status, &["network", "tailscale"]);
        app.set_web_server(Some(status), true);
        assert_eq!(picker(&app).body[1], "  [x] network    http://192.168.1.23:7690/", "untouched: follows each status");
        assert_eq!(picker(&app).body[0], toggled[0]);
    }

    #[test]
    fn the_running_set_with_an_unavailable_reach_applied_again_is_already_on() {
        let mut app = on_devices(on_tailnet(true, Some(crate::serve::web::CERTS_OFF)));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_web(), None);
        assert_eq!(app.status.as_deref(), Some("the web dashboard is reached from local, tailscale already"));
    }

    #[test]
    fn a_start_confirm_whose_premise_changed_closes() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Enter));
        confirm(&app);
        app.set_web_server(Some(web(false, false, Some("exited with status 1"))), true);
        confirm(&app);

        app.set_web_server(Some(on_reaches(true, &["local"])), true);
        assert!(matches!(app.modal, Modal::None), "started elsewhere");
        assert_eq!(app.status.as_deref(), Some("the web dashboard changed: pick again"));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_web(), None);

        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        assert!(confirm(&app).question.starts_with("Restart"));
        app.web_server_lost();
        assert!(matches!(app.modal, Modal::None));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_web(), None);
    }

    #[test]
    fn the_running_set_applied_again_changes_nothing() {
        let mut app = on_devices(web(true, true, None));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.take_pending_web(), None);
        assert_eq!(app.status.as_deref(), Some("the web dashboard is reached from network already"));

        let mut app = on_devices(on_reaches(true, &["local", "network"]));
        app.on_key(key(KeyCode::Char('e')));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Char(' ')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.take_pending_web(), None, "toggled back: the same set");
        assert_eq!(app.status.as_deref(), Some("the web dashboard is reached from local, network already"));
    }

    #[test]
    fn big_s_stops_the_server_after_a_yes() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('S')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("the web dashboard is off: s starts it"));

        let mut app = on_devices(on_reaches(true, &["local", "network"]));
        app.on_key(key(KeyCode::Char('S')));
        let Modal::Confirm(view) = &app.modal else { panic!("no confirm") };
        assert_eq!(view.question, "Stop the web dashboard? Every browser loses it until it starts again.");
        assert_eq!(view.body, ["  http://127.0.0.1:7690/", "  http://192.168.1.23:7690/"]);
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.take_pending_web(), None);
        app.on_key(key(KeyCode::Char('S')));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.take_pending_web(), None);
        app.on_key(key(KeyCode::Char('S')));
        app.on_key(key(KeyCode::Char('y')));
        assert_eq!(app.take_pending_web(), Some(WebPower::Stop));
        assert_eq!(app.status.as_deref(), Some("stopping the web dashboard…"));
    }

    #[test]
    fn s_and_big_s_are_the_web_ui_tab_s() {
        let mut app = new_app();
        app.set_web_server(Some(web(true, true, None)), true);
        app.on_key(key(KeyCode::Char('S')));
        assert!(!matches!(app.modal, Modal::Confirm(_)));
        assert_eq!(app.take_pending_web(), None);
    }

    #[test]
    fn the_server_lines_follow_its_state() {
        let mut app = on_devices(web(false, false, None));
        assert_eq!(
            app.web_server_lines(),
            ["off · s starts the web dashboard on http://192.168.1.23:7690/ (plain HTTP on your network)"]
        );
        assert_eq!(app.web_qr_url(), None, "no QR code while off");

        let mut no_lan = web(false, false, None);
        no_lan.choices[1].address = None;
        app.set_web_server(Some(no_lan), true);
        assert_eq!(app.web_server_lines(), ["off · s starts the web dashboard (plain HTTP on your network, no address now)"]);

        let mut failed = web(false, false, Some("cannot listen on 127.0.0.1 port 7690"));
        reach(&mut failed, &["local"]);
        app.set_web_server(Some(failed), true);
        assert_eq!(
            app.web_server_lines(),
            [
                "off · s starts the web dashboard on http://127.0.0.1:7690/ (this machine only)",
                "last run failed: cannot listen on 127.0.0.1 port 7690",
            ]
        );

        app.set_web_server(Some(web(true, false, None)), true);
        assert_eq!(app.web_server_lines(), ["starting… · S stops it", "http://192.168.1.23:7690/  your network, plain HTTP"]);
        assert_eq!(app.web_qr_url(), Some("http://192.168.1.23:7690/"));

        app.set_web_server(Some(web(true, false, Some("exited with status 1"))), true);
        assert_eq!(app.web_server_lines()[0], "restarting (3), exited with status 1 · S stops it");

        app.set_web_server(Some(web(true, true, None)), false);
        let lines = app.web_server_lines();
        assert_eq!(lines[0], "running · S stops it");
        assert_eq!(lines.last().map(String::as_str), Some(BOOT_NOTE), "not a boot service");

        app.set_web_server(Some(on_reaches(true, &["local", "network"])), true);
        assert_eq!(
            app.web_server_lines(),
            ["running · S stops it", "http://127.0.0.1:7690/  this machine", "http://192.168.1.23:7690/  your network, plain HTTP"],
            "every reach on, in order"
        );

        app.set_web_server(Some(on_reaches(true, &["local"])), true);
        assert_eq!(app.web_server_lines(), ["running · S stops it", "http://127.0.0.1:7690/  this machine"]);
        assert_eq!(app.web_qr_url(), None, "a loopback address only: no QR code");

        let mut no_lan = on_reaches(true, &["local", "network"]);
        no_lan.choices[1].address = None;
        no_lan.urls.truncate(1);
        app.set_web_server(Some(no_lan), true);
        assert_eq!(app.web_server_lines(), ["running · S stops it", "http://127.0.0.1:7690/  this machine", super::NO_LAN]);
        assert_eq!(app.web_qr_url(), None);

        let mut unserved = on_reaches(true, &["local"]);
        unserved.error = Some("the Tailscale sidecar exited: exit 1".into());
        app.set_web_server(Some(unserved), true);
        assert_eq!(
            app.web_server_lines(),
            ["running · S stops it", "http://127.0.0.1:7690/  this machine", "last error: the Tailscale sidecar exited: exit 1"],
            "running with an error: said under its addresses"
        );
    }

    const LOGIN: &str = "https://login.tailscale.com/a/1f2e3d";

    fn on_tailnet(enabled: bool, why: Option<&str>) -> WebStatus {
        let mut s = web(enabled, enabled, None);
        let available = why != Some(crate::serve::web::CERTS_OFF);
        s.choices.push(WebReachChoice { available, ..choice("tailscale", None, why) });
        reach(&mut s, &["local", "tailscale"]);
        s
    }

    #[test]
    fn the_server_lines_show_the_tailnet_nodes_state_and_login_link() {
        let login = format!("log in at {LOGIN}");
        let mut app = on_devices(on_tailnet(true, Some(&login)));
        assert_eq!(
            app.web_server_lines(),
            [
                "running · S stops it".to_string(),
                "http://127.0.0.1:7690/  this machine".into(),
                format!("{LOGIN}  log in to add this machine's dashboard node to your tailnet"),
            ]
        );
        assert_eq!(app.web_login_url(), Some(LOGIN));
        assert_eq!(app.web_qr_url(), None, "a login link is no address to pair from");

        for why in [crate::serve::web::CONNECTING, crate::serve::web::CERTS_OFF] {
            app.set_web_server(Some(on_tailnet(true, Some(why))), true);
            assert_eq!(app.web_server_lines().last().map(String::as_str), Some(why));
            assert_eq!(app.web_login_url(), None);
        }

        app.set_web_server(Some(on_tailnet(true, None)), true);
        assert_eq!(app.web_server_lines().last().map(String::as_str), Some(super::NODE_PENDING), "no report yet");
        app.set_web_server(Some(on_tailnet(false, Some(&login))), true);
        assert_eq!(app.web_login_url(), None, "off: nothing to log in");
        let mut elsewhere = on_tailnet(true, Some(&login));
        reach(&mut elsewhere, &["network"]);
        app.set_web_server(Some(elsewhere), true);
        assert_eq!(app.web_login_url(), None, "another reach runs");
    }

    #[test]
    fn the_qr_code_prefers_the_tailnet_then_the_network() {
        let mut ready = on_tailnet(true, None);
        ready.choices[2].address = Some(TAILNET.into());
        reach(&mut ready, &["local", "network", "tailscale"]);
        let mut app = on_devices(ready.clone());
        assert_eq!(app.web_server_lines()[3], format!("{TAILNET}  tailscale"));
        assert_eq!(app.web_qr_url(), Some(TAILNET));

        let mut logging_in = on_tailnet(true, Some("log in at https://login.tailscale.com/a/1"));
        reach(&mut logging_in, &["local", "network", "tailscale"]);
        app.set_web_server(Some(logging_in), true);
        assert_eq!(app.web_qr_url(), Some("http://192.168.1.23:7690/"), "the node not ready: the network");

        reach(&mut ready, &["local", "tailscale"]);
        app.set_web_server(Some(ready), true);
        assert_eq!(app.web_qr_url(), Some(TAILNET), "network off");
    }

    #[test]
    fn c_shows_the_qr_code_of_the_network_address_until_closed() {
        let mut app = on_devices(web(false, false, None));
        app.on_key(key(KeyCode::Char('c')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("the web dashboard is off: s starts it"));

        app.set_web_server(Some(on_reaches(true, &["local"])), true);
        app.on_key(key(KeyCode::Char('c')));
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.status.as_deref(), Some("no network address: no QR code"));
        let mut unserved = on_reaches(true, &["local"]);
        unserved.error = Some("the Tailscale sidecar exited: exit 1".into());
        app.set_web_server(Some(unserved), true);
        app.on_key(key(KeyCode::Char('c')));
        assert_eq!(app.status.as_deref(), Some("no network address: no QR code (last error: the Tailscale sidecar exited: exit 1)"));

        app.set_web_server(Some(web(true, true, None)), true);
        for close in [KeyCode::Esc, KeyCode::Char('q'), KeyCode::Enter, KeyCode::Char('c')] {
            app.on_key(key(KeyCode::Char('c')));
            assert!(matches!(&app.modal, Modal::Qr(url) if url == "http://192.168.1.23:7690/"));
            app.on_key(key(KeyCode::Char('j')));
            assert!(matches!(app.modal, Modal::Qr(_)), "other keys keep it");
            app.on_key(key(close));
            assert!(matches!(app.modal, Modal::None), "{close:?} closes it");
            assert!(!app.should_quit, "q closes, doesn't quit");
        }

        app.on_key(key(KeyCode::Char('c')));
        let mut moved = web(true, true, None);
        moved.choices[1].address = Some("http://10.0.0.9:7690/".into());
        moved.urls = vec!["http://10.0.0.9:7690/".into()];
        app.set_web_server(Some(moved), true);
        assert!(matches!(&app.modal, Modal::Qr(url) if url == "http://10.0.0.9:7690/"), "follows the address");
        app.set_web_server(Some(web(false, false, None)), true);
        assert!(matches!(app.modal, Modal::None), "stopped: closed");
        app.on_key(key(KeyCode::Char('c')));
        app.set_web_server(Some(web(true, true, None)), true);
        app.on_key(key(KeyCode::Char('c')));
        app.web_server_lost();
        assert!(matches!(app.modal, Modal::None), "daemon lost: closed");
    }

    #[test]
    fn a_lost_daemon_clears_the_server() {
        let mut app = on_devices(web(true, true, None));
        app.web_server_lost();
        assert!(app.web_server_lines().is_empty());
        assert_eq!(app.web_qr_url(), None);
        app.on_key(key(KeyCode::Char('S')));
        assert!(matches!(app.modal, Modal::None));
    }

    #[test]
    fn the_bar_counts_the_inboxs_pairing_threads_after_permission_requests() {
        let mut app = new_app();
        assert_eq!(app.attention_note(), None);
        app.set_pairings(vec![pairing("P-1")]);
        assert_eq!(app.attention_note(), None, "the Inbox is the one source, not the Web UI list");
        with_pairing_threads(&mut app, &["P-1"]);
        assert_eq!(app.attention_note().as_deref(), Some("1 device asking to pair (Inbox)"));
        let mut inbox = access_asks(&["R-1"]);
        pairing_asks(&mut inbox, &["P-1", "P-2"]);
        app.set_inbox(inbox);
        assert_eq!(
            app.attention_note().as_deref(),
            Some("1 permission request (Inbox) · 2 devices asking to pair (Inbox)")
        );
    }
}
