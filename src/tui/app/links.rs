//! Clickable links (docs/architecture/dashboard/selection.md, *Routing*):
//! the draw records where each link is on screen, a click (press and
//! release on the same link, with no drag off the pressed cell) queues it,
//! and the event loop opens or copies it, then reports back.

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use super::App;

impl App {
    pub fn clear_links(&self) {
        self.links.borrow_mut().clear();
    }

    pub fn add_link(&self, rect: Rect, url: &str) {
        if !rect.is_empty() {
            self.links.borrow_mut().push((rect, url.to_string()));
        }
    }

    fn link_at(&self, col: u16, row: u16) -> Option<String> {
        let links = self.links.borrow();
        links.iter().find(|(r, _)| r.contains((col, row).into())).map(|(_, url)| url.clone())
    }

    pub(super) fn link_mouse(&mut self, ev: &MouseEvent) {
        let at = (ev.column, ev.row);
        match ev.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.link_press = self.link_at(at.0, at.1).filter(|_| self.prompt.is_none()).map(|url| (url, at));
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.link_press.as_ref().is_some_and(|(_, pressed)| *pressed != at) {
                    self.link_press = None;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some((url, _)) = self.link_press.take()
                    && self.link_at(at.0, at.1).as_ref() == Some(&url)
                {
                    if crate::inbox::is_url(&url) {
                        self.status = Some(format!("opening {url}…"));
                        self.pending_link = Some(url);
                    } else {
                        self.status = Some(format!("not a web address, not opening: {url}"));
                    }
                }
            }
            _ => {}
        }
    }

    pub fn take_pending_link(&mut self) -> Option<String> {
        self.pending_link.take()
    }

    pub fn link_opened(&mut self, url: String, opened: Result<(), String>) {
        match opened {
            Ok(()) => self.status = Some(format!("opened {url}")),
            Err(why) => self.copy_link(url, why),
        }
    }

    pub fn copy_link(&mut self, url: String, why: String) {
        let note = format!("copied {url}: {why}");
        *self.clipboard.borrow_mut() = Some((url, Some(note)));
    }
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::super::test_support::*;
    use super::super::*;
    use crate::serve::api::{WebReachChoice, WebStatus};

    const DOWN: MouseEventKind = MouseEventKind::Down(MouseButton::Left);
    const DRAG: MouseEventKind = MouseEventKind::Drag(MouseButton::Left);
    const UP: MouseEventKind = MouseEventKind::Up(MouseButton::Left);
    const LAN: &str = "http://192.168.1.23:7690/";

    fn draw(app: &App) -> Vec<String> {
        let mut term = Terminal::new(TestBackend::new(FRAME.width, FRAME.height)).unwrap();
        term.draw(|f| crate::tui::ui::draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect()
    }

    fn ev(app: &mut App, kind: MouseEventKind, (col, row): (u16, u16)) {
        app.on_mouse(&mouse_at(kind, col, row), FRAME);
    }

    fn click(app: &mut App, at: (u16, u16)) {
        ev(app, DOWN, at);
        ev(app, UP, at);
    }

    fn find(rows: &[String], needle: &str, skip: &str) -> (u16, u16) {
        let y = rows.iter().position(|r| r.contains(needle) && !r.contains(skip)).unwrap_or_else(|| panic!("{needle}:\n{}", rows.join("\n")));
        let x = rows[y][..rows[y].find(needle).unwrap()].chars().count();
        (x as u16, y as u16)
    }

    fn status(enabled: bool, error: Option<&str>, urls: &[&str]) -> WebStatus {
        let choice = |reach: &str, address: &str| WebReachChoice {
            reach: reach.into(),
            on: urls.contains(&address),
            available: true,
            why: None,
            address: Some(address.into()),
        };
        let network = urls.iter().copied().find(|u| !u.contains("127.0.0.1")).unwrap_or(LAN);
        let choices = vec![choice("local", "http://127.0.0.1:7690/"), choice("network", network)];
        let mut reaches: Vec<String> = choices.iter().filter(|c| c.on).map(|c| c.reach.clone()).collect();
        if reaches.is_empty() {
            reaches.push("network".into());
        }
        WebStatus {
            enabled,
            running: enabled && error.is_none(),
            pid: Some(42),
            port: 7690,
            reaches,
            choices,
            urls: urls.iter().map(|u| u.to_string()).collect(),
            error: error.map(String::from),
            restarts: 2,
        }
    }

    fn devices_app(status: WebStatus) -> (App, Vec<String>) {
        let mut app = new_app();
        app.on_key(key(KeyCode::Char('6')));
        app.set_web_server(Some(status), true);
        let rows = draw(&app);
        (app, rows)
    }

    fn running_app() -> (App, Vec<String>) {
        devices_app(status(true, None, &["http://127.0.0.1:7690/", LAN]))
    }

    #[test]
    fn a_click_on_an_address_queues_it() {
        let (mut app, rows) = running_app();
        let (x, y) = find(&rows, LAN, "S stops");
        click(&mut app, (x + 3, y));
        assert_eq!(app.take_pending_link().as_deref(), Some(LAN));
        assert_eq!(app.status.as_deref(), Some(format!("opening {LAN}…").as_str()));
        assert!(app.selection.is_none());
        let (x, y) = find(&rows, "http://127.0.0.1:7690/", "S stops");
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link().as_deref(), Some("http://127.0.0.1:7690/"));
        click(&mut app, (x + LAN.len() as u16 + 2, find(&rows, LAN, "S stops").1));
        assert_eq!(app.take_pending_link(), None, "the label beside it");
        click(&mut app, (x - 1, y));
        assert_eq!(app.take_pending_link(), None, "the border");
    }

    #[test]
    fn only_the_address_lines_are_links() {
        let (mut app, rows) = devices_app(status(true, Some(&format!("cannot bind {LAN}")), &[LAN]));
        let (x, y) = find(&rows, &format!("bind {LAN}"), "your network");
        click(&mut app, (x + 5, y));
        assert_eq!(app.take_pending_link(), None, "the address in the error");
        let (x, y) = find(&rows, LAN, "bind");
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link().as_deref(), Some(LAN));

        let (mut app, rows) = devices_app(status(false, None, &[]));
        let (x, y) = find(&rows, LAN, "\u{0}");
        assert!(rows[y as usize].contains("off · s starts"));
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link(), None, "an off server's address");
        assert!(app.links.borrow().is_empty());
    }

    #[test]
    fn a_modal_over_the_panel_hides_its_links() {
        let (mut app, rows) = running_app();
        let (x, y) = find(&rows, LAN, "S stops");
        app.on_key(key(KeyCode::Char('?')));
        assert!(matches!(app.modal, Modal::Help(_)));
        draw(&app);
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link(), None);
        assert!(app.links.borrow().is_empty());
    }

    #[test]
    fn a_link_other_than_http_is_not_opened() {
        let (mut app, rows) = devices_app(status(true, None, &["ftp://192.168.1.23/"]));
        let (x, y) = find(&rows, "ftp://192.168.1.23/", "S stops");
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link(), None);
        assert_eq!(app.status.as_deref(), Some("not a web address, not opening: ftp://192.168.1.23/"));
        draw(&app);
        assert_eq!(app.take_clipboard(), None, "nor copied");
    }

    #[test]
    fn a_drag_over_an_address_selects_and_opens_nothing() {
        let (mut app, rows) = running_app();
        let (x, y) = find(&rows, LAN, "S stops");
        ev(&mut app, DOWN, (x, y));
        ev(&mut app, DRAG, (x + 6, y));
        ev(&mut app, UP, (x + 6, y));
        assert!(app.selection.is_some());
        assert_eq!(app.take_pending_link(), None);
        ev(&mut app, DOWN, (x, y));
        ev(&mut app, DRAG, (x + 6, y));
        ev(&mut app, DRAG, (x, y));
        ev(&mut app, UP, (x, y));
        assert_eq!(app.take_pending_link(), None, "back where it started is still a drag");
    }

    #[test]
    fn a_click_with_the_command_line_open_opens_nothing() {
        let (mut app, rows) = running_app();
        app.on_key(key(KeyCode::Char(':')));
        let rows_now = draw(&app);
        let (x, y) = find(&rows_now, LAN, "S stops");
        assert_eq!((x, y), find(&rows, LAN, "S stops"));
        click(&mut app, (x, y));
        assert_eq!(app.take_pending_link(), None);
    }

    #[test]
    fn the_qr_modal_address_is_a_link_and_the_panel_under_it_is_not() {
        let (mut app, _) = running_app();
        app.on_key(key(KeyCode::Char('c')));
        assert!(matches!(app.modal, Modal::Qr(_)));
        let rows = draw(&app);
        assert_eq!(app.links.borrow().len(), 1, "the modal's address only");
        let (x, y) = find(&rows, LAN, "your network");
        click(&mut app, (x + LAN.len() as u16 - 1, y));
        assert_eq!(app.take_pending_link().as_deref(), Some(LAN));
        assert!(matches!(app.modal, Modal::Qr(_)), "stays open");
    }

    #[test]
    fn an_open_reports_back_and_a_failure_copies() {
        let mut app = new_app();
        app.link_opened(LAN.into(), Ok(()));
        assert_eq!(app.status.as_deref(), Some(format!("opened {LAN}").as_str()));
        assert_eq!(app.take_clipboard(), None);
        app.link_opened(LAN.into(), Err("cannot run `xdg-open`: not found".into()));
        let note = format!("copied {LAN}: cannot run `xdg-open`: not found");
        assert_eq!(app.take_copy(), Some((LAN.to_string(), Some(note))));
        assert_eq!(app.take_copy(), None);
        app.set_clipboard("selected text".into());
        assert_eq!(app.take_copy(), Some(("selected text".to_string(), None)), "a selection copy carries no link note");
    }
}
