//! Interactive questions on stderr: a select list, a checklist, a
//! review (a fold tree above a select), redrawn in place in raw mode, with a plain
//! line-read fallback off a terminal, and a line of text (always a line
//! read). See docs/architecture/cli-prompts.md.
//!
//! Every prompt leaves one summary line on stderr; a review keeps its tree's
//! roots collapsed above it. `Raw` restores the terminal on drop, `?` errors
//! and panics included, and an answered widget is erased before returning.

pub mod filter;
pub mod fold;
pub mod multi;
pub mod review;
pub mod select;

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{Context, Result, bail};
use crossterm::cursor::{Hide, MoveToColumn, MoveUp, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::queue;
use crossterm::terminal::{self, Clear, ClearType, DisableLineWrap, EnableLineWrap};

pub use fold::Node;
pub use multi::Multi;
pub use review::Review;
pub use select::{Choice, Outcome, Select};
pub use crate::style::Style;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Space,
    Backspace,
    Tab,
    Esc,
    CtrlC,
    Char(char),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Picked(usize),
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub body: Vec<String>,
    pub foot: Vec<String>,
    pub focus: Option<usize>,
}

trait Widget {
    type Outcome;
    fn key(&mut self, key: Key) -> Option<Self::Outcome>;
    fn frame(&self, style: Style) -> Frame;
}

fn settled(outcome: Outcome) -> Option<Outcome> {
    (outcome != Outcome::Pending).then_some(outcome)
}

impl Widget for Select {
    type Outcome = Outcome;

    fn key(&mut self, key: Key) -> Option<Outcome> {
        settled(Select::key(self, key))
    }

    fn frame(&self, style: Style) -> Frame {
        list_frame(self.lines(style, true), self.filter(), self.row(), "enter pick", style)
    }
}

impl Widget for Review {
    type Outcome = Outcome;

    fn key(&mut self, key: Key) -> Option<Outcome> {
        settled(Review::key(self, key))
    }

    fn frame(&self, style: Style) -> Frame {
        Review::frame(self, style)
    }
}

impl Widget for Multi {
    type Outcome = multi::Outcome;

    fn key(&mut self, key: Key) -> Option<multi::Outcome> {
        Some(Multi::key(self, key)).filter(|outcome| *outcome != multi::Outcome::Pending)
    }

    fn frame(&self, style: Style) -> Frame {
        list_frame(self.lines(style), self.filter(), self.row(), "space toggle · enter done", style)
    }
}

fn list_frame(mut body: Vec<String>, filter: &filter::Filter, row: Option<usize>, keys: &str, style: Style) -> Frame {
    let focus = row.map(|row| 1 + row);
    if !filter.is_on() {
        body.push(style.dim(&format!("↑↓ move · {keys} · esc cancel")));
        return Frame { body, foot: Vec::new(), focus };
    }
    let help = style.dim(&format!("↑↓ move · {keys} · {}", filter.esc_help()));
    Frame { body, foot: vec![filter.line(style), help], focus }
}

pub fn select(question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
    let style = Style::stderr();
    let mut widget = Select::new(question, choices.to_vec(), default);
    match interactive(&mut widget, style)? {
        Some(outcome) => {
            eprintln!("{}", summary(question, picked_label(choices, outcome), style));
            Ok(answer(outcome))
        }
        None => plain_select(&widget, style),
    }
}

pub fn review(tree: Vec<Node>, question: &str, choices: &[Choice], default: usize) -> Result<Answer> {
    let style = Style::stderr();
    let mut widget = Review::new(tree, Select::new(question, choices.to_vec(), default));
    match interactive(&mut widget, style)? {
        Some(outcome) => {
            for line in widget.fold().summary_lines(style) {
                eprintln!("{line}");
            }
            eprintln!("{}", summary(question, picked_label(choices, outcome), style));
            Ok(answer(outcome))
        }
        None => {
            for line in widget.fold().plain_lines(style) {
                eprintln!("{line}");
            }
            plain_select(widget.select(), style)
        }
    }
}

pub fn multi(question: &str, choices: &[Choice], checked: &[bool]) -> Result<Option<Vec<usize>>> {
    let style = Style::stderr();
    let mut widget = Multi::new(question, choices.to_vec(), checked);
    let picked = match interactive(&mut widget, style)? {
        Some(multi::Outcome::Done(picked)) => Some(picked),
        Some(_) => None,
        None => return plain_multi(&widget, style),
    };
    let labels = picked.as_deref().map(|picked| checked_labels(choices, picked));
    eprintln!("{}", summary(question, labels.as_deref(), style));
    Ok(picked)
}

pub fn line(question: &str) -> Result<Option<String>> {
    let style = Style::stderr();
    eprint!("{} {} › ", style.accent("?"), style.heading(question));
    std::io::stderr().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    end_unechoed_line(read);
    let answer = line.trim();
    Ok((!answer.is_empty()).then(|| answer.to_string()))
}

fn checked_labels(choices: &[Choice], picked: &[usize]) -> String {
    if picked.is_empty() {
        return "none".to_string();
    }
    picked.iter().map(|&i| choices[i].label.as_str()).collect::<Vec<_>>().join(", ")
}

fn answer(outcome: Outcome) -> Answer {
    match outcome {
        Outcome::Picked(i) => Answer::Picked(i),
        _ => Answer::Cancelled,
    }
}

fn picked_label(choices: &[Choice], outcome: Outcome) -> Option<&str> {
    match outcome {
        Outcome::Picked(i) => Some(&choices[i].label),
        _ => None,
    }
}

fn summary(question: &str, picked: Option<&str>, style: Style) -> String {
    match picked {
        Some(label) => format!("{} {} › {}", style.accent("?"), style.heading(question), style.accent(label)),
        None => style.dim(&format!("? {question} › cancelled")),
    }
}

struct Raw;

impl Raw {
    fn enter() -> std::io::Result<Raw> {
        terminal::enable_raw_mode()?;
        let raw = Raw;
        let mut err = std::io::stderr();
        queue!(err, Hide, DisableLineWrap)?;
        err.flush()?;
        Ok(raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let mut err = std::io::stderr();
        let _ = queue!(err, EnableLineWrap, Show);
        let _ = err.flush();
        let _ = terminal::disable_raw_mode();
    }
}

fn interactive<W: Widget>(widget: &mut W, style: Style) -> Result<Option<W::Outcome>> {
    let dumb = std::env::var("TERM").is_ok_and(|t| t == "dumb");
    if dumb || !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(None);
    }
    let Ok(raw) = Raw::enter() else { return Ok(None) };
    let mut err = std::io::stderr();
    let mut drawn = 0;
    let mut top = 0;
    let outcome = loop {
        let height = drawable_rows(terminal::size());
        let frame = widget.frame(style);
        let (lines, next_top) = visible(&frame, height, top);
        top = next_top;
        erase(&mut err, drawn)?;
        write!(err, "{}", lines.join("\r\n"))?;
        err.flush()?;
        drawn = lines.len();
        let key = loop {
            match event::read().context("cannot read the terminal")? {
                Event::Key(ev) if ev.kind != KeyEventKind::Release => {
                    if let Some(key) = key_of(&ev) {
                        break Some(key);
                    }
                }
                Event::Resize(..) => break None,
                _ => {}
            }
        };
        if let Some(outcome) = key.and_then(|key| widget.key(key)) {
            break outcome;
        }
    };
    erase(&mut err, drawn)?;
    err.flush()?;
    drop(raw);
    Ok(Some(outcome))
}

fn drawable_rows(size: std::io::Result<(u16, u16)>) -> usize {
    match size {
        Ok((_, rows)) if rows > 0 => usize::from(rows),
        _ => usize::MAX,
    }
}

fn erase(err: &mut impl Write, drawn: usize) -> Result<()> {
    if drawn == 0 {
        return Ok(());
    }
    queue!(err, MoveToColumn(0))?;
    if drawn > 1 {
        queue!(err, MoveUp(u16::try_from(drawn - 1).unwrap_or(u16::MAX)))?;
    }
    queue!(err, Clear(ClearType::FromCursorDown))?;
    Ok(())
}

fn visible(frame: &Frame, height: usize, top: usize) -> (Vec<String>, usize) {
    let room = height.saturating_sub(frame.foot.len());
    let top = window(frame.body.len(), room, frame.focus, top);
    let end = (top + room).min(frame.body.len());
    let lines = frame.body[top..end].iter().chain(&frame.foot).cloned().collect();
    (lines, top)
}

fn window(len: usize, room: usize, focus: Option<usize>, top: usize) -> usize {
    if len <= room {
        return 0;
    }
    let mut top = top.min(len - room);
    if let Some(focus) = focus {
        if focus < top {
            top = focus;
        } else if focus >= top + room {
            top = focus + 1 - room;
        }
    }
    top
}

fn key_of(ev: &KeyEvent) -> Option<Key> {
    if ev.modifiers.contains(KeyModifiers::CONTROL) {
        return matches!(ev.code, KeyCode::Char('c' | 'C')).then_some(Key::CtrlC);
    }
    Some(match ev.code {
        KeyCode::Up => Key::Up,
        KeyCode::Down => Key::Down,
        KeyCode::Left => Key::Left,
        KeyCode::Right => Key::Right,
        KeyCode::Enter => Key::Enter,
        KeyCode::Tab | KeyCode::BackTab => Key::Tab,
        KeyCode::Esc => Key::Esc,
        KeyCode::Backspace => Key::Backspace,
        KeyCode::Char(' ') => Key::Space,
        KeyCode::Char(c) => Key::Char(c),
        _ => return None,
    })
}

fn plain_select(select: &Select, style: Style) -> Result<Answer> {
    for line in plain_lines(select, style) {
        eprintln!("{line}");
    }
    let choices = select.choices();
    eprint!("[1-{}, default {}] > ", choices.len(), select.cursor() + 1);
    std::io::stderr().flush()?;
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line)?;
    end_unechoed_line(read);
    if read == 0 {
        return Ok(Answer::Cancelled);
    }
    parse_plain(&line, choices, select.cursor()).map(Answer::Picked)
}

fn end_unechoed_line(read: usize) {
    if read == 0 || !std::io::stdin().is_terminal() {
        eprintln!();
    }
}

fn plain_multi(multi: &Multi, style: Style) -> Result<Option<Vec<usize>>> {
    for line in plain_multi_lines(multi, style) {
        eprintln!("{line}");
    }
    loop {
        eprint!("[numbers or names, comma-separated; empty keeps the checked] > ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line)?;
        end_unechoed_line(read);
        if read == 0 {
            return Ok(None);
        }
        match parse_plain_multi(&line, multi.choices(), multi.checked()) {
            Ok(picked) => return Ok(Some(picked)),
            Err(err) => eprintln!("{}", style.warn(&err.to_string())),
        }
    }
}

fn plain_multi_lines(multi: &Multi, style: Style) -> Vec<String> {
    let mut lines = vec![select::question_line(multi.question(), style)];
    for (i, choice) in multi.choices().iter().enumerate() {
        let mark = if multi.checked()[i] { "[x]" } else { "[ ]" };
        lines.push(format!("  {}) {mark} {}", i + 1, select::choice_text(choice, style, false)));
    }
    lines
}

fn parse_plain_multi(input: &str, choices: &[Choice], checked: &[bool]) -> Result<Vec<usize>> {
    let items: Vec<&str> = input.split(|c: char| c == ',' || c.is_whitespace()).filter(|s| !s.is_empty()).collect();
    if items.is_empty() {
        return Ok(multi::checked_indexes(checked));
    }
    let mut picked = Vec::new();
    for item in items {
        let i = match item.parse::<usize>() {
            Ok(n) if n == 0 || n > choices.len() => bail!("selection out of range: {item}"),
            Ok(n) => n - 1,
            Err(_) => match choices.iter().position(|choice| choice.label.eq_ignore_ascii_case(item)) {
                Some(i) => i,
                None => bail!("invalid selection: {item}"),
            },
        };
        picked.push(i);
    }
    picked.sort_unstable();
    picked.dedup();
    Ok(picked)
}

fn plain_lines(select: &Select, style: Style) -> Vec<String> {
    let mut lines = vec![select::question_line(select.question(), style)];
    for (i, choice) in select.choices().iter().enumerate() {
        lines.push(format!("  {}) {}", i + 1, select::choice_text(choice, style, false)));
    }
    lines
}

fn parse_plain(input: &str, choices: &[Choice], default: usize) -> Result<usize> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(default);
    }
    if let Ok(n) = input.parse::<usize>() {
        if n == 0 || n > choices.len() {
            bail!("selection out of range");
        }
        return Ok(n - 1);
    }
    let mut chars = input.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        let c = c.to_ascii_lowercase();
        if let Some(i) = choices.iter().position(|choice| choice.key.map(|k| k.to_ascii_lowercase()) == Some(c)) {
            return Ok(i);
        }
    }
    bail!("invalid selection: {input}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Vec<Choice> {
        vec![Choice::new("Approve").hotkey('a'), Choice::new("Refuse").hotkey('r').hint("safe")]
    }

    #[test]
    fn plain_answers_take_numbers_hotkeys_and_empty_for_default() {
        let c = choices();
        assert_eq!(parse_plain("\n", &c, 1).unwrap(), 1);
        assert_eq!(parse_plain("1\n", &c, 1).unwrap(), 0);
        assert_eq!(parse_plain(" R \n", &c, 0).unwrap(), 1);
        assert!(parse_plain("3", &c, 0).is_err());
        assert!(parse_plain("0", &c, 0).is_err());
        assert!(parse_plain("yes", &c, 0).is_err());
    }

    #[test]
    fn plain_lines_number_the_choices() {
        let select = Select::new("Approve?", choices(), 1);
        assert_eq!(plain_lines(&select, Style::plain()), ["? Approve?", "  1) Approve [a]", "  2) Refuse [r]  safe"]);
    }

    #[test]
    fn plain_multi_answers_are_the_listed_set_and_empty_keeps_the_checked() {
        let c = vec![Choice::new("docker"), Choice::new("host-network"), Choice::new("gpu")];
        let checked = [false, true, true];
        assert_eq!(parse_plain_multi(" \n", &c, &checked).unwrap(), [1, 2]);
        assert_eq!(parse_plain_multi("3, 1\n", &c, &checked).unwrap(), [0, 2]);
        assert_eq!(parse_plain_multi("Host-Network docker,1", &c, &checked).unwrap(), [0, 1]);
        assert_eq!(parse_plain_multi("gpu", &c, &checked).unwrap(), [2]);
        assert_eq!(parse_plain_multi("", &c, &[]).unwrap(), Vec::<usize>::new());
        assert!(parse_plain_multi("0", &c, &checked).is_err());
        assert!(parse_plain_multi("4", &c, &checked).is_err());
        assert!(parse_plain_multi("docker, ssh", &c, &checked).is_err());
    }

    #[test]
    fn plain_multi_lines_number_and_mark_the_choices() {
        let multi = Multi::new("Lend?", vec![Choice::new("docker").hint("containers"), Choice::new("gpu")], &[false, true]);
        assert_eq!(
            plain_multi_lines(&multi, Style::plain()),
            ["? Lend?", "  1) [ ] docker  containers", "  2) [x] gpu"]
        );
    }

    #[test]
    fn checked_labels_join_or_say_none() {
        let c = choices();
        assert_eq!(checked_labels(&c, &[0, 1]), "Approve, Refuse");
        assert_eq!(checked_labels(&c, &[]), "none");
    }

    #[test]
    fn multi_frame_ends_with_its_help_line() {
        let frame = Widget::frame(&Multi::new("q", vec![Choice::new("x")], &[true]), Style::plain());
        assert_eq!(frame.body, ["? q", "❯ ◉ x", "↑↓ move · space toggle · enter done · esc cancel"]);
        assert_eq!(frame.focus, Some(1));
    }

    #[test]
    fn a_long_list_pins_its_filter_line_and_help_below_the_list() {
        let choices: Vec<Choice> = (0..6).map(|i| Choice::new(format!("c{i}"))).collect();
        let mut select = Select::new("q", choices, 2);
        let frame = Widget::frame(&select, Style::plain());
        assert_eq!(frame.body.len(), 7);
        assert_eq!(frame.foot, ["/ type to filter…", "↑↓ move · enter pick · esc cancel"]);
        assert_eq!(frame.focus, Some(3));
        Select::key(&mut select, Key::Char('5'));
        let frame = Widget::frame(&select, Style::plain());
        assert_eq!(frame.body, ["? q", "❯ c5"]);
        assert_eq!(frame.foot, ["/ 5▏", "↑↓ move · enter pick · esc clear"]);
        Select::key(&mut select, Key::Char('x'));
        assert_eq!(Widget::frame(&select, Style::plain()).focus, None);
    }

    #[test]
    fn summary_line() {
        assert_eq!(summary("Approve?", Some("Refuse"), Style::plain()), "? Approve? › Refuse");
        assert_eq!(summary("Approve?", None, Style::plain()), "? Approve? › cancelled");
        assert_eq!(summary("Q", None, Style { on: true }), "\x1b[2m? Q › cancelled\x1b[0m");
    }

    #[test]
    fn window_scrolls_just_enough_to_show_the_focus() {
        assert_eq!(window(5, 10, Some(4), 3), 0);
        assert_eq!(window(20, 5, Some(7), 0), 3);
        assert_eq!(window(20, 5, Some(2), 3), 2);
        assert_eq!(window(20, 5, Some(4), 2), 2);
        assert_eq!(window(20, 5, None, 30), 15);
    }

    #[test]
    fn visible_keeps_the_foot_and_scrolls_the_body() {
        let frame = Frame { body: (0..6).map(|i| i.to_string()).collect(), foot: vec!["q".into(), "c".into()], focus: Some(5) };
        assert_eq!(visible(&frame, 5, 0), (vec!["3".into(), "4".into(), "5".into(), "q".into(), "c".into()], 3));
        let frame = Frame { focus: None, ..frame };
        assert_eq!(visible(&frame, 5, 1).0[0], "1");
    }

    #[test]
    fn an_unsized_pty_draws_unclamped() {
        assert_eq!(drawable_rows(Ok((80, 0))), usize::MAX);
        assert_eq!(drawable_rows(Err(std::io::Error::other("no tty"))), usize::MAX);
        assert_eq!(drawable_rows(Ok((80, 24))), 24);
    }

    #[test]
    fn erase_never_emits_a_zero_line_move_up() {
        let erased = |drawn| {
            let mut out = Vec::new();
            erase(&mut out, drawn).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(erased(0), "");
        assert!(!erased(1).contains('A'));
        assert!(erased(3).contains("\x1b[2A"));
        assert!(!erased(3).contains("\x1b[0A"));
    }

    #[test]
    fn keys_map_from_crossterm() {
        let key = |code, modifiers| key_of(&KeyEvent::new(code, modifiers));
        assert_eq!(key(KeyCode::Char('c'), KeyModifiers::CONTROL), Some(Key::CtrlC));
        assert_eq!(key(KeyCode::Char('x'), KeyModifiers::CONTROL), None);
        assert_eq!(key(KeyCode::Char(' '), KeyModifiers::NONE), Some(Key::Space));
        assert_eq!(key(KeyCode::Char('A'), KeyModifiers::SHIFT), Some(Key::Char('A')));
        assert_eq!(key(KeyCode::BackTab, KeyModifiers::SHIFT), Some(Key::Tab));
        assert_eq!(key(KeyCode::Backspace, KeyModifiers::NONE), Some(Key::Backspace));
        assert_eq!(key(KeyCode::Home, KeyModifiers::NONE), None);
    }
}
