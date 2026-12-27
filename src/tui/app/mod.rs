//! Dashboard state machine. Deliberately free of terminal I/O so key handling
//! and selection logic stay unit-testable; `tui/mod.rs` owns the crossterm/ratatui
//! side and feeds decoded key events in here.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Mutex, Weak};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::data::{visible_nodes, Node, Snapshot};
#[cfg(test)]
use super::data::ContainerStatus;
use super::procs::ProcState;
use super::prompt::{Prompt, PromptAction};
use super::select::{Candidate, Region, RegionId, Selection};
use super::settings::Settings;
use super::term::{TermParser, TermTabs};

mod access;
mod actions;
mod claims;
mod command_line;
mod credentials;
mod forms;
mod identity;
mod inbox;
mod links;
mod missing_deps;
mod procs;
mod selection;
mod terminal;
mod thread_actions;
#[cfg(test)]
mod test_support;
mod tree;
mod view;
mod web_ui;

pub use crate::inbox::Thread;
pub use inbox::{
    chip, pane_feed, pane_header, short_age, title_of, HeaderRow, InboxFocus, InboxView, PaneLine, Tone,
    View,
};
pub use forms::{form_lines, form_title, forms_offset, pinned_forms, FormSpot};
pub use actions::{PendingDone, VerbEnd, not_yet_code};
pub use web_ui::{DeviceRow, PairingAnswer, PairingModal, PairingOutcome, WebPower, BOOT_NOTE, CODE_LEN, LAST_ERROR};
pub use thread_actions::GuardRefusal;
pub use claims::claim_key;
pub use credentials::{CredRow, DetailLine, Shade};
pub use identity::{IdentityOn, IdentityReq};
pub use procs::{PendingSessionRm, PendingSignal, Signal};
pub use selection::{copy_key_intercepted, Extract};
pub use terminal::{ExecCli, Redial};
pub use view::{
    BuildLogModal, ConfigKind, ConfigView, ConfirmModal, Fetch, HelpModal, Modal, Pane, Side, TextModal, BUILD_LOG_LINES,
    LOG_LINES,
};
use view::{col_near, divider_pct};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Instances,
    Services,
    Ports,
    Inbox,
    Machines,
    WebUi,
    Credentials,
}

impl Tab {
    pub const ALL: [Tab; 7] =
        [Tab::Instances, Tab::Services, Tab::Ports, Tab::Inbox, Tab::Machines, Tab::WebUi, Tab::Credentials];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Instances => "Instances",
            Tab::Services => "Services",
            Tab::Ports => "Ports",
            Tab::Inbox => "Inbox",
            Tab::Machines => "Machines",
            Tab::WebUi => "Web UI",
            Tab::Credentials => "Credentials",
        }
    }

    fn index(self) -> usize {
        match self {
            Tab::Instances => 0,
            Tab::Services => 1,
            Tab::Ports => 2,
            Tab::Inbox => 3,
            Tab::Machines => 4,
            Tab::WebUi => 5,
            Tab::Credentials => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Dashboard,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortRow {
    pub id: u64,
    pub local: String,
    pub target: String,
    pub process: Option<String>,
    pub state: String,
    pub conns: usize,
    pub configured: bool,
    pub open: bool,
    pub machine: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortRequest {
    pub instance: String,
    pub service: Option<String>,
    pub address: Option<String>,
    pub spec: String,
    pub machine: Option<String>,
    pub root: Option<String>,
}

pub struct App {
    pub dir: PathBuf,
    pub tab: Tab,
    selected: [usize; 7],
    table_offsets: [Cell<usize>; 7],
    collapsed: BTreeSet<String>,
    expanded_procs: BTreeSet<String>,
    pub procs: BTreeMap<String, ProcState>,
    pub needs_proc_fetch: bool,
    pub snapshot: Option<Snapshot>,
    pub modal: Modal,
    pub prompt: Option<Prompt>,
    pub pending_action: Option<PromptAction>,
    cleared_action: Option<PromptAction>,
    pending_identity: Option<IdentityReq>,
    identity_offered: bool,
    identity_note: Option<String>,
    pending_decide: Option<(String, crate::broker::asks::Answer)>,
    access_in_flight: BTreeSet<String>,
    opening_request: Option<String>,
    pending_claim: Option<(String, String, crate::commands::access::ClaimAnswer)>,
    claim_in_flight: BTreeSet<String>,
    pub code_note: Option<String>,
    pending_install: Option<(Vec<crate::deps::Dep>, PromptAction)>,
    retried_after_install: Vec<PromptAction>,
    pub stopping: BTreeSet<String>,
    pub starting: BTreeSet<String>,
    after_start: Option<(String, thread_actions::Deferred)>,
    pub pending_done: Vec<PendingDone>,
    pub pending_signal: Option<PendingSignal>,
    pub pending_session_rm: Option<PendingSessionRm>,
    pub pending_cancel: Option<String>,
    pub pending_build_log: Option<String>,
    build_log_in_flight: bool,
    build_log_due: Option<std::time::Instant>,
    pending_fetch: Vec<Fetch>,
    logs_container: Option<String>,
    pub ports: Vec<PortRow>,
    pub pending_port: Option<PortRequest>,
    pub pending_unport: Option<u64>,
    pub pending_machine_set: Option<(String, bool)>,
    pub web_devices: Vec<crate::serve::api::WebDevice>,
    pub pairings: Vec<crate::serve::api::PairingRequest>,
    pending_device_revoke: Option<(String, String)>,
    pub web_server: Option<crate::serve::api::WebStatus>,
    pub web_boot_start: bool,
    pending_web: Option<WebPower>,
    pairing_in_flight: BTreeSet<String>,
    pending_pairing: Option<(String, String, PairingAnswer)>,
    pub credentials: Vec<crate::commands::access::Credential>,
    credentials_error: Option<String>,
    credentials_loaded: bool,
    expanded_credentials: BTreeSet<String>,
    credentials_fetch: bool,
    credentials_loading: bool,
    credentials_due: Option<std::time::Instant>,
    pending_access_revoke: Option<String>,
    pub inbox: InboxView,
    pub pending_inbox: Vec<crate::inbox::Op>,
    pub pending_open: Option<String>,
    pub pending_guard: Option<(String, crate::inbox::GuardAnswer)>,
    pub guard_running: std::collections::BTreeSet<String>,
    pub thread_children: BTreeMap<String, BTreeMap<String, String>>,
    pub snapshot_error: Option<crate::tui::data::FetchError>,
    pub machines: Vec<crate::serve::snapshots::SnapshotMachine>,
    pub utc_offset: i64,
    pub status: Option<String>,
    dragging_config_divider: bool,
    pub focus: Focus,
    pub terms: TermTabs,
    pub kitty: bool,
    pub cell_aspect: Option<f32>,
    pub exec_cli: Result<ExecCli, String>,
    selection: Option<Selection>,
    candidate: Option<Candidate>,
    regions: RefCell<Vec<Region>>,
    extract_requested: Cell<Option<Extract>>,
    clipboard: RefCell<Option<(String, Option<String>)>>,
    links: RefCell<Vec<(Rect, String)>>,
    link_press: Option<(String, (u16, u16))>,
    pending_link: Option<String>,
    measured: Cell<Option<(usize, RegionId)>>,
    pub settings: Settings,
    settings_dirty: bool,
    pub copy_key_intercepted: bool,
    term_mouse_down: Option<MouseButton>,
    term_hover: Option<(Weak<Mutex<TermParser>>, (u16, u16))>,
    pub should_quit: bool,
}

impl App {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            tab: Tab::Instances,
            selected: [0; 7],
            table_offsets: Default::default(),
            collapsed: BTreeSet::new(),
            expanded_procs: BTreeSet::new(),
            procs: BTreeMap::new(),
            needs_proc_fetch: false,
            snapshot: None,
            modal: Modal::None,
            prompt: None,
            pending_action: None,
            cleared_action: None,
            pending_identity: None,
            identity_offered: false,
            identity_note: None,
            pending_decide: None,
            access_in_flight: BTreeSet::new(),
            opening_request: None,
            pending_claim: None,
            claim_in_flight: BTreeSet::new(),
            code_note: None,
            pending_install: None,
            retried_after_install: Vec::new(),
            stopping: BTreeSet::new(),
            starting: BTreeSet::new(),
            after_start: None,
            pending_signal: None,
            pending_session_rm: None,
            pending_cancel: None,
            pending_build_log: None,
            build_log_in_flight: false,
            build_log_due: None,
            pending_fetch: Vec::new(),
            logs_container: None,
            pending_done: Vec::new(),
            ports: Vec::new(),
            pending_port: None,
            pending_unport: None,
            pending_machine_set: None,
            web_devices: Vec::new(),
            pairings: Vec::new(),
            pending_device_revoke: None,
            web_server: None,
            web_boot_start: true,
            pending_web: None,
            pairing_in_flight: BTreeSet::new(),
            pending_pairing: None,
            credentials: Vec::new(),
            credentials_error: None,
            credentials_loaded: false,
            expanded_credentials: BTreeSet::new(),
            credentials_fetch: false,
            credentials_loading: false,
            credentials_due: None,
            pending_access_revoke: None,
            inbox: InboxView::default(),
            pending_inbox: Vec::new(),
            pending_open: None,
            pending_guard: None,
            guard_running: std::collections::BTreeSet::new(),
            thread_children: BTreeMap::new(),
            snapshot_error: None,
            machines: Vec::new(),
            utc_offset: 0,
            status: None,
            dragging_config_divider: false,
            focus: Focus::Dashboard,
            terms: TermTabs::default(),
            kitty: false,
            cell_aspect: None,
            exec_cli: Err("the devsandbox executable isn't known yet".into()),
            selection: None,
            candidate: None,
            regions: RefCell::new(Vec::new()),
            extract_requested: Cell::new(None),
            clipboard: RefCell::new(None),
            links: RefCell::new(Vec::new()),
            link_press: None,
            pending_link: None,
            measured: Cell::new(None),
            settings: Settings::default(),
            settings_dirty: false,
            copy_key_intercepted: false,
            term_mouse_down: None,
            term_hover: None,
            should_quit: false,
        }
    }

    pub fn set_snapshot(&mut self, snapshot: Snapshot) {
        self.snapshot = Some(snapshot);
        self.clamp_selection();
        self.refresh_build_log();
        self.run_after_start();
        self.offer_identity_once();
    }

    pub fn set_ports(&mut self, ports: Vec<PortRow>) {
        self.ports = ports;
        self.clamp_selection();
    }

    pub fn set_cell_aspect(&mut self, aspect: Option<f32>) {
        self.cell_aspect = aspect;
    }

    pub fn set_machines(&mut self, machines: Vec<crate::serve::snapshots::SnapshotMachine>) {
        self.machines = machines;
        if self.machines.is_empty() && self.tab == Tab::Machines {
            self.set_tab(Tab::Instances);
        }
        self.clamp_selection();
    }

    pub fn tabs(&self) -> Vec<Tab> {
        Tab::ALL.into_iter().filter(|&t| t != Tab::Machines || !self.machines.is_empty()).collect()
    }

    fn clamp_selection(&mut self) {
        for tab in Tab::ALL {
            let rows = self.row_count_for(tab);
            let slot = tab.index();
            if rows == 0 {
                self.selected[slot] = 0;
            } else if self.selected[slot] >= rows {
                self.selected[slot] = rows - 1;
            }
        }
    }

    pub fn selected(&self) -> usize {
        self.selected[self.tab.index()]
    }

    pub fn table_offset(&self) -> usize {
        self.table_offsets[self.tab.index()].get()
    }

    pub fn set_table_offset(&self, offset: usize) {
        self.table_offsets[self.tab.index()].set(offset);
    }

    fn row_count(&self) -> usize {
        self.row_count_for(self.tab)
    }

    fn row_count_for(&self, tab: Tab) -> usize {
        match tab {
            Tab::Instances => self.visible_nodes().len(),
            Tab::Services => self.snapshot.as_ref().map_or(0, |s| s.services.len()),
            Tab::Ports => self.ports.len(),
            Tab::Inbox => self.inbox.rows().len(),
            Tab::Machines => self.machines.len(),
            Tab::WebUi => self.pairings.len() + self.web_devices.len(),
            Tab::Credentials => self.credential_nodes().len(),
        }
    }

    pub fn visible_nodes(&self) -> Vec<Node> {
        match &self.snapshot {
            Some(s) => visible_nodes(
                &s.sandboxes,
                &s.instances,
                &self.collapsed,
                &self.expanded_procs,
                &self.procs,
            ),
            None => Vec::new(),
        }
    }

    pub fn is_collapsed_group(&self, key: &str) -> bool {
        self.collapsed.contains(key)
    }

    fn selected_node(&self) -> Option<Node> {
        self.visible_nodes()
            .get(self.selected[Tab::Instances.index()])
            .copied()
    }

    pub fn next_tab(&mut self) {
        let tabs = self.tabs();
        let i = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
        self.set_tab(tabs[(i + 1) % tabs.len()]);
    }

    pub fn prev_tab(&mut self) {
        let tabs = self.tabs();
        let i = tabs.iter().position(|&t| t == self.tab).unwrap_or(0);
        self.set_tab(tabs[(i + tabs.len() - 1) % tabs.len()]);
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        let modal = std::mem::discriminant(&self.modal);
        let term = (self.terms.active(), self.terms.sessions().len());
        self.dispatch_key(key);
        if std::mem::discriminant(&self.modal) != modal || (self.terms.active(), self.terms.sessions().len()) != term {
            self.clear_selection();
        }
        self.sync_inbox_selection();
    }

    fn dispatch_key(&mut self, key: KeyEvent) {
        let to_shell = self.prompt.is_none() && matches!(self.modal, Modal::None) && self.focus == Focus::Terminal;
        if key.code == KeyCode::Esc && self.selection.is_some() && !to_shell {
            self.clear_selection();
            return;
        }
        if self.selection_key(&key) {
            return;
        }
        if self.selection.is_some()
            && !to_shell
            && self.prompt.is_none()
            && key.code == KeyCode::Char('c')
            && key.modifiers == KeyModifiers::CONTROL
        {
            self.extract_requested.set(Some(Extract::Copy));
            return;
        }
        if self.prompt.is_some() {
            self.on_key_prompt(key);
            return;
        }
        if self.stray_chord(&key) {
            return;
        }
        if !matches!(self.modal, Modal::None) {
            self.on_key_modal(key);
            return;
        }
        if self.focus == Focus::Terminal {
            self.on_key_terminal(key);
            return;
        }
        if self.tab == Tab::Inbox && self.inbox.focus != InboxFocus::List {
            self.on_key_inbox_pane(key);
            return;
        }
        self.status = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let on_proc = self.tab == Tab::Instances
            && matches!(self.selected_node(), Some(Node::Proc { .. }));
        let on_session = on_proc && self.selected_session().is_some();
        match key.code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('c') if ctrl => self.should_quit = true,
            KeyCode::Char(':') => self.open_prompt(),
            KeyCode::Tab => self.next_tab(),
            KeyCode::BackTab => self.prev_tab(),
            KeyCode::Char('1') => self.set_tab(Tab::Instances),
            KeyCode::Char('2') => self.set_tab(Tab::Services),
            KeyCode::Char('3') => self.set_tab(Tab::Ports),
            KeyCode::Char('4') => self.set_tab(Tab::Inbox),
            KeyCode::Char('5') if !self.machines.is_empty() => self.set_tab(Tab::Machines),
            KeyCode::Char('6') => self.set_tab(Tab::WebUi),
            KeyCode::Char('7') => self.set_tab(Tab::Credentials),
            KeyCode::Char(']') if ctrl => self.enter_terminal(),
            KeyCode::F(12) => self.enter_terminal(),
            KeyCode::Char('o' | 't' | 'l' | 'p' | 'd' | 'u') if self.tab == Tab::Inbox => {
                self.on_inbox_thread_key(key.code);
            }
            KeyCode::Char('a') | KeyCode::Enter if on_session => self.attach_selected_session(),
            KeyCode::Char('K') if on_session => self.end_selected_session(),
            KeyCode::Char('t') if on_session => self.status = Some("a attaches, K ends the session".into()),
            KeyCode::Char('t') if on_proc => self.signal_selected_proc(Signal::Term),
            KeyCode::Char('K') if on_proc => self.signal_selected_proc(Signal::Kill),
            KeyCode::Char('t') => self.open_terminal(false),
            KeyCode::Char('T') if !on_proc => self.open_terminal(true),
            KeyCode::Char('a') if self.tab == Tab::Instances && !on_proc => self.attach_session(),
            KeyCode::Char(']') => self.terms.next(),
            KeyCode::Char('[') => self.terms.prev(),
            KeyCode::Char('x') => self.terms.close_active(),
            KeyCode::Up | KeyCode::Char('k') => self.select_up(),
            KeyCode::Down | KeyCode::Char('j') => self.select_down(),
            KeyCode::Right if self.tab == Tab::Instances => self.tree_expand(),
            KeyCode::Char(' ') if self.tab == Tab::Instances => self.tree_toggle(),
            KeyCode::Left if self.tab == Tab::Instances => self.tree_collapse(),
            KeyCode::Right if self.tab == Tab::Credentials => self.credentials_expand(),
            KeyCode::Char(' ') if self.tab == Tab::Credentials => self.credentials_toggle(),
            KeyCode::Left if self.tab == Tab::Credentials => self.credentials_collapse(),
            KeyCode::Char('d') if self.tab == Tab::Credentials => self.revoke_selected_access(),
            KeyCode::Enter if self.tab == Tab::Inbox => self.focus_inbox_thread(),
            KeyCode::Enter if self.tab == Tab::WebUi => self.pair_selected_request(),
            KeyCode::Char('r' | 'i') if self.tab == Tab::Inbox => self.focus_inbox_input(),
            KeyCode::Left if self.tab == Tab::Inbox => self.step_inbox_view(-1),
            KeyCode::Right if self.tab == Tab::Inbox => self.step_inbox_view(1),
            KeyCode::Char('e') if self.tab == Tab::WebUi => self.pick_web_reach(),
            KeyCode::Enter | KeyCode::Char('e') if !on_proc => self.open_config(),
            KeyCode::Char('r') if self.tab == Tab::Instances && !on_proc => {
                self.open_rename_or_run_prompt()
            }
            KeyCode::Char('o') if self.tab == Tab::Instances && !on_proc => self.attach_code(),
            KeyCode::Char('s') if self.tab == Tab::Instances && !on_proc => {
                self.stop_or_start_instance()
            }
            KeyCode::Char('d') if self.tab == Tab::Instances && !on_proc => self.remove_instance(),
            KeyCode::Char('P') if self.tab == Tab::Instances && !on_proc => self.switch_profile(),
            KeyCode::Char('l') if !on_proc => self.open_logs(),
            KeyCode::Char('b') if self.tab == Tab::Instances && !on_proc => self.open_build_log(),
            KeyCode::Char('p') if self.tab == Tab::Instances && !on_proc => {
                self.open_port_prompt_instance()
            }
            KeyCode::Char('p') if self.tab == Tab::Services => self.open_port_prompt_service(),
            KeyCode::Char('d') if self.tab == Tab::Ports => self.stop_selected_forward(),
            KeyCode::Char('a') if self.tab == Tab::Machines => self.toggle_selected_agent(),
            KeyCode::Char('d') if self.tab == Tab::WebUi => self.revoke_selected_device(),
            KeyCode::Char('r') if self.tab == Tab::WebUi => self.open_device_rename_prompt(),
            KeyCode::Char('s') if self.tab == Tab::WebUi => self.start_web_server(),
            KeyCode::Char('S') if self.tab == Tab::WebUi => self.stop_web_server(),
            KeyCode::Char('c') if self.tab == Tab::WebUi && !ctrl => self.show_web_qr(),
            KeyCode::Char('D') if self.tab == Tab::Inbox => self.clear_notifications(),
            KeyCode::Char('U') if matches!(self.tab, Tab::Instances | Tab::Services) => {
                self.request_identity_offer()
            }
            KeyCode::Char('?') => self.open_help(),
            _ => {}
        }
    }

    fn stray_chord(&self, key: &KeyEvent) -> bool {
        let KeyCode::Char(c) = key.code else { return false };
        let mods = key.modifiers.difference(KeyModifiers::SHIFT);
        if mods.is_empty() || self.takes_raw_keys() {
            return false;
        }
        !matches!(self.modal, Modal::None) || !(mods == KeyModifiers::CONTROL && matches!(c, 'c' | ']'))
    }

    fn takes_raw_keys(&self) -> bool {
        if !matches!(self.modal, Modal::None) {
            return false;
        }
        if self.focus == Focus::Terminal {
            return true;
        }
        self.tab == Tab::Inbox
            && match self.inbox.focus {
                InboxFocus::Input => true,
                InboxFocus::Form => self.inbox.form.as_ref().is_some_and(|e| e.editing.is_some()),
                _ => false,
            }
    }

    pub fn on_mouse(&mut self, ev: &MouseEvent, area: Rect) {
        let modal = std::mem::discriminant(&self.modal);
        self.link_mouse(ev);
        if !self.selection_mouse(ev) {
            self.route_mouse(ev, area);
            if ev.kind == MouseEventKind::Down(MouseButton::Left) {
                self.selection_press(ev);
            }
        }
        if std::mem::discriminant(&self.modal) != modal {
            self.clear_selection();
        }
    }

    fn route_mouse(&mut self, ev: &MouseEvent, area: Rect) {
        let wheel = match ev.kind {
            MouseEventKind::ScrollUp => Some(-3),
            MouseEventKind::ScrollDown => Some(3),
            _ => None,
        };
        if let Some(delta) = wheel {
            match &mut self.modal {
                Modal::Logs(view) | Modal::Help(HelpModal { text: view, .. }) => {
                    view.scroll_by(delta);
                    return;
                }
                Modal::BuildLog(view) => {
                    view.scroll_by(delta);
                    return;
                }
                _ => {}
            }
        }
        let Modal::Config(view) = &mut self.modal else {
            self.dragging_config_divider = false;
            self.help_mouse(ev, area);
            self.inbox_mouse(ev, area);
            self.tab_bar_mouse(ev, area);
            self.terminal_mouse(ev, area);
            self.sync_inbox_selection();
            return;
        };
        let divider = (area.width as u32 * view.split_pct as u32 / 100) as u16;
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if col_near(ev.column, divider) {
                    self.dragging_config_divider = true;
                    view.split_pct = divider_pct(ev.column, area.width);
                }
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.dragging_config_divider {
                    view.split_pct = divider_pct(ev.column, area.width);
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                self.dragging_config_divider = false;
            }
            MouseEventKind::ScrollDown => {
                Self::wheel_scroll(view, ev.column, divider, 3);
            }
            MouseEventKind::ScrollUp => {
                Self::wheel_scroll(view, ev.column, divider, -3);
            }
            _ => {}
        }
    }

    fn tab_bar_mouse(&mut self, ev: &MouseEvent, area: Rect) {
        if ev.kind != MouseEventKind::Down(MouseButton::Left)
            || self.prompt.is_some()
            || !matches!(self.modal, Modal::None)
        {
            return;
        }
        if let Some(tab) = super::ui::tab_hit(self, area, ev.column, ev.row) {
            self.set_tab(tab);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn tab_switching() {
        let mut app = new_app();
        assert_eq!(app.tab, Tab::Instances);

        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Services);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Ports);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Inbox);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::WebUi);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Credentials);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Instances);

        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Credentials);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::WebUi);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Inbox);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Ports);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Services);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Instances);

        app.on_key(key(KeyCode::Char('2')));
        assert_eq!(app.tab, Tab::Services);
        app.on_key(key(KeyCode::Char('3')));
        assert_eq!(app.tab, Tab::Ports);
        app.on_key(key(KeyCode::Char('4')));
        assert_eq!(app.tab, Tab::Inbox);
        app.on_key(key(KeyCode::Char('6')));
        assert_eq!(app.tab, Tab::WebUi);
        app.on_key(key(KeyCode::Char('7')));
        assert_eq!(app.tab, Tab::Credentials);
        app.on_key(key(KeyCode::Char('1')));
        assert_eq!(app.tab, Tab::Instances);
    }

    #[test]
    fn click_tab_title_switches_tabs() {
        let mut app = new_app();
        let press = |col, row| mouse_at(MouseEventKind::Down(MouseButton::Left), col, row);
        let start = |app: &App, tab: Tab| {
            super::super::ui::tab_spans(app).into_iter().find(|(t, _, _)| *t == tab).unwrap().2
        };
        for tab in [Tab::Services, Tab::Ports, Tab::Inbox, Tab::WebUi, Tab::Credentials, Tab::Instances] {
            let r = start(&app, tab);
            app.on_mouse(&press(r.end - 1, 0), FRAME);
            assert_eq!(app.tab, tab);
        }
        let r = start(&app, Tab::Services);
        app.on_mouse(&press(r.end, 0), FRAME);
        app.on_mouse(&press(r.start, 1), FRAME);
        assert_eq!(app.tab, Tab::Instances);
        app.on_key(key(KeyCode::Char(':')));
        app.on_mouse(&press(r.start, 0), FRAME);
        assert_eq!(app.tab, Tab::Instances);
        app.on_key(key(KeyCode::Esc));
        app.on_key(key(KeyCode::Char('?')));
        app.on_mouse(&press(r.start, 0), FRAME);
        assert_eq!(app.tab, Tab::Instances);
    }

    #[test]
    fn machines_tab_listed_only_with_a_machine() {
        use crate::serve::snapshots::LinkState;
        use crate::tui::remote::tests::sm;
        let mut app = new_app();
        let listed = |app: &App| super::super::ui::tab_spans(app).into_iter().map(|(t, _, _)| t).collect::<Vec<_>>();
        assert_eq!(app.tabs(), vec![Tab::Instances, Tab::Services, Tab::Ports, Tab::Inbox, Tab::WebUi, Tab::Credentials]);
        assert_eq!(listed(&app), app.tabs());
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.tab, Tab::Instances);
        app.on_key(key(KeyCode::Char('4')));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::WebUi, "skips the unlisted tab");
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Inbox);

        app.set_machines(vec![sm("box", LinkState::Unreachable)]);
        assert_eq!(app.tabs(), Tab::ALL.to_vec());
        assert_eq!(listed(&app), Tab::ALL.to_vec());
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::Machines);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, Tab::WebUi);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.tab, Tab::Machines);
        app.on_key(key(KeyCode::Char('1')));
        app.on_key(key(KeyCode::Char('5')));
        assert_eq!(app.tab, Tab::Machines);

        app.on_key(key(KeyCode::Char('1')));
        let r = super::super::ui::tab_spans(&app).into_iter().find(|(t, _, _)| *t == Tab::Machines).unwrap().2;
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), r.end - 1, 0), FRAME);
        assert_eq!(app.tab, Tab::Machines);
    }

    #[test]
    fn set_machines_clamps_and_leaves_an_emptied_tab() {
        use crate::serve::snapshots::LinkState;
        use crate::tui::remote::tests::sm;
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, running()));
        app.set_machines(vec![sm("a", LinkState::Connected), sm("b", LinkState::Idle), sm("c", LinkState::Idle)]);
        app.on_key(key(KeyCode::Char('5')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 2);
        for c in ['l', 'e', 'd', 'p'] {
            app.on_key(key(KeyCode::Char(c)));
            assert!(matches!(app.modal, Modal::None) && app.prompt.is_none(), "{c}");
        }
        assert!(app.pending_fetch.is_empty() && app.take_pending_unport().is_none());
        app.on_key(key(KeyCode::Char('t')));
        assert!(app.terms.sessions().is_empty());
        assert_eq!(app.status.as_deref(), Some("terminal: not available on the Machines tab"));

        app.set_machines(vec![sm("a", LinkState::Connected)]);
        assert_eq!(app.selected(), 0);
        assert_eq!(app.tab, Tab::Machines);
        app.set_machines(Vec::new());
        assert_eq!(app.tab, Tab::Instances);
    }

    #[test]
    fn click_tab_unfocuses_a_terminal() {
        let mut app = new_app();
        open_test_term(&mut app, "web-1", "devsandbox-web-1");
        assert_eq!(app.focus, Focus::Terminal);
        let r = super::super::ui::tab_spans(&app).into_iter().find(|(t, _, _)| *t == Tab::Ports).unwrap().2;
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), r.start, 0), FRAME);
        assert_eq!(app.tab, Tab::Ports);
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn set_ports_reclamps_selection() {
        let mut app = new_app();
        app.tab = Tab::Ports;
        app.set_ports(port_rows(3));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.selected(), 2);

        app.set_ports(port_rows(1));
        assert_eq!(app.selected(), 0);

        app.set_ports(port_rows(0));
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn quit_keys() {
        let mut app = new_app();
        app.on_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);

        let mut app = new_app();
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.should_quit);

        let mut app = new_app();
        app.on_key(key(KeyCode::Char('c')));
        assert!(!app.should_quit);
    }
}
