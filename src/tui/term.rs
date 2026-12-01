//! PTY-backed terminal sessions for the dashboard's integrated terminal.
//!
//! A [`TermSession`] owns one child shell attached to a pseudo-terminal: the
//! PTY byte stream is fed into a [`vt100::Parser`] on a background reader
//! thread, so the ratatui event loop only has to render the parsed screen and
//! forward key bytes. The parser's callbacks emulate the kitty keyboard
//! protocol ([`super::kitty`]); the reader writes its query replies back
//! once the parser lock is released, so a slow PTY never stalls rendering.
//! The reader doesn't signal "dirty": the event loop redraws on a fixed
//! cadence while a terminal exists. Self-contained so the app state machine
//! ([`super::app`]) can stay I/O-free and unit-testable.
//!
//! After spawning, the PTY's slave end is dropped so only the child holds it:
//! otherwise the PTY never reports EOF when the child exits and the reader
//! hangs. Dropping a session kills and waits its child, so quitting the
//! dashboard never leaks the `exec` client holding the PTY.
//!
//! [`TermTabs`] holds the open sessions as a pure tab strip (active index,
//! open/dedup/next/prev/close); [`super::app`] drives it and forwards keys.

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEventKind};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use super::app::Redial;
use super::kitty::KittyState;

pub type TermParser = vt100::Parser<KittyState>;

type SharedWriter = Arc<Mutex<Box<dyn Write + Send>>>;

const SCROLLBACK_LINES: usize = 5000;

pub struct TermSession {
    pub title: String,
    pub container: String,
    parser: Arc<Mutex<TermParser>>,
    master: Option<Box<dyn MasterPty + Send>>,
    writer: SharedWriter,
    #[cfg(test)]
    written: Arc<Mutex<Vec<u8>>>,
    child: Option<Box<dyn Child + Send + Sync>>,
    exited: Arc<AtomicBool>,
    size: (u16, u16),
    exit_code: Option<i32>,
    pub redial: Option<Redial>,
}

type Spawned = (Box<dyn MasterPty + Send>, Box<dyn Child + Send + Sync>, Box<dyn Read + Send>, SharedWriter);

fn spawn_on_pty(argv: Vec<String>, rows: u16, cols: u16) -> Result<Spawned> {
    let pair = native_pty_system()
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .context("failed to open pty")?;

    let mut cmd = CommandBuilder::from_argv(argv.into_iter().map(Into::into).collect());
    cmd.env("TERM", "xterm-256color");
    let child = pair
        .slave
        .spawn_command(cmd)
        .context("failed to spawn shell in pty")?;
    drop(pair.slave);

    let reader = pair
        .master
        .try_clone_reader()
        .context("failed to clone pty reader")?;
    let writer: SharedWriter = Arc::new(Mutex::new(
        pair.master
            .take_writer()
            .context("failed to take pty writer")?,
    ));
    Ok((pair.master, child, reader, writer))
}

impl TermSession {
    pub fn spawn(
        title: String,
        container: String,
        argv: Vec<String>,
        rows: u16,
        cols: u16,
        kitty: bool,
    ) -> Result<TermSession> {
        let (master, child, reader, writer) = spawn_on_pty(argv, rows, cols)?;
        let parser = Arc::new(Mutex::new(new_parser(rows, cols, kitty)));
        let exited = Arc::new(AtomicBool::new(false));

        spawn_reader(reader, parser.clone(), writer.clone(), exited.clone());

        Ok(TermSession {
            title,
            container,
            parser,
            master: Some(master),
            writer,
            #[cfg(test)]
            written: Arc::default(),
            child: Some(child),
            exited,
            size: (rows, cols),
            exit_code: None,
            redial: None,
        })
    }

    pub fn respawn(&mut self, argv: Vec<String>) -> Result<()> {
        let (rows, cols) = self.size;
        let (master, child, reader, writer) = spawn_on_pty(argv, rows, cols)?;
        if let Some(mut old) = self.child.replace(child) {
            let _ = old.kill();
            let _ = old.wait();
        }
        self.master = Some(master);
        self.writer = writer;
        self.exited = Arc::new(AtomicBool::new(false));
        self.exit_code = None;
        spawn_reader(reader, self.parser.clone(), self.writer.clone(), self.exited.clone());
        Ok(())
    }

    pub fn exit_code(&mut self) -> Option<i32> {
        if self.exit_code.is_none() && self.exited() {
            let status = self.child.as_mut()?.try_wait().ok()??;
            self.exit_code = Some(i32::try_from(status.exit_code()).unwrap_or(i32::MAX));
        }
        self.exit_code
    }

    pub fn note(&self, line: &str) {
        if let Ok(mut parser) = self.parser.lock() {
            parser.process(format!("\r\n{line}\r\n").as_bytes());
        }
    }

    pub fn reconnecting(&self) -> bool {
        self.exited() && self.redial.as_ref().is_some_and(|r| !r.ended())
    }

    pub fn parser(&self) -> &Arc<Mutex<TermParser>> {
        &self.parser
    }

    pub fn take_clipboard(&self) -> Option<Vec<u8>> {
        self.parser.lock().ok()?.callbacks_mut().take_clipboard()
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        if self.size == (rows, cols) {
            return;
        }
        if let Some(master) = &self.master {
            let _ = master.resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            });
        }
        if let Ok(mut parser) = self.parser.lock() {
            parser.screen_mut().set_size(rows, cols);
        }
        self.size = (rows, cols);
    }

    pub fn write_key_bytes(&mut self, bytes: &[u8]) {
        write_pty(&self.writer, bytes);
    }

    pub fn exited(&self) -> bool {
        self.exited.load(Ordering::Relaxed)
    }

    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    #[cfg(test)]
    pub(crate) fn test_session(title: &str, container: &str, rows: u16, cols: u16) -> TermSession {
        let written: Arc<Mutex<Vec<u8>>> = Arc::default();
        TermSession {
            title: title.into(),
            container: container.into(),
            parser: Arc::new(Mutex::new(new_parser(rows, cols, true))),
            master: None,
            writer: Arc::new(Mutex::new(Box::new(TestWriter(written.clone())))),
            written,
            child: None,
            exited: Arc::new(AtomicBool::new(false)),
            size: (rows, cols),
            exit_code: None,
            redial: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_exited_with(&mut self, code: i32) {
        self.set_exited();
        self.exit_code = Some(code);
    }

    #[cfg(test)]
    pub(crate) fn set_exited(&self) {
        self.exited.store(true, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn take_written(&self) -> Vec<u8> {
        std::mem::take(&mut *self.written.lock().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn feed_output(&self, bytes: &[u8]) {
        process_output(&self.parser, &self.writer, bytes);
    }
}

#[cfg(test)]
struct TestWriter(Arc<Mutex<Vec<u8>>>);

#[cfg(test)]
impl Write for TestWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn new_parser(rows: u16, cols: u16, kitty: bool) -> TermParser {
    vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK_LINES, KittyState::new(kitty))
}

fn write_pty(writer: &SharedWriter, bytes: &[u8]) {
    if let Ok(mut w) = writer.lock() {
        let _ = w.write_all(bytes);
        let _ = w.flush();
    }
}

impl Drop for TermSession {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[derive(Default)]
pub struct TermTabs {
    sessions: Vec<TermSession>,
    active: usize,
}

impl TermTabs {
    pub fn sessions(&self) -> &[TermSession] {
        &self.sessions
    }

    pub fn active(&self) -> usize {
        self.active
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    pub fn resize_all(&mut self, rows: u16, cols: u16) {
        for session in &mut self.sessions {
            session.resize(rows, cols);
        }
    }

    pub fn take_clipboards(&self) -> Vec<(String, Vec<u8>)> {
        self.sessions
            .iter()
            .filter_map(|s| Some((s.title.clone(), s.take_clipboard()?)))
            .collect()
    }

    pub fn active_session(&self) -> Option<&TermSession> {
        self.sessions.get(self.active)
    }

    pub fn sessions_mut(&mut self) -> &mut [TermSession] {
        &mut self.sessions
    }

    pub fn active_session_mut(&mut self) -> Option<&mut TermSession> {
        self.sessions.get_mut(self.active)
    }

    pub fn open(&mut self, session: TermSession) {
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
    }

    pub fn find(&self, container: &str) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.container == container && (!s.exited() || s.reconnecting()))
    }

    pub fn set_active(&mut self, idx: usize) {
        if self.sessions.is_empty() {
            return;
        }
        self.active = idx.min(self.sessions.len() - 1);
    }

    pub fn next(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.active = (self.active + 1) % self.sessions.len();
    }

    pub fn prev(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.active = (self.active + self.sessions.len() - 1) % self.sessions.len();
    }

    pub fn close_active(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.sessions.remove(self.active);
        if self.active >= self.sessions.len() {
            self.active = self.sessions.len().saturating_sub(1);
        }
    }
}

fn spawn_reader(
    mut reader: Box<dyn Read + Send>,
    parser: Arc<Mutex<TermParser>>,
    writer: SharedWriter,
    exited: Arc<AtomicBool>,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => process_output(&parser, &writer, &buf[..n]),
                Err(_) => break,
            }
        }
        exited.store(true, Ordering::Relaxed);
    });
}

fn process_output(parser: &Mutex<TermParser>, writer: &SharedWriter, bytes: &[u8]) {
    let replies = match parser.lock() {
        Ok(mut parser) => {
            parser.process(bytes);
            if !parser.screen().alternate_screen() {
                parser.callbacks_mut().reset_alt();
            }
            parser.callbacks_mut().take_replies()
        }
        Err(_) => return,
    };
    if !replies.is_empty() {
        write_pty(writer, &replies);
    }
}

pub fn encode_wheel(
    up: bool,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    encoding: vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    let kind = if up { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown };
    encode_mouse(kind, modifiers, col, row, vt100::MouseProtocolMode::Press, encoding)
}

pub fn encode_mouse(
    kind: MouseEventKind,
    modifiers: KeyModifiers,
    col: u16,
    row: u16,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    use vt100::MouseProtocolMode as M;
    let code = |b: MouseButton| match b {
        MouseButton::Left => 0,
        MouseButton::Middle => 1,
        MouseButton::Right => 2,
    };
    let reported = match kind {
        MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => mode != M::None,
        MouseEventKind::Up(_) => matches!(mode, M::PressRelease | M::ButtonMotion | M::AnyMotion),
        MouseEventKind::Drag(_) => matches!(mode, M::ButtonMotion | M::AnyMotion),
        MouseEventKind::Moved => mode == M::AnyMotion,
        _ => false,
    };
    if !reported {
        return None;
    }
    let sgr = encoding == vt100::MouseProtocolEncoding::Sgr;
    let (mut button, release): (u32, bool) = match kind {
        MouseEventKind::Down(b) => (code(b), false),
        MouseEventKind::Up(b) if sgr => (code(b), true),
        MouseEventKind::Up(_) => (3, true),
        MouseEventKind::Drag(b) => (code(b) + 32, false),
        MouseEventKind::Moved => (3 + 32, false),
        MouseEventKind::ScrollUp => (64, false),
        MouseEventKind::ScrollDown => (65, false),
        _ => return None,
    };
    for (m, bit) in [
        (KeyModifiers::SHIFT, 4),
        (KeyModifiers::ALT, 8),
        (KeyModifiers::CONTROL, 16),
    ] {
        if modifiers.contains(m) {
            button |= bit;
        }
    }
    let (x, y) = (u32::from(col) + 1, u32::from(row) + 1);
    match encoding {
        vt100::MouseProtocolEncoding::Sgr => {
            let fin = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{button};{x};{y}{fin}").into_bytes())
        }
        vt100::MouseProtocolEncoding::Default => {
            let byte = |v: u32| u8::try_from(v + 32).ok();
            Some(vec![0x1b, b'[', b'M', byte(button)?, byte(x)?, byte(y)?])
        }
        vt100::MouseProtocolEncoding::Utf8 => {
            let mut out = b"\x1b[M".to_vec();
            for v in [button, x, y] {
                let c = char::from_u32(v + 32).filter(|c| u32::from(*c) < 0x800)?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            }
            Some(out)
        }
    }
}

pub fn encode_key(key: KeyEvent, application_cursor: bool) -> Option<Vec<u8>> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    let alt_prefixed = |body: Vec<u8>| -> Vec<u8> {
        if alt {
            let mut out = vec![0x1b];
            out.extend(body);
            out
        } else {
            body
        }
    };

    match key.code {
        KeyCode::Char(c) => {
            if ctrl {
                let byte = match c.to_ascii_lowercase() {
                    'a'..='z' => (c.to_ascii_lowercase() as u8) - b'a' + 1,
                    ' ' | '@' => 0x00,
                    '[' => 0x1b,
                    '\\' => 0x1c,
                    ']' => 0x1d,
                    '^' => 0x1e,
                    '_' | '/' => 0x1f,
                    _ => return None,
                };
                return Some(alt_prefixed(vec![byte]));
            }
            let mut body = [0u8; 4];
            let encoded = c.encode_utf8(&mut body).as_bytes().to_vec();
            Some(alt_prefixed(encoded))
        }
        KeyCode::Enter => Some(alt_prefixed(vec![b'\r'])),
        KeyCode::Tab => Some(alt_prefixed(vec![b'\t'])),
        KeyCode::BackTab => Some(b"\x1b[Z".to_vec()),
        KeyCode::Backspace => Some(alt_prefixed(vec![0x7f])),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(cursor_seq(b'A', application_cursor)),
        KeyCode::Down => Some(cursor_seq(b'B', application_cursor)),
        KeyCode::Right => Some(cursor_seq(b'C', application_cursor)),
        KeyCode::Left => Some(cursor_seq(b'D', application_cursor)),
        KeyCode::Home => Some(cursor_seq(b'H', application_cursor)),
        KeyCode::End => Some(cursor_seq(b'F', application_cursor)),
        KeyCode::PageUp => Some(b"\x1b[5~".to_vec()),
        KeyCode::PageDown => Some(b"\x1b[6~".to_vec()),
        KeyCode::Delete => Some(b"\x1b[3~".to_vec()),
        KeyCode::Insert => Some(b"\x1b[2~".to_vec()),
        KeyCode::F(n) => function_seq(n),
        _ => None,
    }
}

fn cursor_seq(final_byte: u8, application_cursor: bool) -> Vec<u8> {
    if application_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

fn function_seq(n: u8) -> Option<Vec<u8>> {
    let seq: &[u8] = match n {
        1 => b"\x1bOP",
        2 => b"\x1bOQ",
        3 => b"\x1bOR",
        4 => b"\x1bOS",
        5 => b"\x1b[15~",
        6 => b"\x1b[17~",
        7 => b"\x1b[18~",
        8 => b"\x1b[19~",
        9 => b"\x1b[20~",
        10 => b"\x1b[21~",
        11 => b"\x1b[23~",
        12 => b"\x1b[24~",
        _ => return None,
    };
    Some(seq.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn key_mods(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn plain_chars_encode_utf8() {
        assert_eq!(encode_key(key(KeyCode::Char('a')), false), Some(vec![b'a']));
        assert_eq!(encode_key(key(KeyCode::Char('Z')), false), Some(vec![b'Z']));
        assert_eq!(
            encode_key(key(KeyCode::Char('é')), false),
            Some("é".as_bytes().to_vec())
        );
    }

    #[test]
    fn ctrl_letters() {
        for (c, byte) in [('a', 0x01u8), ('c', 0x03), ('z', 0x1a)] {
            assert_eq!(
                encode_key(key_mods(KeyCode::Char(c), KeyModifiers::CONTROL), false),
                Some(vec![byte]),
                "ctrl-{c}"
            );
        }
        assert_eq!(
            encode_key(key_mods(KeyCode::Char('C'), KeyModifiers::CONTROL), false),
            Some(vec![0x03])
        );
    }

    #[test]
    fn ctrl_symbols() {
        for (c, byte) in [
            (' ', 0x00u8),
            ('@', 0x00),
            ('[', 0x1b),
            ('\\', 0x1c),
            (']', 0x1d),
            ('^', 0x1e),
            ('_', 0x1f),
        ] {
            assert_eq!(
                encode_key(key_mods(KeyCode::Char(c), KeyModifiers::CONTROL), false),
                Some(vec![byte]),
                "ctrl-{c:?}"
            );
        }
    }

    #[test]
    fn alt_prefixes_esc() {
        assert_eq!(
            encode_key(key_mods(KeyCode::Char('b'), KeyModifiers::ALT), false),
            Some(vec![0x1b, b'b'])
        );
        assert_eq!(
            encode_key(
                key_mods(
                    KeyCode::Char('c'),
                    KeyModifiers::ALT | KeyModifiers::CONTROL
                ),
                false
            ),
            Some(vec![0x1b, 0x03])
        );
    }

    #[test]
    fn named_keys() {
        assert_eq!(encode_key(key(KeyCode::Enter), false), Some(vec![b'\r']));
        assert_eq!(encode_key(key(KeyCode::Tab), false), Some(vec![b'\t']));
        assert_eq!(
            encode_key(key(KeyCode::BackTab), false),
            Some(b"\x1b[Z".to_vec())
        );
        assert_eq!(encode_key(key(KeyCode::Backspace), false), Some(vec![0x7f]));
        assert_eq!(encode_key(key(KeyCode::Esc), false), Some(vec![0x1b]));
    }

    #[test]
    fn arrows_csi_vs_ss3() {
        assert_eq!(
            encode_key(key(KeyCode::Up), false),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::Down), false),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::Right), false),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::Left), false),
            Some(b"\x1b[D".to_vec())
        );
        assert_eq!(encode_key(key(KeyCode::Up), true), Some(b"\x1bOA".to_vec()));
        assert_eq!(
            encode_key(key(KeyCode::Left), true),
            Some(b"\x1bOD".to_vec())
        );
    }

    #[test]
    fn home_end_pgup_pgdn_del_ins() {
        assert_eq!(
            encode_key(key(KeyCode::Home), false),
            Some(b"\x1b[H".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::End), false),
            Some(b"\x1b[F".to_vec())
        );
        assert_eq!(encode_key(key(KeyCode::Home), true), Some(b"\x1bOH".to_vec()));
        assert_eq!(encode_key(key(KeyCode::End), true), Some(b"\x1bOF".to_vec()));
        assert_eq!(
            encode_key(key(KeyCode::PageUp), false),
            Some(b"\x1b[5~".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::PageDown), false),
            Some(b"\x1b[6~".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::Delete), false),
            Some(b"\x1b[3~".to_vec())
        );
        assert_eq!(
            encode_key(key(KeyCode::Insert), false),
            Some(b"\x1b[2~".to_vec())
        );
    }

    #[test]
    fn function_keys() {
        for (n, seq) in [
            (1u8, &b"\x1bOP"[..]),
            (2, b"\x1bOQ"),
            (3, b"\x1bOR"),
            (4, b"\x1bOS"),
            (5, b"\x1b[15~"),
            (6, b"\x1b[17~"),
            (7, b"\x1b[18~"),
            (8, b"\x1b[19~"),
            (9, b"\x1b[20~"),
            (10, b"\x1b[21~"),
            (11, b"\x1b[23~"),
            (12, b"\x1b[24~"),
        ] {
            assert_eq!(
                encode_key(key(KeyCode::F(n)), false),
                Some(seq.to_vec()),
                "F{n}"
            );
        }
        assert_eq!(encode_key(key(KeyCode::F(13)), false), None);
    }

    #[test]
    fn unmapped_returns_none() {
        assert_eq!(encode_key(key(KeyCode::Null), false), None);
        assert_eq!(encode_key(key(KeyCode::CapsLock), false), None);
    }

    #[test]
    fn wheel_reports_in_each_encoding() {
        use vt100::MouseProtocolEncoding::*;
        let none = KeyModifiers::NONE;
        assert_eq!(encode_wheel(true, none, 4, 9, Sgr), Some(b"\x1b[<64;5;10M".to_vec()));
        assert_eq!(encode_wheel(false, none, 0, 0, Sgr), Some(b"\x1b[<65;1;1M".to_vec()));
        assert_eq!(
            encode_wheel(true, KeyModifiers::CONTROL | KeyModifiers::SHIFT, 0, 0, Sgr),
            Some(b"\x1b[<84;1;1M".to_vec())
        );
        assert_eq!(
            encode_wheel(true, none, 4, 9, Default),
            Some(vec![0x1b, b'[', b'M', 96, 37, 42])
        );
        assert_eq!(encode_wheel(true, none, 223, 0, Default), None, "X10 can't reach column 224+");
        assert_eq!(
            encode_wheel(false, none, 300, 0, Utf8),
            Some([&b"\x1b[M"[..], "a".as_bytes(), 'ō'.to_string().as_bytes(), b"!"].concat())
        );
    }

    #[test]
    fn mouse_buttons_report_in_each_encoding() {
        use vt100::MouseProtocolEncoding::{Default, Sgr, Utf8};
        use MouseEventKind::{Down, Drag, Up};
        let mode = vt100::MouseProtocolMode::ButtonMotion;
        let none = KeyModifiers::NONE;
        let enc = |kind, mods, col, enc| encode_mouse(kind, mods, col, 9, mode, enc);
        for (b, n) in [(MouseButton::Left, 0u8), (MouseButton::Middle, 1), (MouseButton::Right, 2)] {
            assert_eq!(enc(Down(b), none, 4, Sgr), Some(format!("\x1b[<{n};5;10M").into_bytes()), "{b:?}");
            assert_eq!(enc(Drag(b), none, 4, Sgr), Some(format!("\x1b[<{};5;10M", n + 32).into_bytes()));
            assert_eq!(enc(Up(b), none, 4, Sgr), Some(format!("\x1b[<{n};5;10m").into_bytes()));
            assert_eq!(enc(Down(b), none, 4, Default), Some(vec![0x1b, b'[', b'M', 32 + n, 37, 42]));
            assert_eq!(enc(Drag(b), none, 4, Default), Some(vec![0x1b, b'[', b'M', 64 + n, 37, 42]));
            assert_eq!(enc(Up(b), none, 4, Default), Some(vec![0x1b, b'[', b'M', 35, 37, 42]), "X10: a release is button 3 whichever it was");
            let far = |v: u8| [&b"\x1b[M"[..], &[v], 'ō'.to_string().as_bytes(), b"*"].concat();
            assert_eq!(enc(Down(b), none, 300, Utf8), Some(far(32 + n)));
            assert_eq!(enc(Drag(b), none, 300, Utf8), Some(far(64 + n)));
            assert_eq!(enc(Up(b), none, 300, Utf8), Some(far(35)));
        }
        let all = KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL;
        assert_eq!(enc(Drag(MouseButton::Right), all, 0, Sgr), Some(b"\x1b[<62;1;10M".to_vec()), "shift 4, alt 8, ctrl 16 on the drag's 32");
        assert_eq!(enc(Up(MouseButton::Left), KeyModifiers::CONTROL, 0, Default), Some(vec![0x1b, b'[', b'M', 51, 33, 42]));
        assert_eq!(enc(Down(MouseButton::Left), none, 223, Default), None, "X10 can't reach column 224");
        assert_eq!(enc(MouseEventKind::Moved, none, 0, Sgr), None, "ButtonMotion drops hover");
    }

    #[test]
    fn hover_reports_in_each_encoding() {
        use vt100::MouseProtocolEncoding::{Default, Sgr, Utf8};
        let enc = |mods, col, enc| {
            encode_mouse(MouseEventKind::Moved, mods, col, 9, vt100::MouseProtocolMode::AnyMotion, enc)
        };
        let none = KeyModifiers::NONE;
        assert_eq!(enc(none, 4, Sgr), Some(b"\x1b[<35;5;10M".to_vec()), "button 3 (none) + 32 for motion");
        assert_eq!(enc(none, 4, Default), Some(vec![0x1b, b'[', b'M', 67, 37, 42]));
        let far = |v: u8| [&b"\x1b[M"[..], &[v], 'ō'.to_string().as_bytes(), b"*"].concat();
        assert_eq!(enc(none, 300, Utf8), Some(far(67)));
        assert_eq!(enc(none, 223, Default), None, "X10 can't reach column 224");
        assert_eq!(enc(KeyModifiers::SHIFT, 0, Sgr), Some(b"\x1b[<39;1;10M".to_vec()));
        let all = KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL;
        assert_eq!(enc(all, 0, Sgr), Some(b"\x1b[<63;1;10M".to_vec()));
        assert_eq!(enc(KeyModifiers::CONTROL, 0, Default), Some(vec![0x1b, b'[', b'M', 83, 33, 42]));
    }

    #[test]
    fn mouse_reports_follow_the_tracking_mode() {
        use vt100::MouseProtocolMode::*;
        let l = MouseButton::Left;
        let kinds = [MouseEventKind::Down(l), MouseEventKind::Up(l), MouseEventKind::Drag(l), MouseEventKind::ScrollUp, MouseEventKind::Moved];
        for (mode, reports_each_kind) in [
            (None, [false, false, false, false, false]),
            (Press, [true, false, false, true, false]),
            (PressRelease, [true, true, false, true, false]),
            (ButtonMotion, [true, true, true, true, false]),
            (AnyMotion, [true, true, true, true, true]),
        ] {
            let got = kinds.map(|k| {
                encode_mouse(k, KeyModifiers::NONE, 0, 0, mode, vt100::MouseProtocolEncoding::Sgr).is_some()
            });
            assert_eq!(got, reports_each_kind, "{mode:?}");
        }
    }

    #[test]
    fn a_child_exit_is_seen_as_pty_eof_since_only_the_child_holds_the_slave() {
        let argv = ["sh", "-c", "exit 3"].map(String::from).to_vec();
        let mut s = TermSession::spawn("t".into(), "c".into(), argv, 24, 80, false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while s.exit_code().is_none() {
            assert!(std::time::Instant::now() < deadline, "no EOF: exited={}", s.exited());
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(s.exit_code(), Some(3));
    }

    #[test]
    fn test_session_starts_live_and_sized() {
        let s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        assert_eq!(s.title, "web-1");
        assert_eq!(s.container, "devsandbox-web-1");
        assert_eq!(s.size(), (24, 80));
        assert!(!s.exited());
    }

    #[test]
    fn kitty_query_is_answered_on_the_pty() {
        let s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        s.feed_output(b"\x1b[?1049h\x1b[>1u\x1b[?u");
        assert_eq!(s.take_written(), b"\x1b[?1u");
        s.feed_output(b"\x1b[?1049l");
        s.feed_output(b"\x1b[?1049h\x1b[?u");
        assert_eq!(s.take_written(), b"\x1b[?0u", "back on the main screen the alt stack is dropped");
    }

    #[test]
    fn osc52_copy_is_queued_newest_wins() {
        let s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        s.feed_output(b"\x1b]52;c;aGk=\x07");
        assert_eq!(s.take_clipboard().as_deref(), Some(&b"aGk="[..]));
        assert_eq!(s.take_clipboard(), None);
        s.feed_output(b"\x1b]52;c;b2xk\x1b\\\x1b]52;p;bmV3\x1b\\");
        assert_eq!(s.take_clipboard().as_deref(), Some(&b"bmV3"[..]));
        assert_eq!(s.take_written(), b"");
    }

    #[test]
    fn osc52_read_and_oversized_copy_are_ignored() {
        let s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        s.feed_output(b"\x1b]52;c;?\x07");
        assert_eq!(s.take_clipboard(), None);
        assert_eq!(s.take_written(), b"");

        let max = super::super::clipboard::MAX_COPY_BASE64;
        let mut seq = b"\x1b]52;c;".to_vec();
        seq.extend(std::iter::repeat_n(b'A', max + 4));
        seq.push(0x07);
        s.feed_output(&seq);
        assert_eq!(s.take_clipboard(), None);
        seq.truncate(7 + max);
        seq.push(0x07);
        s.feed_output(&seq);
        assert_eq!(s.take_clipboard().map(|c| c.len()), Some(max));
    }

    #[test]
    fn osc52_copy_relays_without_kitty_emulation() {
        let s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        *s.parser.lock().unwrap() = new_parser(24, 80, false);
        s.feed_output(b"\x1b]52;c;aGk=\x07");
        assert_eq!(s.take_clipboard().as_deref(), Some(&b"aGk="[..]));
    }

    #[test]
    fn tabs_take_clipboards_drains_in_tab_order() {
        let mut tabs = TermTabs::default();
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        tabs.open(sess("c", "devsandbox-c"));
        tabs.sessions()[0].feed_output(b"\x1b]52;c;YQ==\x07");
        tabs.sessions()[2].feed_output(b"\x1b]52;c;Yw==\x07");
        assert_eq!(
            tabs.take_clipboards(),
            [("a".to_string(), b"YQ==".to_vec()), ("c".to_string(), b"Yw==".to_vec())]
        );
        assert!(tabs.take_clipboards().is_empty());
    }

    #[test]
    fn test_session_resize_updates_size() {
        let mut s = TermSession::test_session("web-1", "devsandbox-web-1", 24, 80);
        s.resize(30, 100);
        assert_eq!(s.size(), (30, 100));
        s.resize(30, 100);
        assert_eq!(s.size(), (30, 100));
    }

    fn sess(title: &str, container: &str) -> TermSession {
        TermSession::test_session(title, container, 24, 80)
    }

    #[test]
    fn tabs_resize_all_sizes_every_session() {
        let mut tabs = TermTabs::default();
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        tabs.resize_all(40, 120);
        for s in tabs.sessions() {
            assert_eq!(s.size(), (40, 120));
        }
    }

    #[test]
    fn tabs_open_sets_active_last() {
        let mut tabs = TermTabs::default();
        assert!(tabs.is_empty());
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        assert_eq!(tabs.sessions().len(), 2);
        assert_eq!(tabs.active(), 1);
        assert_eq!(tabs.active_session().unwrap().title, "b");
    }

    #[test]
    fn tabs_next_prev_wrap() {
        let mut tabs = TermTabs::default();
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        tabs.open(sess("c", "devsandbox-c"));
        tabs.next();
        assert_eq!(tabs.active(), 0);
        tabs.prev();
        assert_eq!(tabs.active(), 2);
    }

    #[test]
    fn tabs_set_active_clamps() {
        let mut tabs = TermTabs::default();
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        tabs.set_active(99);
        assert_eq!(tabs.active(), 1);
    }

    #[test]
    fn tabs_close_active_clamps() {
        let mut tabs = TermTabs::default();
        tabs.open(sess("a", "devsandbox-a"));
        tabs.open(sess("b", "devsandbox-b"));
        tabs.open(sess("c", "devsandbox-c"));
        tabs.close_active();
        assert_eq!(tabs.sessions().len(), 2);
        assert_eq!(tabs.active(), 1);
        assert_eq!(tabs.active_session().unwrap().title, "b");
        tabs.set_active(0);
        tabs.close_active();
        assert_eq!(tabs.active(), 0);
        assert_eq!(tabs.active_session().unwrap().title, "b", "b shifts into the closed a's place");
        tabs.close_active();
        assert!(tabs.is_empty());
        tabs.close_active();
        assert!(tabs.is_empty());
    }

    #[test]
    fn find_dedup_skips_exited() {
        let mut tabs = TermTabs::default();
        let dead = sess("a", "devsandbox-a");
        dead.set_exited();
        tabs.open(dead);
        assert_eq!(tabs.find("devsandbox-a"), None);
        tabs.open(sess("a2", "devsandbox-a"));
        assert_eq!(tabs.find("devsandbox-a"), Some(1));
        assert_eq!(tabs.find("devsandbox-missing"), None);
    }
}
