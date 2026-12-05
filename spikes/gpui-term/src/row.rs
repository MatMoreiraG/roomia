use super::{BG, CH, CW, color};
use alacritty_terminal::term::cell::{Cell, Flags};
use gpui::*;
use std::{ops::Range, sync::Arc};

const SELECTION: u32 = 0x3a4d6a;

pub struct Row {
    pub cells: Vec<Cell>,
    pub cursor: Option<usize>,
    pub selected: Option<Range<usize>>,
    line: ShapedLine,
    backgrounds: Vec<(Range<usize>, u32)>,
    cursor_color: u32,
}

impl Row {
    pub fn new(
        cells: Vec<Cell>,
        cursor: Option<usize>,
        selected: Option<Range<usize>>,
        font: &Font,
        window: &Window,
    ) -> Self {
        let mut text = String::new();
        let mut runs: Vec<TextRun> = Vec::new();
        let mut columns = Vec::new();
        let mut backgrounds: Vec<(Range<usize>, u32)> = Vec::new();
        let mut cursor_color = BG;
        let text_end = cells
            .iter()
            .rposition(|cell| cell.c != ' ' || cell.zerowidth().is_some());
        for (col, cell) in cells.iter().enumerate() {
            let (mut fg, mut bg) = (color(cell.fg), color(cell.bg));
            if cell.flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if bg != BG {
                if let Some((range, last)) = backgrounds.last_mut()
                    && *last == bg
                    && range.end == col
                {
                    range.end += 1;
                } else {
                    backgrounds.push((col..col + 1, bg));
                }
            }
            if cursor == Some(col) {
                cursor_color = fg;
                fg = bg;
            }
            if text_end.is_none_or(|end| col > end) || cell.flags.contains(Flags::WIDE_CHAR_SPACER)
            {
                continue;
            }
            let start = text.len();
            if cell.flags.contains(Flags::HIDDEN) {
                text.push(' ');
            } else {
                text.push(cell.c);
                if let Some(marks) = cell.zerowidth() {
                    text.extend(marks);
                }
            }
            columns.resize(text.len(), col);
            let len = text.len() - start;
            let mut face = font.clone();
            if matches!(cell.c as u32, 0xe000..=0xf8ff | 0xf0000..=0xffffd | 0x100000..=0x10fffd)
                && let Some(family) = font.fallbacks.as_ref().and_then(|fonts| {
                    fonts
                        .0
                        .first()
                        .filter(|name| name.to_ascii_lowercase().contains("nerd font"))
                })
            {
                face.family = family.clone().into();
            }
            if cell.flags.contains(Flags::BOLD) {
                face.weight = FontWeight::BOLD;
            }
            if cell.flags.contains(Flags::ITALIC) {
                face.style = FontStyle::Italic;
            }
            let color = rgb(fg).into();
            if let Some(last) = runs.last_mut()
                && last.color == color
                && last.font == face
            {
                last.len += len;
            } else {
                runs.push(TextRun {
                    len,
                    font: face,
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
        }
        let len = text.len();
        // Detach GPUI's shared layout before positioning clusters on terminal columns.
        let mut line = window
            .text_system()
            .shape_line(text.into(), px(15.), &runs, None)
            .with_len(len);
        let layout = Arc::get_mut(&mut *line).expect("private row layout");
        let mut cluster = None;
        let mut offset = px(0.);
        for glyph in layout.runs.iter_mut().flat_map(|run| &mut run.glyphs) {
            let col = columns[glyph.index];
            if cluster != Some(col) {
                cluster = Some(col);
                offset = px(col as f32 * CW) - glyph.position.x;
            }
            glyph.position.x += offset;
        }
        layout.width = px(cells.len() as f32 * CW);
        Self {
            cells,
            cursor,
            selected,
            line,
            backgrounds,
            cursor_color,
        }
    }

    pub fn paint(&self, origin: Point<Pixels>, window: &mut Window, cx: &mut App) {
        let mut quad = |col: usize, width: usize, color| {
            window.paint_quad(fill(
                Bounds::new(
                    origin + point(px(col as f32 * CW), px(0.)),
                    size(px(width as f32 * CW), px(CH)),
                ),
                rgb(color),
            ));
        };
        for (span, color) in &self.backgrounds {
            quad(span.start, span.len(), *color);
        }
        if let Some(span) = &self.selected {
            quad(span.start, span.len(), SELECTION);
        }
        if let Some(col) = self.cursor {
            quad(col, 1, self.cursor_color);
        }
        if let Err(err) = self
            .line
            .paint(origin, px(CH), TextAlign::Left, None, window, cx)
        {
            eprintln!("row paint failed: {err}");
        }
    }
}
