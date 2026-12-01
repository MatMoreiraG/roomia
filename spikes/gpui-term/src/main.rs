mod row;
mod terminal;
use alacritty_terminal::{grid::Dimensions, index::Line};
use alacritty_terminal::{
    term::TermMode,
    vte::ansi::{Color, CursorShape, NamedColor},
};
use gpui::{prelude::*, *};
use row::Row;
use std::{
    cell::{Cell, RefCell},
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
    rows: Vec<Vec<Rc<Row>>>,
    font: Font,
    reported: Rc<Cell<bool>>,
    bench: bool,
    frames: Rc<RefCell<Vec<u128>>>,
    panes: Vec<Pane>,
    active: usize,
    focus: FocusHandle,
    first: Rc<Cell<bool>>,
    start: Instant,
}
impl Render for Screen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame_start = Instant::now();
        let finished = self.bench && self.panes[0].eof.load(Ordering::Acquire);
        let spawned = self.panes[0].spawned;
        let frames = self.frames.clone();
        let reported = self.reported.clone();
        let count = self.panes.len();
        let cols = (count as f64).sqrt().ceil() as usize;
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width) / cols as f32;
        let height = f32::from(viewport.height) / count.div_ceil(cols) as f32;
        let mut root = div()
            .relative()
            .size_full()
            .bg(rgb(BG))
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
            let cache = &mut self.rows[i];
            let term = pane.term.lock().unwrap();
            let content = term.renderable_content();
            let height = term.screen_lines();
            let mut changed = Vec::new();
            for y in 0..height {
                let line = Line(y as i32 - content.display_offset as i32);
                let cells = &term.grid()[line][..];
                let cursor = (content.cursor.shape != CursorShape::Hidden
                    && content.cursor.point.line == line)
                    .then_some(content.cursor.point.column.0);
                if cache
                    .get(y)
                    .is_none_or(|row| row.cursor != cursor || row.cells != cells)
                {
                    changed.push((y, cells.to_vec(), cursor));
                }
            }
            drop(term);
            cache.truncate(height);
            for (y, cells, cursor) in changed {
                let row = Rc::new(Row::new(cells, cursor, &self.font, window));
                if y == cache.len() {
                    cache.push(row);
                } else {
                    cache[y] = row;
                }
            }
            let rows = cache.clone();
            view = view.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        for (y, row) in rows.iter().enumerate() {
                            row.paint(bounds.origin + point(px(0.), px(y as f32 * CH)), window, cx);
                        }
                    },
                )
                .size_full(),
            );
            root = root.child(view);
        }
        let first = self.first.clone();
        let start = self.start;
        root.child(
            canvas(
                |_, _, _| (),
                move |_, _, _, cx| {
                    if reported.get() {
                        return;
                    }
                    frames.borrow_mut().push(frame_start.elapsed().as_micros());
                    if !first.replace(true) {
                        eprintln!("FIRST_FRAME_MS={}", start.elapsed().as_millis());
                    }
                    if finished {
                        reported.set(true);
                        eprintln!("CAT_DONE_MS={}", spawned.elapsed().as_millis());
                        cx.defer(|cx| cx.quit());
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
    let mut family = String::from("JetBrainsMonoNL Nerd Font Mono");
    let mut file = None;
    let mut count = 1;
    let mut exit = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--font" => family = args.next().expect("font family"),
            "--bench-cat" => file = Some(args.next().expect("file")),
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
                    let panes = (0..count)
                        .map(|i| Pane::new(dirty.clone(), file.as_deref().filter(|_| i == 0)))
                        .collect();
                    let frames = Rc::new(RefCell::new(Vec::<u128>::new()));
                    let samples = frames.clone();
                    cx.on_app_quit(move |_, _| {
                        let mut samples = samples.borrow_mut();
                        samples.sort_unstable();
                        let n = samples.len();
                        eprintln!("FRAMES={n}");
                        if n > 0 {
                            for p in [50, 99] {
                                eprintln!("FRAME_P{p}_US={}", samples[(n * p).div_ceil(100) - 1]);
                            }
                        }
                        async {}
                    })
                    .detach();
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
                    let mut font = font(family);
                    let mut nerd_fonts: Vec<_> = cx
                        .text_system()
                        .all_font_names()
                        .into_iter()
                        .filter(|name| name.to_ascii_lowercase().contains("nerd font"))
                        .collect();
                    nerd_fonts.sort_by_key(|name| {
                        (
                            name != font.family.as_ref(),
                            !name.ends_with("Nerd Font Mono"),
                            name.clone(),
                        )
                    });
                    font.fallbacks = Some(FontFallbacks(Arc::new(nerd_fonts)));
                    font.features = FontFeatures(Arc::new(vec![
                        ("calt".into(), 0),
                        ("liga".into(), 0),
                        ("clig".into(), 0),
                    ]));
                    Screen {
                        rows: vec![Vec::new(); count],
                        font,
                        reported: Rc::default(),
                        bench: file.is_some(),
                        frames,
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
