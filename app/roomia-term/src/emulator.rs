//! Parsing PTY output into the grid and answering the program's queries.
//!
//! Alacritty reports what a program asked for through [`EventListener`]. [`Listener`] collects
//! those events while the parser holds the grid lock, and [`advance`] turns them into reply bytes
//! and notices ([`Output`]) before returning. The caller writes the replies after the lock is
//! released, so a PTY write never runs under it.

use crate::{palette::Palette, pty::GridSize, settings::TermSettings};
use alacritty_terminal::{
    Term,
    event::{Event, EventListener, WindowSize},
    grid::Dimensions,
    term::{Config, Osc52},
    vte::ansi::{CursorShape, CursorStyle, Processor},
};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What the terminal reports about itself in replies: colors and the cell size in pixels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answers {
    pub palette: Palette,
    pub cell_width: u16,
    pub cell_height: u16,
}

impl Default for Answers {
    fn default() -> Self {
        Self {
            palette: Palette::default(),
            cell_width: 9,
            cell_height: 18,
        }
    }
}

/// Collects the terminal's requests and notices while the parser holds the grid lock.
#[derive(Clone, Default)]
pub struct Listener(Arc<Mutex<Vec<Event>>>);

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if matches!(
            event,
            Event::PtyWrite(_)
                | Event::ColorRequest(..)
                | Event::TextAreaSizeRequest(_)
                | Event::ClipboardStore(..)
                | Event::Title(_)
                | Event::ResetTitle
                | Event::Bell
        ) {
            lock(&self.0).push(event);
        }
    }
}

/// The result of parsing one chunk of output.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Output {
    /// Bytes to write back to the program: CSI 5n/6n, DA1/DA2, DECRQM, kitty `CSI ? u`,
    /// OSC 4/10/11/12 and CSI 14/18 t answers.
    pub reply: Vec<u8>,
    /// Text the program copied with OSC 52.
    pub clipboard: Option<String>,
    /// A title change: `Some(None)` when the program reset it.
    pub title: Option<Option<String>>,
    pub bell: bool,
}

/// A new grid with kitty keyboard support on, as the agent CLIs expect.
pub fn new_term(size: GridSize, listener: Listener) -> Term<Listener> {
    new_term_with(size, listener, &TermSettings::default())
}

/// The grid options for `settings`.
pub fn term_config(settings: &TermSettings) -> Config {
    Config {
        kitty_keyboard: true,
        osc52: Osc52::OnlyCopy,
        scrolling_history: settings.history(),
        default_cursor_style: CursorStyle {
            shape: match settings.cursor_shape {
                crate::settings::CursorShape::Block => CursorShape::Block,
                crate::settings::CursorShape::Beam => CursorShape::Beam,
                crate::settings::CursorShape::Underline => CursorShape::Underline,
            },
            blinking: false,
        },
        ..Config::default()
    }
}

/// Like [`new_term`], with the scrollback of `settings`.
pub fn new_term_with(
    size: GridSize,
    listener: Listener,
    settings: &TermSettings,
) -> Term<Listener> {
    Term::new(term_config(settings), &size, listener)
}

/// Parse `bytes` into `term` and collect what the program asked for. Holds the grid lock only
/// for the parse and for reading colors and size; the caller sends `reply` afterwards.
pub fn advance(
    term: &Mutex<Term<Listener>>,
    parser: &mut Processor,
    listener: &Listener,
    answers: &Answers,
    bytes: &[u8],
) -> Output {
    let mut term = lock(term);
    parser.advance(&mut *term, bytes);
    let mut out = Output::default();
    for event in std::mem::take(&mut *lock(&listener.0)) {
        match event {
            Event::PtyWrite(text) => out.reply.extend(text.into_bytes()),
            Event::ColorRequest(index, format) => {
                let color = term.colors()[index].unwrap_or_else(|| answers.palette.query(index));
                out.reply.extend(format(color).into_bytes());
            }
            Event::TextAreaSizeRequest(format) => out.reply.extend(
                format(WindowSize {
                    num_lines: term.screen_lines() as u16,
                    num_cols: term.columns() as u16,
                    cell_width: answers.cell_width,
                    cell_height: answers.cell_height,
                })
                .into_bytes(),
            ),
            Event::ClipboardStore(_, text) => out.clipboard = Some(text),
            Event::Title(title) => out.title = Some(Some(title)),
            Event::ResetTitle => out.title = Some(None),
            Event::Bell => out.bell = true,
            _ => {}
        }
    }
    out
}

/// Lock a mutex even if a thread panicked while holding it: the grid stays usable for display.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::term::TermMode;

    fn feed(bytes: &[u8]) -> (Output, Mutex<Term<Listener>>) {
        let listener = Listener::default();
        let term = Mutex::new(new_term(GridSize::new(80, 24), listener.clone()));
        let out = advance(
            &term,
            &mut Processor::new(),
            &listener,
            &Answers::default(),
            bytes,
        );
        (out, term)
    }

    fn reply(bytes: &[u8]) -> String {
        String::from_utf8(feed(bytes).0.reply).unwrap()
    }

    #[test]
    fn answers_terminal_queries() {
        assert_eq!(reply(b"ab\x1b[6n"), "\x1b[1;3R");
        assert_eq!(reply(b"\x1b[c"), "\x1b[?6c");
        assert!(reply(b"\x1b[>c").starts_with("\x1b[>0;"));
        assert!(reply(b"\x1b]10;?\x07").contains("]10;rgb:e5e5/e5e5/e5e5"));
        assert!(reply(b"\x1b]11;?\x1b\\").contains("]11;rgb:1818/1818/1818"));
        assert_eq!(reply(b"\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(b"\x1b[>1u\x1b[?u"), "\x1b[?1u");
        assert_eq!(reply(b"\x1b[?2004$p"), "\x1b[?2004;2$y");
        assert_eq!(reply(b"\x1b[18t"), "\x1b[8;24;80t");
    }

    #[test]
    fn scrollback_stops_at_the_cap() {
        use alacritty_terminal::grid::Dimensions;
        let settings = TermSettings {
            scrollback: 100,
            ..TermSettings::default()
        };
        let listener = Listener::default();
        let term = Mutex::new(new_term_with(
            GridSize::new(80, 24),
            listener.clone(),
            &settings,
        ));
        let lines: String = (0..1000).map(|n| format!("line {n}\r\n")).collect();
        advance(
            &term,
            &mut Processor::new(),
            &listener,
            &Answers::default(),
            lines.as_bytes(),
        );
        assert_eq!(lock(&term).history_size(), 100);
        // A smaller cap applied later trims what is kept.
        lock(&term).set_options(term_config(&TermSettings {
            scrollback: 10,
            ..settings
        }));
        assert_eq!(lock(&term).history_size(), 10);
    }

    #[test]
    fn reports_kitty_and_paste_modes() {
        let (_, term) = feed(b"\x1b[>1u\x1b[?2004h");
        let mode = *lock(&term).mode();
        assert!(mode.contains(TermMode::DISAMBIGUATE_ESC_CODES | TermMode::BRACKETED_PASTE));
    }

    #[test]
    fn collects_title_bell_and_clipboard() {
        let (out, _) = feed(b"\x1b]2;leader\x07\x07\x1b]52;c;aGk=\x07");
        assert_eq!(out.title, Some(Some("leader".to_owned())));
        assert!(out.bell);
        assert_eq!(out.clipboard.as_deref(), Some("hi"));
        assert!(out.reply.is_empty());
    }

    #[test]
    fn osc52_clipboard_and_primary_queries_get_no_reply() {
        let (out, _) = feed(b"\x1b]52;c;?\x07\x1b]52;p;?\x1b\\");
        assert_eq!(out, Output::default());
    }
}
