//! A QR code in terminal cells: each module drawn `cols` columns wide and
//! `half_rows` half-rows tall, two half-rows per line (`▀`, the top as
//! foreground, the bottom as background), a 2-module quiet border, and
//! explicit black and white (indexed 0 and 15) so a dark theme can't
//! invert it.
//!
//! [`scale`] picks the module size whose shape is closest to square for the
//! terminal's cell aspect (cell height / width in pixels); with no aspect
//! (the terminal doesn't report its pixel size) it draws 1×1, square only
//! on 1:2 cells. An odd half-row count leaves the last line's bottom half
//! [`Color::Reset`], so the quiet border is as thick at the bottom as at the
//! top.

use qrcodegen::{QrCode, QrCodeEcc};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

const BORDER: i32 = 2;
const MAX_SCALE: usize = 4;
pub const BLACK: Color = Color::Indexed(0);
pub const WHITE: Color = Color::Indexed(15);

pub type Cells = Vec<Vec<(Color, Color)>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scale {
    pub cols: usize,
    pub half_rows: usize,
}

impl Scale {
    pub const ONE: Scale = Scale { cols: 1, half_rows: 1 };

    fn size(self, modules: usize) -> (usize, usize) {
        (modules * self.cols, (modules * self.half_rows).div_ceil(2))
    }

    fn ratio(self, aspect: f32) -> f32 {
        aspect * (self.half_rows as f32 / self.cols as f32) / 2.0
    }
}

fn encode(text: &str) -> Option<QrCode> {
    QrCode::encode_text(text, QrCodeEcc::Low).ok()
}

pub fn modules(text: &str) -> Option<usize> {
    encode(text).map(|qr| (qr.size() + 2 * BORDER) as usize)
}

pub fn scale(aspect: Option<f32>, modules: usize, room: (u16, u16)) -> Option<Scale> {
    let fits = |s: &Scale| {
        let (w, h) = s.size(modules);
        w <= room.0 as usize && h <= room.1 as usize
    };
    let Some(aspect) = aspect else {
        return Some(Scale::ONE).filter(fits);
    };
    (1..=MAX_SCALE)
        .flat_map(|cols| (1..=MAX_SCALE).map(move |half_rows| Scale { cols, half_rows }))
        .filter(fits)
        .min_by(|a, b| {
            let off = |s: &Scale| s.ratio(aspect).ln().abs();
            off(a).total_cmp(&off(b)).then((a.cols * a.half_rows).cmp(&(b.cols * b.half_rows)))
        })
}

pub fn cells(text: &str, scale: Scale) -> Option<Cells> {
    let qr = encode(text)?;
    let modules = (qr.size() + 2 * BORDER) as usize;
    let (width, height) = (modules * scale.cols, modules * scale.half_rows);
    let pixel = |x: usize, y: usize| {
        let (mx, my) = ((x / scale.cols) as i32, (y / scale.half_rows) as i32);
        if qr.get_module(mx - BORDER, my - BORDER) { BLACK } else { WHITE }
    };
    let lines = (0..height)
        .step_by(2)
        .map(|y| (0..width).map(|x| (pixel(x, y), if y + 1 < height { pixel(x, y + 1) } else { Color::Reset })).collect())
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
    const BIG: (u16, u16) = (500, 500);

    #[test]
    fn the_matrix_is_the_code_plus_its_border_two_rows_a_line() {
        let size = QrCode::encode_text(URL, QrCodeEcc::Low).unwrap().size() as usize;
        let cells = cells(URL, Scale::ONE).unwrap();
        let side = size + 4;
        assert_eq!(modules(URL), Some(side));
        assert_eq!(side % 2, 1, "an odd module count: the last line has one row");
        assert_eq!(cells.len(), side.div_ceil(2));
        assert!(cells.iter().all(|row| row.len() == side));
        assert!(cells[0].iter().all(|&c| c == (WHITE, WHITE)), "the quiet border");
        assert!(cells.last().unwrap().iter().all(|&c| c == (WHITE, Color::Reset)), "no row under the last one: the terminal's own");
    }

    #[test]
    fn the_top_module_is_the_foreground_and_the_bottom_one_the_background() {
        let cells = cells(URL, Scale::ONE).unwrap();
        assert_eq!(cells[1][2], (BLACK, BLACK), "the finder's outer column");
        assert_eq!(cells[1][3], (BLACK, WHITE), "its top edge over its white ring");
        assert_eq!(cells[1][1], (WHITE, WHITE), "the border left of it");
        let drawn = lines(&cells);
        let span = &drawn[1].spans[3];
        assert_eq!((span.content.as_ref(), span.style.fg, span.style.bg), ("▀", Some(BLACK), Some(WHITE)));
    }

    #[test]
    fn the_quiet_border_is_two_modules_on_every_side() {
        let scale = Scale { cols: 2, half_rows: 3 };
        let cells = cells(URL, scale).unwrap();
        let pixels: Vec<Vec<Color>> = cells
            .iter()
            .flat_map(|row| [row.iter().map(|c| c.0).collect(), row.iter().map(|c| c.1).collect()])
            .filter(|row: &Vec<Color>| !row.contains(&Color::Reset))
            .collect();
        let m = modules(URL).unwrap();
        assert_eq!((pixels.len(), pixels[0].len()), (m * 3, m * 2));
        let black_rows: Vec<usize> = (0..pixels.len()).filter(|&y| pixels[y].contains(&BLACK)).collect();
        let black_cols: Vec<usize> = (0..pixels[0].len()).filter(|&x| pixels.iter().any(|r| r[x] == BLACK)).collect();
        let top = black_rows[0];
        let bottom = pixels.len() - 1 - black_rows.last().unwrap();
        let left = black_cols[0];
        let right = pixels[0].len() - 1 - black_cols.last().unwrap();
        assert_eq!((top / 3, bottom / 3, left / 2, right / 2), (2, 2, 2, 2));
        assert_eq!((top % 3, bottom % 3, left % 2, right % 2), (0, 0, 0, 0));
    }

    #[test]
    fn an_odd_half_row_count_leaves_the_last_bottom_half_to_the_terminal() {
        let m = modules(URL).unwrap();
        let cells = cells(URL, Scale { cols: 1, half_rows: 3 }).unwrap();
        assert_eq!(cells.len(), (m * 3).div_ceil(2));
        assert!(cells.last().unwrap().iter().all(|&(top, bottom)| top == WHITE && bottom == Color::Reset));
        let even = super::cells(URL, Scale { cols: 1, half_rows: 2 }).unwrap();
        assert!(even.iter().flatten().all(|&(top, bottom)| top != Color::Reset && bottom != Color::Reset));
    }

    #[test]
    fn half_height_cells_or_no_aspect_draw_one_by_one() {
        assert_eq!(scale(Some(2.0), 29, BIG), Some(Scale::ONE));
        assert_eq!(scale(None, 29, BIG), Some(Scale::ONE));
    }

    #[test]
    fn taller_cells_get_a_scale_within_a_tenth_of_square() {
        for aspect in [2.4, 2.6] {
            let s = scale(Some(aspect), 29, BIG).unwrap();
            assert_ne!(s, Scale::ONE, "{aspect}");
            assert!((s.ratio(aspect) - 1.0).abs() < 0.1, "{aspect}: {s:?}");
        }
    }

    #[test]
    fn a_tight_room_falls_back_to_a_smaller_scale() {
        let big = scale(Some(2.4), 29, BIG).unwrap();
        let room = (29 * 2, 29);
        let small = scale(Some(2.4), 29, room).unwrap();
        assert!(small.cols * small.half_rows < big.cols * big.half_rows, "{small:?}");
        let (w, h) = small.size(29);
        assert!(w <= room.0 as usize && h <= room.1 as usize, "{small:?}");
    }

    #[test]
    fn nothing_fits_when_even_one_by_one_does_not() {
        assert_eq!(scale(Some(2.4), 29, (28, 15)), None);
        assert_eq!(scale(None, 29, (29, 14)), None);
        assert_eq!(scale(None, 29, (29, 15)), Some(Scale::ONE));
    }
}
