//! Value escaping for the helper's line-based files (`bootfile.rs`,
//! `notify.rs`): one directive per line, so a value must never contain a raw
//! newline, and NUL is kept free for use as a separator. Shared by both crates
//! (devsbd includes it via `#[path]`), std-only.
//!
//! `\\` → `\`, `\n` → newline, `\0` → NUL; any other escape is an error.
//!
//! [`escape_controls`] is the one-way sibling for diagnostics shown on one
//! line (a command endpoint's failure, its log line): control characters,
//! the line and paragraph separators and the bidi controls (which reorder
//! what a reader sees) become Rust escapes (`\r`, `\u{1b}`, `\u{202e}`),
//! nothing else changes, so running it again changes nothing.

pub fn escape(value: &str, out: &mut String) {
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
}

pub fn escape_controls(value: &str) -> String {
    value.chars().map(|c| if hidden(c) { c.escape_default().to_string() } else { c.to_string() }).collect()
}

pub fn hidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn unescape(value: &str) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('0') => out.push('\0'),
            other => return Err(format!("bad escape `\\{}`", other.map(String::from).unwrap_or_default())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controls_become_escapes_once() {
        let once = escape_controls("bad\u{1b}[31m\r\tx\ny \\ é");
        assert_eq!(once, "bad\\u{1b}[31m\\r\\tx\\ny \\ é");
        assert_eq!(escape_controls(&once), once, "nothing left to escape");
        let bidi = "a\u{202e}b\u{2066}c\u{2069}\u{2028}\u{2029}\u{200e}\u{200f}\u{2027}";
        assert_eq!(escape_controls(bidi), "a\\u{202e}b\\u{2066}c\\u{2069}\\u{2028}\\u{2029}\\u{200e}\\u{200f}\u{2027}");
    }
}
