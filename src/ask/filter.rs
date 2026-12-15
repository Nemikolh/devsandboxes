//! The type-to-filter line under a long list. Lists of more than `LONG`
//! choices take typed characters as a case-insensitive substring of the
//! label; shorter ones have no filter, so their keys keep their meaning.
//! Esc clears a non-empty filter before it can cancel the question.

use super::Key;
use super::select::Choice;
use crate::style::Style;

pub const LONG: usize = 5;

#[derive(Clone, Debug, Default)]
pub struct Filter {
    on: bool,
    text: String,
}

impl Filter {
    pub fn new(len: usize) -> Filter {
        Filter { on: len > LONG, text: String::new() }
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn take(&mut self, key: Key) -> bool {
        if !self.on {
            return false;
        }
        match key {
            Key::Char(c) => self.text.push(c),
            Key::Space => self.text.push(' '),
            Key::Backspace => {
                self.text.pop();
            }
            Key::Esc if !self.text.is_empty() => self.text.clear(),
            _ => return false,
        }
        true
    }

    pub fn shown(&self, choices: &[Choice]) -> Vec<usize> {
        let needle = self.text.to_lowercase();
        (0..choices.len()).filter(|&i| choices[i].label.to_lowercase().contains(&needle)).collect()
    }

    pub fn kept(&self, choices: &[Choice], cursor: usize) -> usize {
        let shown = self.shown(choices);
        if shown.contains(&cursor) { cursor } else { shown.first().copied().unwrap_or(cursor) }
    }

    pub fn moved(&self, choices: &[Choice], cursor: usize, down: bool) -> usize {
        let shown = self.shown(choices);
        let Some(at) = shown.iter().position(|&i| i == cursor) else { return cursor };
        let at = if down { (at + 1).min(shown.len() - 1) } else { at.saturating_sub(1) };
        shown[at]
    }

    pub fn line(&self, style: Style) -> String {
        if self.text.is_empty() {
            format!("{} {}", style.accent("/"), style.dim("type to filter…"))
        } else {
            format!("{} {}{}", style.accent("/"), self.text, style.accent("▏"))
        }
    }

    pub fn esc_help(&self) -> &'static str {
        if self.text.is_empty() { "esc cancel" } else { "esc clear" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choices() -> Vec<Choice> {
        ["web", "Api", "worker"].map(Choice::new).to_vec()
    }

    #[test]
    fn only_lists_longer_than_long_filter() {
        let mut short = Filter::new(LONG);
        assert!(!short.take(Key::Char('a')));
        assert!(Filter::new(LONG + 1).is_on());
    }

    #[test]
    fn typing_narrows_case_insensitively_and_backspace_widens() {
        let mut f = Filter::new(LONG + 1);
        assert_eq!(f.shown(&choices()), [0, 1, 2]);
        f.take(Key::Char('W'));
        assert_eq!(f.shown(&choices()), [0, 2]);
        f.take(Key::Char('o'));
        assert_eq!(f.shown(&choices()), [2]);
        f.take(Key::Char('z'));
        assert_eq!(f.shown(&choices()), Vec::<usize>::new());
        f.take(Key::Backspace);
        f.take(Key::Backspace);
        assert_eq!(f.shown(&choices()), [0, 2]);
    }

    #[test]
    fn the_cursor_moves_over_shown_choices_and_falls_back_to_the_first() {
        let mut f = Filter::new(LONG + 1);
        f.take(Key::Char('w'));
        assert_eq!(f.moved(&choices(), 0, true), 2);
        assert_eq!(f.moved(&choices(), 2, true), 2);
        assert_eq!(f.moved(&choices(), 0, false), 0);
        assert_eq!(f.kept(&choices(), 1), 0);
        assert_eq!(f.kept(&choices(), 2), 2);
        f.take(Key::Char('z'));
        assert_eq!(f.kept(&choices(), 2), 2);
    }

    #[test]
    fn esc_clears_a_filter_but_is_left_to_cancel_an_empty_one() {
        let mut f = Filter::new(LONG + 1);
        assert!(!f.take(Key::Esc));
        f.take(Key::Char('a'));
        assert!(f.take(Key::Esc));
        assert_eq!(f.esc_help(), "esc cancel");
        assert!(!f.take(Key::Enter));
    }

    #[test]
    fn the_line_shows_a_placeholder_or_the_text() {
        let mut f = Filter::new(LONG + 1);
        assert_eq!(f.line(Style::plain()), "/ type to filter…");
        f.take(Key::Char('w'));
        f.take(Key::Space);
        assert_eq!(f.line(Style::plain()), "/ w ▏");
    }
}
