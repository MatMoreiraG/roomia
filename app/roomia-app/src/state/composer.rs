//! Pure editing state for the shared multiline Chat composer.
//!
//! Holds UTF-8 text, selection, IME composition (`marked_range`), cursor movement, clipboard
//! operations, growing viewport height math, disabled state with a reason, and an optional
//! "queued" label. Contains no GPUI types so every editing rule can be unit-tested directly.

// Parts of this module are not wired into the views yet.
#![allow(dead_code)]

use std::{borrow::Cow, ops::Range};

#[allow(unused_imports)] // for the composer, not wired into the chat yet
pub use super::line_input::typed;

/// Default maximum number of visual lines the composer grows to before scrolling.
pub const DEFAULT_MAX_VISIBLE_LINES: usize = 5;

/// Modifier keys relevant to composer shortcuts, independent of GPUI.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub shift: bool,
    pub control: bool,
    pub alt: bool,
    pub platform: bool,
}

impl KeyModifiers {
    /// Primary shortcut modifier (`Ctrl` on Linux/Windows, `Cmd` on macOS).
    pub const fn primary(self) -> bool {
        self.control || self.platform
    }

    /// Word-movement modifier (`Ctrl` on Linux/Windows, `Alt`/`Option` on macOS).
    pub const fn word(self) -> bool {
        self.control || self.alt
    }

    /// No modifier keys held.
    pub const fn is_empty(self) -> bool {
        !self.shift && !self.control && !self.alt && !self.platform
    }
}

/// Outcome of handling one key-down event in [`ComposerState::handle_key`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    /// Key was not consumed (for example, a printable key left for IME / `EntityInputHandler`).
    Ignored,
    /// Text, cursor, or selection changed.
    Changed,
    /// User pressed Enter to send; carries the trimmed message and the composer has been cleared.
    Send(String),
    /// User requested Copy; carries the selected text.
    Copy(String),
    /// User requested Cut; carries the removed text.
    Cut(String),
    /// User requested Paste; the view should read the clipboard and call [`ComposerState::paste`].
    PasteRequested,
}

/// Pure multiline message composer state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComposerState {
    text: String,
    /// Active selection in UTF-8 byte offsets (`start <= end <= text.len()`, on char boundaries).
    selection: Range<usize>,
    /// True when the active cursor is at `selection.start` and the anchor is at `selection.end`.
    selection_reversed: bool,
    /// Active IME preedit / composition range in UTF-8 byte offsets.
    marked_range: Option<Range<usize>>,
    /// Remembered character column for consecutive Up/Down cursor moves.
    preferred_column: Option<usize>,
    /// When `Some`, editing and sending are disabled and this reason is displayed.
    disabled_reason: Option<String>,
    /// Optional label shown when sent messages will be queued (e.g. "Queued").
    queued_label: Option<String>,
    /// Maximum number of visual lines before vertical scrolling begins (always `>= 1`).
    max_visible_lines: usize,
}

impl Default for ComposerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ComposerState {
    pub fn new() -> Self {
        Self {
            text: String::new(),
            selection: 0..0,
            selection_reversed: false,
            marked_range: None,
            preferred_column: None,
            disabled_reason: None,
            queued_label: None,
            max_visible_lines: DEFAULT_MAX_VISIBLE_LINES,
        }
    }

    pub fn with_text(text: impl Into<String>) -> Self {
        let mut state = Self::new();
        state.set_text(text);
        state
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// True when the composer is enabled, has non-whitespace text, and is not mid-IME composition.
    pub fn can_send(&self) -> bool {
        !self.is_disabled() && self.marked_range.is_none() && !self.text.trim().is_empty()
    }

    pub fn set_text(&mut self, text: impl Into<String>) {
        let normalized = normalize_newlines(&text.into()).into_owned();
        let end = normalized.len();
        self.text = normalized;
        self.selection = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.selection = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
    }

    pub fn disabled_reason(&self) -> Option<&str> {
        self.disabled_reason.as_deref()
    }

    pub fn is_disabled(&self) -> bool {
        self.disabled_reason.is_some()
    }

    pub fn set_disabled(&mut self, reason: Option<String>) {
        self.disabled_reason = reason;
        if self.disabled_reason.is_some() {
            self.marked_range = None;
        }
    }

    pub fn queued_label(&self) -> Option<&str> {
        self.queued_label.as_deref()
    }

    pub fn set_queued_label(&mut self, label: Option<String>) {
        self.queued_label = label;
    }

    pub fn max_visible_lines(&self) -> usize {
        self.max_visible_lines
    }

    pub fn set_max_visible_lines(&mut self, lines: usize) {
        self.max_visible_lines = lines.max(1);
    }

    // ---- selection and cursor ----

    pub fn selected_range(&self) -> Range<usize> {
        self.selection.clone()
    }

    pub fn selection_reversed(&self) -> bool {
        self.selection_reversed
    }

    pub fn has_selection(&self) -> bool {
        !self.selection.is_empty()
    }

    pub fn selected_text(&self) -> &str {
        &self.text[self.selection.clone()]
    }

    /// Active caret position in UTF-8 byte offsets.
    pub fn cursor(&self) -> usize {
        if self.selection_reversed {
            self.selection.start
        } else {
            self.selection.end
        }
    }

    /// Fixed end of the selection in UTF-8 byte offsets.
    fn anchor(&self) -> usize {
        if self.selection_reversed {
            self.selection.end
        } else {
            self.selection.start
        }
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        self.selection = offset..offset;
        self.selection_reversed = false;
        self.preferred_column = None;
    }

    pub fn select_to(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        let anchor = self.anchor();
        if offset < anchor {
            self.selection = offset..anchor;
            self.selection_reversed = true;
        } else {
            self.selection = anchor..offset;
            self.selection_reversed = false;
        }
        self.preferred_column = None;
    }

    pub fn select_all(&mut self) {
        self.selection = 0..self.text.len();
        self.selection_reversed = false;
        self.preferred_column = None;
    }

    pub fn set_selected_range(&mut self, range: Range<usize>, reversed: bool) {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end);
        self.selection = if start <= end { start..end } else { end..start };
        self.selection_reversed = reversed && !self.selection.is_empty();
        self.preferred_column = None;
    }

    pub fn select_word_at(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        let start = self.word_start_at(offset);
        let end = self.word_end_at(offset);
        self.selection = start..end;
        self.selection_reversed = false;
        self.preferred_column = None;
    }

    pub fn select_line_at(&mut self, offset: usize) {
        let offset = self.clamp_boundary(offset);
        let start = self.line_start(offset);
        let end = self.line_end(offset);
        self.selection = start..end;
        self.selection_reversed = false;
        self.preferred_column = None;
    }

    // ---- UTF-16 & IME helpers ----

    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked_range.clone()
    }

    pub fn marked_range_utf16(&self) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    pub fn text_length_utf16(&self) -> usize {
        self.text.encode_utf16().count()
    }

    pub fn offset_to_utf16(&self, utf8_offset: usize) -> usize {
        let target = self.clamp_boundary(utf8_offset);
        self.text[..target].encode_utf16().count()
    }

    pub fn offset_from_utf16(&self, utf16_offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.text.chars() {
            if utf16_count >= utf16_offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    pub fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    pub fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        let start = self.offset_from_utf16(range_utf16.start);
        let end = self.offset_from_utf16(range_utf16.end);
        if start <= end { start..end } else { end..start }
    }

    /// Returns `(adjusted_utf16_range, substring)` for `EntityInputHandler::text_for_range`.
    pub fn text_for_range_utf16(&self, range_utf16: Range<usize>) -> (Range<usize>, String) {
        let range = self.range_from_utf16(&range_utf16);
        let adjusted = self.range_to_utf16(&range);
        (adjusted, self.text[range].to_owned())
    }

    pub fn unmark_text(&mut self) -> bool {
        self.marked_range.take().is_some()
    }

    /// Replaces `range_utf16` (or active `marked_range`, or `selection`) with `new_text` and
    /// clears any IME composition mark.
    pub fn replace_text_in_range_utf16(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
    ) -> bool {
        if self.is_disabled() {
            return false;
        }
        let target = self.resolve_replace_range(range_utf16);
        let normalized = normalize_newlines(new_text);
        self.text.replace_range(target.clone(), &normalized);
        let cursor = target.start + normalized.len();
        self.selection = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
        true
    }

    /// Replaces `range_utf16` (or active `marked_range`, or `selection`) with `new_text`, marks
    /// the inserted span as IME preedit when non-empty, and places the selection at
    /// `new_selected_range_utf16` (relative to the start of the inserted text, in UTF-16 units).
    pub fn replace_and_mark_text_in_range_utf16(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
    ) -> bool {
        if self.is_disabled() {
            return false;
        }
        let target = self.resolve_replace_range(range_utf16);
        let normalized = normalize_newlines(new_text);
        self.text.replace_range(target.clone(), &normalized);
        let inserted_end = target.start + normalized.len();
        if normalized.is_empty() {
            self.marked_range = None;
        } else {
            self.marked_range = Some(target.start..inserted_end);
        }
        let insertion_start_utf16 = self.offset_to_utf16(target.start);
        let inserted_len_utf16 = normalized.encode_utf16().count();
        self.selection = new_selected_range_utf16
            .map(|sel| {
                let start = insertion_start_utf16 + sel.start.min(inserted_len_utf16);
                let end = insertion_start_utf16 + sel.end.min(inserted_len_utf16);
                self.range_from_utf16(&(start..end))
            })
            .unwrap_or(inserted_end..inserted_end);
        self.selection_reversed = false;
        self.preferred_column = None;
        true
    }

    fn resolve_replace_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        range_utf16
            .as_ref()
            .map(|range| self.range_from_utf16(range))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selection.clone())
    }

    // ---- editing ----

    pub fn insert_text(&mut self, text: &str) -> bool {
        self.replace_text_in_range_utf16(None, text)
    }

    pub fn insert_newline(&mut self) -> bool {
        self.insert_text("\n")
    }

    pub fn backspace(&mut self) -> bool {
        if self.is_disabled() {
            return false;
        }
        if !self.selection.is_empty() {
            return self.replace_text_in_range_utf16(None, "");
        }
        let cursor = self.cursor();
        let prev = self.prev_char_boundary(cursor);
        if prev == cursor {
            return false;
        }
        self.text.replace_range(prev..cursor, "");
        self.selection = prev..prev;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.is_disabled() {
            return false;
        }
        if !self.selection.is_empty() {
            return self.replace_text_in_range_utf16(None, "");
        }
        let cursor = self.cursor();
        let next = self.next_char_boundary(cursor);
        if next == cursor {
            return false;
        }
        self.text.replace_range(cursor..next, "");
        self.selection = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
        true
    }

    pub fn delete_word_backward(&mut self) -> bool {
        if self.is_disabled() {
            return false;
        }
        if !self.selection.is_empty() {
            return self.replace_text_in_range_utf16(None, "");
        }
        let cursor = self.cursor();
        let prev = self.prev_word_boundary(cursor);
        if prev == cursor {
            return false;
        }
        self.text.replace_range(prev..cursor, "");
        self.selection = prev..prev;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
        true
    }

    pub fn delete_word_forward(&mut self) -> bool {
        if self.is_disabled() {
            return false;
        }
        if !self.selection.is_empty() {
            return self.replace_text_in_range_utf16(None, "");
        }
        let cursor = self.cursor();
        let next = self.next_word_boundary(cursor);
        if next == cursor {
            return false;
        }
        self.text.replace_range(cursor..next, "");
        self.selection = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_column = None;
        true
    }

    // ---- cursor movement ----

    pub fn move_left(&mut self, extend_selection: bool) {
        if extend_selection {
            let next = self.prev_char_boundary(self.cursor());
            self.select_to(next);
        } else if !self.selection.is_empty() {
            self.move_to(self.selection.start);
        } else {
            let next = self.prev_char_boundary(self.cursor());
            self.move_to(next);
        }
    }

    pub fn move_right(&mut self, extend_selection: bool) {
        if extend_selection {
            let next = self.next_char_boundary(self.cursor());
            self.select_to(next);
        } else if !self.selection.is_empty() {
            self.move_to(self.selection.end);
        } else {
            let next = self.next_char_boundary(self.cursor());
            self.move_to(next);
        }
    }

    pub fn move_word_left(&mut self, extend_selection: bool) {
        let next = self.prev_word_boundary(self.cursor());
        if extend_selection {
            self.select_to(next);
        } else {
            self.move_to(next);
        }
    }

    pub fn move_word_right(&mut self, extend_selection: bool) {
        let next = self.next_word_boundary(self.cursor());
        if extend_selection {
            self.select_to(next);
        } else {
            self.move_to(next);
        }
    }

    pub fn move_up(&mut self, extend_selection: bool) {
        let cursor = self.cursor();
        let line_start = self.line_start(cursor);
        let col = self
            .preferred_column
            .unwrap_or_else(|| self.text[line_start..cursor].chars().count());
        let target = if line_start == 0 {
            0
        } else {
            let prev_end = line_start - 1;
            let prev_start = self.line_start(prev_end);
            self.offset_at_char_column(prev_start, prev_end, col)
        };
        if extend_selection {
            self.select_to(target);
        } else {
            self.move_to(target);
        }
        self.preferred_column = Some(col);
    }

    pub fn move_down(&mut self, extend_selection: bool) {
        let cursor = self.cursor();
        let line_start = self.line_start(cursor);
        let line_end = self.line_end(cursor);
        let col = self
            .preferred_column
            .unwrap_or_else(|| self.text[line_start..cursor].chars().count());
        let target = if line_end >= self.text.len() {
            self.text.len()
        } else {
            let next_start = line_end + 1;
            let next_end = self.line_end(next_start);
            self.offset_at_char_column(next_start, next_end, col)
        };
        if extend_selection {
            self.select_to(target);
        } else {
            self.move_to(target);
        }
        self.preferred_column = Some(col);
    }

    pub fn move_line_start(&mut self, extend_selection: bool) {
        let target = self.line_start(self.cursor());
        if extend_selection {
            self.select_to(target);
        } else {
            self.move_to(target);
        }
    }

    pub fn move_line_end(&mut self, extend_selection: bool) {
        let target = self.line_end(self.cursor());
        if extend_selection {
            self.select_to(target);
        } else {
            self.move_to(target);
        }
    }

    pub fn move_doc_start(&mut self, extend_selection: bool) {
        if extend_selection {
            self.select_to(0);
        } else {
            self.move_to(0);
        }
    }

    pub fn move_doc_end(&mut self, extend_selection: bool) {
        let end = self.text.len();
        if extend_selection {
            self.select_to(end);
        } else {
            self.move_to(end);
        }
    }

    // ---- clipboard & submit ----

    pub fn copy_selection(&self) -> Option<String> {
        (!self.selection.is_empty()).then(|| self.selected_text().to_owned())
    }

    pub fn cut_selection(&mut self) -> Option<String> {
        if self.is_disabled() || self.selection.is_empty() {
            return None;
        }
        let copied = self.selected_text().to_owned();
        self.replace_text_in_range_utf16(None, "");
        Some(copied)
    }

    /// Pastes clipboard text at the cursor, preserving line breaks.
    pub fn paste(&mut self, text: &str) -> bool {
        self.insert_text(text)
    }

    /// Submits the message if [`Self::can_send`] is true, clearing the composer.
    pub fn submit(&mut self) -> Option<String> {
        if !self.can_send() {
            return None;
        }
        let message = self.text.trim().to_owned();
        self.clear();
        Some(message)
    }

    /// Handles a key-down event (navigation, deletion, clipboard shortcuts, Enter, Shift+Enter).
    /// Printable characters return [`ComposerAction::Ignored`] so GPUI's `EntityInputHandler` /
    /// IME processes them without double-insertion.
    pub fn handle_key(&mut self, key: &str, mods: KeyModifiers) -> ComposerAction {
        let key_lower = key.to_ascii_lowercase();

        // Clipboard & select-all shortcuts (Copy and SelectAll remain available when disabled).
        if mods.primary() && !mods.alt {
            match key_lower.as_str() {
                "a" if !mods.shift => {
                    self.select_all();
                    return ComposerAction::Changed;
                }
                "c" if !mods.shift => {
                    return self
                        .copy_selection()
                        .map_or(ComposerAction::Ignored, ComposerAction::Copy);
                }
                "x" if !mods.shift => {
                    return self
                        .cut_selection()
                        .map_or(ComposerAction::Ignored, ComposerAction::Cut);
                }
                "v" if !mods.shift => {
                    return if self.is_disabled() {
                        ComposerAction::Ignored
                    } else {
                        ComposerAction::PasteRequested
                    };
                }
                _ => {}
            }
        }

        match key_lower.as_str() {
            "left" => {
                if mods.platform {
                    self.move_line_start(mods.shift);
                } else if mods.word() {
                    self.move_word_left(mods.shift);
                } else {
                    self.move_left(mods.shift);
                }
                ComposerAction::Changed
            }
            "right" => {
                if mods.platform {
                    self.move_line_end(mods.shift);
                } else if mods.word() {
                    self.move_word_right(mods.shift);
                } else {
                    self.move_right(mods.shift);
                }
                ComposerAction::Changed
            }
            "up" => {
                if mods.platform {
                    self.move_doc_start(mods.shift);
                } else {
                    self.move_up(mods.shift);
                }
                ComposerAction::Changed
            }
            "down" => {
                if mods.platform {
                    self.move_doc_end(mods.shift);
                } else {
                    self.move_down(mods.shift);
                }
                ComposerAction::Changed
            }
            "home" => {
                if mods.control || mods.platform {
                    self.move_doc_start(mods.shift);
                } else {
                    self.move_line_start(mods.shift);
                }
                ComposerAction::Changed
            }
            "end" => {
                if mods.control || mods.platform {
                    self.move_doc_end(mods.shift);
                } else {
                    self.move_line_end(mods.shift);
                }
                ComposerAction::Changed
            }
            "backspace" => {
                let changed = if mods.word() {
                    self.delete_word_backward()
                } else {
                    self.backspace()
                };
                if changed {
                    ComposerAction::Changed
                } else {
                    ComposerAction::Ignored
                }
            }
            "delete" => {
                let changed = if mods.word() {
                    self.delete_word_forward()
                } else {
                    self.delete()
                };
                if changed {
                    ComposerAction::Changed
                } else {
                    ComposerAction::Ignored
                }
            }
            "enter" => {
                if self.is_disabled() || self.marked_range.is_some() {
                    return ComposerAction::Ignored;
                }
                if mods.shift && !mods.control && !mods.alt && !mods.platform {
                    if self.insert_newline() {
                        ComposerAction::Changed
                    } else {
                        ComposerAction::Ignored
                    }
                } else if mods.is_empty() {
                    match self.submit() {
                        Some(message) => ComposerAction::Send(message),
                        None => ComposerAction::Changed,
                    }
                } else {
                    ComposerAction::Ignored
                }
            }
            _ => ComposerAction::Ignored,
        }
    }

    // ---- layout / growing height math ----

    /// Number of logical lines separated by `\n` (at least 1).
    pub fn line_count(&self) -> usize {
        self.text.split('\n').count().max(1)
    }

    /// Number of visual lines to display, clamped to `1..=max_visible_lines`.
    pub fn visible_lines(&self, wrapped_line_count: usize) -> usize {
        wrapped_line_count.clamp(1, self.max_visible_lines)
    }

    /// Total pixel height of the shaped text content.
    pub fn content_height(&self, wrapped_line_count: usize, line_height: f32) -> f32 {
        wrapped_line_count.max(1) as f32 * line_height.max(1.0)
    }

    /// Viewport pixel height: grows with wrapped lines up to `max_visible_lines`, then caps.
    pub fn viewport_height(&self, wrapped_line_count: usize, line_height: f32) -> f32 {
        self.visible_lines(wrapped_line_count) as f32 * line_height.max(1.0)
    }

    /// Whether the wrapped content exceeds `max_visible_lines` and needs scrolling.
    pub fn needs_scroll(&self, wrapped_line_count: usize) -> bool {
        wrapped_line_count > self.max_visible_lines
    }

    /// Adjusts `current_scroll` so `[cursor_top, cursor_bottom]` stays inside the viewport, and
    /// clamps it to `[0, max_scroll]`.
    pub fn scroll_offset_for_cursor(
        current_scroll: f32,
        cursor_top: f32,
        cursor_bottom: f32,
        viewport_height: f32,
        content_height: f32,
    ) -> f32 {
        let max_scroll = (content_height - viewport_height).max(0.0);
        let mut scroll = current_scroll.clamp(0.0, max_scroll);
        if cursor_top < scroll {
            scroll = cursor_top;
        } else if cursor_bottom > scroll + viewport_height {
            scroll = cursor_bottom - viewport_height;
        }
        scroll.clamp(0.0, max_scroll)
    }

    // ---- internal boundary helpers ----

    fn clamp_boundary(&self, offset: usize) -> usize {
        let mut pos = offset.min(self.text.len());
        while pos > 0 && !self.text.is_char_boundary(pos) {
            pos -= 1;
        }
        pos
    }

    fn prev_char_boundary(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        self.text[..pos]
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx)
    }

    fn next_char_boundary(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        self.text[pos..]
            .chars()
            .next()
            .map_or(pos, |ch| pos + ch.len_utf8())
    }

    fn prev_word_boundary(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        if pos == 0 {
            return 0;
        }
        let mut iter = self.text[..pos].char_indices().rev().peekable();
        // If immediately after a newline, cross only that newline.
        if let Some(&(idx, '\n')) = iter.peek() {
            return idx;
        }
        // Skip non-word characters (except newlines).
        while let Some(&(_, ch)) = iter.peek() {
            if ch == '\n' || is_word_char(ch) {
                break;
            }
            iter.next();
        }
        // Skip word characters.
        let mut boundary = iter.peek().map_or(0, |&(idx, ch)| idx + ch.len_utf8());
        while let Some(&(idx, ch)) = iter.peek() {
            if !is_word_char(ch) {
                break;
            }
            boundary = idx;
            iter.next();
        }
        boundary
    }

    fn next_word_boundary(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        if pos >= self.text.len() {
            return self.text.len();
        }
        let mut iter = self.text[pos..].char_indices().peekable();
        if let Some(&(_, '\n')) = iter.peek() {
            return pos + 1;
        }
        // Skip non-word characters (except newlines).
        while let Some(&(_, ch)) = iter.peek() {
            if ch == '\n' || is_word_char(ch) {
                break;
            }
            iter.next();
        }
        // Skip word characters.
        while let Some(&(_, ch)) = iter.peek() {
            if !is_word_char(ch) {
                break;
            }
            iter.next();
        }
        iter.peek().map_or(self.text.len(), |&(rel, _)| pos + rel)
    }

    fn word_start_at(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        let mut start = pos;
        for (idx, ch) in self.text[..pos].char_indices().rev() {
            if !is_word_char(ch) {
                break;
            }
            start = idx;
        }
        start
    }

    fn word_end_at(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        for (rel, ch) in self.text[pos..].char_indices() {
            if !is_word_char(ch) {
                return pos + rel;
            }
        }
        self.text.len()
    }

    fn line_start(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        self.text[..pos].rfind('\n').map_or(0, |idx| idx + 1)
    }

    fn line_end(&self, offset: usize) -> usize {
        let pos = self.clamp_boundary(offset);
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |rel| pos + rel)
    }

    fn offset_at_char_column(&self, line_start: usize, line_end: usize, col: usize) -> usize {
        self.text[line_start..line_end]
            .char_indices()
            .nth(col)
            .map_or(line_end, |(rel, _)| line_start + rel)
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn normalize_newlines(text: &str) -> Cow<'_, str> {
    if !text.contains('\r') {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods() -> KeyModifiers {
        KeyModifiers::default()
    }

    #[test]
    fn typing_and_international_unicode_characters() {
        let mut state = ComposerState::new();
        assert!(state.insert_text("Olá "));
        assert!(state.insert_text("ação 日本語 🙂"));
        assert_eq!(state.text(), "Olá ação 日本語 🙂");
        assert_eq!(state.cursor(), state.text().len());

        // Backspace removes one full Unicode scalar (4-byte emoji), not a single byte.
        assert!(state.backspace());
        assert_eq!(state.text(), "Olá ação 日本語 ");
        // UTF-16 length accounts for surrogate pairs.
        state.insert_text("🙂");
        let expected_utf16: usize = state.text().encode_utf16().count();
        assert_eq!(state.text_length_utf16(), expected_utf16);
        assert_eq!(state.offset_from_utf16(expected_utf16), state.text().len());
    }

    #[test]
    fn ime_marked_text_composition_and_commit() {
        let mut state = ComposerState::with_text("A🙂Z");
        // UTF-16 offsets: 'A' = 0..1, '🙂' = 1..3, 'Z' = 3..4.
        assert_eq!(state.text_length_utf16(), 4);

        // Start IME composition replacing '🙂' with "é🙂", selecting '🙂' inside the preedit.
        assert!(state.replace_and_mark_text_in_range_utf16(Some(1..3), "é🙂", Some(1..3)));
        assert_eq!(state.text(), "Aé🙂Z");
        assert_eq!(state.marked_range(), Some(1..7));
        assert_eq!(state.marked_range_utf16(), Some(1..4));
        assert_eq!(state.selected_range(), 3..7);

        // Enter does NOT submit while IME composition is active.
        assert_eq!(state.handle_key("enter", mods()), ComposerAction::Ignored);
        assert!(!state.can_send());

        // Update composition in place (replaces active marked_range when range is None).
        assert!(state.replace_and_mark_text_in_range_utf16(None, "漢", Some(1..1)));
        assert_eq!(state.text(), "A漢Z");
        assert_eq!(state.marked_range(), Some(1..4));
        assert_eq!(state.cursor(), 4);

        // Commit composition via replace_text_in_range.
        assert!(state.replace_text_in_range_utf16(None, "漢字"));
        assert_eq!(state.text(), "A漢字Z");
        assert_eq!(state.marked_range(), None);
        assert!(state.can_send());

        // Unmark clears an active mark without deleting text.
        assert!(state.replace_and_mark_text_in_range_utf16(None, "!", None));
        assert!(state.marked_range().is_some());
        assert!(state.unmark_text());
        assert_eq!(state.marked_range(), None);
        assert_eq!(state.text(), "A漢字!Z");
    }

    #[test]
    fn cursor_movement_horizontal_vertical_and_word() {
        let mut state = ComposerState::with_text("hello world\nab\n123456");
        // Cursor starts at end (line 3, col 6).
        assert_eq!(state.cursor(), state.text().len());

        // Move up to short line "ab" (clamps to col 2), then up to "hello world" (restores col 6).
        state.move_up(false);
        assert_eq!(state.cursor(), "hello world\nab".len());
        state.move_up(false);
        assert_eq!(state.cursor(), "hello ".len());

        // Home and End operate on the current logical line.
        state.move_line_start(false);
        assert_eq!(state.cursor(), 0);
        state.move_line_end(false);
        assert_eq!(state.cursor(), "hello world".len());

        // Word movement.
        state.move_word_left(false);
        assert_eq!(state.cursor(), "hello ".len());
        state.move_word_left(false);
        assert_eq!(state.cursor(), 0);
        state.move_word_right(false);
        assert_eq!(state.cursor(), "hello".len());

        // Doc start / end.
        state.move_doc_end(false);
        assert_eq!(state.cursor(), state.text().len());
        state.move_doc_start(false);
        assert_eq!(state.cursor(), 0);
    }

    #[test]
    fn selection_copy_cut_and_multiline_paste() {
        let mut state = ComposerState::with_text("first line\nsecond line");
        // Select "line" backwards from end.
        let shift = KeyModifiers {
            shift: true,
            ..mods()
        };
        for _ in 0..4 {
            assert_eq!(state.handle_key("left", shift), ComposerAction::Changed);
        }
        assert!(state.selection_reversed());
        assert_eq!(state.selected_text(), "line");

        // Ctrl+C copies without mutating.
        let ctrl = KeyModifiers {
            control: true,
            ..mods()
        };
        assert_eq!(
            state.handle_key("c", ctrl),
            ComposerAction::Copy("line".to_owned())
        );
        assert_eq!(state.text(), "first line\nsecond line");

        // Ctrl+X cuts the selection.
        assert_eq!(
            state.handle_key("x", ctrl),
            ComposerAction::Cut("line".to_owned())
        );
        assert_eq!(state.text(), "first line\nsecond ");

        // Ctrl+V requests paste, and paste normalizes CRLF and keeps newlines.
        assert_eq!(state.handle_key("v", ctrl), ComposerAction::PasteRequested);
        assert!(state.paste("a\r\nb\rc"));
        assert_eq!(state.text(), "first line\nsecond a\nb\nc");

        // Ctrl+A selects all, typing replaces everything.
        assert_eq!(state.handle_key("a", ctrl), ComposerAction::Changed);
        assert_eq!(state.selected_text(), state.text());
        assert!(state.insert_text("replaced"));
        assert_eq!(state.text(), "replaced");
    }

    #[test]
    fn shift_enter_inserts_newline_and_enter_sends() {
        let mut state = ComposerState::new();
        // Empty or whitespace-only Enter does not send.
        assert_eq!(state.handle_key("enter", mods()), ComposerAction::Changed);
        assert!(state.is_empty());
        state.insert_text("   ");
        assert_eq!(state.handle_key("enter", mods()), ComposerAction::Changed);
        assert_eq!(state.text(), "   ");

        state.set_text("line one");
        let shift = KeyModifiers {
            shift: true,
            ..mods()
        };
        assert_eq!(state.handle_key("enter", shift), ComposerAction::Changed);
        state.insert_text("line two");
        assert_eq!(state.text(), "line one\nline two");
        assert_eq!(state.line_count(), 2);

        // Enter emits Send with the multiline text and clears the composer.
        assert_eq!(
            state.handle_key("enter", mods()),
            ComposerAction::Send("line one\nline two".to_owned())
        );
        assert!(state.is_empty());
        assert_eq!(state.cursor(), 0);
    }

    #[test]
    fn grows_up_to_max_visible_lines_then_scrolls() {
        let mut state = ComposerState::new();
        state.set_max_visible_lines(4);
        let line_height = 22.0;

        assert_eq!(state.viewport_height(1, line_height), 22.0);
        assert_eq!(state.viewport_height(3, line_height), 66.0);
        assert_eq!(state.viewport_height(4, line_height), 88.0);
        assert!(!state.needs_scroll(4));

        // Beyond 4 lines, viewport caps at 4 * line_height and content scrolls.
        assert!(state.needs_scroll(7));
        assert_eq!(state.viewport_height(7, line_height), 88.0);
        assert_eq!(state.content_height(7, line_height), 154.0);

        // Scroll follows cursor down past viewport and back up.
        let scrolled_down = ComposerState::scroll_offset_for_cursor(0.0, 110.0, 132.0, 88.0, 154.0);
        assert_eq!(scrolled_down, 44.0);
        let scrolled_up =
            ComposerState::scroll_offset_for_cursor(scrolled_down, 22.0, 44.0, 88.0, 154.0);
        assert_eq!(scrolled_up, 22.0);
    }

    #[test]
    fn disabled_state_with_reason_and_queued_label() {
        let mut state = ComposerState::with_text("draft message");
        assert!(!state.is_disabled());
        assert_eq!(state.queued_label(), None);

        state.set_queued_label(Some("Queued".to_owned()));
        assert_eq!(state.queued_label(), Some("Queued"));

        state.set_disabled(Some("Leader is stopped".to_owned()));
        assert!(state.is_disabled());
        assert_eq!(state.disabled_reason(), Some("Leader is stopped"));
        assert!(!state.can_send());

        // Edits, paste, cut, and send are blocked while disabled.
        assert!(!state.insert_text(" extra"));
        assert!(!state.backspace());
        assert!(!state.paste("nope"));
        assert_eq!(state.handle_key("enter", mods()), ComposerAction::Ignored);
        assert_eq!(state.text(), "draft message");

        // SelectAll and Copy still work when disabled.
        let ctrl = KeyModifiers {
            control: true,
            ..mods()
        };
        assert_eq!(state.handle_key("a", ctrl), ComposerAction::Changed);
        assert_eq!(
            state.handle_key("c", ctrl),
            ComposerAction::Copy("draft message".to_owned())
        );
        assert_eq!(state.handle_key("x", ctrl), ComposerAction::Ignored);
        assert_eq!(state.handle_key("v", ctrl), ComposerAction::Ignored);
    }
}
