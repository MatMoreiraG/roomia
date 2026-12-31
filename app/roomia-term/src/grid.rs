//! Grid to rows: the render path under the grid lock. No GUI types.
//! Each visible line has one [`RowContent`]. Each frame, [`snapshot`] walks visible lines under
//! the lock, compares cells, cursor and selection with the renderer's copy and copies only
//! differing lines; the renderer shapes them after releasing the lock. Comparing cell slices is
//! a memory compare of a few kilobytes per frame, cheaper than shaping and without damage
//! bookkeeping shared with the parser.

use crate::emulator::Listener;
use alacritty_terminal::{
    Term,
    grid::Dimensions,
    index::{Column, Line},
    term::{TermMode, cell::Cell},
    vte::ansi::CursorShape,
};
use std::ops::Range;

/// How the cursor is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorKind {
    Block,
    /// A block outline: the program asked for it, or the pane is not focused.
    HollowBlock,
    Beam,
    Underline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowCursor {
    pub column: usize,
    pub kind: CursorKind,
}

/// Everything a renderer needs to draw one visible line.
#[derive(Clone, Debug, PartialEq)]
pub struct RowContent {
    pub cells: Vec<Cell>,
    pub cursor: Option<RowCursor>,
    /// Selected columns on this line.
    pub selected: Option<Range<usize>>,
}

/// Renderer state that changes how rows look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    pub focused: bool,
    /// False during the off phase of a blinking cursor.
    pub cursor_on: bool,
}

/// What one frame needs from the grid.
#[derive(Debug)]
pub struct Frame {
    pub columns: usize,
    pub lines: usize,
    /// Lines scrolled back into history.
    pub display_offset: usize,
    /// Lines of history above the screen.
    pub history: usize,
    pub mode: TermMode,
    pub cursor_blinking: bool,
    /// Lines whose content differs from the renderer's copy, in ascending order.
    pub changed: Vec<(usize, RowContent)>,
}

impl Frame {
    /// Bring a renderer's row cache to this frame: drop lines past the end and replace or append
    /// the changed ones, building each with `build`.
    pub fn apply<R>(&mut self, cache: &mut Vec<R>, mut build: impl FnMut(RowContent) -> R) {
        cache.truncate(self.lines);
        for (y, content) in self.changed.drain(..) {
            let row = build(content);
            if y < cache.len() {
                cache[y] = row;
            } else {
                // Lines at or past the old length are always changed, so they arrive in order.
                debug_assert_eq!(y, cache.len());
                cache.push(row);
            }
        }
    }
}

fn cursor_kind(shape: CursorShape, focused: bool) -> Option<CursorKind> {
    Some(match shape {
        CursorShape::Hidden => return None,
        _ if !focused => CursorKind::HollowBlock,
        CursorShape::Block => CursorKind::Block,
        CursorShape::HollowBlock => CursorKind::HollowBlock,
        CursorShape::Beam => CursorKind::Beam,
        CursorShape::Underline => CursorKind::Underline,
    })
}

/// Copy out the visible lines that differ from `previous(y)`. Call with the grid locked; the
/// work is a compare per line plus a copy of the changed lines.
pub fn snapshot<'a>(
    term: &Term<Listener>,
    view: View,
    previous: impl Fn(usize) -> Option<&'a RowContent>,
) -> Frame {
    let content = term.renderable_content();
    let lines = term.screen_lines();
    let columns = term.columns();
    let last_column = columns.saturating_sub(1);
    let offset = content.display_offset;
    let cursor = content.cursor;
    let kind = cursor_kind(cursor.shape, view.focused).filter(|_| view.cursor_on);
    let selection = content.selection;
    let mut changed = Vec::new();
    for y in 0..lines {
        let line = Line(y as i32 - offset as i32);
        let cells = &term.grid()[line][..];
        let row_cursor = kind
            .filter(|_| cursor.point.line == line)
            .map(|kind| RowCursor {
                column: cursor.point.column.0,
                kind,
            });
        let selected = selection
            .filter(|s| s.start.line <= line && line <= s.end.line)
            .map(|s| {
                let from = if s.is_block || s.start.line == line {
                    s.start.column.0
                } else {
                    0
                };
                let to = if s.is_block || s.end.line == line {
                    s.end.column.0
                } else {
                    last_column
                };
                from..to + 1
            });
        let same = previous(y).is_some_and(|row| {
            row.cursor == row_cursor && row.selected == selected && row.cells[..] == *cells
        });
        if !same {
            changed.push((
                y,
                RowContent {
                    cells: cells.to_vec(),
                    cursor: row_cursor,
                    selected,
                },
            ));
        }
    }
    Frame {
        columns,
        lines,
        display_offset: offset,
        history: term.total_lines() - lines,
        mode: *term.mode(),
        cursor_blinking: cursor.shape != CursorShape::Hidden
            && (0..lines as i32).contains(&(cursor.point.line.0 + offset as i32))
            && term.cursor_style().blinking,
        changed,
    }
}

/// The visible screen as text, one line per row with trailing blanks removed.
pub fn screen_text(term: &Term<Listener>) -> String {
    let offset = term.grid().display_offset() as i32;
    (0..term.screen_lines())
        .map(|y| {
            let row = &term.grid()[Line(y as i32 - offset)];
            (0..term.columns())
                .map(|x| match row[Column(x)].c {
                    // The grid keeps the tab in the cell where it started.
                    '\t' => ' ',
                    c => c,
                })
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        emulator::{Answers, advance, new_term},
        pty::GridSize,
    };
    use alacritty_terminal::vte::ansi::Processor;
    use std::sync::Mutex;

    struct Fixture {
        term: Mutex<Term<Listener>>,
        listener: Listener,
        parser: Processor,
        rows: Vec<RowContent>,
    }

    const FOCUSED: View = View {
        focused: true,
        cursor_on: true,
    };

    impl Fixture {
        fn new(columns: u16, lines: u16) -> Self {
            let listener = Listener::default();
            let term = Mutex::new(new_term(GridSize::new(columns, lines), listener.clone()));
            Self {
                term,
                listener,
                parser: Processor::new(),
                rows: Vec::new(),
            }
        }

        fn feed(&mut self, bytes: &[u8]) {
            let answers = Answers::default();
            advance(
                &self.term,
                &mut self.parser,
                &self.listener,
                &answers,
                bytes,
            );
        }

        /// Take a frame against the cached rows, apply it, and return the changed line numbers.
        fn frame(&mut self, view: View) -> (Vec<usize>, Frame) {
            let term = self.term.lock().unwrap();
            let rows = &self.rows;
            let mut frame = snapshot(&term, view, |y| rows.get(y));
            drop(term);
            let changed = frame.changed.iter().map(|(y, _)| *y).collect();
            frame.apply(&mut self.rows, |row| row);
            (changed, frame)
        }

        fn line(&self, y: usize) -> String {
            self.rows[y].cells.iter().map(|c| c.c).collect::<String>()
        }
    }

    #[test]
    fn only_changed_rows_are_copied() {
        let mut f = Fixture::new(10, 3);
        f.feed(b"ab");
        let (changed, frame) = f.frame(FOCUSED);
        assert_eq!(changed, [0, 1, 2]);
        assert_eq!((frame.columns, frame.lines), (10, 3));
        assert_eq!(f.line(0), "ab        ");
        assert_eq!(
            f.rows[0].cursor,
            Some(RowCursor {
                column: 2,
                kind: CursorKind::Beam
            })
        );
        assert!(f.frame(FOCUSED).0.is_empty(), "nothing changed");
        // The cursor leaves line 0 and text lands on line 1.
        f.feed(b"\r\ncd");
        assert_eq!(f.frame(FOCUSED).0, [0, 1]);
        assert_eq!(f.rows[0].cursor, None);
        assert_eq!(f.line(1), "cd        ");
    }

    #[test]
    fn cursor_follows_shape_focus_and_blink() {
        let mut f = Fixture::new(10, 2);
        f.feed(b"\x1b[6 q");
        f.frame(FOCUSED);
        assert_eq!(f.rows[0].cursor.map(|c| c.kind), Some(CursorKind::Beam));
        f.feed(b"\x1b[4 q");
        f.frame(FOCUSED);
        assert_eq!(
            f.rows[0].cursor.map(|c| c.kind),
            Some(CursorKind::Underline)
        );
        let unfocused = View {
            focused: false,
            cursor_on: true,
        };
        assert_eq!(f.frame(unfocused).0, [0]);
        assert_eq!(
            f.rows[0].cursor.map(|c| c.kind),
            Some(CursorKind::HollowBlock)
        );
        let off = View {
            focused: true,
            cursor_on: false,
        };
        f.feed(b"\x1b[5 q");
        assert!(f.frame(off).1.cursor_blinking);
        assert_eq!(f.rows[0].cursor, None);
        f.feed(b"\x1b[?25l");
        assert!(!f.frame(FOCUSED).1.cursor_blinking);
        assert_eq!(f.rows[0].cursor, None, "hidden by DECTCEM");
    }

    #[test]
    fn resize_truncates_and_extends_the_cache() {
        let mut f = Fixture::new(10, 4);
        f.frame(FOCUSED);
        assert_eq!(f.rows.len(), 4);
        f.term.lock().unwrap().resize(GridSize::new(6, 2));
        let (changed, _) = f.frame(FOCUSED);
        assert_eq!(f.rows.len(), 2);
        assert_eq!(changed, [0, 1], "every row is narrower");
        f.term.lock().unwrap().resize(GridSize::new(6, 3));
        f.frame(FOCUSED);
        assert_eq!(f.rows.len(), 3);
        assert!(f.rows.iter().all(|row| row.cells.len() == 6));
    }

    #[test]
    fn scrollback_moves_the_view() {
        let mut f = Fixture::new(10, 2);
        f.feed(b"1\r\n2\r\n3\r\n4");
        let (_, frame) = f.frame(FOCUSED);
        assert_eq!(frame.history, 2);
        assert_eq!(screen_text(&f.term.lock().unwrap()), "3\n4");
        f.term
            .lock()
            .unwrap()
            .scroll_display(alacritty_terminal::grid::Scroll::Delta(2));
        let (changed, frame) = f.frame(FOCUSED);
        assert_eq!(frame.display_offset, 2);
        assert_eq!(changed, [0, 1]);
        assert_eq!(f.line(0).trim_end(), "1");
        assert_eq!(screen_text(&f.term.lock().unwrap()), "1\n2");
    }
}
