//! Shared multiline message composer widget for Chat views.
//!
//! Styled after the approved meeting-setup-v4 composer: rounded raised card with an accent focus
//! ring, a multiline text area that grows up to a few lines and then scrolls vertically, a bottom
//! tools row with an optional "queued" badge or disabled reason, and a primary send button.
//!
//! Supports international input and IME composition via [`EntityInputHandler`], keyboard and mouse
//! selection, copy/cut/paste, `Shift+Enter` for a new line, and `Enter` to send (emitting
//! [`ComposerEvent::Send`]). Pure editing state lives in [`crate::state::composer`].

use std::{ops::Range, sync::Arc, time::Instant};

use gpui::{
    App, AvailableSpace, Bounds, BoxShadow, ClipboardItem, ContentMask, Context, CursorStyle,
    Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, FontWeight, GlobalElementId, Hsla, InspectorElementId, InteractiveElement,
    IntoElement, KeyDownEvent, LayoutId, LineCap, LineJoin, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement, PathBuilder, PathStyle, Pixels, Point,
    Render, ScrollEvent, SharedString, StatefulInteractiveElement, StrokeOptions, Style, Styled,
    TextAlign, TextInputAction, TextInputConfiguration, TextRun, UTF16Selection, UnderlineStyle,
    Window, WrappedLine, canvas, deferred, div, fill, point, prelude::FluentBuilder, px, relative,
    size,
};

use roomia_i18n::t;

use super::{Fonts, Icon, agent_icon, chat_links, hsla, icon, pill, tip};
use crate::{
    state::composer::{ComposerAction, ComposerState, KeyModifiers},
    state::{icon_style, leader_status::ContextReading},
    theme::{Color, Theme},
    views::motion,
};

/// Events emitted by [`Composer`] to its parent view via `cx.subscribe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerEvent {
    /// The user pressed Enter (without Shift) or clicked Send with non-empty text.
    Send(String),
    /// The draft text changed.
    Changed,
}

/// Context-attachment events emitted by [`Composer`] when attachment is enabled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachEvent {
    /// The user opened the context attachment popover (parent should refresh workspace files).
    Open,
    /// The user selected a room-relative file candidate from the context attachment popover.
    SelectFile(String),
    /// The user chose to pick files via the system file chooser.
    Browse,
}

/// Whether an edit changed the draft text, even when its byte length stayed the same.
fn text_changed(previous: &str, current: &str) -> bool {
    previous != current
}

/// Applies validated room-relative `@path` references at the current selection of `state`.
/// Returns `false` without mutating `state` when disabled or when no valid paths remain.
fn apply_attachment_to_state(state: &mut ComposerState, relative_paths: &[String]) -> bool {
    if state.is_disabled() {
        return false;
    }
    let range = state.selected_range();
    let text = state.text();
    let before = &text[..range.start];
    let after = &text[range.end..];
    let Some(inserted) = chat_links::format_attachment_insertion(before, after, relative_paths)
    else {
        return false;
    };
    state.insert_text(&inserted)
}
/// Width and height of the square send button in the tools row.
const SEND_BUTTON_PX: f32 = 30.0;
/// The smaller send button of a meeting's composer.
const MEETING_SEND_PX: f32 = 29.0;
/// Least height of the text area, as in the mockup.
const MIN_TEXT_AREA_PX: f32 = 27.0;
/// Minimum line height so single-line height matches the mockup (~24–27 px).
const MIN_LINE_HEIGHT_PX: f32 = 24.0;
/// Size of the draft and placeholder text, as in the mockup.
const TEXT_SIZE_PX: f32 = 16.0;
/// Share of the faint colour in the placeholder; the rest is the text colour.
const PLACEHOLDER_FAINT_SHARE: f32 = 0.78;
/// How long the border takes to change colour, as in the mockup.
const BORDER_MS: f32 = 180.0;
/// How long the send arrow takes to leave and come back, as in the mockup.
const SEND_MS: f32 = 390.0;
/// Width of the caret bar in pixels.
const CARET_WIDTH_PX: f32 = 2.0;
/// Width of the subtle vertical scrollbar thumb when content overflows.
const SCROLLBAR_WIDTH_PX: f32 = 3.0;

/// One logical line (split on `\n`) shaped and wrapped for painting and hit-testing.
struct ShapedParagraph {
    /// UTF-8 byte range in `ComposerState::text()` (excluding the trailing `\n`).
    byte_range: Range<usize>,
    /// Top offset in content coordinates.
    y_offset: Pixels,
    /// Height of this wrapped paragraph (`visual_lines * line_height`).
    height: Pixels,
    line: WrappedLine,
}

/// Cached layout from the most recent prepaint/paint pass, used for mouse hit-testing and IME
/// geometry queries.
struct LayoutSnapshot {
    text: String,
    paragraphs: Vec<ShapedParagraph>,
    line_height: Pixels,
    content_height: Pixels,
    viewport_height: Pixels,
    bounds: Bounds<Pixels>,
    scroll_y: f32,
}

impl LayoutSnapshot {
    fn max_scroll(&self) -> f32 {
        (f32::from(self.content_height) - f32::from(self.viewport_height)).max(0.0)
    }

    /// Maps a UTF-8 byte offset in `self.text` to its top-left content coordinates.
    fn position_for_offset(&self, offset: usize) -> Point<Pixels> {
        let Some(para) = self
            .paragraphs
            .iter()
            .find(|p| offset >= p.byte_range.start && offset <= p.byte_range.end)
            .or_else(|| self.paragraphs.last())
        else {
            return point(px(0.), px(0.));
        };
        let local = offset
            .saturating_sub(para.byte_range.start)
            .min(para.line.len());
        let rel = para
            .line
            .position_for_index(local, self.line_height)
            .unwrap_or(point(px(0.), px(0.)));
        point(rel.x, para.y_offset + rel.y)
    }

    /// Maps a window point to the closest UTF-8 byte offset in `self.text`.
    fn index_for_window_point(&self, window_point: Point<Pixels>) -> usize {
        if self.text.is_empty() || self.paragraphs.is_empty() {
            return 0;
        }
        let local_x = (window_point.x - self.bounds.left()).max(px(0.));
        let local_y = window_point.y - self.bounds.top() + px(self.scroll_y);
        if local_y < px(0.) {
            return 0;
        }
        let Some(para) = self
            .paragraphs
            .iter()
            .find(|p| local_y < p.y_offset + p.height)
        else {
            return self.text.len();
        };
        let rel_pos = point(local_x, (local_y - para.y_offset).max(px(0.)));
        let local_idx = match para
            .line
            .closest_index_for_position(rel_pos, self.line_height)
        {
            Ok(idx) | Err(idx) => idx,
        };
        (para.byte_range.start + local_idx).min(para.byte_range.end)
    }

    /// Selection rectangles in window coordinates for `range` (UTF-8 byte offsets).
    fn selection_bounds(&self, range: Range<usize>) -> Vec<Bounds<Pixels>> {
        if range.is_empty() || self.text.is_empty() {
            return Vec::new();
        }
        let mut rects = Vec::new();
        let scroll = px(self.scroll_y);
        let width = self.bounds.size.width;
        let lh = self.line_height;

        for para in &self.paragraphs {
            if range.end < para.byte_range.start || range.start > para.byte_range.end {
                continue;
            }
            let local_start = range.start.saturating_sub(para.byte_range.start);
            let local_end = range
                .end
                .min(para.byte_range.end)
                .saturating_sub(para.byte_range.start);
            let includes_newline = range.end > para.byte_range.end;

            let start_pos = para
                .line
                .position_for_index(local_start.min(para.line.len()), lh)
                .unwrap_or(point(px(0.), px(0.)));
            let end_pos = para
                .line
                .position_for_index(local_end.min(para.line.len()), lh)
                .unwrap_or(start_pos);

            let top_row = (f32::from(start_pos.y) / f32::from(lh)).round() as usize;
            let bottom_row = (f32::from(end_pos.y) / f32::from(lh)).round() as usize;

            for row in top_row..=bottom_row {
                let row_y = para.y_offset + lh * row as f32 - scroll;
                let left_x = if row == top_row { start_pos.x } else { px(0.) };
                let right_x = if row < bottom_row {
                    width
                } else if includes_newline {
                    (end_pos.x + px(6.)).min(width)
                } else {
                    end_pos.x
                };
                if right_x > left_x {
                    rects.push(Bounds::new(
                        point(self.bounds.left() + left_x, self.bounds.top() + row_y),
                        size(right_x - left_x, lh),
                    ));
                }
            }
        }
        rects
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LeaderPopover {
    Model,
    Context,
}

pub struct OpenModelTerminal;

/// Reusable GPUI multiline message composer.
pub struct Composer {
    focus_handle: FocusHandle,
    state: ComposerState,
    theme: Arc<Theme>,
    fonts: Fonts,
    placeholder: SharedString,
    model: Option<String>,
    context: ContextReading,
    /// Why the model named here cannot be changed here.
    model_note: Option<&'static str>,
    leader: Option<(String, String)>,
    popover: Option<LeaderPopover>,
    attach_enabled: bool,
    attach_open: bool,
    attach_files: Vec<String>,
    attach_loading: bool,
    scroll_y: f32,
    keep_cursor_visible: bool,
    is_selecting: bool,
    last_layout: Option<LayoutSnapshot>,
    /// A reply to a chair: it names the sender in place of the model and has no context meter.
    chair: bool,
    /// The person's message to a meeting: it is marked as priority, has no context meter and
    /// keeps the draft until the parent says it was saved.
    meeting: bool,
    /// The border colour change: from, to, and when it started.
    border: Option<(Color, Color, Instant)>,
    /// When the last message was sent, to move the send arrow.
    sent_at: Option<Instant>,
}

impl EventEmitter<OpenModelTerminal> for Composer {}
impl EventEmitter<ComposerEvent> for Composer {}
impl EventEmitter<AttachEvent> for Composer {}

impl Focusable for Composer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Composer {
    pub fn new(theme: Arc<Theme>, fonts: Fonts, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            state: ComposerState::new(),
            theme,
            fonts,
            placeholder: SharedString::from("Message…"),
            model: None,
            context: ContextReading::default(),
            model_note: None,
            leader: None,
            popover: None,
            attach_enabled: false,
            attach_open: false,
            attach_files: Vec::new(),
            attach_loading: false,
            scroll_y: 0.0,
            keep_cursor_visible: false,
            is_selecting: false,
            last_layout: None,
            chair: false,
            meeting: false,
            border: None,
            sent_at: None,
        }
    }

    /// Makes this the composer of a chair chat.
    pub fn set_chair(&mut self, cx: &mut Context<Self>) {
        self.chair = true;
        cx.notify();
    }

    /// Makes this the composer of a meeting.
    pub fn set_meeting(&mut self, cx: &mut Context<Self>) {
        self.meeting = true;
        cx.notify();
    }

    /// Clears a meeting draft once `sent` is saved, unless it was edited since.
    pub fn clear_sent(&mut self, sent: &str, cx: &mut Context<Self>) {
        if self.state.text().trim() == sent {
            self.state.clear();
            self.scroll_y = 0.0;
            cx.emit(ComposerEvent::Changed);
            cx.notify();
        }
    }

    pub fn set_theme(&mut self, theme: Arc<Theme>, fonts: Fonts, cx: &mut Context<Self>) {
        if Arc::ptr_eq(&self.theme, &theme)
            && self.fonts.ui == fonts.ui
            && self.fonts.read == fonts.read
        {
            return;
        }
        self.theme = theme;
        self.fonts = fonts;
        cx.notify();
    }

    pub fn set_status(
        &mut self,
        model: Option<String>,
        context: ContextReading,
        cx: &mut Context<Self>,
    ) {
        if self.model != model || self.context != context {
            self.model = model;
            self.context = context;
            cx.notify();
        }
    }

    pub fn set_leader(&mut self, account: &str, program: &str, cx: &mut Context<Self>) {
        if !self
            .leader
            .as_ref()
            .is_some_and(|(a, p)| a == account && p == program)
        {
            self.leader = Some((account.to_owned(), program.to_owned()));
            cx.notify();
        }
    }

    pub fn open_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.attach_open = false;
        self.popover = Some(LeaderPopover::Context);
        cx.notify();
    }

    pub fn set_model_note(&mut self, note: Option<&'static str>, cx: &mut Context<Self>) {
        if self.model_note != note {
            self.model_note = note;
            cx.notify();
        }
    }

    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let placeholder = placeholder.into();
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
            cx.notify();
        }
    }

    pub fn set_disabled(&mut self, reason: Option<String>, cx: &mut Context<Self>) {
        self.state.set_disabled(reason);
        if self.state.is_disabled() {
            self.is_selecting = false;
            self.attach_open = false;
        }
        cx.notify();
    }

    pub fn set_attach_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.attach_enabled != enabled {
            self.attach_enabled = enabled;
            if !enabled {
                self.attach_open = false;
            }
            cx.notify();
        }
    }

    pub fn set_attach_files(&mut self, files: Vec<String>, loading: bool, cx: &mut Context<Self>) {
        if self.attach_files != files || self.attach_loading != loading {
            self.attach_files = files;
            self.attach_loading = loading;
            cx.notify();
        }
    }

    /// Inserts validated room-relative `@path` references at the current selection without
    /// altering draft text when `relative_paths` has no valid entries or the composer is disabled.
    pub fn insert_context_files(
        &mut self,
        relative_paths: &[String],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !apply_attachment_to_state(&mut self.state, relative_paths) {
            return false;
        }
        self.attach_open = false;
        self.popover = None;
        self.keep_cursor_visible = true;
        window.notify_text_input_changed(&self.focus_handle);
        window.focus(&self.focus_handle, cx);
        cx.emit(ComposerEvent::Changed);
        cx.notify();
        true
    }

    pub fn set_queued_label(&mut self, label: Option<String>, cx: &mut Context<Self>) {
        self.state.set_queued_label(label);
        cx.notify();
    }

    pub fn state(&self) -> &ComposerState {
        &self.state
    }

    pub fn text(&self) -> &str {
        self.state.text()
    }

    pub fn set_text(&mut self, text: impl Into<String>, window: &Window, cx: &mut Context<Self>) {
        self.state.set_text(text);
        self.keep_cursor_visible = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(ComposerEvent::Changed);
        cx.notify();
    }

    fn line_height_px(&self) -> f32 {
        self.theme.chat.line_height.max(MIN_LINE_HEIGHT_PX)
    }

    fn send(&mut self, window: &Window, cx: &mut Context<Self>) {
        let kept = self.meeting.then(|| self.state.clone());
        if let Some(message) = self.state.submit() {
            if let Some(draft) = kept {
                self.state = draft;
            }
            self.sent_at = Some(Instant::now());
            self.popover = None;
            self.attach_open = false;
            self.scroll_y = 0.0;
            self.keep_cursor_visible = true;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(ComposerEvent::Send(message));
            cx.emit(ComposerEvent::Changed);
            cx.notify();
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let stroke = &event.keystroke;
        if self.popover.is_some() || self.attach_open {
            self.popover = None;
            self.attach_open = false;
            cx.notify();
            if stroke.key == "escape" {
                cx.stop_propagation();
                return;
            }
        }
        let mods = KeyModifiers {
            shift: stroke.modifiers.shift,
            control: stroke.modifiers.control,
            alt: stroke.modifiers.alt,
            platform: stroke.modifiers.platform,
        };
        let prev_text = self.state.text().to_owned();
        let kept = self.meeting.then(|| self.state.clone());
        match self.state.handle_key(&stroke.key, mods) {
            ComposerAction::Ignored => {}
            ComposerAction::Changed => {
                self.keep_cursor_visible = true;
                if text_changed(&prev_text, self.state.text()) {
                    window.notify_text_input_changed(&self.focus_handle);
                    cx.emit(ComposerEvent::Changed);
                } else {
                    window.notify_text_selection_changed(&self.focus_handle);
                }
                cx.stop_propagation();
                cx.notify();
            }
            ComposerAction::Send(message) => {
                if let Some(draft) = kept {
                    self.state = draft;
                }
                self.sent_at = Some(Instant::now());
                self.scroll_y = 0.0;
                self.keep_cursor_visible = true;
                window.notify_text_input_changed(&self.focus_handle);
                cx.emit(ComposerEvent::Send(message));
                cx.emit(ComposerEvent::Changed);
                cx.stop_propagation();
                cx.notify();
            }
            ComposerAction::Copy(copied) => {
                cx.write_clipboard(
                    gpui::ClipboardKind::Standard,
                    ClipboardItem::new_string(copied),
                );
                cx.stop_propagation();
            }
            ComposerAction::Cut(cut) => {
                cx.write_clipboard(
                    gpui::ClipboardKind::Standard,
                    ClipboardItem::new_string(cut),
                );
                self.keep_cursor_visible = true;
                window.notify_text_input_changed(&self.focus_handle);
                cx.emit(ComposerEvent::Changed);
                cx.stop_propagation();
                cx.notify();
            }
            ComposerAction::PasteRequested => {
                if let Some(text) = cx
                    .read_clipboard(gpui::ClipboardKind::Standard)
                    .and_then(|item| item.text())
                    && self.state.paste(&text)
                {
                    self.keep_cursor_visible = true;
                    window.notify_text_input_changed(&self.focus_handle);
                    cx.emit(ComposerEvent::Changed);
                    cx.notify();
                }
                cx.stop_propagation();
            }
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if !self.state.is_disabled() {
            window.request_virtual_keyboard();
        }
        self.popover = None;
        self.attach_open = false;
        self.is_selecting = true;
        let offset = self
            .last_layout
            .as_ref()
            .map_or(0, |layout| layout.index_for_window_point(event.position));
        match event.click_count {
            2 => self.state.select_word_at(offset),
            3 => self.state.select_line_at(offset),
            _ if event.modifiers.shift => self.state.select_to(offset),
            _ => self.state.move_to(offset),
        }
        self.keep_cursor_visible = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_selecting {
            return;
        }
        let offset = self
            .last_layout
            .as_ref()
            .map_or(0, |layout| layout.index_for_window_point(event.position));
        self.state.select_to(offset);
        self.keep_cursor_visible = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        let Some(layout) = self.last_layout.as_ref() else {
            return;
        };
        let max_scroll = layout.max_scroll();
        if max_scroll <= 0.0 {
            return;
        }
        let delta_y = f32::from(event.delta.pixel_delta(layout.line_height, viewport).y);
        let next = (self.scroll_y - delta_y).clamp(0.0, max_scroll);
        if (next - self.scroll_y).abs() > f32::EPSILON {
            self.scroll_y = next;
            self.keep_cursor_visible = false;
            cx.stop_propagation();
            cx.notify();
        }
    }
}

impl EntityInputHandler for Composer {
    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        !self.state.is_disabled()
    }

    fn text_input_configuration(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> TextInputConfiguration {
        TextInputConfiguration {
            input_action: TextInputAction::Send,
            ..Default::default()
        }
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let (adjusted, text) = self.state.text_for_range_utf16(range_utf16);
        adjusted_range.replace(adjusted);
        Some(text)
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.state.range_to_utf16(&self.state.selected_range()),
            reversed: self.state.selection_reversed(),
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.state.range_from_utf16(&range_utf16);
        self.state.set_selected_range(range, false);
        self.keep_cursor_visible = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.state.text_length_utf16())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.state.marked_range_utf16()
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.unmark_text() {
            window.notify_text_input_changed(&self.focus_handle);
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.replace_text_in_range_utf16(range_utf16, text) {
            self.keep_cursor_visible = true;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(ComposerEvent::Changed);
            cx.notify();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.replace_and_mark_text_in_range_utf16(
            range_utf16,
            new_text,
            new_selected_range_utf16,
        ) {
            self.keep_cursor_visible = true;
            window.notify_text_input_changed(&self.focus_handle);
            cx.emit(ComposerEvent::Changed);
            cx.notify();
        }
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let layout = self.last_layout.as_ref()?;
        if layout.text != self.state.text() {
            return None;
        }
        let range = self.state.range_from_utf16(&range_utf16);
        let start = layout.position_for_offset(range.start);
        let end = layout.position_for_offset(range.end);
        let scroll = px(layout.scroll_y);
        let left = layout.bounds.left() + start.x;
        let top = layout.bounds.top() + start.y - scroll;
        let right = if start.y == end.y {
            layout.bounds.left() + end.x
        } else {
            layout.bounds.right()
        };
        let bottom = layout.bounds.top() + end.y + layout.line_height - scroll;
        Some(Bounds::from_corners(point(left, top), point(right, bottom)))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        let Some(layout) = self.last_layout.as_ref() else {
            return Vec::new();
        };
        if layout.text != self.state.text() {
            return Vec::new();
        }
        let range = self.state.range_from_utf16(&range_utf16);
        layout.selection_bounds(range)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.last_layout.as_ref()?;
        if layout.text != self.state.text() {
            return None;
        }
        let utf8 = layout.index_for_window_point(point);
        Some(self.state.offset_to_utf16(utf8))
    }
}

/// Builds `TextRun`s for `text`, applying an underline to any active IME `marked_range`.
fn build_text_runs(
    text_len: usize,
    font: gpui::Font,
    color: Hsla,
    marked_range: Option<Range<usize>>,
) -> Vec<TextRun> {
    let base = TextRun {
        len: text_len,
        font,
        color,
        letter_spacing: gpui::Pixels::ZERO,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    if let Some(marked) = marked_range
        && marked.start < marked.end
        && marked.end <= text_len
    {
        vec![
            TextRun {
                len: marked.start,
                ..base.clone()
            },
            TextRun {
                len: marked.end - marked.start,
                underline: Some(UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.0),
                    wavy: false,
                }),
                ..base.clone()
            },
            TextRun {
                len: text_len - marked.end,
                ..base
            },
        ]
        .into_iter()
        .filter(|run| run.len > 0)
        .collect()
    } else if text_len > 0 {
        vec![base]
    } else {
        Vec::new()
    }
}

/// Shapes `text` (or `placeholder` when empty) into paragraphs with cumulative vertical offsets.
#[allow(clippy::too_many_arguments)]
fn shape_paragraphs(
    text: &str,
    placeholder: &SharedString,
    font: gpui::Font,
    font_size: Pixels,
    line_height: Pixels,
    text_color: Hsla,
    placeholder_color: Hsla,
    marked_range: Option<Range<usize>>,
    wrap_width: Option<Pixels>,
    window: &Window,
) -> (Vec<ShapedParagraph>, usize, Pixels) {
    let is_placeholder = text.is_empty();
    let display = if is_placeholder {
        placeholder.clone()
    } else {
        SharedString::from(text.to_owned())
    };
    let color = if is_placeholder {
        placeholder_color
    } else {
        text_color
    };
    let runs = build_text_runs(
        display.len(),
        font,
        color,
        if is_placeholder { None } else { marked_range },
    );

    let shaped = window
        .text_system()
        .shape_text(display, font_size, &runs, wrap_width, None)
        .unwrap_or_default();

    let mut paragraphs = Vec::with_capacity(shaped.len().max(1));
    let mut y_offset = px(0.);
    let mut total_visual_lines = 0usize;

    if is_placeholder {
        if let Some(line) = shaped.into_iter().next() {
            let rows = line.wrap_boundaries().len() + 1;
            let height = line_height * rows as f32;
            paragraphs.push(ShapedParagraph {
                byte_range: 0..0,
                y_offset,
                height,
                line,
            });
            y_offset += height;
            total_visual_lines = rows;
        } else {
            total_visual_lines = 1;
            y_offset = line_height;
        }
    } else {
        let mut byte_start = 0usize;
        for (line, raw_segment) in shaped.into_iter().zip(text.split('\n')) {
            let byte_end = byte_start + raw_segment.len();
            let rows = line.wrap_boundaries().len() + 1;
            let height = line_height * rows as f32;
            paragraphs.push(ShapedParagraph {
                byte_range: byte_start..byte_end,
                y_offset,
                height,
                line,
            });
            y_offset += height;
            total_visual_lines += rows;
            byte_start = byte_end + 1;
        }
    }

    (
        paragraphs,
        total_visual_lines.max(1),
        y_offset.max(line_height),
    )
}

struct ComposerTextElement {
    composer: Entity<Composer>,
}

struct PrepaintState {
    layout: LayoutSnapshot,
    selection_quads: Vec<PaintQuad>,
    cursor_quad: Option<PaintQuad>,
    scrollbar_quad: Option<PaintQuad>,
    scroll_y: f32,
}

impl Element for ComposerTextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();

        let composer = self.composer.clone();
        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, cx| {
                let wrap_width = known_dimensions.width.or(match available_space.width {
                    AvailableSpace::Definite(w) => Some(w),
                    _ => None,
                });
                let view = composer.read(cx);
                let line_height_f32 = view.line_height_px();
                let line_height = px(line_height_f32);
                let font_size = px(TEXT_SIZE_PX);
                let c = &view.theme.colors;
                let (_, visual_lines, _) = shape_paragraphs(
                    view.state.text(),
                    &view.placeholder,
                    view.fonts.read.clone(),
                    font_size,
                    line_height,
                    hsla(c.text),
                    hsla(c.faint.mix(c.text, PLACEHOLDER_FAINT_SHARE)),
                    view.state.marked_range(),
                    wrap_width,
                    window,
                );
                let height = px(view.state.viewport_height(visual_lines, line_height_f32));
                size(wrap_width.unwrap_or(px(0.)), height)
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let view = self.composer.read(cx);
        let c = &view.theme.colors;
        let line_height_f32 = view.line_height_px();
        let line_height = px(line_height_f32);
        let font_size = px(TEXT_SIZE_PX);
        let text_color = if view.state.is_disabled() {
            hsla(c.muted)
        } else {
            hsla(c.text)
        };
        let placeholder_color = hsla(c.faint.mix(c.text, PLACEHOLDER_FAINT_SHARE));
        let text_owned = view.state.text().to_owned();
        let selection = view.state.selected_range();
        let cursor = view.state.cursor();
        let marked = view.state.marked_range();
        let disabled = view.state.is_disabled();
        let keep_cursor_visible = view.keep_cursor_visible;
        let current_scroll = view.scroll_y;
        let selection_fill = hsla(c.accent_2.alpha(0.28));
        let caret_fill = hsla(c.accent_2);
        let scrollbar_fill = hsla(c.faint.alpha(0.45));

        let (paragraphs, _, content_height) = shape_paragraphs(
            &text_owned,
            &view.placeholder,
            view.fonts.read.clone(),
            font_size,
            line_height,
            text_color,
            placeholder_color,
            marked,
            Some(bounds.size.width),
            window,
        );

        let mut snapshot = LayoutSnapshot {
            text: text_owned,
            paragraphs,
            line_height,
            content_height,
            viewport_height: bounds.size.height,
            bounds,
            scroll_y: current_scroll,
        };

        let cursor_pos = snapshot.position_for_offset(cursor);
        let max_scroll = snapshot.max_scroll();
        let scroll_y = if keep_cursor_visible {
            ComposerState::scroll_offset_for_cursor(
                current_scroll,
                f32::from(cursor_pos.y),
                f32::from(cursor_pos.y + line_height),
                f32::from(bounds.size.height),
                f32::from(content_height),
            )
        } else {
            current_scroll.clamp(0.0, max_scroll)
        };
        snapshot.scroll_y = scroll_y;

        let selection_quads = snapshot
            .selection_bounds(selection.clone())
            .into_iter()
            .map(|rect| fill(rect, selection_fill))
            .collect();

        let cursor_quad = if !disabled && selection.is_empty() {
            let caret_x = (bounds.left() + cursor_pos.x).min(bounds.right() - px(CARET_WIDTH_PX));
            let caret_y = bounds.top() + cursor_pos.y - px(scroll_y) + px(2.0);
            let caret_h = (line_height - px(4.0)).max(px(12.0));
            Some(fill(
                Bounds::new(point(caret_x, caret_y), size(px(CARET_WIDTH_PX), caret_h)),
                caret_fill,
            ))
        } else {
            None
        };

        let scrollbar_quad = if max_scroll > 0.0 {
            let vp = f32::from(bounds.size.height);
            let ch = f32::from(content_height);
            let thumb_h = ((vp / ch) * vp).clamp(18.0, vp);
            let track = (vp - thumb_h).max(0.0);
            let thumb_y = if max_scroll > 0.0 {
                (scroll_y / max_scroll) * track
            } else {
                0.0
            };
            Some(
                fill(
                    Bounds::new(
                        point(
                            bounds.right() - px(SCROLLBAR_WIDTH_PX),
                            bounds.top() + px(thumb_y),
                        ),
                        size(px(SCROLLBAR_WIDTH_PX), px(thumb_h)),
                    ),
                    scrollbar_fill,
                )
                .corner_radii(px(SCROLLBAR_WIDTH_PX * 0.5)),
            )
        } else {
            None
        };

        PrepaintState {
            layout: snapshot,
            selection_quads,
            cursor_quad,
            scrollbar_quad,
            scroll_y,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.composer.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.composer.clone()),
            cx,
        );

        let focused = focus_handle.is_focused(window);
        let scroll = px(prepaint.scroll_y);
        let line_height = prepaint.layout.line_height;

        window.with_content_mask(Some(ContentMask::new(bounds)), |window| {
            for quad in prepaint.selection_quads.drain(..) {
                window.paint_quad(quad);
            }

            for para in &prepaint.layout.paragraphs {
                let top = bounds.top() + para.y_offset - scroll;
                let bottom = top + para.height;
                if bottom < bounds.top() || top > bounds.bottom() {
                    continue;
                }
                let _ = para.line.paint(
                    point(bounds.left(), top),
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            if focused && let Some(caret) = prepaint.cursor_quad.take() {
                window.paint_quad(caret);
            }

            if let Some(scrollbar) = prepaint.scrollbar_quad.take() {
                window.paint_quad(scrollbar);
            }
        });

        let snapshot = std::mem::replace(
            &mut prepaint.layout,
            LayoutSnapshot {
                text: String::new(),
                paragraphs: Vec::new(),
                line_height,
                content_height: px(0.),
                viewport_height: px(0.),
                bounds,
                scroll_y: 0.0,
            },
        );
        let scroll_y = prepaint.scroll_y;
        self.composer.update(cx, |composer, _| {
            composer.scroll_y = scroll_y;
            composer.keep_cursor_visible = false;
            composer.last_layout = Some(snapshot);
        });
    }
}

fn context_counts(context: ContextReading) -> String {
    let short_tokens = |tokens: u64| match tokens {
        0..1_000 => tokens.to_string(),
        1_000..999_500 => format!("{}k", tokens.saturating_add(500) / 1_000),
        _ => format!(
            "{}M",
            format!("{:.1}", tokens as f64 / 1_000_000.0).trim_end_matches(".0")
        ),
    };
    let count = |value: Option<u64>| {
        value
            .map(short_tokens)
            .unwrap_or_else(|| t("composer.unknown", "Unknown").to_owned())
    };
    let percent = context
        .usage
        .map(|usage| usage.percent)
        .or_else(|| match (context.used, context.window) {
            (Some(used), Some(window)) if window > 0 => {
                Some((used as f64 * 100.0 / window as f64).round_ties_even() as i64)
            }
            _ => None,
        })
        .map(|percent| format!("{percent}%"))
        .unwrap_or_else(|| t("composer.unknown", "Unknown").to_owned());
    t(
        "composer.context_usage",
        "{percent} used · {used} of {window} tokens",
    )
    .replace("{percent}", &percent)
    .replace("{used}", &count(context.used))
    .replace("{window}", &count(context.window))
}

impl Composer {
    fn context_popover(&self, model: &str) -> impl IntoElement {
        let c = &self.theme.colors;
        let s = &self.theme.sizes;
        div()
            .absolute()
            .right_0()
            .bottom(relative(1.))
            .max_w_full()
            .occlude()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .p(px(s.pad))
            .rounded(px(self.theme.radii.button))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .text_size(px(s.text_small))
            .text_color(hsla(c.text))
            .child(t("composer.context", "Context window"))
            .child(div().text_color(hsla(c.muted)).child(model.to_owned()))
            .child(context_counts(self.context))
    }

    fn model_popover(&self, model: &str, cx: &Context<Self>) -> impl IntoElement {
        let c = &self.theme.colors;
        let hover = c.hover;
        super::menu_surface(&self.theme)
            .id("leader-model-menu")
            .absolute()
            .left_0()
            .bottom(relative(1.))
            .max_w_full()
            .occlude()
            .child(
                div()
                    .px(px(10.))
                    .py(px(6.))
                    .text_color(hsla(c.muted))
                    .child(model.to_owned()),
            )
            .when_some(self.model_note, |el, note| {
                el.child(
                    div()
                        .id("leader-model-terminal")
                        .px(px(10.))
                        .py(px(6.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(hsla(hover)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.popover = None;
                            cx.emit(OpenModelTerminal);
                            cx.notify();
                        }))
                        .child(note),
                )
            })
    }

    fn attach_popover(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let quiet = c.quiet;
        let text_color = c.text;
        let entity_id = cx.entity_id();

        let body: gpui::AnyElement = if self.attach_loading && self.attach_files.is_empty() {
            div()
                .px(px(s.pad_small))
                .py(px(s.small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(t("composer.attach_loading", "Loading workspace files…"))
                .into_any_element()
        } else if self.attach_files.is_empty() {
            div()
                .px(px(s.pad_small))
                .py(px(s.small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(t("composer.attach_empty", "No workspace files found"))
                .into_any_element()
        } else {
            div()
                .id(SharedString::from(format!(
                    "composer-attach-list-{entity_id:?}"
                )))
                .max_h(px(220.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(self.attach_files.iter().enumerate().map(|(ix, path)| {
                    let path_for_click = path.clone();
                    div()
                        .id(SharedString::from(format!(
                            "composer-attach-item-{entity_id:?}-{ix}"
                        )))
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .px(px(s.pad_small))
                        .py(px(s.tiny + 2.))
                        .rounded(px(theme.radii.button))
                        .cursor_pointer()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .hover(move |style| style.bg(hsla(quiet)).text_color(hsla(text_color)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.attach_open = false;
                            window.focus(&this.focus_handle, cx);
                            cx.emit(AttachEvent::SelectFile(path_for_click.clone()));
                            cx.notify();
                        }))
                        .child(icon(Icon::File, 13.0, c.muted))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font(self.fonts.mono.clone())
                                .child(path.clone()),
                        )
                }))
                .into_any_element()
        };

        div()
            .id(SharedString::from(format!(
                "composer-attach-menu-{entity_id:?}"
            )))
            .absolute()
            .left_0()
            .bottom(relative(1.))
            .mb(px(s.tiny))
            .min_w(px(220.))
            .max_w(px(420.))
            .occlude()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .p(px(s.small))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.strong))
            .bg(hsla(c.raised))
            .when(motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(12.), hsla(c.shadow.alpha(0.34)))
                        .blur_radius(px(36.)),
                ])
            })
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if this.attach_open {
                    this.attach_open = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(t("composer.attach_title", "Add context")),
            )
            .child(body)
            .child(div().h(px(1.)).bg(hsla(c.line)).my(px(2.)))
            .child(
                div()
                    .id(SharedString::from(format!(
                        "composer-attach-browse-{entity_id:?}"
                    )))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .px(px(s.pad_small))
                    .py(px(s.tiny + 2.))
                    .rounded(px(theme.radii.button))
                    .cursor_pointer()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .hover(move |style| style.bg(hsla(quiet)).text_color(hsla(text_color)))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.attach_open = false;
                        window.focus(&this.focus_handle, cx);
                        cx.emit(AttachEvent::Browse);
                        cx.notify();
                    }))
                    .child(icon(Icon::Folder, 13.0, c.muted))
                    .child(t("composer.attach_browse", "Choose file…")),
            )
    }
}

/// The context meter: a ring with an accent arc for the used share, clockwise from the top.
fn context_ring(percent: i64, track: Color, accent: Color) -> impl IntoElement {
    let share = percent.clamp(0, 100) as f32 / 100.0;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            const WIDTH: f32 = 2.0;
            let radius = (f32::from(bounds.size.width) - WIDTH) * 0.5;
            let center = bounds.center();
            let at = |turn: f32| {
                let angle = (turn - 0.25) * std::f32::consts::TAU;
                center + point(px(radius * angle.cos()), px(radius * angle.sin()))
            };
            let radii = point(px(radius), px(radius));
            for (end, color) in [(1.0, track), (share, accent)] {
                if end <= 0.0 {
                    continue;
                }
                let mut p = PathBuilder::stroke(px(WIDTH));
                p.move_to(at(0.0));
                // Two arcs: one cannot draw a whole circle.
                p.arc_to(radii, px(0.), false, true, at(end * 0.5));
                p.arc_to(radii, px(0.), false, true, at(end));
                if let Ok(path) = p.build() {
                    window.paint_path(path, hsla(color));
                }
            }
        },
    )
    .size(px(14.))
    .flex_none()
}

/// Draws the send-arrow icon inside the primary send button.
fn send_icon(size_px: f32, color: Color) -> impl IntoElement {
    let color = hsla(color);
    canvas(
        move |_, _, _| (),
        move |bounds, _, window, _| {
            let pad = (f32::from(bounds.size.width) - size_px).max(0.) * 0.5;
            let origin = bounds.origin + point(px(pad), px(pad));
            let o = |x: f32, y: f32| origin + point(px(x * size_px / 14.), px(y * size_px / 14.));
            let width = 1.5 * size_px / 14.;
            let mut p =
                PathBuilder::stroke(px(width)).with_style(PathStyle::Stroke(StrokeOptions {
                    line_width: width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    miter_limit: 4.,
                }));
            // Upward send arrow (matches modern chat composer send icon).
            p.move_to(o(7., 11.5));
            p.line_to(o(7., 2.5));
            p.move_to(o(3.2, 6.3));
            p.line_to(o(7., 2.5));
            p.line_to(o(10.8, 6.3));
            if let Ok(path) = p.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(size_px))
    .flex_none()
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let focused = self.focus_handle.is_focused(window);
        let disabled = self.state.is_disabled();
        let can_send = self.state.can_send();
        let border_color = if disabled {
            c.line_soft
        } else if focused {
            c.accent_2
        } else {
            c.strong
        };
        let background = if disabled { c.sidebar } else { c.raised };
        let (from, to, at) = self
            .border
            .get_or_insert_with(|| (border_color, border_color, Instant::now()));
        let step = |at: Instant| {
            if motion::moving() {
                motion::eased(at, 0.0, BORDER_MS, motion::EASE)
            } else {
                1.0
            }
        };
        if *to != border_color {
            *from = motion::mix(*from, *to, step(*at));
            *to = border_color;
            *at = Instant::now();
        }
        let progress = step(*at);
        let shown_border = motion::mix(*from, *to, progress);
        let border_moving = progress < 1.0;

        // The send arrow leaves upwards and comes back from below.
        let sending = self
            .sent_at
            .filter(|at| motion::moving() && motion::since(*at) < SEND_MS)
            .map(|at| motion::eased(at, 0.0, SEND_MS, motion::EASE_OUT));
        let (arrow_dy, arrow_alpha) = sending.map_or((0.0, 1.0), |t| {
            (
                motion::keyframes(
                    &[(0.0, 0.0), (1. / 3., -17.0), (2. / 3., 7.0), (1.0, 0.0)],
                    t,
                ),
                motion::keyframes(&[(0.0, 1.0), (1. / 3., 0.0), (2. / 3., 0.0), (1.0, 1.0)], t),
            )
        });
        let arrow_color = if can_send { c.button_text } else { c.faint };

        let disabled_reason = self.state.disabled_reason().map(str::to_owned);
        let queued_label = self.state.queued_label().map(str::to_owned);

        let send_size = if self.meeting {
            MEETING_SEND_PX
        } else {
            SEND_BUTTON_PX
        };
        let send_button = div()
            .id(SharedString::from(format!(
                "composer-send-{:?}",
                cx.entity_id()
            )))
            .flex_none()
            .size(px(send_size))
            .rounded(px(theme.radii.button))
            .flex()
            .items_center()
            .justify_center()
            .when(can_send, |el| {
                el.bg(hsla(c.accent))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.accent.brightness(1.12))))
                    .on_click(cx.listener(|this, _, window, cx| this.send(window, cx)))
            })
            .when(!can_send, |el| el.bg(hsla(c.hover)))
            .tooltip(tip(
                "Send message · Enter".into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(div().relative().top(px(arrow_dy)).child(send_icon(
                14.0,
                arrow_color.alpha(arrow_color.a * arrow_alpha),
            )))
            .children(sending.map(|_| motion::frames()));

        let attach_button = self.attach_enabled.then(|| {
            let enabled = !disabled;
            let open = self.attach_open;
            let quiet = c.quiet;
            div()
                .id(SharedString::from(format!(
                    "composer-attach-{:?}",
                    cx.entity_id()
                )))
                .flex_none()
                .size(px(SEND_BUTTON_PX))
                .rounded(px(theme.radii.button))
                .flex()
                .items_center()
                .justify_center()
                .when(open && enabled, |el| el.bg(hsla(c.hover)))
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .hover(move |style| style.bg(hsla(quiet)))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, window, cx| {
                                window.focus(&this.focus_handle, cx);
                                this.popover = None;
                                this.attach_open = !open;
                                if this.attach_open {
                                    cx.emit(AttachEvent::Open);
                                }
                                cx.stop_propagation();
                                cx.notify();
                            }),
                        )
                })
                .when(!enabled, |el| el.opacity(theme.opacity.disabled))
                .tooltip(tip(
                    t("composer.attach_tooltip", "Add context").into(),
                    self.theme.clone(),
                    self.fonts.ui.clone(),
                ))
                .child(icon(
                    Icon::Plus,
                    14.0,
                    if enabled {
                        if open { c.text } else { c.muted }
                    } else {
                        c.faint
                    },
                ))
        });

        let attach_menu = (self.attach_open && self.attach_enabled && !disabled)
            .then(|| deferred(self.attach_popover(cx)).with_priority(1));
        let model = self
            .model
            .as_deref()
            .unwrap_or_else(|| t("composer.model_unknown", "Unknown model"));
        let percent = self.context.usage.map(|usage| usage.percent);
        let toggle = |kind| {
            cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.attach_open = false;
                this.popover = (this.popover != Some(kind)).then_some(kind);
                cx.notify();
            })
        };
        let tools_row = div()
            .relative()
            .w_full()
            .when(!self.chair && !self.meeting, |el| el.mt(px(6.)))
            .flex()
            .items_center()
            .gap(px(3.))
            .children(attach_menu)
            .when_some(self.popover, |el, popover| match popover {
                LeaderPopover::Context => {
                    el.child(deferred(self.context_popover(model)).with_priority(1))
                }
                LeaderPopover::Model => {
                    el.child(deferred(self.model_popover(model, cx)).with_priority(1))
                }
            })
            .children(attach_button)
            .when(self.chair, |el| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(icon(Icon::Person, 13.0, c.muted))
                        .child(t("composer.sending_as", "Sending as"))
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .child(t("composer.sender_you", "You")),
                        ),
                )
            })
            .when(self.meeting, |el| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(icon(Icon::Person, 13.0, c.muted))
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .child(t("composer.sender_you", "You")),
                        )
                        .child("·")
                        .child(t("meeting.chat_priority", "Priority")),
                )
            })
            .children((!self.chair && !self.meeting).then(|| {
                div()
                    .id("composer-model")
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .rounded(px(theme.radii.button))
                    .px(px(7.))
                    .py(px(5.))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click(toggle(LeaderPopover::Model))
                    .when_some(self.leader.as_ref(), |el, (account, program)| {
                        el.child(agent_icon(
                            icon_style::icon(theme, account, program),
                            15.,
                            c.text,
                        ))
                    })
                    .child(div().min_w_0().truncate().child(model.to_owned()))
                    .child(icon(Icon::Down, 12., c.muted))
            }))
            .when_some(disabled_reason, |el, reason| {
                el.child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.muted))
                        .child(icon(Icon::Lock, 12.0, c.muted))
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(SharedString::from(reason)),
                        ),
                )
            })
            .when(!disabled, |el| {
                el.when_some(queued_label, |el, label| {
                    el.child(pill(theme, label, c.warn, c.warn.alpha(theme.opacity.pill)))
                })
            })
            .child(div().flex_1())
            .children((!self.chair && !self.meeting).then(|| {
                div()
                    .id("composer-context")
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .cursor_pointer()
                    .hover(|style| style.text_color(hsla(c.text)))
                    .on_click(toggle(LeaderPopover::Context))
                    .when_some(percent, |el, percent| {
                        el.child(context_ring(percent, c.line, c.accent_2))
                            .child(format!("{percent}%"))
                    })
                    .when(percent.is_none(), |el| {
                        el.child(t("composer.context_unknown", "Context unknown"))
                    })
            }))
            .child(div().flex_none().ml(px(7.)).child(send_button));

        div()
            .w_full()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.composer))
            .bg(hsla(background))
            .border_1()
            .border_color(hsla(shown_border))
            .children(border_moving.then(motion::frames))
            .px(px(s.pad))
            .map(|el| {
                if self.chair || self.meeting {
                    el.pt(px(8.)).pb(px(6.))
                } else {
                    el.pt(px(s.pad)).pb(px(s.pad_small))
                }
            })
            .font(self.fonts.ui.clone())
            .when(motion::shadow(), |el| {
                el.shadow(vec![
                    BoxShadow::new(px(0.), px(4.), hsla(c.shadow.alpha(0.08))).blur_radius(px(14.)),
                ])
            })
            .when(self.popover.is_some(), |el| {
                el.on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.popover = None;
                    cx.notify();
                }))
            })
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .w_full()
                    .min_h(px(MIN_TEXT_AREA_PX))
                    .px(px(3.))
                    .cursor(if disabled {
                        CursorStyle::OperationNotAllowed
                    } else {
                        CursorStyle::IBeam
                    })
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(Self::on_scroll))
                    .child(ComposerTextElement {
                        composer: cx.entity(),
                    }),
            )
            .child(tools_row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_enter_over_one_selected_character_changes_the_text() {
        let mut state = ComposerState::with_text("a");
        state.set_selected_range(0..1, false);
        let previous = state.text().to_owned();
        let action = state.handle_key(
            "enter",
            KeyModifiers {
                shift: true,
                control: false,
                alt: false,
                platform: false,
            },
        );
        assert!(matches!(action, ComposerAction::Changed));
        assert_eq!(state.text(), "\n");
        assert!(text_changed(&previous, state.text()));
    }

    #[test]
    fn context_counts_distinguish_zero_from_missing_data() {
        let mut context = ContextReading::default();
        assert_eq!(
            context_counts(context),
            "Unknown used · Unknown of Unknown tokens"
        );
        context.window = Some(200000);
        assert_eq!(
            context_counts(context),
            "Unknown used · Unknown of 200k tokens"
        );
        context.used = Some(0);
        assert_eq!(context_counts(context), "0% used · 0 of 200k tokens");
    }

    #[test]
    fn context_counts_show_usage_percent_and_short_tokens() {
        let context = ContextReading {
            used: Some(76000),
            window: Some(200000),
            ..Default::default()
        };
        assert_eq!(context_counts(context), "38% used · 76k of 200k tokens");
    }

    #[test]
    fn context_attachment_inserts_validated_refs_and_preserves_draft_on_refusal_or_cancel() {
        let mut state = ComposerState::with_text("Check this");
        state.move_to(5);

        // Cancelled or refused attachments keep draft text and cursor intact.
        assert!(!apply_attachment_to_state(&mut state, &[]));
        assert!(!apply_attachment_to_state(
            &mut state,
            &["../secret.rs".into(), "/etc/passwd".into()]
        ));
        assert_eq!(state.text(), "Check this");
        assert_eq!(state.cursor(), 5);

        // Valid room-relative reference inserts cleanly at the cursor.
        assert!(apply_attachment_to_state(
            &mut state,
            &["src/main.rs".into()]
        ));
        assert_eq!(state.text(), "Check @src/main.rs this");

        // Disabled composer refuses attachment and preserves draft.
        state.set_disabled(Some("stopped".into()));
        assert!(!apply_attachment_to_state(
            &mut state,
            &["README.md".into()]
        ));
        assert_eq!(state.text(), "Check @src/main.rs this");
    }
}
