//! A list of answers, one picked with the arrows, a hotkey or Enter. The
//! cursor clamps at both ends rather than wrapping: a held arrow never lands
//! on the answer at the other end, and `Review` needs "up on the first
//! choice" to mean leaving the list. Only lists of at most `HOTKEYS` choices
//! keep their hotkeys: in a longer one a stray letter picking an answer is
//! too easy, and letters belong to its `Filter`. The cursor is a choice's
//! index, never a row, so a pick survives filtering.

use super::Key;
use super::filter::Filter;
use crate::style::Style;

pub const HOTKEYS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub label: String,
    pub hint: Option<String>,
    pub key: Option<char>,
}

impl Choice {
    pub fn new(label: impl Into<String>) -> Choice {
        Choice { label: label.into(), hint: None, key: None }
    }

    pub fn hint(mut self, hint: impl Into<String>) -> Choice {
        self.hint = Some(hint.into());
        self
    }

    pub fn hotkey(mut self, key: char) -> Choice {
        self.key = Some(key);
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Picked(usize),
    Cancelled,
}

pub(super) fn keyed(choices: Vec<Choice>) -> Vec<Choice> {
    if choices.len() <= HOTKEYS {
        return choices;
    }
    choices.into_iter().map(|choice| Choice { key: None, ..choice }).collect()
}

#[derive(Clone, Debug)]
pub struct Select {
    question: String,
    choices: Vec<Choice>,
    cursor: usize,
    filter: Filter,
}

impl Select {
    pub fn new(question: impl Into<String>, choices: Vec<Choice>, default: usize) -> Select {
        let choices = keyed(choices);
        let cursor = default.min(choices.len().saturating_sub(1));
        let filter = Filter::new(choices.len());
        Select { question: question.into(), choices, cursor, filter }
    }

    pub fn question(&self) -> &str {
        &self.question
    }

    pub fn choices(&self) -> &[Choice] {
        &self.choices
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn row(&self) -> Option<usize> {
        self.filter.shown(&self.choices).iter().position(|&i| i == self.cursor)
    }

    pub(super) fn at_top(&self) -> bool {
        self.row() == Some(0)
    }

    pub(super) fn focus_first(&mut self) {
        if let Some(&first) = self.filter.shown(&self.choices).first() {
            self.cursor = first;
        }
    }

    pub fn key(&mut self, key: Key) -> Outcome {
        if key == Key::CtrlC {
            return Outcome::Cancelled;
        }
        if self.filter.take(key) {
            self.cursor = self.filter.kept(&self.choices, self.cursor);
            return Outcome::Pending;
        }
        match key {
            Key::Up | Key::Down => self.cursor = self.filter.moved(&self.choices, self.cursor, key == Key::Down),
            Key::Esc => return Outcome::Cancelled,
            Key::Enter if self.choices.is_empty() => return Outcome::Cancelled,
            Key::Enter if self.row().is_some() => return Outcome::Picked(self.cursor),
            Key::Char(c) => return hotkey_index(&self.choices, c).map_or(Outcome::Pending, Outcome::Picked),
            _ => {}
        }
        Outcome::Pending
    }

    pub fn lines(&self, style: Style, focused: bool) -> Vec<String> {
        let mut lines = vec![question_line(&self.question, style)];
        let shown = self.filter.shown(&self.choices);
        for &i in &shown {
            let choice = &self.choices[i];
            lines.push(if focused && i == self.cursor {
                format!("{} {}", style.accent("❯"), choice_text(choice, style, true))
            } else {
                format!("  {}", choice_text(choice, style, false))
            });
        }
        if shown.is_empty() && self.filter.is_on() {
            lines.push(format!("  {}", style.dim("no matches")));
        }
        lines
    }
}

pub(super) fn hotkey_index(choices: &[Choice], c: char) -> Option<usize> {
    let c = c.to_ascii_lowercase();
    choices.iter().position(|choice| choice.key.map(|k| k.to_ascii_lowercase()) == Some(c))
}

pub(super) fn question_line(question: &str, style: Style) -> String {
    format!("{} {}", style.accent("?"), style.heading(question))
}

pub(super) fn choice_text(choice: &Choice, style: Style, bold: bool) -> String {
    let mut text = if bold { style.heading(&choice.label) } else { choice.label.clone() };
    if let Some(k) = choice.key {
        text.push_str(&style.dim(&format!(" [{k}]")));
    }
    if let Some(hint) = &choice.hint {
        text.push_str(&style.dim(&format!("  {hint}")));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approve() -> Select {
        Select::new(
            "Approve?",
            vec![Choice::new("Approve").hotkey('a').hint("use it"), Choice::new("Refuse").hotkey('r')],
            1,
        )
    }

    #[test]
    fn default_is_preselected_and_clamped() {
        assert_eq!(approve().cursor(), 1);
        assert_eq!(Select::new("q", vec![Choice::new("x")], 5).cursor(), 0);
    }

    fn long() -> Select {
        let names = ["web", "api", "worker", "db", "cache", "queue"];
        Select::new("Which?", names.map(|n| Choice::new(n).hotkey('w')).to_vec(), 1)
    }

    fn typed(s: &mut Select, text: &str) {
        for c in text.chars() {
            s.key(Key::Char(c));
        }
    }

    #[test]
    fn arrows_move_clamped_and_jk_do_not() {
        let mut s = approve();
        assert_eq!(s.key(Key::Down), Outcome::Pending);
        assert_eq!(s.cursor(), 1);
        s.key(Key::Up);
        s.key(Key::Up);
        assert_eq!(s.cursor(), 0);
        s.key(Key::Char('j'));
        assert_eq!(s.cursor(), 0);
    }

    #[test]
    fn more_than_three_choices_drop_their_hotkeys() {
        let four = ["a", "b", "c", "d"].map(|n| Choice::new(n).hotkey(n.chars().next().unwrap())).to_vec();
        let mut s = Select::new("q", four, 0);
        assert!(s.choices().iter().all(|c| c.key.is_none()));
        assert_eq!(s.key(Key::Char('b')), Outcome::Pending);
        assert_eq!(s.lines(Style::plain(), true)[1], "❯ a");
    }

    #[test]
    fn typing_filters_a_long_list_and_picks_by_original_index() {
        let mut s = long();
        typed(&mut s, "W");
        assert_eq!(s.lines(Style::plain(), true), ["? Which?", "❯ web", "  worker"]);
        s.key(Key::Down);
        assert_eq!(s.key(Key::Enter), Outcome::Picked(2));
    }

    #[test]
    fn no_matches_never_answers_and_esc_clears_before_cancelling() {
        let mut s = long();
        typed(&mut s, "zz");
        assert_eq!(s.lines(Style::plain(), true)[1..], ["  no matches"]);
        assert_eq!(s.key(Key::Enter), Outcome::Pending);
        assert_eq!(s.key(Key::Esc), Outcome::Pending);
        assert_eq!(s.lines(Style::plain(), true).len(), 7);
        assert_eq!(s.key(Key::Enter), Outcome::Picked(1));
        assert_eq!(s.key(Key::Esc), Outcome::Cancelled);
    }

    #[test]
    fn backspace_widens_the_filter_and_the_cursor_stays_put() {
        let mut s = long();
        typed(&mut s, "wo");
        assert_eq!(s.cursor(), 2);
        s.key(Key::Backspace);
        assert_eq!(s.cursor(), 2);
        assert_eq!(s.row(), Some(1));
    }

    #[test]
    fn enter_picks_the_cursor_hotkeys_pick_directly() {
        let mut s = approve();
        assert_eq!(s.key(Key::Enter), Outcome::Picked(1));
        assert_eq!(s.key(Key::Char('a')), Outcome::Picked(0));
        assert_eq!(s.key(Key::Char('A')), Outcome::Picked(0));
        assert_eq!(s.key(Key::Char('x')), Outcome::Pending);
    }

    #[test]
    fn esc_and_ctrl_c_cancel() {
        assert_eq!(approve().key(Key::Esc), Outcome::Cancelled);
        assert_eq!(approve().key(Key::CtrlC), Outcome::Cancelled);
        assert_eq!(Select::new("q", vec![], 0).key(Key::Enter), Outcome::Cancelled);
    }

    #[test]
    fn lines_mark_the_cursor() {
        let s = approve();
        assert_eq!(s.lines(Style::plain(), true), ["? Approve?", "  Approve [a]  use it", "❯ Refuse [r]"]);
        assert_eq!(s.lines(Style::plain(), false), ["? Approve?", "  Approve [a]  use it", "  Refuse [r]"]);
    }

    #[test]
    fn lines_style_the_cursor_label() {
        let lines = approve().lines(Style { on: true }, true);
        assert_eq!(lines[2], "\x1b[36m❯\x1b[0m \x1b[1mRefuse\x1b[0m\x1b[2m [r]\x1b[0m");
    }
}
