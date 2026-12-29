//! Integrated terminal panel: opening/targeting sessions, focus, and
//! key/mouse routing into the active PTY.

use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::widgets::Block;

use crate::runtime::NAME_PREFIX;
use crate::host_terminals::UNSANDBOXED;
use crate::state::on_this_host;
use crate::tui::data::{ContainerStatus, InstanceRow, Node};
use crate::tui::kitty;
use crate::tui::remote::{self, instance_key, qualify, service_key};
use crate::commands::exec::SHELL_FALLBACK_CMD;
use crate::tui::select;
use crate::serve::machines::cli::{Next, Reconnect};
use crate::tui::term::{encode_key, encode_mouse, encode_wheel, TermSession};

use super::view::{point_in, session_lines, ConfirmModal, Confirmed, Fetch, Modal};
use super::{App, Focus, Tab};

const WHEEL_LINES: i16 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecCli {
    pub exe: Option<PathBuf>,
    pub root: PathBuf,
}

impl ExecCli {
    pub fn argv(&self, instance: &str, command: &[String]) -> Result<Vec<String>, String> {
        let mut argv = vec![
            self.exe()?,
            "-C".into(),
            self.root.to_string_lossy().into_owned(),
            "exec".into(),
            "-i".into(),
            "-t".into(),
            "--".into(),
            instance.into(),
        ];
        argv.extend(command.iter().cloned());
        Ok(argv)
    }

    pub fn attach_argv(&self, instance: &str, id: &str) -> Result<Vec<String>, String> {
        Ok(vec![
            self.exe()?,
            "-C".into(),
            self.root.to_string_lossy().into_owned(),
            "exec".into(),
            format!("--attach={id}"),
            "--".into(),
            instance.into(),
        ])
    }

    pub fn exe(&self) -> Result<String, String> {
        let exe = match &self.exe {
            Some(exe) => exe.clone(),
            None => crate::exe::devsandbox().map_err(|e| format!("can't find the devsandbox executable: {e}"))?,
        };
        Ok(exe.to_string_lossy().into_owned())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redial {
    attach: Vec<String>,
    state: Reconnect,
    dialed: Instant,
    phase: Phase,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    Live,
    Waiting { until: Instant, attempt: u32 },
    Ended,
}

impl Redial {
    pub fn new(attach: Vec<String>, now: Instant) -> Self {
        Self { attach, state: Reconnect::default(), dialed: now, phase: Phase::Live }
    }

    pub fn live(&self) -> bool {
        self.phase == Phase::Live
    }

    pub fn ended(&self) -> bool {
        self.phase == Phase::Ended
    }

    pub fn step(&mut self, exit: Option<i32>, now: Instant) -> Option<&[String]> {
        match self.phase {
            Phase::Live => {
                let code = exit?;
                self.phase = match self.state.after(code, now.saturating_duration_since(self.dialed)) {
                    Next::Retry { wait, attempt } => Phase::Waiting { until: now + wait, attempt },
                    Next::Done { .. } => Phase::Ended,
                };
                None
            }
            Phase::Waiting { until, .. } if now >= until => Some(&self.attach),
            Phase::Waiting { .. } | Phase::Ended => None,
        }
    }

    pub fn dialed(&mut self, now: Instant) {
        self.dialed = now;
        self.phase = Phase::Live;
    }

    pub fn end(&mut self) {
        self.phase = Phase::Ended;
    }

    pub fn attempt(&self) -> Option<u32> {
        match self.phase {
            Phase::Waiting { attempt, .. } => Some(attempt),
            _ => None,
        }
    }
}

impl App {
    pub fn redial_terminals(&mut self, now: Instant) {
        for session in self.terms.sessions_mut() {
            let Some(mut redial) = session.redial.take() else { continue };
            let exit = if redial.live() { session.exit_code() } else { None };
            if let Some(argv) = redial.step(exit, now).map(<[String]>::to_vec) {
                match session.respawn(argv) {
                    Ok(()) => redial.dialed(now),
                    Err(e) => {
                        redial.end();
                        session.note(&format!("terminal: {e:#}"));
                    }
                }
            }
            session.redial = Some(redial);
        }
    }

    pub fn take_terminal_clipboard(&mut self) -> Option<(String, Vec<u8>)> {
        let last = self.terms.take_clipboards().pop();
        last.filter(|_| self.settings.terminal_clipboard)
    }

    pub(super) fn on_key_terminal(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if matches!(key.code, KeyCode::Char(']') if ctrl) || key.code == KeyCode::F(12) {
            self.focus = Focus::Dashboard;
            return;
        }
        let Some(session) = self.terms.active_session_mut() else {
            self.focus = Focus::Dashboard;
            return;
        };
        if session.exited() {
            if key.code == KeyCode::Char('x') && key.modifiers.is_empty() {
                self.terms.close_active();
                if self.terms.is_empty() {
                    self.focus = Focus::Dashboard;
                }
            }
            return;
        }
        let (application_cursor, kitty_flags) = session
            .parser()
            .lock()
            .map(|p| {
                let screen = p.screen();
                (screen.application_cursor(), p.callbacks().flags(screen.alternate_screen()))
            })
            .unwrap_or((false, 0));
        let bytes =
            kitty::encode_key(key, kitty_flags).or_else(|| encode_key(key, application_cursor));
        if let Some(bytes) = bytes {
            session.write_key_bytes(&bytes);
        }
    }

    pub(super) fn enter_terminal(&mut self) {
        if self.terms.is_empty() {
            self.status = Some("no terminal open — press t".into());
        } else {
            self.focus = Focus::Terminal;
        }
    }

    pub(super) fn terminal_mouse(&mut self, ev: &MouseEvent, area: Rect) {
        if self.terms.is_empty() || !matches!(self.modal, Modal::None) {
            return;
        }
        let prompt_open = self.prompt.is_some();
        let panel = crate::tui::ui::terminal_panel_rect(area, prompt_open);
        let inside = point_in(panel, ev.column, ev.row);
        if let MouseEventKind::Down(_) = ev.kind {
            self.term_hover = None;
        }
        self.forward_terminal_mouse(ev, panel);
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                if inside {
                    let focused = self.focus == Focus::Terminal;
                    if let Some(i) =
                        crate::tui::ui::terminal_tab_hit(self, panel, focused, ev.column, ev.row)
                    {
                        self.terms.set_active(i);
                    }
                    self.focus = Focus::Terminal;
                } else if self.focus == Focus::Terminal {
                    self.focus = Focus::Dashboard;
                }
            }
            MouseEventKind::ScrollUp if inside => self.wheel_active_terminal(true, ev, panel),
            MouseEventKind::ScrollDown if inside => self.wheel_active_terminal(false, ev, panel),
            MouseEventKind::Moved => self.hover_terminal(ev, panel),
            _ => {}
        }
    }

    fn hover_terminal(&mut self, ev: &MouseEvent, panel: Rect) {
        let body = Block::bordered().inner(panel);
        if !point_in(body, ev.column, ev.row) {
            self.term_hover = None;
            return;
        }
        let Some(session) = self.terms.active_session_mut() else {
            return;
        };
        if session.exited() {
            return;
        }
        let cell = body_cell(body, ev);
        let same_session = |w: &Weak<_>| w.upgrade().is_some_and(|p| Arc::ptr_eq(&p, session.parser()));
        if matches!(&self.term_hover, Some((w, c)) if *c == cell && same_session(w)) {
            return;
        }
        let Some((mode, encoding)) = session.parser().lock().ok().map(|p| {
            let screen = p.screen();
            (screen.mouse_protocol_mode(), screen.mouse_protocol_encoding())
        }) else {
            return;
        };
        let Some(bytes) = encode_mouse(ev.kind, ev.modifiers, cell.0, cell.1, mode, encoding) else {
            return;
        };
        session.write_key_bytes(&bytes);
        self.term_hover = Some((Arc::downgrade(session.parser()), cell));
    }

    fn forward_terminal_mouse(&mut self, ev: &MouseEvent, panel: Rect) {
        let body = Block::bordered().inner(panel);
        let button = match ev.kind {
            MouseEventKind::Down(b) if point_in(body, ev.column, ev.row) => b,
            MouseEventKind::Down(_) => {
                self.term_mouse_down = None;
                return;
            }
            MouseEventKind::Drag(b) | MouseEventKind::Up(b) if self.term_mouse_down == Some(b) => b,
            _ => return,
        };
        if let MouseEventKind::Up(_) = ev.kind {
            self.term_mouse_down = None;
        }
        let Some(session) = self.terms.active_session_mut() else {
            return;
        };
        let modes = session.parser().lock().ok().map(|p| {
            let screen = p.screen();
            (screen.mouse_protocol_mode(), screen.mouse_protocol_encoding())
        });
        let Some((mode, encoding)) = modes.filter(|(m, _)| *m != vt100::MouseProtocolMode::None && !session.exited())
        else {
            return;
        };
        if let MouseEventKind::Down(_) = ev.kind {
            self.term_mouse_down = Some(button);
        }
        let (col, row) = body_cell(body, ev);
        if let Some(bytes) = encode_mouse(ev.kind, ev.modifiers, col, row, mode, encoding) {
            session.write_key_bytes(&bytes);
        }
    }

    pub(super) fn scroll_terminal_selection(&mut self, delta: i16) -> Option<usize> {
        self.scroll_active_terminal(delta);
        let mut parser = self.terms.active_session()?.parser().lock().ok()?;
        Some(select::terminal_top(parser.screen_mut()))
    }

    fn wheel_active_terminal(&mut self, up: bool, ev: &MouseEvent, panel: Rect) {
        let Some(session) = self.terms.active_session_mut() else {
            return;
        };
        let bytes = {
            let Ok(parser) = session.parser().lock() else {
                return;
            };
            let screen = parser.screen();
            let mode = screen.mouse_protocol_mode();
            if session.exited()
                || (mode == vt100::MouseProtocolMode::None && !screen.alternate_screen())
            {
                None
            } else if mode != vt100::MouseProtocolMode::None {
                let (col, row) = body_cell(Block::bordered().inner(panel), ev);
                Some(
                    encode_wheel(up, ev.modifiers, col, row, screen.mouse_protocol_encoding())
                        .unwrap_or_default(),
                )
            } else {
                let key = KeyEvent::new(
                    if up { KeyCode::Up } else { KeyCode::Down },
                    KeyModifiers::NONE,
                );
                encode_key(key, screen.application_cursor())
                    .map(|b| b.repeat(WHEEL_LINES as usize))
            }
        };
        match bytes {
            Some(bytes) if !bytes.is_empty() => session.write_key_bytes(&bytes),
            Some(_) => {}
            None => self.scroll_active_terminal(if up { WHEEL_LINES } else { -WHEEL_LINES }),
        }
    }

    fn scroll_active_terminal(&mut self, delta: i16) {
        let Some(session) = self.terms.active_session() else {
            return;
        };
        let Ok(mut parser) = session.parser().lock() else {
            return;
        };
        let current = parser.screen().scrollback() as i32;
        let next = (current + delta as i32).max(0) as usize;
        parser.screen_mut().set_scrollback(next);
    }

    fn term_target(&self) -> Result<(String, String, bool), String> {
        let snapshot = self
            .snapshot
            .as_ref()
            .ok_or_else(|| "terminal: no data yet".to_string())?;
        match self.tab {
            Tab::Instances => {
                let idx = self
                    .selected_instance_index()
                    .ok_or_else(|| "terminal: select an instance".to_string())?;
                let row = snapshot
                    .instances
                    .get(idx)
                    .ok_or_else(|| "terminal: select an instance".to_string())?;
                instance_term_target(row, "terminal")
            }
            Tab::Services => {
                let row = snapshot
                    .services
                    .get(self.selected())
                    .ok_or_else(|| "terminal: select a service".to_string())?;
                let container = row
                    .containers
                    .iter()
                    .find(|(_, status, _)| matches!(status, ContainerStatus::Running(_)))
                    .map(|(name, _, _)| name.clone())
                    .ok_or_else(|| {
                        format!("terminal: no running container for `{}`", service_key(row))
                    })?;
                let title = container
                    .strip_prefix(NAME_PREFIX)
                    .unwrap_or(&container)
                    .to_string();
                let machine = row.machine.as_deref();
                Ok((qualify(machine, &title), qualify(machine, &container), false))
            }
            Tab::Ports => Err("terminal: not available on the Ports tab".to_string()),
            Tab::Inbox => Err("terminal: not available on the Inbox tab".to_string()),
            Tab::Machines => Err("terminal: not available on the Machines tab".to_string()),
            Tab::WebUi => Err("terminal: not available on the Web UI tab".to_string()),
            Tab::Credentials => Err("terminal: not available on the Credentials tab".to_string()),
        }
    }

    pub(super) fn open_terminal(&mut self, force_new: bool) {
        let target = self.term_target();
        self.open_terminal_to(target, force_new);
    }

    pub(super) fn open_instance_terminal(&mut self, name: &str) {
        let target = match self.snapshot.as_ref().map(|s| remote::find_instance(s, name)) {
            None => Err("terminal: no data yet".to_string()),
            Some(None) => Err(format!("terminal: `{name}` not in the snapshot")),
            Some(Some(row)) => instance_term_target(row, "terminal"),
        };
        self.open_terminal_to(target, false);
    }

    pub(super) fn attach_session(&mut self) {
        let Some(Node::Instance(i)) = self.selected_node() else { return };
        let Some(row) = self.snapshot.as_ref().and_then(|s| s.instances.get(i)) else { return };
        let key = instance_key(row);
        if let Err(msg) = instance_term_target(row, "attach") {
            self.status = Some(msg);
        } else if remote::unreachable(&self.machines, row.machine.as_deref()) {
            self.status = Some(format!("attach: `{key}`'s machine is unreachable"));
        } else {
            self.status = Some(format!("attach: listing `{key}`'s sessions…"));
            self.pending_fetch.push(Fetch::Sessions { instance: key });
        }
    }

    pub fn sessions_listed(&mut self, instance: &str, lines: Result<Vec<String>, String>) {
        let listing = match lines {
            Ok(lines) => lines.join("\n"),
            Err(msg) => {
                self.status = Some(msg);
                return;
            }
        };
        let found: Vec<(String, String)> = crate::commands::exec::attach_candidates(&listing)
            .into_iter()
            .map(|(s, line)| (s.id, line.to_string()))
            .collect();
        match found.as_slice() {
            [] => self.status = Some(format!("attach: no running session in `{instance}`")),
            [(id, _)] => {
                let id = id.clone();
                self.open_attach(instance, &id);
            }
            _ if !matches!(self.modal, Modal::None) => {
                self.status = Some(format!("attach: `{instance}` has {} running sessions (a again to pick)", found.len()));
            }
            _ => {
                self.status = None;
                let body = session_lines(&found, 0);
                let question = format!("{instance}: attach to a session");
                let action = Confirmed::Attach { instance: instance.to_string(), sessions: found, cursor: 0 };
                self.modal = Modal::Confirm(ConfirmModal::new(question, body, action));
            }
        }
    }

    pub(super) fn open_attach(&mut self, key: &str, id: &str) {
        let target = match self.snapshot.as_ref().map(|s| remote::find_instance(s, key)) {
            None => Err("attach: no data yet".to_string()),
            Some(None) => Err(format!("attach: `{key}` not in the snapshot")),
            Some(Some(row)) => instance_term_target(row, "attach"),
        };
        match target {
            Ok((title, container, _)) => {
                let argvs = self.attach_argvs(&title, id);
                self.spawn_tab(title, container, argvs);
            }
            Err(msg) => self.status = Some(msg),
        }
    }

    fn attach_argvs(&self, key: &str, id: &str) -> Result<(Vec<String>, Option<Vec<String>>), String> {
        let attach = |e: String| format!("attach: {e}");
        if let (Some(machine), name) = remote::split(key) {
            let m = self.machine_entry(machine).map_err(attach)?;
            let argv = remote::attach_argv(m, name, id, &|| self.local_exe()).map_err(attach)?;
            return Ok((argv.clone(), Some(argv)));
        }
        self.exec_cli.as_ref().map_err(|e| attach(e.clone()))?.attach_argv(key, id).map(|argv| (argv, None)).map_err(attach)
    }

    fn open_terminal_to(&mut self, target: Result<(String, String, bool), String>, force_new: bool) {
        let (title, container, is_instance) = match target {
            Ok(t) => t,
            Err(msg) => {
                self.status = Some(msg);
                return;
            }
        };

        if !force_new {
            if let Some(idx) = self.terms.find(&container) {
                self.terms.set_active(idx);
                self.focus = Focus::Terminal;
                self.status = None;
                return;
            }
        }

        let id = crate::commands::exec::mint_session_id(crate::state::Instance::now());
        let argvs = self.term_argv(&title, &container, is_instance, &id);
        self.spawn_tab(title, container, argvs);
    }

    fn spawn_tab(&mut self, title: String, container: String, argvs: Result<(Vec<String>, Option<Vec<String>>), String>) {
        let (argv, attach) = match argvs {
            Ok(argvs) => argvs,
            Err(msg) => {
                self.status = Some(msg);
                return;
            }
        };

        let (rows, cols) = self
            .terms
            .active_session()
            .map(|s| s.size())
            .unwrap_or((24, 80));
        match TermSession::spawn(title, container, argv, rows, cols, self.kitty) {
            Ok(mut session) => {
                session.redial = attach.map(|attach| Redial::new(attach, Instant::now()));
                self.terms.open(session);
                self.focus = Focus::Terminal;
                self.status = None;
            }
            Err(e) => self.status = Some(format!("terminal: {e:#}")),
        }
    }

    fn term_argv(
        &self,
        title: &str,
        container: &str,
        is_instance: bool,
        id: &str,
    ) -> Result<(Vec<String>, Option<Vec<String>>), String> {
        let terminal = |e: String| format!("terminal: {e}");
        if is_instance {
            if let (Some(machine), name) = remote::split(title) {
                let m = self.machine_entry(machine).map_err(terminal)?;
                let exe = || self.local_exe();
                let first = remote::session_exec_argv(m, name, id, &exe).map_err(terminal)?;
                let attach = remote::attach_argv(m, name, id, &exe).map_err(terminal)?;
                return Ok((first, Some(attach)));
            }
            return self.exec_argv(title, &[]).map(|argv| (argv, None)).map_err(terminal);
        }
        let snapshot = self.snapshot.as_ref().ok_or_else(|| "terminal: no data yet".to_string())?;
        if let (Some(machine), container) = remote::split(container) {
            let row = snapshot
                .services
                .iter()
                .find(|r| r.machine.as_deref() == Some(machine) && r.containers.iter().any(|(c, _, _)| c == container))
                .ok_or_else(|| terminal(format!("`{machine}/{container}` not in the snapshot")))?;
            let exe = || self.local_exe();
            return remote::service_argv(self.machine_entry(machine)?, row, container, &exe).map(|argv| (argv, None)).map_err(terminal);
        }
        let own = snapshot.services.iter().filter(|r| r.machine.is_none()).flat_map(|r| &r.containers);
        let runtime = own
            .filter(|(c, _, _)| c == container)
            .min_by_key(|(_, status, _)| !matches!(status, ContainerStatus::Running(_)))
            .map(|(_, _, runtime)| *runtime)
            .ok_or_else(|| terminal(format!("`{container}` not in the snapshot")))?;
        let (program, leading) = crate::runtime::of(runtime).engine();
        let exec = ["exec", "-i", "-t", container].into_iter().chain(SHELL_FALLBACK_CMD);
        let argv = std::iter::once(program).chain(leading).chain(exec.map(String::from)).collect();
        Ok((argv, None))
    }

    pub fn exec_argv(&self, key: &str, command: &[String]) -> Result<Vec<String>, String> {
        let (machine, name) = remote::split(key);
        let Some(machine) = machine else {
            return self.exec_cli.as_ref().map_err(String::clone)?.argv(name, command);
        };
        remote::exec_argv(self.machine_entry(machine)?, name, command, &|| self.local_exe())
    }

    fn local_exe(&self) -> Result<String, String> {
        self.exec_cli.as_ref().map_err(String::clone)?.exe()
    }

    fn machine_entry(&self, name: &str) -> Result<&crate::serve::snapshots::SnapshotMachine, String> {
        remote::machine(&self.machines, name).ok_or_else(|| format!("no machine named `{name}`"))
    }
}

fn body_cell(body: Rect, ev: &MouseEvent) -> (u16, u16) {
    let col = ev.column.saturating_sub(body.x).min(body.width.saturating_sub(1));
    let row = ev.row.saturating_sub(body.y).min(body.height.saturating_sub(1));
    (col, row)
}

fn instance_term_target(row: &InstanceRow, what: &str) -> Result<(String, String, bool), String> {
    let key = instance_key(row);
    if row.on_host() {
        if row.machine.is_some() && row.os_sandbox == Some(false) {
            return Err(format!("{what}: {}", on_this_host(&key, UNSANDBOXED)));
        }
        if row.status == ContainerStatus::Missing {
            return Err(format!("{what}: `{key}`'s folder is gone"));
        }
        return Ok((key, qualify(row.machine.as_deref(), &format!("host:{}", row.name)), true));
    }
    if !matches!(row.status, ContainerStatus::Running(_)) {
        return Err(format!("{what}: `{key}` is not running"));
    }
    Ok((key, qualify(row.machine.as_deref(), row.container.as_deref().unwrap_or_default()), true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::Runtime;
    use crate::tui::app::test_support::*;
    use crate::tui::app::*;

    #[test]
    fn terminal_clipboard_relay_follows_the_setting_and_always_drains() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        let copy = |app: &App, b64: &str| {
            app.terms.active_session().unwrap().feed_output(format!("\x1b]52;c;{b64}\x07").as_bytes())
        };
        copy(&app, "aGk=");
        assert_eq!(app.take_terminal_clipboard(), Some(("web-1".to_string(), b"aGk=".to_vec())), "on by default");
        app.settings.terminal_clipboard = false;
        copy(&app, "b2Zm");
        assert_eq!(app.take_terminal_clipboard(), None);
        app.settings.terminal_clipboard = true;
        assert_eq!(app.take_terminal_clipboard(), None);
    }

    #[test]
    fn mouse_click_in_panel_focuses_terminal() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        assert_eq!(app.focus, Focus::Dashboard);
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let click = mouse_at(
            MouseEventKind::Down(MouseButton::Left),
            panel.x + 2,
            panel.y + 2,
        );
        app.on_mouse(&click, FRAME);
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn mouse_click_outside_panel_unfocuses() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        app.focus = Focus::Terminal;
        let click = mouse_at(MouseEventKind::Down(MouseButton::Left), 0, 0);
        app.on_mouse(&click, FRAME);
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn mouse_click_on_tab_label_activates_it() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        app.terms.open(term_sess("api-2", "devsandbox-api-2"));
        assert_eq!(app.terms.active(), 1);
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let click = mouse_at(
            MouseEventKind::Down(MouseButton::Left),
            panel.x + 1,
            panel.y,
        );
        app.on_mouse(&click, FRAME);
        assert_eq!(app.terms.active(), 0);
        assert_eq!(app.focus, Focus::Terminal);
        let click2 = mouse_at(
            MouseEventKind::Down(MouseButton::Left),
            panel.x + 1 + 2 + 7 + 2,
            panel.y,
        );
        app.on_mouse(&click2, FRAME);
        assert_eq!(app.terms.active(), 1);
    }

    #[test]
    fn mouse_click_in_gap_between_tabs_keeps_active() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        app.terms.open(term_sess("api-2", "devsandbox-api-2"));
        app.terms.set_active(0);
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let click = mouse_at(
            MouseEventKind::Down(MouseButton::Left),
            panel.x + 1 + 7,
            panel.y,
        );
        app.on_mouse(&click, FRAME);
        assert_eq!(app.terms.active(), 0);
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn mouse_in_panel_ignored_when_no_terminal() {
        let mut app = new_app();
        let click = mouse_at(MouseEventKind::Down(MouseButton::Left), 50, 30);
        app.on_mouse(&click, FRAME);
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn mouse_wheel_scrolls_active_terminal_scrollback() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        {
            let session = app.terms.active_session().unwrap();
            let mut parser = session.parser().lock().unwrap();
            for i in 0..60 {
                parser.process(format!("line {i}\r\n").as_bytes());
            }
        }
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let body = (panel.x + 2, panel.y + 2);
        fn offset(app: &App) -> usize {
            app.terms
                .active_session()
                .unwrap()
                .parser()
                .lock()
                .unwrap()
                .screen()
                .scrollback()
        }
        assert_eq!(offset(&app), 0);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, body.0, body.1), FRAME);
        assert_eq!(offset(&app), 3);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, body.0, body.1), FRAME);
        assert_eq!(offset(&app), 6);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollDown, body.0, body.1), FRAME);
        assert_eq!(offset(&app), 3);
        for _ in 0..5 {
            app.on_mouse(&mouse_at(MouseEventKind::ScrollDown, body.0, body.1), FRAME);
        }
        assert_eq!(offset(&app), 0);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, 0, 0), FRAME);
        assert_eq!(offset(&app), 0);
    }

    #[test]
    fn wheel_is_reported_to_a_child_tracking_the_mouse() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        let session = app.terms.active_session().unwrap();
        session.feed_output(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let (x, y) = (panel.x + 3, panel.y + 2);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, x, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollDown, x, y), FRAME);
        let session = app.terms.active_session().unwrap();
        assert_eq!(session.take_written(), b"\x1b[<64;3;2M\x1b[<65;3;2M");
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, panel.x, panel.y), FRAME);
        let session = app.terms.active_session().unwrap();
        assert_eq!(session.take_written(), b"\x1b[<64;1;1M");
    }

    fn tracking_app(modes: &[u8]) -> (App, Rect) {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        app.terms.active_session().unwrap().feed_output(modes);
        (app, crate::tui::ui::terminal_panel_rect(FRAME, false))
    }

    fn written(app: &App) -> Vec<u8> {
        app.terms.active_session().unwrap().take_written()
    }

    #[test]
    fn a_tracking_child_gets_press_drag_and_release() {
        let (mut app, panel) = tracking_app(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        let (x, y) = (panel.x + 3, panel.y + 2);
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), x, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<0;3;2M");
        assert_eq!(app.focus, Focus::Terminal, "the click still focuses");
        app.on_mouse(&mouse_at(MouseEventKind::Drag(MouseButton::Left), x + 4, y + 1), FRAME);
        assert_eq!(written(&app), b"\x1b[<32;7;3M");
        app.on_mouse(&mouse_at(MouseEventKind::Drag(MouseButton::Left), 200, 200), FRAME);
        let (w, h) = (panel.width - 2, panel.height - 2);
        assert_eq!(written(&app), format!("\x1b[<32;{w};{h}M").into_bytes());
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Left), 0, 0), FRAME);
        assert_eq!(written(&app), b"\x1b[<0;1;1m");
        assert!(app.selection.is_none() && app.candidate.is_none());
        assert_eq!(app.term_mouse_down, None);
        app.on_mouse(&mouse_at(MouseEventKind::Drag(MouseButton::Left), x, y), FRAME);
        assert!(written(&app).is_empty());
        let mut right = mouse_at(MouseEventKind::Down(MouseButton::Right), x, y);
        right.modifiers = KeyModifiers::CONTROL;
        app.on_mouse(&right, FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Right), x, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Middle), x, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Middle), x, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<18;3;2M\x1b[<2;3;2m\x1b[<1;3;2M\x1b[<1;3;2m");
    }

    #[test]
    fn forwarding_follows_the_childs_mode_and_encoding() {
        let (mut app, panel) = tracking_app(b"\x1b[?1000h");
        let (x, y) = (panel.x + 1, panel.y + 1);
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), x, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Drag(MouseButton::Left), x + 1, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Left), x + 1, y), FRAME);
        assert_eq!(written(&app), b"\x1b[M !!\x1b[M#\"!");
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), panel.x + 5, panel.y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Left), panel.x + 5, panel.y), FRAME);
        assert!(written(&app).is_empty());
        let (mut app, panel) = tracking_app(b"");
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), panel.x + 2, panel.y + 2), FRAME);
        assert!(written(&app).is_empty() && app.term_mouse_down.is_none());
        let (mut app, panel) = tracking_app(b"\x1b[?1000h");
        app.terms.active_session().unwrap().set_exited();
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), panel.x + 2, panel.y + 2), FRAME);
        assert!(written(&app).is_empty());
    }

    #[test]
    fn hover_goes_to_an_any_motion_child_once_per_cell() {
        let (mut app, panel) = tracking_app(b"\x1b[?1003h\x1b[?1006h");
        let moved = |x, y| mouse_at(MouseEventKind::Moved, x, y);
        let (x, y) = (panel.x + 3, panel.y + 2);
        app.on_mouse(&moved(x, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;3;2M");
        app.on_mouse(&moved(x, y), FRAME);
        assert!(written(&app).is_empty());
        app.on_mouse(&moved(x + 1, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;4;2M");
        for (bx, by) in [(panel.x, panel.y + 2), (panel.x + 5, panel.y), (0, 0)] {
            app.on_mouse(&moved(bx, by), FRAME);
        }
        assert!(written(&app).is_empty());
        app.on_mouse(&moved(x + 1, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;4;2M");
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), x + 1, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::Up(MouseButton::Left), x + 1, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<0;4;2M\x1b[<0;4;2m");
        app.on_mouse(&moved(x + 1, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;4;2M");
        assert!(app.selection.is_none() && app.candidate.is_none(), "hover never selects");
        let mut ctrl = moved(x, y);
        ctrl.modifiers = KeyModifiers::CONTROL;
        app.on_mouse(&ctrl, FRAME);
        assert_eq!(written(&app), b"\x1b[<51;3;2M");
    }

    #[test]
    fn hover_resets_when_the_active_session_changes() {
        let (mut app, panel) = tracking_app(b"\x1b[?1003h\x1b[?1006h");
        let (x, y) = (panel.x + 3, panel.y + 2);
        app.on_mouse(&mouse_at(MouseEventKind::Moved, x, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;3;2M");
        app.terms.open(term_sess("api-2", "devsandbox-api-2"));
        app.terms.active_session().unwrap().feed_output(b"\x1b[?1003h\x1b[?1006h");
        app.on_mouse(&mouse_at(MouseEventKind::Moved, x, y), FRAME);
        assert_eq!(written(&app), b"\x1b[<35;3;2M");
    }

    #[test]
    fn hover_is_dropped_without_any_motion() {
        for modes in [&b""[..], b"\x1b[?9h", b"\x1b[?1000h\x1b[?1006h", b"\x1b[?1002h\x1b[?1006h"] {
            let (mut app, panel) = tracking_app(modes);
            app.on_mouse(&mouse_at(MouseEventKind::Moved, panel.x + 3, panel.y + 2), FRAME);
            assert!(written(&app).is_empty(), "{modes:?}");
        }
        let (mut app, panel) = tracking_app(b"\x1b[?1003h");
        app.terms.active_session().unwrap().set_exited();
        app.on_mouse(&mouse_at(MouseEventKind::Moved, panel.x + 3, panel.y + 2), FRAME);
        assert!(written(&app).is_empty());
    }

    #[test]
    fn a_modal_hides_the_terminal_from_the_mouse() {
        let (mut app, panel) = tracking_app(b"");
        for i in 0..60 {
            app.terms.active_session().unwrap().feed_output(format!("line {i}\r\n").as_bytes());
        }
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.modal, Modal::Help(_)));
        let (x, y) = (panel.x + 2, panel.y + 2);
        app.on_mouse(&mouse_at(MouseEventKind::Down(MouseButton::Left), x, y), FRAME);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, x, y), FRAME);
        assert_eq!(app.focus, Focus::Dashboard);
        let session = app.terms.active_session().unwrap();
        assert_eq!(session.parser().lock().unwrap().screen().scrollback(), 0);
    }

    #[test]
    fn wheel_sends_arrows_on_the_alternate_screen_without_mouse_tracking() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        let session = app.terms.active_session().unwrap();
        session.feed_output(b"\x1b[?1049h\x1b[?1h");
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        let (x, y) = (panel.x + 2, panel.y + 2);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollDown, x, y), FRAME);
        let session = app.terms.active_session().unwrap();
        assert_eq!(session.take_written(), b"\x1bOB\x1bOB\x1bOB");
        assert_eq!(session.parser().lock().unwrap().screen().scrollback(), 0);
    }

    #[test]
    fn wheel_on_an_exited_session_only_scrolls_back() {
        let mut app = new_app();
        app.terms.open(term_sess("web-1", "devsandbox-web-1"));
        let session = app.terms.active_session().unwrap();
        for i in 0..60 {
            session.feed_output(format!("line {i}\r\n").as_bytes());
        }
        session.feed_output(b"\x1b[?1000h");
        session.set_exited();
        let panel = crate::tui::ui::terminal_panel_rect(FRAME, false);
        app.on_mouse(&mouse_at(MouseEventKind::ScrollUp, panel.x + 2, panel.y + 2), FRAME);
        let session = app.terms.active_session().unwrap();
        assert!(session.take_written().is_empty());
        assert_eq!(session.parser().lock().unwrap().screen().scrollback(), 3);
    }

    #[test]
    fn keys_follow_the_childs_kitty_flags() {
        let mut app = new_app();
        open_test_term(&mut app, "web-1", "devsandbox-web-1");
        let ctrl_m = KeyEvent::new(KeyCode::Char('m'), KeyModifiers::CONTROL);
        let written = |app: &App| app.terms.active_session().unwrap().take_written();
        app.on_key(ctrl_m);
        assert_eq!(written(&app), b"\r");
        app.terms.active_session().unwrap().feed_output(b"\x1b[?1049h\x1b[>1u");
        app.on_key(ctrl_m);
        assert_eq!(written(&app), b"\x1b[109;5u");
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(written(&app), b"a");
    }

    #[test]
    fn terminal_focus_swallows_dashboard_keys() {
        let mut app = new_app();
        open_test_term(&mut app, "web-1", "devsandbox-web-1");
        let before = app.tab;
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.tab, before);
        app.on_key(key(KeyCode::Char('q')));
        assert!(!app.should_quit);
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn ctrl_bracket_and_f12_leave_terminal() {
        let mut app = new_app();
        open_test_term(&mut app, "web-1", "devsandbox-web-1");
        app.on_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Dashboard);

        open_test_term(&mut app, "web-1", "devsandbox-web-1");
        app.on_key(key(KeyCode::F(12)));
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn enter_terminal_needs_a_terminal() {
        let mut app = new_app();
        app.on_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Dashboard);
        assert_eq!(app.status.as_deref(), Some("no terminal open — press t"));
        app.on_key(key(KeyCode::F(12)));
        assert_eq!(app.focus, Focus::Dashboard);
        assert_eq!(app.status.as_deref(), Some("no terminal open — press t"));

        app.terms
            .open(TermSession::test_session("web-1", "devsandbox-web-1", 24, 80));
        app.on_key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::CONTROL));
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn dashboard_brackets_cycle_and_x_closes() {
        let mut app = new_app();
        app.terms
            .open(TermSession::test_session("a", "devsandbox-a", 24, 80));
        app.terms
            .open(TermSession::test_session("b", "devsandbox-b", 24, 80));
        app.on_key(key(KeyCode::Char(']')));
        assert_eq!(app.terms.active(), 0);
        app.on_key(key(KeyCode::Char('[')));
        assert_eq!(app.terms.active(), 1);
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.terms.sessions().len(), 1);
        assert_eq!(app.terms.active_session().unwrap().title, "a");
    }

    #[test]
    fn exited_terminal_swallows_keys_but_leaves() {
        let mut app = new_app();
        app.terms
            .open(TermSession::test_session("web-1", "devsandbox-web-1", 24, 80));
        app.terms.active_session().unwrap().set_exited();
        app.focus = Focus::Terminal;
        app.on_key(key(KeyCode::Char('a')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.focus, Focus::Terminal);
        app.on_key(key(KeyCode::F(12)));
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn x_closes_exited_terminal_and_returns_to_dashboard() {
        let mut app = new_app();
        app.terms
            .open(TermSession::test_session("web-1", "devsandbox-web-1", 24, 80));
        app.terms.active_session().unwrap().set_exited();
        app.focus = Focus::Terminal;
        app.on_key(key(KeyCode::Char('x')));
        assert!(app.terms.is_empty());
        assert_eq!(app.focus, Focus::Dashboard);
    }

    #[test]
    fn x_closes_exited_terminal_but_stays_focused_with_others() {
        let mut app = new_app();
        app.terms
            .open(TermSession::test_session("web-1", "devsandbox-web-1", 24, 80));
        app.terms
            .open(TermSession::test_session("web-2", "devsandbox-web-2", 24, 80));
        app.terms.active_session().unwrap().set_exited();
        app.focus = Focus::Terminal;
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.terms.sessions().len(), 1);
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn term_target_instance_requires_running() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, ContainerStatus::Missing));
        app.on_key(key(KeyCode::Down));
        assert_eq!(
            app.term_target(),
            Err("terminal: `inst0` is not running".into())
        );
        app.set_snapshot(snapshot_with_status(1, running()));
        app.on_key(key(KeyCode::Down));
        assert_eq!(
            app.term_target(),
            Ok(("inst0".into(), "devsandbox-inst0".into(), true))
        );
    }

    #[test]
    fn term_target_service_picks_first_running() {
        let mut app = new_app();
        app.tab = Tab::Services;
        app.set_snapshot(service_snapshot(vec![(
            "devsandbox-svc-web-1".into(),
            ContainerStatus::Exited("Exited (0)".into()),
            Runtime::Docker,
        )]));
        assert_eq!(
            app.term_target(),
            Err("terminal: no running container for `svc`".into())
        );
        app.set_snapshot(service_snapshot(vec![
            (
                "devsandbox-svc-web-1".into(),
                ContainerStatus::Exited("Exited (0)".into()),
                Runtime::Docker,
            ),
            ("devsandbox-svc-api-2".into(), running(), Runtime::Docker),
        ]));
        assert_eq!(
            app.term_target(),
            Ok(("svc-api-2".into(), "devsandbox-svc-api-2".into(), false))
        );
    }

    #[test]
    fn a_machines_rows_open_terminals_through_the_local_cli() {
        for kind in [crate::serve::machines::MachineKind::Ssh, crate::serve::machines::MachineKind::Inbound] {
            let mut app = machine_app();
            app.machines[0].kind = kind;
            app.selected[Tab::Instances.index()] = 5;
            let target = app.term_target();
            assert_eq!(target, Ok(("box/inst1".into(), "box/devsandbox-inst1".into(), true)));
            assert_eq!(app.term_argv("box/inst1", "box/devsandbox-inst1", true, ID), Err("terminal: the devsandbox executable isn't known yet".into()));
            app.exec_cli = Ok(cli());
            let (argv, attach) = app.term_argv("box/inst1", "box/devsandbox-inst1", true, ID).unwrap();
            assert_eq!(argv, ["/opt/bin/devsandbox", "exec", "-i", "-t", "--reserve-255", "--session=1790000000-a1b2", "--", "box/inst1"]);
            assert_eq!(attach, Some(["/opt/bin/devsandbox", "exec", "--reserve-255", "--attach=1790000000-a1b2", "--", "box/inst1"].map(String::from).to_vec()));
            let (argv, attach) = app.term_argv("inst1", "devsandbox-inst1", true, ID).unwrap();
            assert_eq!(argv[..4], ["/opt/bin/devsandbox", "-C", "/home/u/cfg", "exec"]);
            assert_eq!(attach, None);
            assert_eq!(app.exec_argv("box/inst1", &["uname".into()]).unwrap(), ["/opt/bin/devsandbox", "exec", "-i", "-t", "--", "box/inst1", "uname"]);
            assert_eq!(app.exec_argv("nope/x", &[]), Err("no machine named `nope`".into()));
            let mut seen = app.machines.clone();
            seen[0].via = Some("k".into());
            seen[0].kind = crate::serve::machines::MachineKind::Routed;
            let real = std::mem::replace(&mut app.machines, seen);
            assert_eq!(app.exec_argv("box/inst1", &[]).unwrap(), ["/opt/bin/devsandbox", "exec", "-i", "-t", "--", "box/inst1"]);
            assert_eq!(app.term_argv("box/inst1", "box/devsandbox-inst1", true, ID).unwrap().0[..5], ["/opt/bin/devsandbox", "exec", "-i", "-t", "--reserve-255"]);
            app.machines = real;

            app.terms.open(term_sess("box/inst1", "box/devsandbox-inst1"));
            assert_eq!(app.terms.find("devsandbox-inst1"), None);
            assert_eq!(app.terms.find("box/devsandbox-inst1"), Some(0));

            app.tab = Tab::Services;
            let db = app.snapshot.as_ref().unwrap().services.iter().position(|s| s.name == "db").unwrap();
            app.selected[Tab::Services.index()] = db;
            assert_eq!(app.term_target(), Ok(("box/svc-db".into(), "box/devsandbox-svc-db".into(), false)));
            let unused = app.term_argv("box/svc-db", "box/devsandbox-svc-db", false, ID).unwrap_err();
            assert!(unused.contains("no instance on `box` uses service `db`"), "{unused}");
            app.snapshot.as_mut().unwrap().services[db].used_by = vec!["inst1".into()];
            let (argv, attach) = app.term_argv("box/svc-db", "box/devsandbox-svc-db", false, ID).unwrap();
            assert_eq!(attach, None, "a service tab doesn't re-dial");
            assert_eq!(argv, ["/opt/bin/devsandbox", "exec", "--service=db", "--", "box/inst1"]);
        }
    }

    const ID: &str = "1790000000-a1b2";

    fn attach() -> Vec<String> {
        vec!["devsandbox".into(), "attach".into()]
    }

    #[test]
    fn redial_waits_then_re_dials_until_the_session_answers() {
        use std::time::Duration;
        let t0 = Instant::now();
        let s = Duration::from_secs;
        let mut r = Redial::new(attach(), t0);
        assert_eq!(r.step(None, t0 + s(60)), None, "running");
        assert!(r.live() && !r.ended());
        assert_eq!(r.step(Some(255), t0 + s(60)), None);
        assert_eq!(r.attempt(), Some(1));
        assert_eq!(r.step(None, t0 + s(60) + Duration::from_millis(500)), None, "still waiting");
        assert_eq!(r.step(None, t0 + s(61)), Some(&attach()[..]));
        r.dialed(t0 + s(61));
        assert!(r.live() && r.attempt().is_none());
        assert_eq!(r.step(Some(255), t0 + s(62)), None);
        assert_eq!(r.attempt(), Some(2));
        assert_eq!(r.step(None, t0 + s(63)), None);
        assert_eq!(r.step(None, t0 + s(64)), Some(&attach()[..]));
        r.dialed(t0 + s(64));
        assert_eq!(r.step(Some(0), t0 + s(90)), None);
        assert!(r.ended());
        assert_eq!(r.step(Some(255), t0 + s(200)), None, "ended stays ended");

        let mut r = Redial::new(attach(), t0);
        assert_eq!(r.step(Some(255), t0 + Duration::from_millis(300)), None);
        assert!(r.ended());
        let mut r = Redial::new(attach(), t0);
        r.step(Some(255), t0 + s(60));
        r.step(None, t0 + s(61));
        r.dialed(t0 + s(61));
        r.step(Some(250), t0 + s(62));
        assert!(r.ended());
    }

    #[test]
    fn a_dropped_remote_tab_reconnects_in_place() {
        use std::time::Duration;
        let mut app = new_app();
        let t0 = Instant::now();
        let mut remote = TermSession::test_session("box/web", "box/devsandbox-web", 24, 80);
        remote.redial = Some(Redial::new(attach(), t0));
        app.terms.open(remote);
        app.terms.open(TermSession::test_session("web", "devsandbox-web", 24, 80));
        app.redial_terminals(t0 + Duration::from_secs(30));
        assert!(!app.terms.sessions()[0].reconnecting(), "running");

        app.terms.sessions_mut()[0].set_exited_with(255);
        app.terms.sessions_mut()[1].set_exited_with(255);
        app.redial_terminals(t0 + Duration::from_secs(30));
        let tabs = app.terms.sessions();
        assert!(tabs[0].reconnecting() && tabs[0].redial.as_ref().unwrap().attempt() == Some(1));
        assert!(!tabs[1].reconnecting(), "a local tab just exits");
        assert_eq!(app.terms.find("box/devsandbox-web"), Some(0), "`t` focuses the reconnecting tab");
        assert_eq!(app.terms.find("devsandbox-web"), None);
        assert_eq!(crate::tui::ui::terminal_tab_labels(&app), ["1:box/web (reconnecting…)", "2:web (exited)"]);
        let mut second = Redial::new(attach(), t0);
        second.step(Some(255), t0 + Duration::from_secs(30));
        assert!(second.step(None, t0 + Duration::from_secs(31)).is_some());
        second.dialed(t0 + Duration::from_secs(31));
        second.step(Some(255), t0 + Duration::from_secs(32));
        let saved = app.terms.sessions_mut()[0].redial.replace(second);
        assert_eq!(crate::tui::ui::terminal_tab_labels(&app)[0], "1:box/web (reconnecting… 2)");
        app.terms.sessions_mut()[0].redial = saved;

        app.terms.set_active(0);
        app.focus = Focus::Terminal;
        app.on_key(key(KeyCode::Char('a')));
        assert!(app.terms.sessions()[0].take_written().is_empty());
        app.on_key(key(KeyCode::Char('x')));
        assert_eq!(app.terms.sessions().len(), 1);
        assert_eq!(app.terms.sessions()[0].title, "web");
    }

    fn cli() -> ExecCli {
        ExecCli { exe: Some("/opt/bin/devsandbox".into()), root: "/home/u/cfg".into() }
    }

    #[test]
    fn a_terminal_on_a_host_opens_here_and_from_another_machine_unless_unsandboxed() {
        let mut row = snapshot_with_status(1, ContainerStatus::Host).instances.remove(0);
        (row.container, row.runtime, row.os_sandbox) = (None, None, Some(false));
        assert_eq!(instance_term_target(&row, "terminal"), Ok(("inst0".into(), "host:inst0".into(), true)));
        let gone = InstanceRow { status: ContainerStatus::Missing, ..row.clone() };
        assert!(instance_term_target(&gone, "terminal").unwrap_err().contains("folder is gone"));
        let there = InstanceRow { machine: Some("a".into()), ..row };
        let why = instance_term_target(&there, "terminal").unwrap_err();
        assert!(why.starts_with("terminal: `a/inst0`") && why.contains("`os-sandbox = false`"), "{why}");
        let sandboxed = InstanceRow { os_sandbox: Some(true), ..there };
        assert_eq!(instance_term_target(&sandboxed, "terminal"), Ok(("a/inst0".into(), "a/host:inst0".into(), true)));
    }

    #[test]
    fn sessions_on_a_host_are_listed_here_and_from_another_machine_unless_unsandboxed() {
        for (row, os_sandbox, listed) in [(1, false, true), (5, true, true), (5, false, false)] {
            let mut app = machine_app();
            let mut snap = app.snapshot.take().unwrap();
            let machine = if row == 5 { Some("box") } else { None };
            let on_host = snap.instances.iter_mut().filter(|i| i.machine.as_deref() == machine);
            on_host.for_each(|i| (i.container, i.status, i.os_sandbox) = (None, ContainerStatus::Host, Some(os_sandbox)));
            app.set_snapshot(snap);
            app.selected[Tab::Instances.index()] = row;
            app.attach_session();
            assert_eq!(app.pending_fetch.len(), usize::from(listed), "{:?}", app.status);
        }
    }

    #[test]
    fn exec_cli_argv_puts_the_instance_after_the_separator() {
        let base = ["/opt/bin/devsandbox", "-C", "/home/u/cfg", "exec", "-i", "-t", "--", "-web"];
        assert_eq!(cli().argv("-web", &[]).unwrap(), base);
        let cmd = ["ls".to_string(), "-la".to_string()];
        assert_eq!(cli().argv("-web", &cmd).unwrap(), [&base[..], &["ls", "-la"]].concat());
    }

    #[test]
    fn instance_terminal_runs_devsandbox_exec() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, running()));
        assert_eq!(
            app.term_argv("inst0", "devsandbox-inst0", true, ID),
            Err("terminal: the devsandbox executable isn't known yet".into())
        );
        app.exec_cli = Ok(cli());
        assert_eq!(app.term_argv("inst0", "devsandbox-inst0", true, ID), Ok((cli().argv("inst0", &[]).unwrap(), None)));
    }

    #[test]
    fn service_terminal_runs_its_containers_runtime() {
        let mut app = new_app();
        app.set_snapshot(service_snapshot(vec![
            ("devsandbox-svc-api-1".into(), running(), Runtime::Docker),
            ("devsandbox-svc-api-2".into(), running(), Runtime::Podman),
        ]));
        for (container, runtime) in [("devsandbox-svc-api-1", Runtime::Docker), ("devsandbox-svc-api-2", Runtime::Podman)] {
            let (argv, attach) = app.term_argv("svc", container, false, ID).unwrap();
            assert_eq!(attach, None);
            let (program, leading) = crate::runtime::of(runtime).engine();
            let engine: Vec<String> = std::iter::once(program).chain(leading).collect();
            assert_eq!(argv[..engine.len()], engine);
            assert_eq!(argv[engine.len()..], [&["exec", "-i", "-t", container][..], &SHELL_FALLBACK_CMD[..]].concat());
        }
        assert!(app.term_argv("svc", "devsandbox-svc-gone", false, ID).unwrap_err().contains("not in the snapshot"));
        assert!(app.exec_cli.is_err());

        app.set_snapshot(service_snapshot(vec![
            ("devsandbox-svc-db".into(), ContainerStatus::Exited("Exited (0)".into()), Runtime::Docker),
            ("devsandbox-svc-db".into(), running(), Runtime::Podman),
        ]));
        let (argv, _) = app.term_argv("svc", "devsandbox-svc-db", false, ID).unwrap();
        assert_eq!(argv[0], crate::runtime::of(Runtime::Podman).engine().0, "of two copies, the one running");
    }

    #[test]
    fn exec_cli_attach_argv_is_an_attach_only_exec() {
        use clap::Parser;
        let argv = cli().attach_argv("-web", ID).unwrap();
        assert_eq!(argv, ["/opt/bin/devsandbox", "-C", "/home/u/cfg", "exec", "--attach=1790000000-a1b2", "--", "-web"]);
        let parsed = crate::Cli::try_parse_from(std::iter::once("devsandbox").chain(argv[1..].iter().map(String::as_str))).unwrap();
        assert!(matches!(
            parsed.command.unwrap(),
            crate::Command::Exec { attach: Some(Some(ref a)), session: None, name: Some(ref name), ref command, .. }
                if a == ID && name == "-web" && command.is_empty()
        ));
    }

    #[test]
    fn a_queues_a_sessions_fetch_for_a_running_instance_row() {
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, ContainerStatus::Missing));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), []);
        assert_eq!(app.status.as_deref(), Some("attach: `inst0` is not running"));

        app.set_snapshot(snapshot_with_status(1, running()));
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), [Fetch::Sessions { instance: "inst0".into() }]);

        let mut app = app_on_proc_row(&["7"]);
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), []);

        let mut app = machine_app();
        app.selected[Tab::Instances.index()] = 5;
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), [Fetch::Sessions { instance: "box/inst1".into() }]);
        app.machines[0].state = crate::serve::snapshots::LinkState::Unreachable;
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), []);
        assert_eq!(app.status.as_deref(), Some("attach: `box/inst1`'s machine is unreachable"));
        app.tab = Tab::Services;
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.take_pending_fetch(), []);
    }

    const RUNNING: &str = "1790000000-a1b2 running detached 2026-01-01T00:00:00Z bash -l";
    const OTHER: &str = "1790000100-c3d4 running detached 2026-01-01T00:01:40Z vim";
    const ATTACHED: &str = "1790000200-e5f6 running attached 2026-01-01T00:03:20Z zsh -l";

    fn attach_app() -> App {
        let mut app = new_app();
        app.set_snapshot(snapshot_with_status(1, running()));
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() });
        app
    }

    #[test]
    fn sessions_listed_reports_an_error_or_none() {
        let mut app = attach_app();
        app.sessions_listed("inst0", Err("attach: no instance `inst0`".into()));
        assert_eq!(app.status.as_deref(), Some("attach: no instance `inst0`"));
        let lines = vec![
            "1790000100-c3d4 exited 0 - 2026-01-01T00:01:40Z vim".to_string(),
            "1790000200-e5f6 lost - 2026-01-01T00:03:20Z sh".to_string(),
        ];
        app.sessions_listed("inst0", Ok(lines));
        assert_eq!(app.status.as_deref(), Some("attach: no running session in `inst0`"));
        assert!(app.terms.is_empty() && matches!(app.modal, Modal::None));
    }

    #[test]
    fn a_single_attached_session_opens_a_tab() {
        let mut app = attach_app();
        app.sessions_listed("inst0", Ok(vec![ATTACHED.into(), "1790000100-c3d4 exited 0 - 2026-01-01T00:01:40Z vim".into()]));
        assert_eq!(app.status, None);
        assert_eq!(app.terms.sessions().len(), 1);
        assert!(matches!(app.modal, Modal::None));

        let mut app = machine_app();
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() });
        app.sessions_listed("box/inst1", Ok(vec![ATTACHED.into(), OTHER.into()]));
        assert!(matches!(app.modal, Modal::None), "the one detached wins");
        assert_eq!(app.terms.sessions()[0].redial.as_ref().unwrap().attach[3], "--attach=1790000100-c3d4");
    }

    #[test]
    fn one_detached_session_opens_an_attach_tab() {
        let mut app = attach_app();
        app.terms.open(term_sess("inst0", "devsandbox-inst0"));
        assert_eq!(app.attach_argvs("inst0", ID), Ok((ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() }.attach_argv("inst0", ID).unwrap(), None)));
        app.sessions_listed("inst0", Ok(vec![RUNNING.into()]));
        assert_eq!(app.status, None);
        let tabs = app.terms.sessions();
        assert_eq!(tabs.len(), 2, "not deduped against the `t` tab");
        assert_eq!((tabs[1].title.as_str(), tabs[1].container.as_str()), ("inst0", "devsandbox-inst0"));
        assert!(tabs[1].redial.is_none());
        assert_eq!(app.focus, Focus::Terminal);

        let mut app = machine_app();
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() });
        app.sessions_listed("box/inst1", Ok(vec![RUNNING.into()]));
        let tab = &app.terms.sessions()[0];
        assert_eq!((tab.title.as_str(), tab.container.as_str()), ("box/inst1", "box/devsandbox-inst1"));
        let attach = ["/bin/true", "exec", "--reserve-255", "--attach=1790000000-a1b2", "--", "box/inst1"].map(String::from).to_vec();
        assert_eq!(tab.redial.as_ref().unwrap().attach, attach);
        assert_eq!(app.attach_argvs("box/inst1", ID), Ok((attach.clone(), Some(attach))));
    }

    #[test]
    fn several_sessions_open_a_picker() {
        let mut app = attach_app();
        app.sessions_listed("inst0", Ok(vec![ATTACHED.into(), RUNNING.into(), OTHER.into()]));
        let Modal::Confirm(view) = &app.modal else { panic!("no picker") };
        assert_eq!(view.question, "inst0: attach to a session");
        assert_eq!(view.body, [format!("› {RUNNING}"), format!("  {OTHER}"), format!("  {ATTACHED}")]);
        assert_eq!(view.keys_hint(), "↑↓ move · enter attach · esc cancel");
        assert_eq!(view.choices(), "[enter] attach (an attached one is taken over)  [esc] cancel");
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None) && app.terms.is_empty());

        let mut app = attach_app();
        let other_attached = OTHER.replace("detached", "attached");
        app.sessions_listed("inst0", Ok(vec![ATTACHED.into(), other_attached.clone()]));
        let Modal::Confirm(view) = &app.modal else { panic!("no picker") };
        assert_eq!(view.body, [format!("› {ATTACHED}"), format!("  {other_attached}")]);
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.modal, Modal::None) && app.terms.is_empty());

        let mut app = machine_app();
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() });
        app.sessions_listed("box/inst1", Ok(vec![RUNNING.into(), OTHER.into()]));
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('k')));
        let Modal::Confirm(view) = &app.modal else { panic!("no picker") };
        assert_eq!(view.body[1], format!("› {OTHER}"));
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.modal, Modal::None));
        let tabs = app.terms.sessions();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].redial.as_ref().unwrap().attach[3], "--attach=1790000100-c3d4");
        assert_eq!(app.focus, Focus::Terminal);
    }

    #[test]
    fn a_or_enter_on_a_session_row_attaches_it() {
        let mut app = select_session_row(attach_app(), "inst0", "1790000000-a1b2 attached bash -l");
        app.on_key(key(KeyCode::Char('a')));
        assert_eq!(app.terms.sessions().len(), 1);
        assert_eq!(app.focus, Focus::Terminal);
        app.focus = Focus::Dashboard;
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.terms.sessions().len(), 2, "never deduped");
        assert!(matches!(app.modal, Modal::None), "enter isn't the config view here");

        let mut app = machine_app();
        app.exec_cli = Ok(ExecCli { exe: Some("/bin/true".into()), root: "/home/u/cfg".into() });
        let mut app = select_session_row(app, "box/inst1", "1790000100-c3d4 detached vim");
        app.on_key(key(KeyCode::Enter));
        let tab = &app.terms.sessions()[0];
        assert_eq!(tab.title, "box/inst1");
        assert_eq!(tab.redial.as_ref().unwrap().attach[3], "--attach=1790000100-c3d4");
    }

    #[test]
    fn find_dedup_vs_force_new() {
        let mut app = new_app();
        let dead = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        dead.set_exited();
        app.terms.open(dead);
        assert_eq!(app.terms.find("devsandbox-web-1"), None);
        app.terms
            .open(TermSession::test_session("web-1", "devsandbox-web-1", 24, 80));
        assert_eq!(app.terms.find("devsandbox-web-1"), Some(1));
    }
}
