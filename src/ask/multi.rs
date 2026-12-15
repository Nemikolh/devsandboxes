//! A checklist: any number of answers checked with Space, confirmed with
//! Enter. Moves and filters like `Select`, but a hotkey toggles its choice
//! instead of answering; nothing checked is an answer, not a cancel, and a
//! choice the filter hides stays checked.

use super::Key;
use super::filter::Filter;
use super::select::{Choice, choice_text, hotkey_index, keyed, question_line};
use crate::style::Style;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Pending,
    Done(Vec<usize>),
    Cancelled,
}

#[derive(Clone, Debug)]
pub struct Multi {
    question: String,
    choices: Vec<Choice>,
    checked: Vec<bool>,
    cursor: usize,
    filter: Filter,
}

impl Multi {
    pub fn new(question: impl Into<String>, choices: Vec<Choice>, checked: &[bool]) -> Multi {
        let choices = keyed(choices);
        let checked = (0..choices.len()).map(|i| checked.get(i).copied().unwrap_or(false)).collect();
        let filter = Filter::new(choices.len());
        Multi { question: question.into(), choices, checked, cursor: 0, filter }
    }

    pub fn question(&self) -> &str {
        &self.question
    }

    pub fn choices(&self) -> &[Choice] {
        &self.choices
    }

    pub fn checked(&self) -> &[bool] {
        &self.checked
    }

    pub fn filter(&self) -> &Filter {
        &self.filter
    }

    pub fn row(&self) -> Option<usize> {
        self.filter.shown(&self.choices).iter().position(|&i| i == self.cursor)
    }

    fn toggle(&mut self, i: usize) {
        if let Some(on) = self.checked.get_mut(i) {
            *on = !*on;
        }
    }

    pub fn key(&mut self, key: Key) -> Outcome {
        match key {
            Key::CtrlC => return Outcome::Cancelled,
            Key::Space if self.row().is_some() => self.toggle(self.cursor),
            Key::Space => {}
            _ if self.filter.take(key) => self.cursor = self.filter.kept(&self.choices, self.cursor),
            Key::Up | Key::Down => self.cursor = self.filter.moved(&self.choices, self.cursor, key == Key::Down),
            Key::Esc => return Outcome::Cancelled,
            Key::Enter => return Outcome::Done(checked_indexes(&self.checked)),
            Key::Char(c) => {
                if let Some(i) = hotkey_index(&self.choices, c) {
                    self.toggle(i);
                }
            }
            _ => {}
        }
        Outcome::Pending
    }

    pub fn lines(&self, style: Style) -> Vec<String> {
        let mut lines = vec![question_line(&self.question, style)];
        let shown = self.filter.shown(&self.choices);
        for &i in &shown {
            let at = i == self.cursor;
            let gutter = if at { style.accent("❯") } else { " ".to_string() };
            lines.push(format!("{gutter} {} {}", mark(self.checked[i], style), choice_text(&self.choices[i], style, at)));
        }
        if shown.is_empty() && self.filter.is_on() {
            lines.push(format!("  {}", style.dim("no matches")));
        }
        lines
    }
}

pub(super) fn checked_indexes(checked: &[bool]) -> Vec<usize> {
    checked.iter().enumerate().filter(|(_, on)| **on).map(|(i, _)| i).collect()
}

fn mark(on: bool, style: Style) -> String {
    if on { style.accent("◉") } else { "◯".to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Multi {
        fn cursor(&self) -> usize {
            self.cursor
        }
    }

    fn multi() -> Multi {
        Multi::new(
            "Lend?",
            vec![Choice::new("docker").hint("runs containers"), Choice::new("ssh").hotkey('s'), Choice::new("gpu")],
            &[false, true],
        )
    }

    #[test]
    fn checked_pads_to_the_choices() {
        assert_eq!(multi().checked(), [false, true, false]);
        assert_eq!(Multi::new("q", vec![Choice::new("x")], &[true, true]).checked(), [true]);
    }

    #[test]
    fn arrows_move_clamped_and_jk_do_not() {
        let mut m = multi();
        assert_eq!(m.key(Key::Up), Outcome::Pending);
        assert_eq!(m.cursor(), 0);
        m.key(Key::Char('j'));
        assert_eq!(m.cursor(), 0);
        m.key(Key::Down);
        m.key(Key::Down);
        m.key(Key::Down);
        assert_eq!(m.cursor(), 2);
        m.key(Key::Up);
        assert_eq!(m.cursor(), 1);
    }

    fn long() -> Multi {
        let names = ["docker", "ssh", "gpus", "inbox", "publish", "host-network"];
        Multi::new("Lend?", names.map(Choice::new).to_vec(), &[false, false, true])
    }

    #[test]
    fn typing_filters_a_long_list_and_hidden_choices_stay_checked() {
        let mut m = long();
        m.key(Key::Char('s'));
        m.key(Key::Char('h'));
        assert_eq!(m.lines(Style::plain()), ["? Lend?", "❯ ◯ ssh", "  ◯ publish"]);
        m.key(Key::Down);
        m.key(Key::Space);
        assert_eq!(m.key(Key::Enter), Outcome::Done(vec![2, 4]));
    }

    #[test]
    fn space_with_no_matches_toggles_nothing_and_esc_clears_first() {
        let mut m = long();
        m.key(Key::Char('z'));
        m.key(Key::Space);
        assert_eq!(m.lines(Style::plain())[1..], ["  no matches"]);
        assert_eq!(m.key(Key::Esc), Outcome::Pending);
        assert_eq!(m.checked(), [false, false, true, false, false, false]);
        assert_eq!(m.key(Key::Esc), Outcome::Cancelled);
    }

    #[test]
    fn space_toggles_the_cursor_and_enter_confirms_the_checked() {
        let mut m = multi();
        assert_eq!(m.key(Key::Space), Outcome::Pending);
        m.key(Key::Down);
        m.key(Key::Space);
        assert_eq!(m.key(Key::Enter), Outcome::Done(vec![0]));
        m.key(Key::Space);
        assert_eq!(m.key(Key::Enter), Outcome::Done(vec![0, 1]));
    }

    #[test]
    fn nothing_checked_is_still_an_answer() {
        let mut m = Multi::new("q", vec![Choice::new("x")], &[]);
        assert_eq!(m.key(Key::Enter), Outcome::Done(vec![]));
        assert_eq!(Multi::new("q", vec![], &[]).key(Key::Enter), Outcome::Done(vec![]));
    }

    #[test]
    fn a_hotkey_toggles_without_answering() {
        let mut m = multi();
        assert_eq!(m.key(Key::Char('S')), Outcome::Pending);
        assert_eq!(m.checked(), [false, false, false]);
        assert_eq!(m.cursor(), 0);
        assert_eq!(m.key(Key::Char('x')), Outcome::Pending);
    }

    #[test]
    fn esc_and_ctrl_c_cancel() {
        assert_eq!(multi().key(Key::Esc), Outcome::Cancelled);
        assert_eq!(multi().key(Key::CtrlC), Outcome::Cancelled);
    }

    #[test]
    fn lines_mark_the_cursor_and_the_checked() {
        let mut m = multi();
        assert_eq!(m.lines(Style::plain()), ["? Lend?", "❯ ◯ docker  runs containers", "  ◉ ssh [s]", "  ◯ gpu"]);
        m.key(Key::Down);
        assert_eq!(m.lines(Style::plain())[1..], ["  ◯ docker  runs containers", "❯ ◉ ssh [s]", "  ◯ gpu"]);
    }

    #[test]
    fn lines_style_the_cursor_and_checked_marks() {
        let mut m = multi();
        m.key(Key::Down);
        let lines = m.lines(Style { on: true });
        assert_eq!(lines[2], "\x1b[36m❯\x1b[0m \x1b[36m◉\x1b[0m \x1b[1mssh\x1b[0m\x1b[2m [s]\x1b[0m");
        assert_eq!(lines[3], "  ◯ gpu");
    }
}
