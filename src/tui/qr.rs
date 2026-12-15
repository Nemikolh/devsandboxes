//! A QR code in terminal cells, drawn as `web/server/qr.ts` draws it: two
//! module rows per line (`▀`, the top module as foreground, the bottom one
//! as background), a 2-module quiet border, and explicit black and white
//! (indexed 0 and 15) so a dark theme can't invert it.

use qrcodegen::{QrCode, QrCodeEcc};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

const BORDER: i32 = 2;
pub const BLACK: Color = Color::Indexed(0);
pub const WHITE: Color = Color::Indexed(15);

pub type Cells = Vec<Vec<(Color, Color)>>;

pub fn cells(text: &str) -> Option<Cells> {
    let qr = QrCode::encode_text(text, QrCodeEcc::Low).ok()?;
    let size = qr.size() + 2 * BORDER;
    let color = |x: i32, y: i32| if qr.get_module(x - BORDER, y - BORDER) { BLACK } else { WHITE };
    let lines = (0..size)
        .step_by(2)
        .map(|y| (0..size).map(|x| (color(x, y), color(x, y + 1))).collect())
        .collect();
    Some(lines)
}

pub fn lines(cells: &Cells) -> Vec<Line<'static>> {
    cells
        .iter()
        .map(|row| Line::from(row.iter().map(|&(top, bottom)| Span::styled("▀", Style::default().fg(top).bg(bottom))).collect::<Vec<_>>()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://192.168.1.23:7690/";

    #[test]
    fn the_matrix_is_the_code_plus_its_border_two_rows_a_line() {
        let size = QrCode::encode_text(URL, QrCodeEcc::Low).unwrap().size() as usize;
        let cells = cells(URL).unwrap();
        let side = size + 4;
        assert_eq!(side % 2, 1, "an odd module count: the last line has one row");
        assert_eq!(cells.len(), side.div_ceil(2));
        assert!(cells.iter().all(|row| row.len() == side));
        let white = |row: &Vec<(Color, Color)>| row.iter().all(|&c| c == (WHITE, WHITE));
        assert!(white(&cells[0]) && white(cells.last().unwrap()), "the quiet border");
        assert!(cells.last().unwrap().iter().all(|&(_, bottom)| bottom == WHITE), "no row under the last one: white");
    }

    #[test]
    fn the_top_module_is_the_foreground_and_the_bottom_one_the_background() {
        let cells = cells(URL).unwrap();
        assert_eq!(cells[1][2], (BLACK, BLACK), "the finder's outer column");
        assert_eq!(cells[1][3], (BLACK, WHITE), "its top edge over its white ring");
        assert_eq!(cells[1][1], (WHITE, WHITE), "the border left of it");
        let drawn = lines(&cells);
        let span = &drawn[1].spans[3];
        assert_eq!((span.content.as_ref(), span.style.fg, span.style.bg), ("▀", Some(BLACK), Some(WHITE)));
    }
}
