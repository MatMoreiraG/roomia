//! Input encodings that need no GUI types: paste, mouse, focus reports, drag autoscroll.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseButton {
    Left = 0,
    Middle = 1,
    Right = 2,
    Back = 128,
    Forward = 129,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseAction {
    Press(MouseButton),
    Release(MouseButton),
    Move(Option<MouseButton>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MouseModifiers {
    pub shift: bool,
    pub alt: bool,
    pub control: bool,
}

/// Encode a pointer event over a zero-based viewport cell when its tracking mode allows it.
pub fn mouse_report(
    action: MouseAction,
    mode: TermMode,
    modifiers: MouseModifiers,
    column: usize,
    line: usize,
) -> Option<Vec<u8>> {
    let (button, release) = match action {
        MouseAction::Press(button) if mode.intersects(TermMode::MOUSE_MODE) => {
            (button as u8, false)
        }
        MouseAction::Release(button) if mode.intersects(TermMode::MOUSE_MODE) => {
            (button as u8, true)
        }
        MouseAction::Move(Some(button))
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) =>
        {
            (32 | button as u8, false)
        }
        MouseAction::Move(None) if mode.contains(TermMode::MOUSE_MOTION) => (35, false),
        _ => return None,
    };
    encode_mouse(button, release, mode, modifiers, column, line)
}

fn encode_mouse(
    button: u8,
    release: bool,
    mode: TermMode,
    modifiers: MouseModifiers,
    column: usize,
    line: usize,
) -> Option<Vec<u8>> {
    let (x, y) = (column.checked_add(1)?, line.checked_add(1)?);
    let flags = (u8::from(modifiers.shift) << 2)
        | (u8::from(modifiers.alt) << 3)
        | (u8::from(modifiers.control) << 4);
    if mode.contains(TermMode::SGR_MOUSE) {
        let code = button | flags;
        let suffix = if release { 'm' } else { 'M' };
        Some(format!("\x1b[<{code};{x};{y}{suffix}").into_bytes())
    } else {
        // The legacy encoding has one byte per coordinate, limiting each axis to 223 cells.
        let x = u8::try_from(x).ok()?.checked_add(32)?;
        let y = u8::try_from(y).ok()?.checked_add(32)?;
        let code = if release { 3 } else { button } | flags;
        Some(vec![0x1b, b'[', b'M', code + 32, x, y])
    }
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
    wheel_with_modifiers(lines, mode, MouseModifiers::default(), column, line)
}

pub(crate) fn wheel_with_modifiers(
    lines: i32,
    mode: TermMode,
    modifiers: MouseModifiers,
    column: usize,
    line: usize,
) -> Wheel {
    let count = lines.unsigned_abs() as usize;
    if mode.intersects(TermMode::MOUSE_MODE) {
        let button = if lines > 0 { 64 } else { 65 };
        let report = encode_mouse(button, false, mode, modifiers, column, line);
        Wheel::Send(report.unwrap_or_default().repeat(count))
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
    fn sgr_mouse_events() {
        use MouseAction::*;
        use MouseButton::*;

        let mode = TermMode::MOUSE_MOTION | TermMode::SGR_MOUSE;
        let modifiers = MouseModifiers {
            shift: true,
            alt: true,
            control: true,
        };
        for (action, expected) in [
            (Press(Left), "\x1b[<28;4;2M"),
            (Press(Forward), "\x1b[<157;4;2M"),
            (Release(Middle), "\x1b[<29;4;2m"),
            (Move(Some(Right)), "\x1b[<62;4;2M"),
            (Move(None), "\x1b[<63;4;2M"),
        ] {
            assert_eq!(
                mouse_report(action, mode, modifiers, 3, 1).as_deref(),
                Some(expected.as_bytes())
            );
        }
        assert_eq!(
            mouse_report(Press(Right), mode, MouseModifiers::default(), 223, 300).as_deref(),
            Some(b"\x1b[<2;224;301M".as_slice())
        );
    }

    #[test]
    fn x10_mouse_events_and_coordinate_limit() {
        use MouseAction::*;
        use MouseButton::*;

        let mode = TermMode::MOUSE_MOTION;
        let modifiers = MouseModifiers {
            alt: true,
            ..MouseModifiers::default()
        };
        for (action, expected) in [
            (Press(Middle), b"\x1b[M)!\xff"),
            (Release(Right), b"\x1b[M+!\xff"),
            (Move(Some(Left)), b"\x1b[MH!\xff"),
            (Move(None), b"\x1b[MK!\xff"),
        ] {
            assert_eq!(
                mouse_report(action, mode, modifiers, 0, 222).as_deref(),
                Some(expected.as_slice())
            );
        }
        assert_eq!(mouse_report(Press(Left), mode, modifiers, 223, 0), None);
        assert_eq!(mouse_report(Press(Left), mode, modifiers, 0, 223), None);
    }

    #[test]
    fn mouse_modes_gate_each_event() {
        use MouseAction::*;

        let button = MouseButton::Left;
        let supported =
            |action, mode| mouse_report(action, mode, MouseModifiers::default(), 0, 0).is_some();
        for (mode, clicks, drag, motion) in [
            (TermMode::SGR_MOUSE, false, false, false),
            (TermMode::MOUSE_REPORT_CLICK, true, false, false),
            (TermMode::MOUSE_DRAG, true, true, false),
            (TermMode::MOUSE_MOTION, true, true, true),
        ] {
            assert_eq!(supported(Press(button), mode), clicks);
            assert_eq!(supported(Release(button), mode), clicks);
            assert_eq!(supported(Move(Some(button)), mode), drag);
            assert_eq!(supported(Move(None), mode), motion);
        }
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
        assert_eq!(wheel(1, x10, 223, 0), Wheel::Send(vec![]));
        let control = MouseModifiers {
            control: true,
            ..MouseModifiers::default()
        };
        assert_eq!(
            wheel_with_modifiers(-1, sgr, control, 3, 2),
            Wheel::Send(b"\x1b[<81;4;3M".to_vec())
        );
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
