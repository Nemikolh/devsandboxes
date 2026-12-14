//! The CLI's one colour scheme: text is painted by [`Role`], never by colour,
//! and each stream decides on its own whether to paint (stdout may be piped
//! while stderr is a terminal). The decision, first match wins: `--color`
//! (`always`/`never`), `DEVSANDBOX_NO_COLOR`, `DEVSANDBOX_FORCE_COLOR`,
//! `NO_COLOR`, `FORCE_COLOR` (set means non-empty), then a TTY whose `TERM`
//! isn't `dumb`. A verb the daemon runs writes to spool files, so the client
//! decides for it and says so in the env it sends ([`forward`]).

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::IsTerminal;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Choice {
    #[default]
    Auto,
    Always,
    Never,
}

static CHOICE: OnceLock<Choice> = OnceLock::new();

#[macro_export]
macro_rules! warning {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::style::Style::stderr().lines(&format!("warning: {}", format_args!($($arg)*))))
    };
}

#[macro_export]
macro_rules! note {
    ($($arg:tt)*) => {
        eprintln!("{}", $crate::style::Style::stderr().lines(&format!("note: {}", format_args!($($arg)*))))
    };
}

pub fn set_choice(choice: Choice) {
    let _ = CHOICE.set(choice);
}

const NO_COLOR_ENV: &str = "DEVSANDBOX_NO_COLOR";
const FORCE_COLOR_ENV: &str = "DEVSANDBOX_FORCE_COLOR";

pub fn forward(env: &mut BTreeMap<String, String>) {
    forward_as(env, Style::stdout().on && Style::stderr().on);
}

fn forward_as(env: &mut BTreeMap<String, String>, on: bool) {
    env.remove(NO_COLOR_ENV);
    env.remove(FORCE_COLOR_ENV);
    env.insert(if on { FORCE_COLOR_ENV } else { NO_COLOR_ENV }.into(), "1".into());
}

fn enabled(tty: bool) -> bool {
    decide(CHOICE.get().copied().unwrap_or_default(), &|name| std::env::var_os(name), tty)
}

fn decide(choice: Choice, var: &dyn Fn(&str) -> Option<OsString>, tty: bool) -> bool {
    let set = |name: &str| var(name).is_some_and(|v| !v.is_empty());
    match choice {
        Choice::Always => true,
        Choice::Never => false,
        Choice::Auto if set(NO_COLOR_ENV) => false,
        Choice::Auto if set(FORCE_COLOR_ENV) => true,
        Choice::Auto if set("NO_COLOR") => false,
        Choice::Auto if set("FORCE_COLOR") => true,
        Choice::Auto => tty && var("TERM").is_none_or(|t| t != "dumb"),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Role {
    #[default]
    Plain,
    Heading,
    Name,
    Danger,
    Warn,
    Note,
    Ok,
    Dim,
    Added,
    Removed,
    Accent,
}

impl Role {
    fn sgr(self) -> Option<&'static str> {
        Some(match self {
            Role::Plain => return None,
            Role::Heading => "1",
            Role::Name => "1;36",
            Role::Danger => "1;31",
            Role::Warn => "33",
            Role::Note | Role::Accent => "36",
            Role::Ok | Role::Added => "32",
            Role::Removed => "31",
            Role::Dim => "2",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    pub on: bool,
}

impl Style {
    pub fn stdout() -> Style {
        Style { on: enabled(std::io::stdout().is_terminal()) }
    }

    pub fn stderr() -> Style {
        Style { on: enabled(std::io::stderr().is_terminal()) }
    }

    pub fn plain() -> Style {
        Style { on: false }
    }

    pub fn paint(self, role: Role, text: &str) -> String {
        match role.sgr() {
            Some(code) if self.on => format!("\x1b[{code}m{text}\x1b[0m"),
            _ => text.to_string(),
        }
    }

    pub fn heading(self, text: &str) -> String {
        self.paint(Role::Heading, text)
    }

    pub fn warn(self, text: &str) -> String {
        self.paint(Role::Warn, text)
    }

    pub fn note(self, text: &str) -> String {
        self.paint(Role::Note, text)
    }

    pub fn ok(self, text: &str) -> String {
        self.paint(Role::Ok, text)
    }

    pub fn dim(self, text: &str) -> String {
        self.paint(Role::Dim, text)
    }

    pub fn accent(self, text: &str) -> String {
        self.paint(Role::Accent, text)
    }

    pub fn code(self, text: &str) -> String {
        let parts: Vec<&str> = text.split('`').collect();
        let closed = parts.len() % 2 == 1;
        let span = |(i, part): (usize, &&str)| match i % 2 {
            0 => part.to_string(),
            _ if closed || i + 1 < parts.len() => self.accent(&format!("`{part}`")),
            _ => format!("`{part}"),
        };
        parts.iter().enumerate().map(span).collect()
    }

    pub fn lines(self, text: &str) -> String {
        text.split_inclusive('\n')
            .map(|line| {
                if let Some(rest) = line.strip_prefix("warning:") {
                    format!("{}{rest}", self.warn("warning:"))
                } else if let Some(rest) = line.strip_prefix("note:") {
                    format!("{}{rest}", self.note("note:"))
                } else if let Some(rest) = line.strip_prefix("error:") {
                    format!("{}{rest}", self.paint(Role::Danger, "error:"))
                } else {
                    line.to_string()
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.into())
    }

    #[test]
    fn auto_needs_a_tty_and_a_capable_term() {
        assert!(decide(Choice::Auto, &with(&[("TERM", "xterm-256color")]), true));
        assert!(decide(Choice::Auto, &with(&[]), true));
        assert!(!decide(Choice::Auto, &with(&[("TERM", "xterm")]), false));
        assert!(!decide(Choice::Auto, &with(&[("TERM", "dumb")]), true));
    }

    #[test]
    fn flag_then_devsandbox_vars_then_standard_vars_decide() {
        let all = with(&[("DEVSANDBOX_NO_COLOR", "1"), ("DEVSANDBOX_FORCE_COLOR", "1"), ("NO_COLOR", "1"), ("FORCE_COLOR", "1")]);
        assert!(decide(Choice::Always, &all, false));
        assert!(!decide(Choice::Never, &with(&[("FORCE_COLOR", "1")]), true));
        assert!(!decide(Choice::Auto, &all, true));
        assert!(decide(Choice::Auto, &with(&[("DEVSANDBOX_FORCE_COLOR", "1"), ("NO_COLOR", "1")]), false));
        assert!(!decide(Choice::Auto, &with(&[("NO_COLOR", "1"), ("FORCE_COLOR", "1")]), true));
        assert!(decide(Choice::Auto, &with(&[("FORCE_COLOR", "1"), ("TERM", "dumb")]), false));
    }

    #[test]
    fn a_forwarded_decision_wins_in_the_verb_whatever_the_caller_exported() {
        for on in [true, false] {
            let mut env = BTreeMap::from([(NO_COLOR_ENV.to_string(), "1".to_string()), ("NO_COLOR".into(), "1".into())]);
            forward_as(&mut env, on);
            assert_eq!(decide(Choice::Auto, &|name| env.get(name).map(OsString::from), false), on);
        }
    }

    #[test]
    fn empty_vars_count_as_unset() {
        assert!(decide(Choice::Auto, &with(&[("NO_COLOR", ""), ("DEVSANDBOX_NO_COLOR", "")]), true));
        assert!(!decide(Choice::Auto, &with(&[("FORCE_COLOR", "")]), false));
    }

    #[test]
    fn on_wraps_in_sgr_off_returns_the_text() {
        let on = Style { on: true };
        assert_eq!(on.paint(Role::Danger, "never"), "\x1b[1;31mnever\x1b[0m");
        assert_eq!(on.heading("gh"), "\x1b[1mgh\x1b[0m");
        assert_eq!(on.paint(Role::Added, "+ a"), "\x1b[32m+ a\x1b[0m");
        assert_eq!(on.dim("…"), "\x1b[2m…\x1b[0m");
        assert_eq!(on.paint(Role::Plain, "x"), "x");
        assert_eq!(Style::plain().paint(Role::Danger, "never"), "never");
    }

    #[test]
    fn code_accents_backtick_spans_and_leaves_an_unclosed_one() {
        let on = Style { on: true };
        assert_eq!(on.code("run `a b` then `c`"), "run \x1b[36m`a b`\x1b[0m then \x1b[36m`c`\x1b[0m");
        assert_eq!(on.code("odd `x"), "odd `x");
        assert_eq!(Style::plain().code("run `a`"), "run `a`");
    }

    #[test]
    fn lines_styles_warning_and_note_prefixes() {
        let on = Style { on: true };
        let text = "warning: check failed\nnote: use --yes\nerror: gone\nplain line\n";
        assert_eq!(
            on.lines(text),
            "\x1b[33mwarning:\x1b[0m check failed\n\x1b[36mnote:\x1b[0m use --yes\n\x1b[1;31merror:\x1b[0m gone\nplain line\n"
        );
        assert_eq!(Style::plain().lines(text), text);
    }
}
