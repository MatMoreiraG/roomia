//! One visible line, shaped once and painted every frame until its content changes.
//!
//! Shaping runs on the UI thread after the grid lock is released. Each glyph cluster is moved to
//! the x of its source cell, so the text keeps the grid even when a fallback font's advance
//! differs; wide characters keep their two-cell slot.

use super::{CellMetrics, TerminalConfig, fonts::icon_family};
use crate::{
    grid::{CursorKind, RowContent},
    palette::dim,
};
use alacritty_terminal::term::cell::{Cell, Flags};
use gpui::{
    App, Bounds, FontStyle, FontWeight, Pixels, Point, ShapedGlyphs, ShapedLine,
    StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, Window, fill, point, px, rgb, size,
};
use std::{ops::Range, sync::Arc};

struct Cursor {
    column: usize,
    /// Cells covered: 2 on a wide character.
    width: usize,
    kind: CursorKind,
    color: u32,
}

pub struct Row {
    pub content: RowContent,
    line: ShapedLine,
    backgrounds: Vec<(Range<usize>, u32)>,
    selection: u32,
    cursor: Option<Cursor>,
}

/// Private-use code points, where Nerd Font icons live.
fn private_use(c: char) -> bool {
    matches!(c as u32, 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd)
}

/// The last column that draws something: a character, combining marks, or a blank that carries
/// an underline or strikethrough (a status line's tail). Blanks after it are not shaped.
fn text_end(cells: &[Cell]) -> Option<usize> {
    cells.iter().rposition(|cell| {
        cell.c != ' '
            || cell.zerowidth().is_some()
            || cell
                .flags
                .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
    })
}

impl Row {
    pub fn new(content: RowContent, config: &TerminalConfig, window: &Window) -> Self {
        let palette = &config.palette;
        let cells = &content.cells;
        let mut text = String::new();
        let mut runs: Vec<TextRun> = Vec::new();
        // The style of the last run, to extend it instead of starting a new one.
        let mut last_style = None;
        // Source column of each byte of `text`.
        let mut columns = Vec::new();
        let mut backgrounds: Vec<(Range<usize>, u32)> = Vec::new();
        let mut cursor = None;
        let text_end = text_end(cells);
        for (col, cell) in cells.iter().enumerate() {
            let (mut fg, mut bg) = (palette.color(cell.fg), palette.color(cell.bg));
            if cell.flags.contains(Flags::DIM) {
                fg = dim(fg);
            }
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if bg != palette.background {
                if let Some((range, last)) = backgrounds.last_mut()
                    && *last == bg
                    && range.end == col
                {
                    range.end += 1;
                } else {
                    backgrounds.push((col..col + 1, bg));
                }
            }
            if let Some(at) = content.cursor.filter(|c| c.column == col) {
                cursor = Some(Cursor {
                    column: col,
                    width: if cell.flags.contains(Flags::WIDE_CHAR) {
                        2
                    } else {
                        1
                    },
                    kind: at.kind,
                    color: palette.cursor.unwrap_or(fg),
                });
                if at.kind == CursorKind::Block {
                    fg = bg;
                }
            }
            if text_end.is_none_or(|end| col > end) || cell.flags.contains(Flags::WIDE_CHAR_SPACER)
            {
                continue;
            }
            let start = text.len();
            if cell.flags.contains(Flags::HIDDEN) || cell.c == '\t' {
                text.push(' ');
            } else {
                text.push(cell.c);
                if let Some(marks) = cell.zerowidth() {
                    text.extend(marks);
                }
            }
            columns.resize(text.len(), col);
            let len = text.len() - start;
            let style = (
                fg,
                cell.flags.contains(Flags::BOLD),
                cell.flags.contains(Flags::ITALIC),
                cell.flags.intersects(Flags::ALL_UNDERLINES),
                cell.flags.contains(Flags::STRIKEOUT),
                private_use(cell.c),
            );
            if last_style == Some(style)
                && let Some(last) = runs.last_mut()
            {
                last.len += len;
                continue;
            }
            last_style = Some(style);
            let (_, bold, italic, underline, strike, icon) = style;
            let mut face = config.font.clone();
            if icon && let Some(family) = icon_family(&config.font) {
                face.family = family.clone().into();
            }
            if bold {
                face.weight = FontWeight::BOLD;
            }
            if italic {
                face.style = FontStyle::Italic;
            }
            let color = rgb(fg).into();
            runs.push(TextRun {
                len,
                letter_spacing: px(0.),
                font: face,
                color,
                background_color: None,
                underline: underline.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(color),
                    wavy: false,
                }),
                strikethrough: strike.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(color),
                }),
            });
        }
        let metrics = config.metrics;
        let len = text.len();
        // Detach GPUI's shared layout before positioning clusters on terminal columns.
        let mut line = window
            .text_system()
            .shape_line(text.into(), px(metrics.font_size), &runs, None)
            .with_len(len);
        let layout = Arc::get_mut(&mut *line).expect("private row layout");
        let mut cluster = None;
        let mut offset = px(0.);
        for run in &mut layout.runs {
            let mut glyphs = std::mem::take(&mut run.glyphs).into_vec();
            for glyph in &mut glyphs {
                let col = columns[glyph.index];
                if cluster != Some(col) {
                    cluster = Some(col);
                    offset = px(col as f32 * metrics.width) - glyph.position.x;
                }
                glyph.position.x += offset;
            }
            run.glyphs = ShapedGlyphs::from_vec(glyphs);
        }
        layout.width = px(cells.len() as f32 * metrics.width);
        Self {
            content,
            line,
            backgrounds,
            selection: palette.selection,
            cursor,
        }
    }

    pub fn paint(
        &self,
        origin: Point<Pixels>,
        metrics: &CellMetrics,
        window: &mut Window,
        cx: &mut App,
    ) {
        // A rectangle `width` cells wide from `col`, `top`..`top + height` pixels down the row.
        let rect = |col: usize, width: usize, top: f32, height: f32| {
            Bounds::new(
                origin + point(px(col as f32 * metrics.width), px(top)),
                size(px(width as f32 * metrics.width), px(height)),
            )
        };
        let full = metrics.height;
        for (span, color) in &self.backgrounds {
            window.paint_quad(fill(rect(span.start, span.len(), 0., full), rgb(*color)));
        }
        if let Some(span) = &self.content.selected {
            window.paint_quad(fill(
                rect(span.start, span.len(), 0., full),
                rgb(self.selection),
            ));
        }
        let cursor = self.cursor.as_ref();
        if let Some(c) = cursor.filter(|c| c.kind == CursorKind::Block) {
            window.paint_quad(fill(rect(c.column, c.width, 0., full), rgb(c.color)));
        }
        if let Err(err) = self
            .line
            .paint(origin, px(full), TextAlign::Left, None, window, cx)
        {
            eprintln!("roomia-term: row paint failed: {err}");
        }
        let Some(c) = cursor else { return };
        let bar = (metrics.width / 8.).max(1.);
        let x = c.column as f32 * metrics.width;
        let wide = c.width as f32 * metrics.width;
        let quad = |window: &mut Window, left: f32, top: f32, w: f32, h: f32| {
            window.paint_quad(fill(
                Bounds::new(origin + point(px(left), px(top)), size(px(w), px(h))),
                rgb(c.color),
            ));
        };
        match c.kind {
            CursorKind::Block => {}
            CursorKind::Beam => quad(window, x, 0., bar, full),
            CursorKind::Underline => quad(window, x, full - bar, wide, bar),
            CursorKind::HollowBlock => {
                quad(window, x, 0., wide, 1.);
                quad(window, x, full - 1., wide, 1.);
                quad(window, x, 0., 1., full);
                quad(window, x + wide - 1., 0., 1., full);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cells(text: &str) -> Vec<Cell> {
        text.chars()
            .map(|c| Cell {
                c,
                ..Cell::default()
            })
            .collect()
    }

    #[test]
    fn underlined_or_struck_blanks_at_the_end_are_shaped() {
        let mut row = cells("ab   ");
        assert_eq!(text_end(&row), Some(1));
        row[3].flags.insert(Flags::UNDERLINE);
        assert_eq!(text_end(&row), Some(3));
        row[4].flags.insert(Flags::STRIKEOUT);
        assert_eq!(text_end(&row), Some(4));
        assert_eq!(text_end(&cells("   ")), None);
    }
}
