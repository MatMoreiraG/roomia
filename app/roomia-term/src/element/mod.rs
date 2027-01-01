//! The GPUI view that hosts one [`Session`].
//!
//! Render path, per frame: size from last painted bounds (a change reflows the grid and
//! schedules the debounced PTY resize, [`Session::request_resize`]); snapshot copies changed
//! rows under one grid-lock hold ([`grid::snapshot`]); shape turns changed rows into [`row::Row`]s
//! after releasing the lock, replacing their row-cache slot; paint draws cached rows, the
//! scrollbar and bell flash, and changed bounds schedule another render.
//!
//! The view re-renders on reader output ([`crate::Updates`]) and on a housekeeping tick
//! ([`HOUSEKEEPING`]) only when something visible changed: blink phase, bell flash, exit. The
//! tick also applies debounced resizes, drag autoscroll, OSC 52 copies and title changes.

mod fonts;
#[cfg(target_os = "linux")]
mod ime;
mod row;

pub use fonts::{DEFAULT_FAMILY, terminal_font};

use crate::{
    emulator::Answers,
    grid::{self, View},
    input::{self, MouseAction, MouseModifiers, Wheel},
    keys,
    palette::Palette,
    program::{Program, SpawnOptions},
    pty::{Exit, GridSize, Session, Updates},
    settings::TermSettings,
};
use alacritty_terminal::{
    grid::Scroll,
    index::{Column, Line, Point as GridPoint, Side},
    selection::{Selection, SelectionType},
    term::TermMode,
};
use futures::StreamExt;
use gpui::{
    App, Bounds, ClipboardItem, Context, DispatchPhase, Entity, EventEmitter, FocusHandle,
    Focusable, Font, KeyDownEvent, Keystroke, Modifiers, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, NavigationDirection, Pixels, Point, Render, ScrollEvent, Task,
    WeakEntity, Window, canvas, div, fill, point, prelude::*, px, rgb, rgba, size,
};
use row::Row;
use std::{
    cell::Cell,
    collections::HashSet,
    io,
    rc::Rc,
    time::{Duration, Instant},
};

/// Default interval of the housekeeping tick (see [`TermSettings::housekeeping`]).
pub const HOUSEKEEPING: Duration = Duration::from_millis(50);
/// Half period of a blinking cursor.
const BLINK: Duration = Duration::from_millis(530);
/// How long the pane flashes on a bell.
const BELL_FLASH: Duration = Duration::from_millis(150);
/// Time between drag autoscroll steps while the pointer stays outside the pane.
const EDGE_TICK: Duration = Duration::from_millis(50);
/// Scrollbar thumb width in pixels.
const SCROLLBAR: f32 = 4.;

/// Cell size in pixels and the font size that fills it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CellMetrics {
    pub width: f32,
    pub height: f32,
    pub font_size: f32,
}

impl CellMetrics {
    /// The cell of `font` at `font_size` pixels: the advance of `m` wide (every glyph of a
    /// monospace font has it) and `line_height` times the font size tall. Falls back to the
    /// usual 0.6 em width when the font cannot be measured.
    pub fn measure(font: &Font, font_size: f32, line_height: f32, cx: &App) -> Self {
        let text = cx.text_system();
        let width = text
            .advance(text.resolve_font(font), px(font_size), 'm')
            .map(|advance| f32::from(advance.width))
            .ok()
            .filter(|width| width.is_finite() && *width > 0.)
            .unwrap_or(font_size * 0.6);
        Self {
            width,
            height: (font_size * line_height).round().max(1.),
            font_size,
        }
    }
}

impl Default for CellMetrics {
    fn default() -> Self {
        Self {
            width: 9.,
            height: 18.,
            font_size: 15.,
        }
    }
}

#[derive(Clone)]
pub struct TerminalConfig {
    pub settings: TermSettings,
    pub font: Font,
    pub metrics: CellMetrics,
    pub palette: Palette,
}

impl TerminalConfig {
    pub fn new(font: Font) -> Self {
        Self {
            settings: TermSettings::default(),
            font,
            metrics: CellMetrics::default(),
            palette: Palette::default(),
        }
    }

    /// What query replies report for this look.
    pub fn answers(&self) -> Answers {
        Answers {
            palette: self.palette.clone(),
            cell_width: self.metrics.width.round() as u16,
            cell_height: self.metrics.height.round() as u16,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TerminalEvent {
    /// The program exited and the PTY closed.
    Exited(Exit),
    /// The program set or reset the title; read it with [`TerminalView::title`].
    TitleChanged,
    Bell,
}

pub struct TerminalView {
    session: Session,
    config: TerminalConfig,
    focus: FocusHandle,
    rows: Vec<Rc<Row>>,
    /// Bounds of the last paint, written by the canvas.
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Modes as of the last frame.
    mode: TermMode,
    focused: bool,
    blinking: bool,
    blink_epoch: Instant,
    /// Whether the last frame drew the cursor, to repaint when the blink phase flips.
    painted_cursor_on: bool,
    selecting: bool,
    drag: Point<Pixels>,
    edge: Instant,
    /// Buttons whose press was sent to the program, and the last reported viewport cell.
    reported_buttons: HashSet<MouseButton>,
    reported_cell: Option<(TermMode, usize, usize)>,
    /// Wheel movement not yet worth a whole line.
    wheel: f32,
    bell: Option<Instant>,
    title: Option<String>,
    exit: Option<Exit>,
    /// See [`TerminalView::set_unseen`].
    unseen: bool,
    _output: Task<()>,
    timer: Option<(Instant, Task<()>)>,
}

/// Output (including EOF) wakes the view independently. Only timed work
/// needs a timer, and a blinking cursor can sleep until its next transition.
fn next_tick(
    now: Instant,
    tick: Duration,
    polling: bool,
    resize: Option<Instant>,
    bell: Option<Instant>,
    blink: Option<Instant>,
) -> Option<Instant> {
    let phase = blink.map(|epoch| {
        let elapsed = now.saturating_duration_since(epoch);
        now + BLINK - Duration::from_nanos((elapsed.as_nanos() % BLINK.as_nanos()) as u64)
    });
    [
        polling.then_some(now + tick),
        resize,
        bell.map(|at| at + BELL_FLASH),
        phase,
    ]
    .into_iter()
    .flatten()
    .min()
}

impl EventEmitter<TerminalEvent> for TerminalView {}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl TerminalView {
    /// Start `program` and wrap it in a view. The query replies follow `config`'s look.
    pub fn spawn(
        program: &Program,
        mut options: SpawnOptions,
        config: TerminalConfig,
        cx: &mut App,
    ) -> io::Result<Entity<Self>> {
        options.answers = config.answers();
        options.settings = config.settings;
        let (session, updates) = Session::spawn(program, &options)?;
        Ok(cx.new(|cx| Self::new(session, updates, config, cx)))
    }

    pub fn new(
        session: Session,
        mut updates: Updates,
        config: TerminalConfig,
        cx: &mut Context<Self>,
    ) -> Self {
        let output = cx.spawn(async move |this, cx| {
            while updates.next().await.is_some() {
                let alive = this.update(cx, |this, cx| {
                    this.session.rearm();
                    this.housekeep(cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
                // Output that arrives during the gap waits in the channel and draws once after.
                let gap = this.read_with(cx, |this, _| this.config.settings.redraw_gap());
                match gap {
                    Ok(gap) if !gap.is_zero() => cx.background_executor().timer(gap).await,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
        });
        let now = Instant::now();
        Self {
            session,
            config,
            focus: cx.focus_handle(),
            rows: Vec::new(),
            bounds: Rc::default(),
            mode: TermMode::empty(),
            focused: false,
            blinking: false,
            blink_epoch: now,
            painted_cursor_on: true,
            selecting: false,
            drag: Point::default(),
            edge: now,
            reported_buttons: HashSet::new(),
            reported_cell: None,
            wheel: 0.,
            bell: None,
            title: None,
            exit: None,
            unseen: false,
            _output: output,
            timer: None,
        }
    }

    /// Hidden terminals still finish resizes, bell flashes and process exits.
    pub fn set_unseen(&mut self, unseen: bool, cx: &mut Context<Self>) {
        self.unseen = unseen;
        self.schedule(cx);
    }

    fn schedule(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        let polling = (self.session.is_eof() && self.exit.is_none())
            || (!self.unseen && self.drag_lines() != 0);
        let blink = !self.unseen
            && self.blinking
            && self.focused
            && self.config.settings.cursor_blink
            && self.cursor_on(now) == self.painted_cursor_on;
        let Some(due) = next_tick(
            now,
            self.config.settings.housekeeping,
            polling,
            self.session.resize_due(),
            self.bell,
            blink.then_some(self.blink_epoch),
        ) else {
            self.timer = None;
            return;
        };
        if self.timer.as_ref().is_some_and(|(at, _)| *at <= due) {
            return;
        }
        self.timer = Some((
            due,
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(due.saturating_duration_since(Instant::now()))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.timer = None;
                    this.housekeep(cx);
                });
            }),
        ));
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn config(&self) -> &TerminalConfig {
        &self.config
    }

    /// Change font, cell size or colours at runtime (for example after a theme change). Rows
    /// reshape, the grid follows a new cell size next frame, query replies use the new colours.
    pub fn set_config(&mut self, config: TerminalConfig, cx: &mut Context<Self>) {
        self.session.set_answers(config.answers());
        self.session.set_history(config.settings.history());
        self.config = config;
        self.rows.clear();
        cx.notify();
    }

    pub fn title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    pub fn exit(&self) -> Option<&Exit> {
        self.exit.as_ref()
    }

    /// Paste text as if typed, bracketed when the program asked for it.
    pub fn paste(&mut self, text: Option<String>, cx: &mut Context<Self>) {
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            return;
        };
        let bracketed = self
            .session
            .lock()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.send(&input::paste(&text, bracketed), cx);
    }

    /// Send bytes typed by the user: jump to the bottom and restart the blink.
    fn send(&mut self, bytes: &[u8], cx: &mut Context<Self>) {
        self.session.lock().scroll_display(Scroll::Bottom);
        self.blink_epoch = Instant::now();
        self.session.send(bytes);
        cx.notify();
    }

    fn cursor_on(&self, now: Instant) -> bool {
        !(self.blinking && self.focused && self.config.settings.cursor_blink)
            || ((now - self.blink_epoch).as_millis() / BLINK.as_millis()).is_multiple_of(2)
    }

    fn housekeep(&mut self, cx: &mut Context<Self>) {
        let now = Instant::now();
        self.autoscroll(now, cx);
        self.session.apply_resize(now);
        if let Some(text) = self.session.take_clipboard() {
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text),
            );
        }
        if let Some(title) = self.session.take_title() {
            self.title = title;
            cx.emit(TerminalEvent::TitleChanged);
        }
        if self.session.take_bell() {
            self.bell = Some(now);
            cx.emit(TerminalEvent::Bell);
            cx.notify();
        } else if self.bell.is_some_and(|rang| now - rang >= BELL_FLASH) {
            self.bell = None;
            cx.notify();
        }
        if self.cursor_on(now) != self.painted_cursor_on {
            cx.notify();
        }
        if self.exit.is_none()
            && self.session.is_eof()
            && let Some(exit) = self.session.exit_status()
        {
            self.exit = Some(exit.clone());
            cx.emit(TerminalEvent::Exited(exit));
            cx.notify();
        }
        self.schedule(cx);
    }

    fn key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        let m = &key.modifiers;
        match key.key.as_str() {
            "c" if m.control && m.shift => {
                let text = self.session.lock().selection_to_string();
                if let Some(text) = text {
                    cx.write_clipboard(
                        gpui::ClipboardKind::Standard,
                        ClipboardItem::new_string(text),
                    );
                }
                return true;
            }
            "v" if m.control && m.shift => {
                let text = cx
                    .read_clipboard(gpui::ClipboardKind::Standard)
                    .and_then(|item| item.text());
                self.paste(text, cx);
                return true;
            }
            "insert" if m.shift && !m.control => {
                let text = cx
                    .read_clipboard(gpui::ClipboardKind::Standard)
                    .and_then(|item| item.text());
                self.paste(text, cx);
                return true;
            }
            "pageup" | "pagedown" if m.shift && !m.control && !m.alt => {
                let page = if key.key == "pageup" {
                    Scroll::PageUp
                } else {
                    Scroll::PageDown
                };
                self.session.lock().scroll_display(page);
                cx.notify();
                return true;
            }
            _ => {}
        }
        let mode = *self.session.lock().mode();
        let Some(bytes) = keys::encode(key, mode) else {
            return false;
        };
        self.send(&bytes, cx);
        true
    }

    /// The grid size that fills `area`, or `None` before the first paint.
    fn grid_size(&self, area: gpui::Size<Pixels>) -> Option<GridSize> {
        let (width, height) = (f32::from(area.width), f32::from(area.height));
        let m = self.config.metrics;
        (width >= m.width && height >= m.height)
            .then(|| GridSize::new((width / m.width) as u16, (height / m.height) as u16))
    }

    /// The viewport cell under `position` (column, line from the top), clamped to the grid, and
    /// the half of the cell it is in.
    fn viewport_cell(&self, position: Point<Pixels>) -> (usize, usize, Side) {
        let bounds = self.bounds.get();
        let m = self.config.metrics;
        let size = self.session.size();
        let x = f32::from(position.x - bounds.origin.x).max(0.);
        let y = f32::from(position.y - bounds.origin.y).max(0.);
        let column = ((x / m.width) as usize).min(usize::from(size.columns) - 1);
        let line = ((y / m.height) as usize).min(usize::from(size.lines) - 1);
        let side = if x % m.width < m.width / 2. {
            Side::Left
        } else {
            Side::Right
        };
        (column, line, side)
    }

    /// The grid point under `position`, accounting for scrollback.
    fn grid_point(&self, position: Point<Pixels>) -> (GridPoint, Side) {
        let (column, line, side) = self.viewport_cell(position);
        let offset = self.session.lock().grid().display_offset();
        let line = Line(line as i32 - offset as i32);
        (GridPoint::new(line, Column(column)), side)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let mode = *self.session.lock().mode();
        if !event.modifiers.shift && mode.intersects(TermMode::MOUSE_MODE) {
            self.focus.focus(window, cx);
            self.reported_buttons.remove(&event.button);
            if self.report_mouse(
                MouseAction::Press(terminal_button(event.button)),
                mode,
                event.modifiers,
                event.position,
            ) {
                self.reported_buttons.insert(event.button);
            }
            return;
        }
        match event.button {
            MouseButton::Left => self.focus.focus(window, cx),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            MouseButton::Middle => {
                self.focus.focus(window, cx);
                let text = cx
                    .read_clipboard(gpui::ClipboardKind::Primary)
                    .and_then(|item| item.text());
                self.paste(text, cx);
                return;
            }
            _ => return,
        }
        let (point, side) = self.grid_point(event.position);
        let kind = match event.click_count {
            2 => SelectionType::Semantic,
            3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        self.session.lock().selection = Some(Selection::new(kind, point, side));
        self.selecting = true;
        self.drag = event.position;
        self.edge = Instant::now();
        cx.notify();
    }

    fn report_mouse(
        &mut self,
        action: MouseAction,
        mode: TermMode,
        modifiers: Modifiers,
        position: Point<Pixels>,
    ) -> bool {
        let (column, line, _) = self.viewport_cell(position);
        let protocol = mode & (TermMode::MOUSE_MODE | TermMode::SGR_MOUSE);
        let cell = (protocol, column, line);
        if matches!(action, MouseAction::Move(_)) && self.reported_cell == Some(cell) {
            return false;
        }
        let Some(bytes) =
            input::mouse_report(action, mode, mouse_modifiers(modifiers), column, line)
        else {
            return false;
        };
        self.reported_cell = Some(cell);
        self.session.send(&bytes);
        true
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent) {
        if self.selecting || event.modifiers.shift {
            return;
        }
        // A drag belongs to the program only if it received the press in this pane.
        if event
            .pressed_button
            .is_some_and(|button| !self.reported_buttons.contains(&button))
        {
            return;
        }
        let mode = *self.session.lock().mode();
        self.report_mouse(
            MouseAction::Move(event.pressed_button.map(terminal_button)),
            mode,
            event.modifiers,
            event.position,
        );
    }

    fn drag_to(
        &mut self,
        position: Point<Pixels>,
        pressed: Option<MouseButton>,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting || pressed != Some(MouseButton::Left) {
            return;
        }
        self.drag = position;
        self.extend_selection();
        cx.notify();
    }

    /// Move the selection end to the pointer's cell, clamped to the pane.
    fn extend_selection(&self) {
        let (point, side) = self.grid_point(self.drag);
        if let Some(selection) = self.session.lock().selection.as_mut() {
            selection.update(point, side);
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.reported_buttons.remove(&event.button) {
            let mode = *self.session.lock().mode();
            self.report_mouse(
                MouseAction::Release(terminal_button(event.button)),
                mode,
                event.modifiers,
                event.position,
            );
        }
        if event.button != MouseButton::Left || !self.selecting {
            return;
        }
        self.selecting = false;
        self.drag = event.position;
        self.extend_selection();
        let text = {
            let mut term = self.session.lock();
            if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                term.selection = None;
            }
            term.selection_to_string()
        };
        if let Some(text) = text {
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            cx.write_clipboard(
                gpui::ClipboardKind::Primary,
                ClipboardItem::new_string(text.clone()),
            );
            cx.write_clipboard(
                gpui::ClipboardKind::Standard,
                ClipboardItem::new_string(text),
            );
        }
        cx.notify();
    }

    fn drag_lines(&self) -> i32 {
        if !self.selecting {
            return 0;
        }
        let bounds = self.bounds.get();
        input::edge_scroll(
            f32::from(self.drag.y),
            f32::from(bounds.origin.y),
            f32::from(bounds.origin.y + bounds.size.height),
            self.config.metrics.height,
        )
    }

    /// While a drag sits above or below the pane, scroll the history and extend the selection.
    fn autoscroll(&mut self, now: Instant, cx: &mut Context<Self>) {
        let lines = self.drag_lines();
        if lines == 0 || now - self.edge < EDGE_TICK {
            return;
        }
        self.edge = now;
        self.session.lock().scroll_display(Scroll::Delta(lines));
        self.extend_selection();
        cx.notify();
    }

    fn wheel(
        &mut self,
        event: &ScrollEvent,
        viewport: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) {
        let height = self.config.metrics.height;
        self.wheel += f32::from(event.delta.pixel_delta(px(height), viewport).y);
        let lines = (self.wheel / height) as i32;
        if lines == 0 {
            return;
        }
        self.wheel -= lines as f32 * height;
        let mut mode = *self.session.lock().mode();
        if event.modifiers.shift && mode.intersects(TermMode::MOUSE_MODE) {
            mode.remove(TermMode::MOUSE_MODE | TermMode::ALTERNATE_SCROLL);
        }
        let (column, line, _) = self.viewport_cell(event.position);
        match input::wheel_with_modifiers(
            lines,
            mode,
            mouse_modifiers(event.modifiers),
            column,
            line,
        ) {
            Wheel::Send(bytes) => self.session.send(&bytes),
            Wheel::Scroll(lines) => {
                self.session.lock().scroll_display(Scroll::Delta(lines));
                cx.notify();
            }
        }
    }

    /// Track focus changes: restart the blink and report them when the program asked (1004).
    fn sync_focus(&mut self, window: &Window) {
        let focused = self.focus.is_focused(window);
        if focused == self.focused {
            return;
        }
        self.focused = focused;
        self.blink_epoch = Instant::now();
        if self.mode.contains(TermMode::FOCUS_IN_OUT) {
            self.session.send(input::focus_report(focused));
        }
    }
}

fn terminal_button(button: MouseButton) -> input::MouseButton {
    match button {
        MouseButton::Left => input::MouseButton::Left,
        MouseButton::Middle => input::MouseButton::Middle,
        MouseButton::Right => input::MouseButton::Right,
        MouseButton::Navigate(NavigationDirection::Back) => input::MouseButton::Back,
        MouseButton::Navigate(NavigationDirection::Forward) => input::MouseButton::Forward,
    }
}

fn mouse_modifiers(modifiers: Modifiers) -> MouseModifiers {
    MouseModifiers {
        shift: modifiers.shift,
        alt: modifiers.alt,
        control: modifiers.control,
    }
}

/// Window-wide pointer listeners keep selection drags and button releases working outside the pane.
fn listen_for_drag(view: &WeakEntity<TerminalView>, window: &mut Window) {
    let moved = view.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase == DispatchPhase::Bubble {
            let _ = moved.update(cx, |this, cx| {
                this.drag_to(event.position, event.pressed_button, cx)
            });
        }
    });
    let released = view.clone();
    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
        if phase == DispatchPhase::Capture {
            let _ = released.update(cx, |this, cx| this.mouse_up(event, cx));
        }
    });
}

/// The scrollbar thumb as (top, height) fractions of the pane, shown while scrolled back.
fn scrollbar(display_offset: usize, history: usize, lines: usize) -> Option<(f32, f32)> {
    if display_offset == 0 || history == 0 {
        return None;
    }
    let total = (history + lines) as f32;
    let top = (history - display_offset) as f32 / total;
    Some((top, lines as f32 / total))
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let now = Instant::now();
        self.sync_focus(window);
        if let Some(size) = self.grid_size(self.bounds.get().size) {
            self.session.request_resize(size, now);
        }
        let cursor_on = self.cursor_on(now);
        self.painted_cursor_on = cursor_on;
        let view = View {
            focused: self.focused,
            cursor_on,
        };

        // The only grid lock on the render path: compare and copy the changed rows.
        let term = self.session.lock();
        let rows = &self.rows;
        let mut frame = grid::snapshot(&term, view, |y| rows.get(y).map(|row| &row.content));
        drop(term);

        // Shape outside the lock.
        self.mode = frame.mode;
        self.blinking = frame.cursor_blinking;
        // A mode change during the off phase may now require a steady cursor.
        if self.cursor_on(Instant::now()) != cursor_on {
            cx.notify();
        }
        self.schedule(cx);
        let config = &self.config;
        frame.apply(&mut self.rows, |content| {
            Rc::new(Row::new(content, config, window))
        });

        let rows = self.rows.clone();
        let metrics = self.config.metrics;
        let palette = &self.config.palette;
        let (background, thumb) = (palette.background, palette.foreground);
        let scrollbar = scrollbar(frame.display_offset, frame.history, frame.lines);
        let flash = self.bell.is_some();
        let slot = self.bounds.clone();
        let entity = cx.entity().downgrade();
        #[cfg(target_os = "linux")]
        let (focus, input_view) = (self.focus.clone(), cx.entity());
        let surface = canvas(
            |_, _, _| (),
            move |bounds, _, window, cx| {
                #[cfg(target_os = "linux")]
                window.handle_input(
                    &focus,
                    gpui::ElementInputHandler::new(bounds, input_view.clone()),
                    cx,
                );
                if slot.replace(bounds).size != bounds.size {
                    // The grid size follows the bounds: render again with them.
                    let entity = entity.clone();
                    cx.defer(move |cx| {
                        let _ = entity.update(cx, |_, cx| cx.notify());
                    });
                }
                for (y, row) in rows.iter().enumerate() {
                    let origin = bounds.origin + point(px(0.), px(y as f32 * metrics.height));
                    row.paint(origin, &metrics, window, cx);
                }
                if let Some((top, height)) = scrollbar {
                    let pane = f32::from(bounds.size.height);
                    let thumb_bounds = Bounds::new(
                        bounds.origin
                            + point(bounds.size.width - px(SCROLLBAR + 1.), px(top * pane)),
                        size(px(SCROLLBAR), px((height * pane).max(8.))),
                    );
                    window.paint_quad(fill(thumb_bounds, rgba((thumb << 8) | 0x60)));
                }
                if flash {
                    window.paint_quad(fill(bounds, rgba(0xffffff18)));
                }
                listen_for_drag(&entity, window);
            },
        )
        .size_full();

        div()
            .size_full()
            .overflow_hidden()
            .bg(rgb(background))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.key(&event.keystroke, cx) {
                    // A handled key must not reach the platform's text input fallback.
                    cx.stop_propagation();
                }
            }))
            .on_any_mouse_down(cx.listener(|this, event, window, cx| {
                this.mouse_down(event, window, cx);
            }))
            .on_mouse_move(cx.listener(|this, event, _, _| this.mouse_move(event)))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.wheel(event, window.viewport_size(), cx)
            }))
            .child(surface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_sleeps_and_earliest_deadline_wins() {
        let now = Instant::now();
        let due =
            |poll, resize, bell, blink| next_tick(now, HOUSEKEEPING, poll, resize, bell, blink);
        assert_eq!(due(false, None, None, None), None);
        assert_eq!(due(true, None, None, None), Some(now + HOUSEKEEPING));
        assert_eq!(due(false, None, None, Some(now)), Some(now + BLINK));
        assert_eq!(
            due(false, None, Some(now), Some(now)),
            Some(now + BELL_FLASH)
        );
        assert_eq!(due(true, Some(now), Some(now), Some(now)), Some(now));
    }

    #[test]
    fn scrollbar_thumb_tracks_the_view() {
        assert_eq!(scrollbar(0, 100, 20), None);
        assert_eq!(scrollbar(5, 0, 20), None);
        assert_eq!(scrollbar(100, 100, 20), Some((0., 20. / 120.)));
        assert_eq!(scrollbar(50, 100, 20), Some((50. / 120., 20. / 120.)));
    }
}
