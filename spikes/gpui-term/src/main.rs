mod terminal;
use alacritty_terminal::{
    term::TermMode,
    vte::ansi::{Color, CursorShape, NamedColor},
};
use gpui::{prelude::*, *};
use std::{
    cell::Cell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use terminal::{Pane, Size as GridSize};

const CW: f32 = 9.;
const CH: f32 = 18.;
const BG: u32 = 0x181818;
const FG: u32 = 0xe5e5e5;

fn indexed(i: u8) -> u32 {
    const BASIC: [u32; 16] = [
        0, 0xcd0000, 0x00cd00, 0xcdcd00, 0x5050ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x777777,
        0xff5555, 0x55ff55, 0xffff55, 0x7777ff, 0xff55ff, 0x55ffff, 0xffffff,
    ];
    match i {
        0..=15 => BASIC[i as usize],
        16..=231 => {
            let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * u32::from(n) };
            let n = i - 16;
            level(n / 36) << 16 | level(n / 6 % 6) << 8 | level(n % 6)
        }
        _ => u32::from(8 + 10 * (i - 232)) * 0x010101,
    }
}
fn color(c: Color) -> u32 {
    match c {
        Color::Spec(c) => u32::from_be_bytes([0, c.r, c.g, c.b]),
        Color::Indexed(i) => indexed(i),
        Color::Named(NamedColor::Background) => BG,
        Color::Named(n) if (n as usize) < 16 => indexed(n as u8),
        _ => FG,
    }
}

fn bytes(key: &Keystroke, application_cursor: bool) -> Option<Vec<u8>> {
    let name = key.key.as_str();
    if key.modifiers.control && name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic() {
        return Some(vec![name.as_bytes()[0] & 31]);
    }
    let s = match name {
        "enter" => "\r",
        "backspace" => "\x7f",
        "tab" => "\t",
        "escape" => "\x1b",
        "up" | "down" | "right" | "left" => {
            let last = match name {
                "up" => b'A',
                "down" => b'B',
                "right" => b'C',
                _ => b'D',
            };
            return Some(vec![27, if application_cursor { b'O' } else { b'[' }, last]);
        }
        "space" => " ",
        _ => key.key_char.as_deref()?,
    };
    Some(s.as_bytes().to_vec())
}

struct Screen {
    panes: Vec<Pane>,
    active: usize,
    focus: FocusHandle,
    first: Rc<Cell<bool>>,
    start: Instant,
}
impl Render for Screen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.panes.len();
        let cols = (count as f64).sqrt().ceil() as usize;
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) / cols as f32;
        let height = f32::from(viewport.height) / count.div_ceil(cols) as f32;
        let mut root = div()
            .relative()
            .size_full()
            .bg(rgb(BG))
            .font_family("monospace")
            .text_size(px(15.))
            .line_height(px(CH))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, _| {
                let pane = &this.panes[this.active];
                let app_mode = pane
                    .term
                    .lock()
                    .unwrap()
                    .mode()
                    .contains(TermMode::APP_CURSOR);
                if let Some(data) = bytes(&event.keystroke, app_mode) {
                    pane.input.send(&data);
                }
            }));
        for (i, pane) in self.panes.iter_mut().enumerate() {
            pane.resize(GridSize(
                (((width - 2.) / CW) as u16).max(2),
                (((height - 2.) / CH) as u16).max(1),
            ));
            let mut view = div()
                .absolute()
                .overflow_hidden()
                .left(px(width * (i % cols) as f32))
                .top(px(height * (i / cols) as f32))
                .w(px(width))
                .h(px(height))
                .border_1()
                .border_color(rgb(if i == self.active { 0x6580a0 } else { 0x333333 }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.active = i;
                        this.focus.focus(window, cx);
                        cx.notify();
                    }),
                );
            let term = pane.term.lock().unwrap();
            let content = term.renderable_content();
            for cell in content.display_iter {
                let cursor = cell.point == content.cursor.point
                    && content.cursor.shape != CursorShape::Hidden;
                let (mut fg, mut bg) = (color(cell.fg), color(cell.bg));
                if cursor
                    || cell
                        .flags
                        .contains(alacritty_terminal::term::cell::Flags::INVERSE)
                {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if cell.c == ' ' && bg == BG {
                    continue;
                }
                view = view.child(
                    div()
                        .absolute()
                        .left(px(cell.point.column.0 as f32 * CW))
                        .top(px(cell.point.line.0 as f32 * CH))
                        .w(px(CW))
                        .h(px(CH))
                        .bg(rgb(bg))
                        .text_color(rgb(fg))
                        .child(cell.c.to_string()),
                );
            }
            root = root.child(view);
        }
        let first = self.first.clone();
        let start = self.start;
        root.child(
            canvas(
                |_, _, _| (),
                move |_, _, _, _| {
                    if !first.replace(true) {
                        eprintln!("FIRST_FRAME_MS={}", start.elapsed().as_millis());
                    }
                },
            )
            .absolute()
            .size_full(),
        )
    }
}

fn rss() {
    if let Ok(status) = std::fs::read_to_string("/proc/self/status")
        && let Some(value) = status.lines().find_map(|s| s.strip_prefix("VmRSS:"))
        && let Some(kb) = value.split_whitespace().next()
    {
        eprintln!("RSS_KB={kb}");
    }
}

fn main() {
    let start = Instant::now();
    let mut args = std::env::args().skip(1);
    let mut count = 1;
    let mut exit = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--terms" => {
                count = args
                    .next()
                    .unwrap()
                    .parse::<usize>()
                    .expect("positive terminal count");
                assert!(count > 0);
            }
            "--exit-after-ms" => {
                exit = Some(Duration::from_millis(
                    args.next().unwrap().parse().expect("milliseconds"),
                ))
            }
            _ => panic!("unknown argument {flag}"),
        }
    }
    gpui_platform::application().run(move |cx| {
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit()
            }
        })
        .detach();
        let bounds = Bounds::centered(None, size(px(960.), px(600.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            move |window, cx| {
                cx.new(|cx| {
                    let dirty = Arc::new(AtomicBool::new(false));
                    let panes = (0..count).map(|_| Pane::new(dirty.clone())).collect();
                    let focus = cx.focus_handle();
                    focus.focus(window, cx);
                    cx.spawn(async move |this, cx| {
                        let mut sample = Instant::now();
                        loop {
                            cx.background_executor()
                                .timer(Duration::from_millis(16))
                                .await;
                            if exit.is_some_and(|delay| start.elapsed() >= delay) {
                                rss();
                                cx.update(|cx| cx.quit());
                                break;
                            }
                            if sample.elapsed() >= Duration::from_secs(1) {
                                rss();
                                sample = Instant::now();
                            }
                            if dirty.swap(false, Ordering::Acquire)
                                && this.update(cx, |_, cx| cx.notify()).is_err()
                            {
                                break;
                            }
                        }
                    })
                    .detach();
                    Screen {
                        panes,
                        active: 0,
                        focus,
                        first: Rc::new(Cell::new(false)),
                        start,
                    }
                })
            },
        )
        .expect("open GPUI window");
        cx.activate(true);
    });
}
