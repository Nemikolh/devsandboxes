//! The CLI's tables (cells styled by [`Role`], aligned on their plain text).
//! The JSON line classification and `humanize_secs` are shared by the
//! dashboard and the CLI so both render alike.

use std::collections::BTreeMap;

use crate::style::{Role, Style};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub role: Role,
}

impl Cell {
    pub fn new(text: impl Into<String>, role: Role) -> Cell {
        Cell { text: text.into(), role }
    }
}

impl From<String> for Cell {
    fn from(text: String) -> Cell {
        Cell::new(text, Role::Plain)
    }
}

impl From<&str> for Cell {
    fn from(text: &str) -> Cell {
        Cell::new(text, Role::Plain)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum JsonLine {
    Structural,
    KeyValue(usize),
    Plain,
}

pub fn classify_json_line(line: &str) -> JsonLine {
    let trimmed = line.trim();
    if !trimmed.is_empty() && trimmed.chars().all(|c| matches!(c, '{' | '}' | '[' | ']' | ',')) {
        return JsonLine::Structural;
    }
    if line.trim_start().starts_with('"') {
        if let Some(colon) = line.find(':') {
            return JsonLine::KeyValue(colon + 1);
        }
    }
    JsonLine::Plain
}

pub fn humanize_secs(secs: u64) -> String {
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else if mins > 0 {
        format!("{mins}m")
    } else {
        format!("{secs}s")
    }
}

pub fn ports(ports: &BTreeMap<String, u16>) -> String {
    ports.iter().map(|(name, port)| format!("{name}={port}")).collect::<Vec<_>>().join(", ")
}

pub fn table<R: AsRef<[Cell]>>(style: Style, headers: &[&str], rows: &[R]) -> String {
    let n = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (i, cell) in row.as_ref().iter().enumerate() {
            widths[i] = widths[i].max(cell.text.len());
        }
    }
    let header_row: Vec<Cell> = headers.iter().map(|h| Cell::new(*h, Role::Dim)).collect();
    let mut out = String::new();
    for row in std::iter::once(header_row.as_slice()).chain(rows.iter().map(AsRef::as_ref)) {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push_str("  ");
            }
            if !cell.text.is_empty() {
                out.push_str(&style.paint(cell.role, &cell.text));
            }
            if i + 1 < n {
                out.extend(std::iter::repeat(' ').take(widths[i] - cell.text.len()));
            }
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_json_lines_by_kind() {
        assert_eq!(classify_json_line("    \"Id\": \"abc\","), JsonLine::KeyValue(9));
        assert_eq!(classify_json_line("  {"), JsonLine::Structural);
        assert_eq!(classify_json_line("],"), JsonLine::Structural);
        assert_eq!(classify_json_line("    \"abc\""), JsonLine::Plain);
        assert_eq!(classify_json_line(""), JsonLine::Plain);
        assert_eq!(classify_json_line("not json"), JsonLine::Plain);
    }

    #[test]
    fn humanize_secs_keeps_two_largest_units() {
        assert_eq!(humanize_secs(40), "40s");
        assert_eq!(humanize_secs(12 * 60), "12m");
        assert_eq!(humanize_secs(2 * 3600 + 5 * 60), "2h05m");
        assert_eq!(humanize_secs(3 * 86_400 + 4 * 3600 + 59), "3d4h");
    }

    #[test]
    fn table_aligns_and_never_pads_last_column() {
        let rows = vec![
            [Cell::from("devsandbox-repo"), "node:22".into(), "Up 3 minutes".into()],
            ["devsandbox-x".into(), "alpine".into(), "running".into()],
        ];
        assert_eq!(
            table(Style::plain(), &["NAME", "IMAGE", "STATUS"], &rows),
            "NAME             IMAGE    STATUS\n\
             devsandbox-repo  node:22  Up 3 minutes\n\
             devsandbox-x     alpine   running\n"
        );
    }

    #[test]
    fn styled_cells_pad_by_their_plain_text_and_empty_ones_stay_bare() {
        let rows = vec![[Cell::new("web", Role::Name), Cell::new("ok", Role::Ok), Cell::from("")]];
        assert_eq!(
            table(Style { on: true }, &["NAME", "S", "X"], &rows),
            "\x1b[2mNAME\x1b[0m  \x1b[2mS\x1b[0m   \x1b[2mX\x1b[0m\n\
             \x1b[1;36mweb\x1b[0m   \x1b[32mok\x1b[0m  \n"
        );
    }
}
