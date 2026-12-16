//! A QR code in terminal cells: each cell is a 2×2 grid of sub-pixels drawn
//! with the quadrant block glyphs, each module `sub_cols` sub-pixels wide and
//! `sub_rows` tall, a 2-module quiet border, and explicit black and white
//! (indexed 0 and 15) so a dark theme can't invert it.
//!
//! [`scale`] picks, among the module sizes that fit, the smallest drawing
//! whose module is within a tenth of square for the terminal's cell aspect
//! (cell height / width in pixels), else the one closest to square; with no
//! aspect (the terminal doesn't report its pixel size) it draws 2×1, square
//! only on 1:2 cells. When the drawing's width or height in sub-pixels is
//! odd, the sub-pixels past it in the last column or line of cells are
//! [`Color::Reset`], so the quiet border is exactly 2 modules on every side.

use qrcodegen::{QrCode, QrCodeEcc};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

const BORDER: i32 = 2;
const MAX_SUB_COLS: usize = 6;
const MAX_SUB_ROWS: usize = 4;
const SQUARE_ENOUGH: f32 = 1.1;
pub const BLACK: Color = Color::Indexed(0);
pub const WHITE: Color = Color::Indexed(15);

const QUADRANTS: [char; 16] = [' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█'];

pub type Cells = Vec<Vec<(char, Color, Color)>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scale {
    pub sub_cols: usize,
    pub sub_rows: usize,
}

impl Scale {
    pub const HALF_BLOCK: Scale = Scale { sub_cols: 2, sub_rows: 1 };

    pub fn size(self, modules: usize) -> (usize, usize) {
        ((modules * self.sub_cols).div_ceil(2), (modules * self.sub_rows).div_ceil(2))
    }

    fn ratio(self, aspect: f32) -> f32 {
        aspect * self.sub_rows as f32 / self.sub_cols as f32
    }
}

pub fn glyph(tl: bool, tr: bool, bl: bool, br: bool) -> char {
    QUADRANTS[tl as usize | (tr as usize) << 1 | (bl as usize) << 2 | (br as usize) << 3]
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
        return Some(Scale::HALF_BLOCK).filter(fits);
    };
    let candidates: Vec<Scale> = (1..=MAX_SUB_COLS)
        .flat_map(|sub_cols| (1..=MAX_SUB_ROWS).map(move |sub_rows| Scale { sub_cols, sub_rows }))
        .filter(fits)
        .collect();
    let area = |s: &Scale| {
        let (w, h) = s.size(modules);
        w * h
    };
    let off = |s: &Scale| s.ratio(aspect).ln().abs();
    let tolerance = SQUARE_ENOUGH.ln() + 1e-4;
    candidates.iter().copied().filter(|s| off(s) <= tolerance).min_by_key(area).or_else(|| {
        candidates.iter().copied().min_by(|a, b| off(a).total_cmp(&off(b)).then(area(a).cmp(&area(b))))
    })
}

pub fn cells(text: &str, scale: Scale) -> Option<Cells> {
    let qr = encode(text)?;
    let modules = (qr.size() + 2 * BORDER) as usize;
    let (width, height) = (modules * scale.sub_cols, modules * scale.sub_rows);
    let black = |x: usize, y: usize| {
        (x < width && y < height)
            .then(|| qr.get_module((x / scale.sub_cols) as i32 - BORDER, (y / scale.sub_rows) as i32 - BORDER))
    };
    let (cols, rows) = scale.size(modules);
    let cells = (0..rows)
        .map(|cy| {
            (0..cols)
                .map(|cx| {
                    let quads = [(0, 0), (1, 0), (0, 1), (1, 1)].map(|(dx, dy)| black(2 * cx + dx, 2 * cy + dy));
                    if quads.contains(&None) {
                        let [tl, tr, bl, br] = quads.map(|q| q.is_some());
                        (glyph(tl, tr, bl, br), WHITE, Color::Reset)
                    } else {
                        let [tl, tr, bl, br] = quads.map(|q| q == Some(true));
                        (glyph(tl, tr, bl, br), BLACK, WHITE)
                    }
                })
                .collect()
        })
        .collect();
    Some(cells)
}

pub fn lines(cells: &Cells) -> Vec<Line<'static>> {
    cells
        .iter()
        .map(|row| {
            Line::from(
                row.iter()
                    .map(|&(glyph, fg, bg)| Span::styled(glyph.to_string(), Style::default().fg(fg).bg(bg)))
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://192.168.1.23:7690/";
    const BIG: (u16, u16) = (500, 500);

    fn quadrants(glyph: char) -> [bool; 4] {
        let i = QUADRANTS.iter().position(|&g| g == glyph).unwrap();
        [i & 1 != 0, i & 2 != 0, i & 4 != 0, i & 8 != 0]
    }

    fn sub_pixels(cells: &Cells) -> Vec<Vec<Color>> {
        cells
            .iter()
            .flat_map(|row| {
                [0, 1].map(|dy| {
                    row.iter()
                        .flat_map(|&(glyph, fg, bg)| {
                            let q = quadrants(glyph);
                            [0, 1].map(|dx| if q[2 * dy + dx] { fg } else { bg })
                        })
                        .collect()
                })
            })
            .collect()
    }

    fn module_colour(x: usize, y: usize) -> Color {
        let qr = encode(URL).unwrap();
        if qr.get_module(x as i32 - BORDER, y as i32 - BORDER) { BLACK } else { WHITE }
    }

    #[test]
    fn the_glyph_covers_its_foreground_quadrants() {
        let cases = [
            ((false, false, false, false), ' '),
            ((true, false, false, false), '▘'),
            ((false, true, false, false), '▝'),
            ((true, true, false, false), '▀'),
            ((false, false, true, false), '▖'),
            ((true, false, true, false), '▌'),
            ((false, true, true, false), '▞'),
            ((true, true, true, false), '▛'),
            ((false, false, false, true), '▗'),
            ((true, false, false, true), '▚'),
            ((false, true, false, true), '▐'),
            ((true, true, false, true), '▜'),
            ((false, false, true, true), '▄'),
            ((true, false, true, true), '▙'),
            ((false, true, true, true), '▟'),
            ((true, true, true, true), '█'),
        ];
        for ((tl, tr, bl, br), expected) in cases {
            assert_eq!(glyph(tl, tr, bl, br), expected, "{tl} {tr} {bl} {br}");
        }
    }

    #[test]
    fn every_sub_pixel_is_its_module_and_the_terminal_past_the_drawing() {
        let m = modules(URL).unwrap();
        for scale in [Scale::HALF_BLOCK, Scale { sub_cols: 5, sub_rows: 2 }, Scale { sub_cols: 3, sub_rows: 3 }] {
            let cells = cells(URL, scale).unwrap();
            let (cols, rows) = scale.size(m);
            assert_eq!(cells.len(), rows, "{scale:?}");
            assert!(cells.iter().all(|row| row.len() == cols), "{scale:?}");
            let (width, height) = (m * scale.sub_cols, m * scale.sub_rows);
            for (y, row) in sub_pixels(&cells).iter().enumerate() {
                for (x, &colour) in row.iter().enumerate() {
                    let expected = if x < width && y < height {
                        module_colour(x / scale.sub_cols, y / scale.sub_rows)
                    } else {
                        Color::Reset
                    };
                    assert_eq!(colour, expected, "{scale:?} at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn the_quiet_border_is_two_modules_on_every_side() {
        let m = modules(URL).unwrap();
        for scale in [Scale::HALF_BLOCK, Scale { sub_cols: 5, sub_rows: 2 }] {
            let (width, height) = (m * scale.sub_cols, m * scale.sub_rows);
            assert!(width % 2 == 1 || height % 2 == 1, "an odd edge: {scale:?}");
            let pixels = sub_pixels(&cells(URL, scale).unwrap());
            let black_rows: Vec<usize> = (0..pixels.len()).filter(|&y| pixels[y].contains(&BLACK)).collect();
            let black_cols: Vec<usize> = (0..pixels[0].len()).filter(|&x| pixels.iter().any(|r| r[x] == BLACK)).collect();
            let top = black_rows[0];
            let bottom = height - 1 - black_rows.last().unwrap();
            let left = black_cols[0];
            let right = width - 1 - black_cols.last().unwrap();
            assert_eq!((top, bottom), (2 * scale.sub_rows, 2 * scale.sub_rows), "{scale:?}");
            assert_eq!((left, right), (2 * scale.sub_cols, 2 * scale.sub_cols), "{scale:?}");
        }
    }

    #[test]
    fn half_block_cells_are_one_module_column_and_two_module_rows() {
        let m = modules(URL).unwrap();
        let cells = cells(URL, Scale::HALF_BLOCK).unwrap();
        assert_eq!((cells.len(), cells[0].len()), (m.div_ceil(2), m));
        assert!(cells.iter().flatten().all(|&(g, _, _)| [' ', '▀', '▄', '█'].contains(&g)));
        assert_eq!(cells[0][0], (' ', BLACK, WHITE), "the quiet border");
        assert_eq!(cells[1][2], ('█', BLACK, WHITE), "the finder's outer column");
        assert_eq!(cells[1][3], ('▀', BLACK, WHITE), "its top edge over its white ring");
        assert!(cells.last().unwrap().iter().all(|&c| c == ('▀', WHITE, Color::Reset)), "no row under the last one");
        let drawn = lines(&cells);
        let span = &drawn[1].spans[3];
        assert_eq!((span.content.as_ref(), span.style.fg, span.style.bg), ("▀", Some(BLACK), Some(WHITE)));
    }

    #[test]
    fn the_smallest_drawing_within_a_tenth_of_square() {
        assert_eq!(scale(Some(2.0), 29, BIG), Some(Scale::HALF_BLOCK));
        assert_eq!(scale(Some(2.2), 29, BIG), Some(Scale::HALF_BLOCK), "1.1 is within");
        assert_eq!(scale(Some(2.4), 29, BIG), Some(Scale { sub_cols: 5, sub_rows: 2 }));
        assert_eq!(scale(Some(2.6), 29, BIG), Some(Scale { sub_cols: 5, sub_rows: 2 }));
        assert_eq!(scale(None, 29, BIG), Some(Scale::HALF_BLOCK));
    }

    #[test]
    fn a_tight_room_falls_back_to_the_closest_to_square() {
        assert_eq!(Scale { sub_cols: 5, sub_rows: 2 }.size(29), (73, 29));
        assert_eq!(scale(Some(2.4), 29, (72, 29)), Some(Scale::HALF_BLOCK), "1.2 ties 4×2, the smaller wins");
    }

    #[test]
    fn nothing_fits_when_the_smallest_drawing_does_not() {
        assert_eq!(scale(Some(2.4), 29, (14, 15)), None);
        assert_eq!(scale(Some(2.4), 29, (15, 15)), Some(Scale { sub_cols: 1, sub_rows: 1 }));
        assert_eq!(scale(None, 29, (29, 14)), None);
        assert_eq!(scale(None, 29, (29, 15)), Some(Scale::HALF_BLOCK));
    }
}
