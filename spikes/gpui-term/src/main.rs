mod keys;
mod row;
mod terminal;
use alacritty_terminal::{
    grid::{Dimensions, Scroll},
    index::{Column, Line, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    term::TermMode,
    vte::ansi::{Color, CursorShape, NamedColor},
};
use futures::StreamExt;
use gpui::{prelude::*, *};
use row::Row;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use terminal::{Pane, Program, Size as GridSize, Wake};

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

/// Families that cover CJK ideographs, matched by name among the installed fonts.
fn is_cjk_font(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "cjk",
        "source han",
        "noto sans sc",
        "noto sans tc",
        "noto sans jp",
        "noto sans kr",
        "noto serif sc",
        "noto serif tc",
        "noto serif jp",
        "noto serif kr",
        "wenquanyi",
        "wqy",
        "droid sans fallback",
        "unifont",
        "sarasa",
        "ipagothic",
        "ipaexgothic",
        "takao",
        "vl gothic",
        "baekmuk",
        "nanum",
        "ar pl",
        "ming",
        "simsun",
        "simhei",
        "microsoft yahei",
        "pingfang",
        "hiragino",
        "meiryo",
        "yu gothic",
        "malgun",
    ]
    .iter()
    .any(|pattern| name.contains(pattern))
}

/// Order among CJK fallbacks: monospace first, so wide cells keep the terminal's look.
fn cjk_rank(name: &str) -> u8 {
    let name = name.to_ascii_lowercase();
    if name.contains("mono") || name.contains("sarasa") || name.contains("wenquanyi") {
        0
    } else if name.contains("sans") {
        1
    } else {
        2
    }
}

/// How far past an edge a drag may sit, in lines scrolled per tick: 1 at the edge, more further out.
fn edge_scroll(y: f32, top: f32, bottom: f32) -> i32 {
    let (outside, sign) = if y < top {
        (top - y, 1)
    } else if y >= bottom {
        (y - bottom + 1., -1)
    } else {
        return 0;
    };
    sign * (1 + (outside / CH) as i32).min(MAX_EDGE_LINES)
}

/// Most lines one autoscroll tick moves.
const MAX_EDGE_LINES: i32 = 6;
/// Time between autoscroll ticks while the pointer stays outside the pane.
const EDGE_TICK: Duration = Duration::from_millis(50);
/// A keypress sample counts only if output is painted within this long after the key.
const KEY_WINDOW: Duration = Duration::from_millis(500);

/// Nearest-rank percentiles of `samples`, printed as `{name}_P{p}_US`.
fn report(name: &str, samples: &mut [u128], percentiles: &[usize]) {
    samples.sort_unstable();
    let n = samples.len();
    eprintln!("{name}_SAMPLES={n}");
    if n > 0 {
        for p in percentiles {
            eprintln!("{name}_P{p}_US={}", samples[(n * p).div_ceil(100) - 1]);
        }
    }
}

/// A key sent to a pane, waiting for the first frame painted after the pane's next output.
#[derive(Clone, Copy)]
struct Pending {
    sent: Instant,
    pane: usize,
    reads: u64,
}

struct Screen {
    rows: Vec<Vec<Rc<Row>>>,
    bounds: Vec<Rc<Cell<Bounds<Pixels>>>>,
    font: Font,
    reported: Rc<Cell<bool>>,
    bench: bool,
    frames: Rc<RefCell<Vec<u128>>>,
    latency: Rc<RefCell<Vec<u128>>>,
    pending: Option<Pending>,
    panes: Vec<Pane>,
    active: usize,
    selecting: Option<usize>,
    /// Last pointer position of the drag in progress, and when it last autoscrolled.
    drag: Point<Pixels>,
    edge: Instant,
    /// Keypress samples dropped because no output followed within `KEY_WINDOW`.
    dropped: u64,
    wheel: f32,
    focus: FocusHandle,
    first: Rc<Cell<bool>>,
    start: Instant,
}

impl Screen {
    fn send(&mut self, pane: usize, bytes: &[u8]) {
        let target = &self.panes[pane];
        target.term.lock().unwrap().scroll_display(Scroll::Bottom);
        if self.pending.is_none() {
            self.pending = Some(Pending {
                sent: Instant::now(),
                pane,
                reads: target.reads.load(Ordering::Acquire),
            });
        }
        target.input.send(bytes);
    }

    fn paste(&mut self, text: Option<String>) {
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            return;
        };
        let pane = &self.panes[self.active];
        let bracketed = pane
            .term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        let bytes = keys::paste(&text, bracketed);
        self.send(self.active, &bytes);
    }

    fn key(&mut self, key: &Keystroke, cx: &mut Context<Self>) {
        let m = &key.modifiers;
        let pane = &self.panes[self.active];
        match key.key.as_str() {
            "c" if m.control && m.shift => {
                let text = pane.term.lock().unwrap().selection_to_string();
                if let Some(text) = text {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                return;
            }
            "v" if m.control && m.shift => {
                return self.paste(cx.read_from_clipboard().and_then(|item| item.text()));
            }
            "insert" if m.shift && !m.control => {
                return self.paste(cx.read_from_clipboard().and_then(|item| item.text()));
            }
            "pageup" | "pagedown" if m.shift && !m.control && !m.alt => {
                let page = if key.key == "pageup" {
                    Scroll::PageUp
                } else {
                    Scroll::PageDown
                };
                pane.term.lock().unwrap().scroll_display(page);
                return cx.notify();
            }
            _ => {}
        }
        let mode = *pane.term.lock().unwrap().mode();
        if let Some(bytes) = keys::encode(key, mode) {
            self.send(self.active, &bytes);
        }
    }

    /// The pane under `position`, if any.
    fn pane_at(&self, position: Point<Pixels>) -> Option<usize> {
        self.bounds.iter().position(|b| b.get().contains(&position))
    }

    /// The grid cell and side under `position` in pane `i`, clamped to the grid.
    fn cell_at(&self, i: usize, position: Point<Pixels>) -> (GridPoint, Side) {
        let bounds = self.bounds[i].get();
        let term = self.panes[i].term.lock().unwrap();
        let x = f32::from(position.x - bounds.origin.x).max(0.);
        let y = f32::from(position.y - bounds.origin.y).max(0.);
        let col = ((x / CW) as usize).min(term.columns() - 1);
        let row = ((y / CH) as usize).min(term.screen_lines() - 1);
        let side = if x % CW < CW / 2. {
            Side::Left
        } else {
            Side::Right
        };
        let line = Line(row as i32 - term.grid().display_offset() as i32);
        (GridPoint::new(line, Column(col)), side)
    }

    fn mouse_down(&mut self, i: usize, event: &MouseDownEvent, cx: &mut Context<Self>) {
        self.active = i;
        let pane = &self.panes[i];
        let mouse_mode = pane
            .term
            .lock()
            .unwrap()
            .mode()
            .intersects(TermMode::MOUSE_MODE);
        if mouse_mode && !event.modifiers.shift {
            return cx.notify();
        }
        let (point, side) = self.cell_at(i, event.position);
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        pane.term.lock().unwrap().selection = Some(Selection::new(kind, point, side));
        self.selecting = Some(i);
        self.drag = event.position;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(i) = self.selecting else { return };
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        self.drag = event.position;
        self.extend_selection(i);
        cx.notify();
    }

    /// Move the selection end to the pointer's cell, clamped to the pane.
    fn extend_selection(&self, i: usize) {
        let (point, side) = self.cell_at(i, self.drag);
        if let Some(selection) = self.panes[i].term.lock().unwrap().selection.as_mut() {
            selection.update(point, side);
        }
    }

    /// While a drag sits above or below its pane, scroll the scrollback and extend the selection.
    /// Called from a timer, since a still pointer produces no mouse events.
    fn autoscroll(&mut self, cx: &mut Context<Self>) {
        let Some(i) = self.selecting else { return };
        let bounds = self.bounds[i].get();
        let lines = edge_scroll(
            f32::from(self.drag.y),
            f32::from(bounds.origin.y),
            f32::from(bounds.origin.y + bounds.size.height),
        );
        if lines == 0 || self.edge.elapsed() < EDGE_TICK {
            return;
        }
        self.edge = Instant::now();
        self.panes[i]
            .term
            .lock()
            .unwrap()
            .scroll_display(Scroll::Delta(lines));
        self.extend_selection(i);
        cx.notify();
    }

    /// Forget a pending key that no output answered within the window.
    fn expire_pending(&mut self) {
        if self.pending.is_some_and(|p| p.sent.elapsed() > KEY_WINDOW) {
            self.pending = None;
            self.dropped += 1;
        }
    }

    fn mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(i) = self.selecting.take() else {
            return;
        };
        let mut term = self.panes[i].term.lock().unwrap();
        if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
            term.selection = None;
        }
        let text = term.selection_to_string();
        drop(term);
        if let Some(text) = text {
            cx.write_to_primary(ClipboardItem::new_string(text));
        }
        cx.notify();
    }

    fn wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let i = self.pane_at(event.position).unwrap_or(self.active);
        self.wheel += f32::from(event.delta.pixel_delta(px(CH)).y);
        let lines = (self.wheel / CH) as i32;
        if lines == 0 {
            return;
        }
        self.wheel -= lines as f32 * CH;
        let mode = *self.panes[i].term.lock().unwrap().mode();
        if mode.intersects(TermMode::MOUSE_MODE) {
            let (point, _) = self.cell_at(i, event.position);
            let offset = self.panes[i].term.lock().unwrap().grid().display_offset() as i32;
            let (x, y) = (point.column.0 + 1, (point.line.0 + offset + 1) as usize);
            let button = if lines > 0 { 64 } else { 65 };
            let report = if mode.contains(TermMode::SGR_MOUSE) {
                format!("\x1b[<{button};{x};{y}M").into_bytes()
            } else {
                let byte = |v: usize| (32 + v).min(255) as u8;
                vec![0x1b, b'[', b'M', byte(button), byte(x), byte(y)]
            };
            for _ in 0..lines.unsigned_abs() {
                self.panes[i].input.send(&report);
            }
        } else if mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL) {
            let arrow = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            for _ in 0..lines.unsigned_abs() {
                self.panes[i].input.send(arrow);
            }
        } else {
            let mut term = self.panes[i].term.lock().unwrap();
            term.scroll_display(Scroll::Delta(lines));
            cx.notify();
        }
    }
}

impl Render for Screen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame_start = Instant::now();
        let finished = self.bench && self.panes[0].eof.load(Ordering::Acquire);
        let spawned = self.panes[0].spawned;
        let frames = self.frames.clone();
        let reported = self.reported.clone();
        // A pending key is answered once its pane has parsed output that arrived after it.
        let answered = self
            .pending
            .filter(|p| self.panes[p.pane].reads.load(Ordering::Acquire) > p.reads);
        let answered = answered.filter(|p| {
            // Output that came long after the key is not an answer to it.
            let late = p.sent.elapsed() > KEY_WINDOW;
            self.dropped += u64::from(late);
            !late
        });
        if self.pending.is_some_and(|p| {
            answered.is_some() || self.panes[p.pane].reads.load(Ordering::Acquire) > p.reads
        }) {
            self.pending = None;
        }
        self.expire_pending();
        let latency = self.latency.clone();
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
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.key(&event.keystroke, cx);
                cx.stop_propagation();
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| this.wheel(event, cx)))
            .on_mouse_move(
                cx.listener(|this, event: &MouseMoveEvent, _, cx| this.mouse_move(event, cx)),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.mouse_up(cx)),
            );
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
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.focus.focus(window, cx);
                        this.mouse_down(i, event, cx);
                    }),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.active = i;
                        this.paste(cx.read_from_primary().and_then(|item| item.text()));
                    }),
                );
            let cache = &mut self.rows[i];
            let term = pane.term.lock().unwrap();
            let content = term.renderable_content();
            let height = term.screen_lines();
            let last_col = term.columns().saturating_sub(1);
            let selection = content.selection;
            let mut changed = Vec::new();
            for y in 0..height {
                let line = Line(y as i32 - content.display_offset as i32);
                let cells = &term.grid()[line][..];
                let cursor = (content.cursor.shape != CursorShape::Hidden
                    && content.cursor.point.line == line)
                    .then_some(content.cursor.point.column.0);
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
                            last_col
                        };
                        from..to + 1
                    });
                if cache.get(y).is_none_or(|row| {
                    row.cursor != cursor || row.selected != selected || row.cells != cells
                }) {
                    changed.push((y, cells.to_vec(), cursor, selected));
                }
            }
            drop(term);
            cache.truncate(height);
            for (y, cells, cursor, selected) in changed {
                let row = Rc::new(Row::new(cells, cursor, selected, &self.font, window));
                if y == cache.len() {
                    cache.push(row);
                } else {
                    cache[y] = row;
                }
            }
            let rows = cache.clone();
            let bounds_slot = self.bounds[i].clone();
            view = view.child(
                canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        bounds_slot.set(bounds);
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
                    if let Some(key) = answered {
                        latency.borrow_mut().push(key.sent.elapsed().as_micros());
                    }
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

const USAGE: &str = "usage: gpui-term [--cmd COMMAND] [--terms N] [--font FAMILY] \
[--probe-keys N] [--exit-after-ms MS] [--bench-cat FILE]";

fn main() {
    let start = Instant::now();
    let mut args = std::env::args().skip(1);
    let mut family = String::from("JetBrainsMonoNL Nerd Font Mono");
    let mut file = None;
    let mut cmd = None;
    let mut count = 1;
    let mut exit = None;
    let mut probe_keys = 0_usize;
    while let Some(flag) = args.next() {
        let mut value = || {
            args.next()
                .unwrap_or_else(|| panic!("{flag} needs a value\n{USAGE}"))
        };
        match flag.as_str() {
            "--font" => family = value(),
            "--bench-cat" => file = Some(value()),
            "--cmd" => cmd = Some(value()),
            "--terms" => {
                count = value().parse::<usize>().expect("positive terminal count");
                assert!(count > 0);
            }
            "--exit-after-ms" => {
                exit = Some(Duration::from_millis(
                    value().parse().expect("milliseconds"),
                ))
            }
            "--probe-keys" => probe_keys = value().parse().expect("key count"),
            "-h" | "--help" => return println!("{USAGE}"),
            _ => panic!("unknown argument {flag}\n{USAGE}"),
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
                    let (wake, mut woken) = Wake::new();
                    let panes: Vec<Pane> = (0..count)
                        .map(|i| {
                            let program = match (&file, &cmd) {
                                (Some(file), _) if i == 0 => Program::Cat(file),
                                (_, Some(cmd)) if i == 0 => Program::Command(cmd),
                                _ => Program::Shell,
                            };
                            Pane::new(wake.clone(), program)
                        })
                        .collect();
                    let frames = Rc::new(RefCell::new(Vec::<u128>::new()));
                    let latency = Rc::new(RefCell::new(Vec::<u128>::new()));
                    let (frame_samples, latency_samples) = (frames.clone(), latency.clone());
                    cx.on_app_quit(move |this: &mut Screen, _| {
                        report("FRAME", &mut frame_samples.borrow_mut(), &[50, 99]);
                        report(
                            "KEY_TO_GLYPH",
                            &mut latency_samples.borrow_mut(),
                            &[50, 90, 99],
                        );
                        eprintln!("KEY_TO_GLYPH_DROPPED={}", this.dropped);
                        for (i, pane) in this.panes.iter_mut().enumerate() {
                            if let Some(status) = pane.exit_status() {
                                eprintln!("PANE{i}_EXIT={status}");
                            }
                        }
                        async {}
                    })
                    .detach();
                    let focus = cx.focus_handle();
                    focus.focus(window, cx);
                    let bench = file.is_some();
                    // Redraw as soon as a reader thread has parsed output.
                    cx.spawn(async move |this, cx| {
                        while woken.next().await.is_some() {
                            wake.clear();
                            if this.update(cx, |_, cx| cx.notify()).is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                    cx.spawn(async move |this, cx| {
                        let mut sample = Instant::now();
                        let mut probed = 0;
                        let mut last_probe = Instant::now();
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
                            let Ok(done) = this.update(cx, |this, cx| {
                                this.autoscroll(cx);
                                this.expire_pending();
                                for pane in &this.panes {
                                    if let Some(text) = pane.copied.lock().unwrap().take() {
                                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                                    }
                                }
                                let exited = !bench
                                    && this.panes.iter().all(|p| p.eof.load(Ordering::Acquire));
                                if probe_keys > 0
                                    && this.first.get()
                                    && this.pending.is_none()
                                    && start.elapsed() > Duration::from_secs(2)
                                    && last_probe.elapsed() >= Duration::from_millis(30)
                                {
                                    if probed == probe_keys {
                                        return true;
                                    }
                                    let name = if probed % 2 == 0 { "x" } else { "backspace" };
                                    let key = Keystroke {
                                        modifiers: Modifiers::default(),
                                        key: name.into(),
                                        key_char: (name == "x").then(|| name.into()),
                                    };
                                    this.key(&key, cx);
                                    probed += 1;
                                    last_probe = Instant::now();
                                }
                                exited
                            }) else {
                                break;
                            };
                            if done {
                                cx.update(|cx| cx.quit());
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
                    let mut cjk_fonts: Vec<_> = cx
                        .text_system()
                        .all_font_names()
                        .into_iter()
                        .filter(|name| is_cjk_font(name))
                        .collect();
                    cjk_fonts.sort_by_key(|name| (cjk_rank(name), name.clone()));
                    nerd_fonts.extend(cjk_fonts);
                    font.fallbacks = Some(FontFallbacks(Arc::new(nerd_fonts)));
                    font.features = FontFeatures(Arc::new(vec![
                        ("calt".into(), 0),
                        ("liga".into(), 0),
                        ("clig".into(), 0),
                    ]));
                    Screen {
                        rows: vec![Vec::new(); count],
                        bounds: (0..count).map(|_| Rc::default()).collect(),
                        font,
                        reported: Rc::default(),
                        bench,
                        frames,
                        latency,
                        pending: None,
                        panes,
                        active: 0,
                        selecting: None,
                        drag: Point::default(),
                        edge: Instant::now(),
                        dropped: 0,
                        wheel: 0.,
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

#[cfg(test)]
mod tests {
    use super::{CH, MAX_EDGE_LINES, cjk_rank, edge_scroll, is_cjk_font};

    #[test]
    fn edge_scroll_follows_the_pointer_outside_the_pane() {
        assert_eq!(edge_scroll(50., 10., 100.), 0);
        assert_eq!(edge_scroll(10., 10., 100.), 0);
        assert_eq!(edge_scroll(9., 10., 100.), 1);
        assert_eq!(edge_scroll(10. - 3. * CH, 10., 100.), 4);
        assert_eq!(edge_scroll(100., 10., 100.), -1);
        assert_eq!(edge_scroll(100. + 2. * CH, 10., 100.), -3);
        assert_eq!(edge_scroll(-5000., 10., 100.), MAX_EDGE_LINES);
        assert_eq!(edge_scroll(5000., 10., 100.), -MAX_EDGE_LINES);
    }

    #[test]
    fn cjk_fonts_are_recognised_by_name() {
        assert!(is_cjk_font("Noto Sans Mono CJK SC"));
        assert!(is_cjk_font("WenQuanYi Micro Hei"));
        assert!(!is_cjk_font("JetBrainsMonoNL Nerd Font Mono"));
        assert!(cjk_rank("Noto Sans Mono CJK SC") < cjk_rank("Noto Sans CJK SC"));
    }
}
