//! Mouse text selection (docs/architecture/dashboard/selection.md): the regions each frame makes
//! selectable, the drag state, and reading and highlighting the selected
//! cells. Pure: a frame buffer in, text out; `App` routes the mouse, `ui`
//! registers the regions and patches the highlight into the frame it drew.
//!
//! Positions are in a region's own coordinates ([`Pos`]), not screen cells,
//! so a scrolled document ([`Source::Rows`], the terminal's vt100 scrollback
//! [`Source::Terminal`]) counts rows in content and keeps a selection across
//! a scroll.
//! A [`Source::Screen`] region is the identity case: row 0 is its rect's
//! top. A region's rect is a pane's inner text area, so borders and titles
//! are out of any selection by construction. What is highlighted is what is
//! copied: whole glyphs, a wide one taken whole when any of its cells is in.

use std::rc::Rc;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionId {
    InstancesTree,
    Detail,
    ServicesTable,
    ServiceDetail,
    PortsTable,
    MachinesTable,
    DevicesTable,
    CredentialsTable,
    WebServer,
    InboxList,
    InboxHeader,
    InboxThread,
    Terminal,
    ConfigLeft,
    ConfigRight,
    TextModal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Screen,
    Rows { scroll: usize, rows: Rc<[RowText]> },
    Terminal { top: usize },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Join {
    #[default]
    Newline,
    Space,
    Tight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowMeta {
    pub join: Join,
    pub prefix: u16,
    pub fill: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowText {
    pub text: String,
    pub join: Join,
    pub prefix: u16,
}

impl RowText {
    pub fn plain(text: impl Into<String>) -> Self {
        Self { text: text.into(), join: Join::Newline, prefix: 0 }
    }

    pub fn new(line: &Line, meta: RowMeta) -> Self {
        let mut text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        text.truncate(text.len().saturating_sub(meta.fill as usize));
        Self { text, join: meta.join, prefix: meta.prefix }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Region {
    pub id: RegionId,
    pub rect: Rect,
    pub source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pos {
    pub row: usize,
    pub col: u16,
}

impl Region {
    pub fn contains(&self, col: u16, row: u16) -> bool {
        self.rect.contains(Position::new(col, row))
    }

    pub fn pos_at(&self, col: u16, row: u16) -> Pos {
        let r = self.rect;
        let top = self.scroll();
        if r.is_empty() || row < r.y {
            return Pos { row: top, col: 0 };
        }
        if row >= r.bottom() {
            return Pos { row: top + (r.height - 1) as usize, col: r.width - 1 };
        }
        let col = col.clamp(r.x, r.right() - 1) - r.x;
        Pos { row: top + (row - r.y) as usize, col }
    }

    pub fn scroll(&self) -> usize {
        match self.source {
            Source::Screen => 0,
            Source::Rows { scroll, .. } => scroll,
            Source::Terminal { top } => top,
        }
    }

    fn screen_row(&self, row: usize) -> Option<u16> {
        let on = row.checked_sub(self.scroll()).filter(|&r| r < self.rect.height as usize);
        on.map(|r| self.rect.y + r as u16)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub region: RegionId,
    pub anchor: Pos,
    pub at: (u16, u16),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub region: RegionId,
    pub anchor: Pos,
    pub head: Pos,
    pub dragging: bool,
}

impl Selection {
    pub fn range(&self) -> (Pos, Pos) {
        ordered(self.anchor, self.head)
    }
}

pub fn ordered(a: Pos, b: Pos) -> (Pos, Pos) {
    if a <= b { (a, b) } else { (b, a) }
}

pub fn row_span(from: Pos, to: Pos, row: usize, width: u16) -> Option<(u16, u16)> {
    if row < from.row || row > to.row || width == 0 {
        return None;
    }
    let start = if row == from.row { from.col } else { 0 };
    let end = if row == to.row { to.col } else { width - 1 };
    (start <= end).then_some((start, end.min(width - 1)))
}

fn glyphs(buf: &Buffer, rect: Rect, y: u16) -> Vec<(u16, u16, &str)> {
    let mut out = Vec::new();
    let mut x = rect.x;
    while x < rect.right() {
        let Some(cell) = buf.cell((x, y)) else { break };
        let sym = cell.symbol();
        let w = (Span::raw(sym).width() as u16).max(1);
        out.push((x - rect.x, w, sym));
        x = x.saturating_add(w);
    }
    out
}

pub fn extract_screen(buf: &Buffer, rect: Rect, from: Pos, to: Pos) -> String {
    let rect = rect.intersection(buf.area);
    let region = Region { id: RegionId::Detail, rect, source: Source::Screen };
    let mut lines = Vec::new();
    for row in from.row..=to.row {
        let (Some(y), Some((c0, c1))) = (region.screen_row(row), row_span(from, to, row, rect.width)) else {
            break;
        };
        let line: String = glyphs(buf, rect, y)
            .into_iter()
            .filter(|&(x, w, _)| x + w > c0 && x <= c1)
            .map(|(_, _, s)| s)
            .collect();
        lines.push(line.trim_end_matches(' ').to_string());
    }
    lines.join("\n")
}

pub fn extract_rows(rows: &[RowText], width: u16, from: Pos, to: Pos) -> String {
    let mut out = String::new();
    let last = to.row.min(rows.len().saturating_sub(1));
    for (i, r) in rows.iter().enumerate().take(last + 1).skip(from.row) {
        let Some((c0, c1)) = row_span(from, to, i, width) else { continue };
        let mut start = c0 as usize;
        let end = if c1 + 1 >= width { usize::MAX } else { c1 as usize };
        if i > from.row {
            match r.join {
                Join::Newline => {
                    trim_line_end(&mut out);
                    out.push('\n');
                }
                Join::Space => {
                    trim_line_end(&mut out);
                    if !out.is_empty() && !out.ends_with('\n') {
                        out.push(' ');
                    }
                    start = start.max(r.prefix as usize);
                }
                Join::Tight => start = start.max(r.prefix as usize),
            }
        }
        out.push_str(&cols(&r.text, start, end));
    }
    trim_line_end(&mut out);
    out
}

fn trim_line_end(s: &mut String) {
    s.truncate(s.trim_end_matches(' ').len());
}

fn cols(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let (mut x, mut taken) = (0usize, false);
    let mut buf = [0u8; 4];
    for c in text.chars() {
        let w = Span::raw(&*c.encode_utf8(&mut buf)).width();
        if w > 0 {
            taken = x + w > start && x <= end;
        }
        if taken {
            out.push(c);
        }
        x += w;
        if x > end {
            break;
        }
    }
    out
}

fn scrollback_len(screen: &mut vt100::Screen) -> usize {
    let offset = screen.scrollback();
    screen.set_scrollback(usize::MAX);
    let len = screen.scrollback();
    screen.set_scrollback(offset);
    len
}

pub fn terminal_top(screen: &mut vt100::Screen) -> usize {
    scrollback_len(screen) - screen.scrollback()
}

pub fn extract_terminal(screen: &mut vt100::Screen, from: Pos, to: Pos) -> String {
    let (rows, cols) = screen.size();
    if rows == 0 {
        return String::new();
    }
    let (offset, len) = (screen.scrollback(), scrollback_len(screen));
    let last = to.row.min(len + rows as usize - 1);
    let mut out = String::new();
    let mut row = from.row;
    while row <= last {
        screen.set_scrollback(len.saturating_sub(row));
        let top = len - screen.scrollback();
        let (r0, r1) = ((row - top) as u16, (last.min(top + rows as usize - 1) - top) as u16);
        let c0 = if row == from.row { from.col.min(cols) } else { 0 };
        let end = top + r1 as usize == to.row;
        let c1 = if end { to.col.saturating_add(1).min(cols) } else { cols };
        out.push_str(&screen.contents_between(r0, c0, r1, c1));
        if top + (r1 as usize) < last && !screen.row_wrapped(r1) {
            out.push('\n');
        }
        row = top + r1 as usize + 1;
    }
    screen.set_scrollback(offset);
    let lines: Vec<&str> = out.split('\n').map(|l| l.trim_end_matches(' ')).collect();
    lines.join("\n").trim_end_matches('\n').to_string()
}

pub fn extract(buf: &Buffer, region: &Region, sel: &Selection) -> String {
    let (from, to) = sel.range();
    match &region.source {
        Source::Screen => extract_screen(buf, region.rect, from, to),
        Source::Terminal { .. } => String::new(),
        Source::Rows { rows, .. } => extract_rows(rows, region.rect.width, from, to),
    }
}

pub fn highlight(buf: &mut Buffer, region: &Region, sel: &Selection) {
    let (from, to) = sel.range();
    let rect = region.rect.intersection(buf.area);
    let reversed = Style::default().add_modifier(Modifier::REVERSED);
    let top = from.row.max(region.scroll());
    let bottom = to.row.min(region.scroll() + rect.height as usize);
    for row in top..=bottom {
        let (Some(y), Some((c0, c1))) = (region.screen_row(row), row_span(from, to, row, rect.width)) else {
            continue;
        };
        let cells: Vec<(u16, u16)> = glyphs(buf, rect, y)
            .into_iter()
            .filter(|&(x, w, _)| x + w > c0 && x <= c1)
            .map(|(x, w, _)| (x, w))
            .collect();
        for (x, w) in cells {
            for dx in 0..w.min(rect.width - x) {
                if let Some(cell) = buf.cell_mut((rect.x + x + dx, y)) {
                    cell.set_style(reversed);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(row: usize, col: u16) -> Pos {
        Pos { row, col }
    }

    fn framed(rows: &[&str], width: u16) -> (Buffer, Rect) {
        let inner = Rect::new(1, 1, width, rows.len() as u16);
        let mut buf = Buffer::filled(Rect::new(0, 0, width + 2, inner.height + 2), ratatui::buffer::Cell::new("#"));
        for y in inner.y..inner.bottom() {
            for x in inner.x..inner.right() {
                buf[(x, y)].set_symbol(" ");
            }
        }
        for (i, r) in rows.iter().enumerate() {
            buf.set_string(inner.x, inner.y + i as u16, r, Style::default());
        }
        (buf, inner)
    }

    fn sel(anchor: Pos, head: Pos) -> Selection {
        Selection { region: RegionId::Detail, anchor, head, dragging: false }
    }

    #[test]
    fn single_row_forward_and_backward() {
        let (buf, r) = framed(&["hello world"], 12);
        assert_eq!(extract_screen(&buf, r, pos(0, 0), pos(0, 4)), "hello");
        let (from, to) = sel(pos(0, 10), pos(0, 6)).range();
        assert_eq!(extract_screen(&buf, r, from, to), "world");
    }

    #[test]
    fn multi_row_partial_ends_and_trim() {
        let (buf, r) = framed(&["first line", "middle", "last line"], 12);
        let (from, to) = sel(pos(2, 1), pos(0, 6)).range();
        assert_eq!(extract_screen(&buf, r, from, to), "line\nmiddle\nla", "the middle row whole, none of the `#` frame");
        assert_eq!(extract_screen(&buf, r, pos(1, 0), pos(2, 11)), "middle\nlast line", "trailing blanks trimmed");
        assert_eq!(extract_screen(&buf, r, pos(1, 7), pos(1, 11)), "", "a run of blanks alone is an empty line");
    }

    #[test]
    fn wide_glyphs_are_taken_whole_once() {
        let (buf, r) = framed(&["a日本b"], 8);
        assert_eq!(extract_screen(&buf, r, pos(0, 0), pos(0, 7)), "a日本b");
        assert_eq!(extract_screen(&buf, r, pos(0, 2), pos(0, 3)), "日本", "from 日's continuation cell to 本's first one");
        assert_eq!(extract_screen(&buf, r, pos(0, 4), pos(0, 4)), "本");
    }

    #[test]
    fn pos_at_clamps_to_the_region() {
        let region = Region { id: RegionId::Detail, rect: Rect::new(5, 3, 10, 4), source: Source::Screen };
        assert_eq!(region.pos_at(7, 4), pos(1, 2));
        assert_eq!(region.pos_at(0, 4), pos(1, 0), "left of it: the edge column of that row");
        assert_eq!(region.pos_at(50, 4), pos(1, 9));
        assert_eq!(region.pos_at(9, 0), pos(0, 0), "above: the start");
        assert_eq!(region.pos_at(0, 30), pos(3, 9), "below: the end");
        assert!(region.contains(5, 3) && !region.contains(15, 3) && !region.contains(5, 7));
    }

    #[test]
    fn row_span_streams() {
        let (from, to) = (pos(1, 3), pos(3, 2));
        assert_eq!(row_span(from, to, 0, 10), None);
        assert_eq!(row_span(from, to, 1, 10), Some((3, 9)));
        assert_eq!(row_span(from, to, 2, 10), Some((0, 9)));
        assert_eq!(row_span(from, to, 3, 10), Some((0, 2)));
        assert_eq!(row_span(from, to, 4, 10), None);
        assert_eq!(row_span(pos(0, 4), pos(0, 4), 0, 10), Some((4, 4)));
    }

    fn row(text: &str, join: Join, prefix: u16) -> RowText {
        RowText { text: text.into(), join, prefix }
    }

    #[test]
    fn rows_join_as_they_were_wrapped() {
        let rows = [
            row("• one two", Join::Newline, 2),
            row("  three", Join::Space, 2),
            row("│ ab ", Join::Newline, 2),
            row("│  cd", Join::Tight, 2),
            row("plain", Join::Newline, 0),
        ];
        assert_eq!(
            extract_rows(&rows, 9, pos(0, 0), pos(4, 8)),
            "• one two three\n│ ab  cd\nplain",
            "a continuation drops its prefix, a soft break gets one space, a tight one keeps the code's spaces"
        );
        assert_eq!(extract_rows(&rows, 9, pos(0, 6), pos(1, 3)), "two th", "a joined row's cut counts its dropped prefix columns");
        assert_eq!(extract_rows(&rows, 9, pos(1, 0), pos(1, 6)), "  three", "starting on a continuation: as shown");
        assert_eq!(extract_rows(&rows, 9, pos(4, 0), pos(9, 8)), "plain", "past the content: up to its end");
        assert_eq!(extract_rows(&[], 9, pos(0, 0), pos(3, 3)), "");
    }

    #[test]
    fn rows_wider_than_the_region_are_taken_whole_from_the_edge() {
        let rows = [RowText::plain("key = \"a very long value\""), RowText::plain("x = 日本語")];
        assert_eq!(extract_rows(&rows, 8, pos(0, 0), pos(0, 7)), "key = \"a very long value\"");
        assert_eq!(extract_rows(&rows, 8, pos(0, 0), pos(0, 2)), "key");
        assert_eq!(extract_rows(&rows, 8, pos(0, 6), pos(1, 4)), "\"a very long value\"\nx = 日", "a middle row is whole");
        assert_eq!(extract_rows(&rows, 8, pos(1, 5), pos(1, 6)), "日本");
    }

    #[test]
    fn row_text_drops_the_fill() {
        let line = Line::from(vec![Span::raw("  ab "), Span::raw("   ")]);
        let meta = RowMeta { join: Join::Tight, prefix: 2, fill: 3 };
        assert_eq!(RowText::new(&line, meta), row("  ab ", Join::Tight, 2));
    }

    #[test]
    fn a_scrolled_region_maps_content_rows() {
        let rows: Rc<[RowText]> = (0..20).map(|i| RowText::plain(format!("r{i}"))).collect();
        let region = Region { id: RegionId::Detail, rect: Rect::new(1, 1, 4, 3), source: Source::Rows { scroll: 5, rows } };
        assert_eq!(region.pos_at(2, 2), pos(6, 1));
        assert_eq!(region.pos_at(2, 0), pos(5, 0), "above: the first visible row");
        assert_eq!(region.pos_at(2, 9), pos(7, 3), "below: the last visible row");
        let (mut buf, _) = framed(&["r5", "r6", "r7"], 4);
        highlight(&mut buf, &region, &sel(pos(2, 0), pos(9, 1)));
        let rev = |x, y| buf[(x, y)].modifier.contains(Modifier::REVERSED);
        assert!((1..5).all(|x| (1..4).all(|y| rev(x, y))), "rows 5-7 of a 2..=9 selection, only where on screen");
        assert!(!rev(0, 1) && !rev(1, 4) && !rev(1, 0));
    }

    #[test]
    fn terminal_rows_count_from_the_oldest_scrollback_line() {
        let mut parser = vt100::Parser::new(3, 10, 100);
        for i in 0..8 {
            parser.process(format!("line {i}\r\n").as_bytes());
        }
        let screen = parser.screen_mut();
        assert_eq!(terminal_top(screen), 6);
        screen.set_scrollback(2);
        assert_eq!(terminal_top(screen), 4);
        assert_eq!(extract_terminal(screen, pos(1, 2), pos(7, 3)), "ne 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline");
        assert_eq!(screen.scrollback(), 2, "the view is put back");
        assert_eq!(extract_terminal(screen, pos(6, 0), pos(6, 9)), "line 6");
        let past_the_bottom = extract_terminal(screen, pos(0, 0), pos(99, 9));
        assert_eq!(past_the_bottom.lines().count(), 8, "clamped to the last row");
        assert!(past_the_bottom.ends_with("line 7"), "the blank rows below the cursor are trimmed: {past_the_bottom:?}");
        let mut parser = vt100::Parser::new(3, 4, 0);
        parser.process(b"abcdefg\r\nxy");
        assert_eq!(extract_terminal(parser.screen_mut(), pos(0, 1), pos(2, 3)), "bcdefg\nxy", "a line vt100 wrapped joins without a break");
    }

    #[test]
    fn highlight_reverses_exactly_the_selection() {
        let (mut buf, r) = framed(&["abc", "de日"], 4);
        let region = Region { id: RegionId::Detail, rect: r, source: Source::Screen };
        highlight(&mut buf, &region, &sel(pos(1, 3), pos(0, 2)));
        let rev = |x, y| buf[(x, y)].modifier.contains(Modifier::REVERSED);
        let got: Vec<(u16, u16)> =
            (0..buf.area.height).flat_map(|y| (0..buf.area.width).map(move |x| (x, y))).filter(|&(x, y)| rev(x, y)).collect();
        assert_eq!(got, [(3, 1), (4, 1), (1, 2), (2, 2), (3, 2), (4, 2)], "row 0 from col 2, row 1 up to col 3 with 日 whole");
    }
}
