//! Input encodings that need no GUI types: paste, wheel, focus reports, drag autoscroll.
//! Key encoding lives in [`crate::keys`] because it reads GPUI keystrokes.

use alacritty_terminal::term::TermMode;

/// Bytes for pasted text: bracketed when the program asked for it, with ESC removed so the text
/// cannot end the bracket early; otherwise newlines become carriage returns.
pub fn paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        let body: String = text.chars().filter(|&c| c != '\x1b').collect();
        format!("\x1b[200~{body}\x1b[201~").into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

/// The focus report sent when the program enabled mode 1004.
pub fn focus_report(focused: bool) -> &'static [u8] {
    if focused { b"\x1b[I" } else { b"\x1b[O" }
}

/// What a wheel movement does.
#[derive(Debug, PartialEq, Eq)]
pub enum Wheel {
    /// Bytes for the program: mouse reports, or arrows on the alternate screen.
    Send(Vec<u8>),
    /// Scroll the history by this many lines (positive is up).
    Scroll(i32),
}

/// A wheel movement of `lines` (positive is up) over viewport cell (`column`, `line`), both from
/// 0. With mouse reporting on it becomes button 64/65 reports (SGR or X10); on the alternate
/// screen with alternate scroll it becomes arrows; otherwise it scrolls the history.
pub fn wheel(lines: i32, mode: TermMode, column: usize, line: usize) -> Wheel {
    let count = lines.unsigned_abs() as usize;
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if lines > 0 { 64 } else { 65 };
        let (x, y) = (column + 1, line + 1);
        let report = if mode.contains(TermMode::SGR_MOUSE) {
            format!("\x1b[<{button};{x};{y}M").into_bytes()
        } else {
            let byte = |v: usize| (32 + v).min(255) as u8;
            vec![0x1b, b'[', b'M', byte(button), byte(x), byte(y)]
        };
        Wheel::Send(report.repeat(count))
    } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
        let arrow: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
            (true, true) => b"\x1bOA",
            (true, false) => b"\x1b[A",
            (false, true) => b"\x1bOB",
            (false, false) => b"\x1b[B",
        };
        Wheel::Send(arrow.repeat(count))
    } else {
        Wheel::Scroll(lines)
    }
}

/// Most lines one drag autoscroll tick moves.
pub const MAX_EDGE_LINES: i32 = 6;

/// While a selection drag sits above or below the pane (`top`..`bottom` in pixels), the lines to
/// scroll per tick: 1 at the edge, more further out, positive when above.
pub fn edge_scroll(y: f32, top: f32, bottom: f32, line_height: f32) -> i32 {
    let (outside, sign) = if y < top {
        (top - y, 1)
    } else if y >= bottom {
        (y - bottom + 1., -1)
    } else {
        return 0;
    };
    sign * (1 + (outside / line_height) as i32).min(MAX_EDGE_LINES)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_modes() {
        assert_eq!(paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(paste("x\x1b[201~y", true), b"\x1b[200~x[201~y\x1b[201~");
        assert_eq!(paste("a\r\nb\nc", false), b"a\rb\rc");
    }

    #[test]
    fn wheel_reports_arrows_or_scrolls() {
        let sgr = TermMode::MOUSE_REPORT_CLICK | TermMode::SGR_MOUSE;
        assert_eq!(wheel(1, sgr, 3, 2), Wheel::Send(b"\x1b[<64;4;3M".to_vec()));
        assert_eq!(
            wheel(-2, sgr, 0, 0),
            Wheel::Send(b"\x1b[<65;1;1M\x1b[<65;1;1M".to_vec())
        );
        let x10 = TermMode::MOUSE_REPORT_CLICK;
        assert_eq!(wheel(1, x10, 0, 0), Wheel::Send(b"\x1b[M`!!".to_vec()));
        let alt = TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL;
        assert_eq!(wheel(1, alt, 0, 0), Wheel::Send(b"\x1b[A".to_vec()));
        assert_eq!(
            wheel(-1, alt | TermMode::APP_CURSOR, 0, 0),
            Wheel::Send(b"\x1bOB".to_vec())
        );
        assert_eq!(wheel(3, TermMode::empty(), 0, 0), Wheel::Scroll(3));
        assert_eq!(focus_report(true), b"\x1b[I");
    }

    #[test]
    fn edge_scroll_follows_the_pointer_outside_the_pane() {
        let h = 18.;
        assert_eq!(edge_scroll(50., 10., 100., h), 0);
        assert_eq!(edge_scroll(10., 10., 100., h), 0);
        assert_eq!(edge_scroll(9., 10., 100., h), 1);
        assert_eq!(edge_scroll(10. - 3. * h, 10., 100., h), 4);
        assert_eq!(edge_scroll(100., 10., 100., h), -1);
        assert_eq!(edge_scroll(100. + 2. * h, 10., 100., h), -3);
        assert_eq!(edge_scroll(-5000., 10., 100., h), MAX_EDGE_LINES);
        assert_eq!(edge_scroll(5000., 10., 100., h), -MAX_EDGE_LINES);
    }
}
