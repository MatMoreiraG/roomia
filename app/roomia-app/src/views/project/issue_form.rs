//! Forms and write state for the Project tab's Issues sub-tab: creating a new issue,
//! commenting on the selected issue, and closing it. Drafts survive failures, nothing is
//! sent without an explicit click, and failed writes wait for a refresh before retrying.

use std::collections::HashMap;

use gpui::{
    Context, Div, FocusHandle, KeyDownEvent, Keystroke, MouseButton, ParentElement, Stateful,
    Styled, Task, Window, div, prelude::*, px,
};

use super::ProjectView;
use crate::{
    state::line_input::{self, LineInput, Outcome},
    theme::Theme,
    views::widgets::{button, hsla, modal_backdrop, modal_buttons, modal_card, modal_title},
};

/// Minimum height for the new-issue description box.
const BODY_MIN_HEIGHT: f32 = 110.0;
/// Maximum height for the new-issue description box before scrolling.
const BODY_MAX_HEIGHT: f32 = 220.0;
/// Minimum height for the selected-issue reply box.
const COMMENT_MIN_HEIGHT: f32 = 72.0;
/// Maximum height for the selected-issue reply box before scrolling.
const COMMENT_MAX_HEIGHT: f32 = 160.0;

pub(crate) mod words {
    use roomia_i18n::t;

    pub fn new_issue() -> &'static str {
        t("project_issues.new_issue", "New issue")
    }
    pub fn title_placeholder() -> &'static str {
        t("project_issues.title_placeholder", "Title")
    }
    pub fn body_placeholder() -> &'static str {
        t("project_issues.body_placeholder", "Description")
    }
    pub fn create() -> &'static str {
        t("project_issues.create", "Create")
    }
    pub fn creating() -> &'static str {
        t("project_issues.creating", "Creating…")
    }
    pub fn cancel() -> &'static str {
        t("project_issues.cancel", "Cancel")
    }
    pub fn create_failed(error: &str) -> String {
        t(
            "project_issues.create_failed",
            "Could not create the issue: {error}. Your draft is kept.",
        )
        .replace("{error}", error)
    }
    pub fn comment_placeholder() -> &'static str {
        t("project_issues.comment_placeholder", "Reply to this issue")
    }
    pub fn comment() -> &'static str {
        t("project_issues.comment", "Comment")
    }
    pub fn commenting() -> &'static str {
        t("project_issues.commenting", "Posting…")
    }
    pub fn comment_confirm(number: u64) -> String {
        t(
            "project_issues.comment_confirm",
            "Post this comment on #{number}?",
        )
        .replace("{number}", &number.to_string())
    }
    pub fn comment_confirm_button() -> &'static str {
        t("project_issues.comment_confirm_button", "Post comment")
    }
    pub fn comment_failed(error: &str) -> String {
        t(
            "project_issues.comment_failed",
            "Could not post the comment: {error}. Your draft is kept.",
        )
        .replace("{error}", error)
    }
    pub fn close_issue() -> &'static str {
        t("project_issues.close_issue", "Close issue")
    }
    pub fn closing() -> &'static str {
        t("project_issues.closing", "Closing…")
    }
    pub fn close_confirm(number: u64) -> String {
        t("project_issues.close_confirm", "Close issue #{number}?")
            .replace("{number}", &number.to_string())
    }
    pub fn close_confirm_button() -> &'static str {
        t("project_issues.close_confirm_button", "Confirm close")
    }
    pub fn close_failed(error: &str) -> String {
        t(
            "project_issues.close_failed",
            "Could not close the issue: {error}",
        )
        .replace("{error}", error)
    }
}

/// Multiline text buffer with a cursor, backed by [`line_input::edit_chars`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MultilineInput {
    chars: Vec<char>,
    cursor: usize,
}

impl MultilineInput {
    pub(crate) fn text(&self) -> String {
        self.chars.iter().collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    pub(crate) fn split(&self) -> (String, String) {
        let cursor = self.cursor.min(self.chars.len());
        (
            self.chars[..cursor].iter().collect(),
            self.chars[cursor..].iter().collect(),
        )
    }

    pub(crate) fn key(&mut self, key: &str, typed: Option<&str>) {
        line_input::edit_chars(&mut self.chars, &mut self.cursor, key, typed);
    }

    pub(crate) fn paste(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        let cursor = self.cursor.min(self.chars.len());
        let inserted: Vec<char> = normalized
            .chars()
            .filter(|&ch| ch == '\n' || ch == '\t' || !ch.is_control())
            .collect();
        let count = inserted.len();
        self.chars.splice(cursor..cursor, inserted);
        self.cursor = cursor + count;
    }

    pub(crate) fn clear(&mut self) {
        self.chars.clear();
        self.cursor = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormField {
    Title,
    Body,
}

/// Pure draft and request state for the "New issue" modal.
#[derive(Default)]
struct NewIssueDraft {
    open: bool,
    title: LineInput,
    body: MultilineInput,
    pending: bool,
    /// A create failed and may have landed on GitHub; wait for a list refresh before retrying.
    stale: bool,
    error: Option<String>,
}

impl NewIssueDraft {
    fn can_submit(&self) -> bool {
        !self.pending && !self.stale && !self.title.text().trim().is_empty()
    }

    fn begin_create(&mut self) -> Option<(String, String)> {
        if !self.can_submit() {
            return None;
        }
        let title = self.title.text().trim().to_owned();
        let body = self.body.text();
        self.pending = true;
        self.error = None;
        Some((title, body))
    }

    fn finish_create(&mut self, result: Result<u64, String>) -> Option<u64> {
        self.pending = false;
        match result {
            Ok(number) => {
                self.title = LineInput::default();
                self.body.clear();
                self.error = None;
                self.stale = false;
                self.open = false;
                Some(number)
            }
            Err(error) => {
                self.stale = true;
                self.error = Some(error);
                None
            }
        }
    }

    fn refreshed(&mut self) {
        self.stale = false;
    }
}

/// The "New issue" modal controller owned by [`super::super::project_issues::ProjectIssues`].
pub(crate) struct NewIssueForm {
    draft: NewIssueDraft,
    active: FormField,
    title_focus: FocusHandle,
    body_focus: FocusHandle,
    task: Option<Task<()>>,
}

impl NewIssueForm {
    pub(crate) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            draft: NewIssueDraft::default(),
            active: FormField::Title,
            title_focus: cx.focus_handle(),
            body_focus: cx.focus_handle(),
            task: None,
        }
    }

    /// Resets drafts and cancels any in-flight creation when switching workspace or repository.
    pub(crate) fn reset(&mut self) {
        self.draft = NewIssueDraft::default();
        self.active = FormField::Title;
        self.task = None;
    }

    pub(crate) fn is_open(&self) -> bool {
        self.draft.open
    }

    pub(crate) fn open(&mut self, window: &mut Window, cx: &mut Context<ProjectView>) {
        self.draft.open = true;
        self.active = FormField::Title;
        self.title_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the modal while preserving drafts, unless a create request is in flight.
    pub(crate) fn close(&mut self) -> bool {
        if !self.draft.open || self.draft.pending {
            return false;
        }
        self.draft.open = false;
        true
    }

    pub(crate) fn begin_create(&mut self) -> Option<(String, String)> {
        self.draft.begin_create()
    }

    pub(crate) fn set_task(&mut self, task: Task<()>) {
        self.task = Some(task);
    }

    pub(crate) fn set_error(&mut self, error: String) {
        self.draft.error = Some(error);
    }

    pub(crate) fn finish_create(&mut self, result: Result<u64, String>) -> Option<u64> {
        self.task = None;
        self.draft.finish_create(result)
    }

    pub(crate) fn refreshed(&mut self) {
        self.draft.refreshed();
    }

    fn key_title(
        &mut self,
        stroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) -> bool {
        if self.draft.pending {
            return false;
        }
        let mods = stroke.modifiers;
        if (mods.control || mods.platform) && !mods.alt && stroke.key == "v" {
            if let Some(text) = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text())
            {
                let single_line = text.replace(['\r', '\n'], " ");
                for ch in single_line.chars() {
                    if !ch.is_control() {
                        let s = ch.to_string();
                        self.draft.title.key(&s, Some(&s));
                    }
                }
                cx.notify();
            }
            return true;
        }
        if mods.control || mods.alt || mods.platform {
            return false;
        }
        if stroke.key == "tab" {
            self.active = FormField::Body;
            self.body_focus.focus(window, cx);
            cx.notify();
            return true;
        }
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        match self.draft.title.key(&stroke.key, typed) {
            Outcome::Edited => {}
            // Never submit on Enter; move to the description field instead.
            Outcome::Submit => {
                self.active = FormField::Body;
                self.body_focus.focus(window, cx);
            }
            Outcome::Cancel => {
                self.close();
            }
        }
        cx.notify();
        true
    }

    fn key_body(&mut self, stroke: &Keystroke, cx: &mut Context<ProjectView>) -> bool {
        if self.draft.pending {
            return false;
        }
        let mods = stroke.modifiers;
        if (mods.control || mods.platform) && !mods.alt && stroke.key == "v" {
            if let Some(text) = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text())
            {
                self.draft.body.paste(&text);
                cx.notify();
            }
            return true;
        }
        if mods.control || mods.alt || mods.platform {
            return false;
        }
        if stroke.key == "escape" {
            self.close();
            cx.notify();
            return true;
        }
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        self.draft.body.key(&stroke.key, typed);
        cx.notify();
        true
    }

    pub(crate) fn render(
        &self,
        theme: &Theme,
        has_repo: bool,
        cx: &mut Context<ProjectView>,
    ) -> Option<Stateful<Div>> {
        if !self.draft.open {
            return None;
        }
        let s = &theme.sizes;
        let c = &theme.colors;
        let pending = self.draft.pending;
        let can_create = has_repo && self.draft.can_submit();

        let (title_before, title_after) = self.draft.title.split();
        let title_empty = title_before.is_empty() && title_after.is_empty();
        let title_active = self.active == FormField::Title && !pending;
        let title_focus = self.title_focus.clone();
        let title_input = div()
            .id("new-issue-title")
            .track_focus(&self.title_focus)
            .w_full()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if title_active { c.accent } else { c.line }))
            .cursor_text()
            .text_size(px(s.text_label))
            .text_color(hsla(c.text))
            .map(|el| {
                if title_empty {
                    el.when(title_active, |el| {
                        el.child(div().text_color(hsla(c.accent)).child("▏"))
                    })
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(words::title_placeholder()),
                    )
                } else if title_active {
                    el.child(title_before)
                        .child(div().text_color(hsla(c.accent)).child("▏"))
                        .child(title_after)
                } else {
                    el.child(format!("{title_before}{title_after}"))
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    view.issues.form.active = FormField::Title;
                    title_focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if view.issues.form.key_title(&event.keystroke, window, cx) {
                    if !view.issues.form.is_open() {
                        view.focus(window, cx);
                    }
                    cx.stop_propagation();
                }
            }));

        let (body_before, body_after) = self.draft.body.split();
        let body_empty = self.draft.body.is_empty();
        let body_active = self.active == FormField::Body && !pending;
        let body_focus = self.body_focus.clone();
        let body_input = div()
            .id("new-issue-body")
            .track_focus(&self.body_focus)
            .w_full()
            .min_h(px(BODY_MIN_HEIGHT))
            .max_h(px(BODY_MAX_HEIGHT))
            .overflow_y_scroll()
            .p(px(s.pad_small))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if body_active { c.accent } else { c.line }))
            .cursor_text()
            .text_size(px(s.text_label))
            .text_color(hsla(c.text))
            .map(|el| {
                if body_empty {
                    el.child(if body_active {
                        div()
                            .flex()
                            .child(div().text_color(hsla(c.accent)).child("▏"))
                            .child(
                                div()
                                    .text_color(hsla(c.faint))
                                    .child(words::body_placeholder()),
                            )
                    } else {
                        div()
                            .text_color(hsla(c.faint))
                            .child(words::body_placeholder())
                    })
                } else if body_active {
                    el.child(format!("{body_before}▏{body_after}"))
                } else {
                    el.child(format!("{body_before}{body_after}"))
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    view.issues.form.active = FormField::Body;
                    body_focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if view.issues.form.key_body(&event.keystroke, cx) {
                    if !view.issues.form.is_open() {
                        view.focus(window, cx);
                    }
                    cx.stop_propagation();
                }
            }));

        let create_label = if pending {
            words::creating()
        } else {
            words::create()
        };

        let cancel_btn = button(theme, "new-issue-cancel", words::cancel(), false)
            .when(pending, |el| {
                el.cursor_default().opacity(theme.opacity.stopped)
            })
            .when(!pending, |el| {
                el.on_click(cx.listener(|view, _, window, cx| {
                    view.issues.form.close();
                    view.focus(window, cx);
                    cx.notify();
                }))
            });

        let create_btn = button(theme, "new-issue-create", create_label, true)
            .when(!can_create, |el| {
                el.cursor_default().opacity(theme.opacity.stopped)
            })
            .when(can_create, |el| {
                el.on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.issues.submit_new_issue(&view.repo, cx);
                }))
            });

        let card = modal_card(theme, s.dialog_width)
            .max_w_full()
            .max_h_full()
            .overflow_hidden()
            .child(modal_title(theme, words::new_issue()))
            .child(title_input)
            .child(body_input)
            .children(self.draft.error.as_deref().map(|error| {
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.warn))
                    .child(words::create_failed(error))
            }))
            .child(modal_buttons(theme).child(cancel_btn).child(create_btn));

        Some(
            modal_backdrop(theme, "new-issue-modal")
                .occlude()
                .p(px(s.pad))
                .child(card),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfirmAction {
    Comment,
    Close,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingAction {
    Comment,
    Close,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ActionError {
    Comment(String),
    Close(String),
}

#[derive(Default)]
struct IssueDraft {
    comment: MultilineInput,
    confirm: Option<ConfirmAction>,
    pending: Option<PendingAction>,
    /// Set after a write failure; cleared once the issue detail refreshes.
    stale: bool,
    error: Option<ActionError>,
}

/// Pure per-issue comment and close state machine.
#[derive(Default)]
struct IssueActionMap(HashMap<u64, IssueDraft>);

impl IssueActionMap {
    fn key_comment(&mut self, number: u64, key: &str, typed: Option<&str>) {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() {
            return;
        }
        entry.comment.key(key, typed);
        if entry.confirm == Some(ConfirmAction::Comment) {
            entry.confirm = None;
        }
    }

    fn paste_comment(&mut self, number: u64, text: &str) {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() {
            return;
        }
        entry.comment.paste(text);
        if entry.confirm == Some(ConfirmAction::Comment) {
            entry.confirm = None;
        }
    }

    fn request_comment_confirm(&mut self, number: u64) -> bool {
        let Some(entry) = self.0.get_mut(&number) else {
            return false;
        };
        if entry.pending.is_some() || entry.stale || entry.comment.text().trim().is_empty() {
            return false;
        }
        entry.confirm = Some(ConfirmAction::Comment);
        entry.error = None;
        true
    }

    fn request_close_confirm(&mut self, number: u64) -> bool {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() || entry.stale {
            return false;
        }
        entry.confirm = Some(ConfirmAction::Close);
        entry.error = None;
        true
    }

    fn cancel_confirm(&mut self, number: u64) -> bool {
        self.0
            .get_mut(&number)
            .and_then(|entry| entry.confirm.take())
            .is_some()
    }

    fn begin_comment(&mut self, number: u64) -> Option<String> {
        let entry = self.0.get_mut(&number)?;
        if entry.confirm != Some(ConfirmAction::Comment) || entry.pending.is_some() || entry.stale {
            return None;
        }
        let body = entry.comment.text();
        if body.trim().is_empty() {
            entry.confirm = None;
            return None;
        }
        entry.confirm = None;
        entry.pending = Some(PendingAction::Comment);
        entry.error = None;
        Some(body)
    }

    fn begin_close(&mut self, number: u64) -> bool {
        let Some(entry) = self.0.get_mut(&number) else {
            return false;
        };
        if entry.confirm != Some(ConfirmAction::Close) || entry.pending.is_some() || entry.stale {
            return false;
        }
        entry.confirm = None;
        entry.pending = Some(PendingAction::Close);
        entry.error = None;
        true
    }

    fn set_error(&mut self, number: u64, error: ActionError) {
        let entry = self.0.entry(number).or_default();
        entry.confirm = None;
        entry.error = Some(error);
    }

    fn finish_comment(&mut self, number: u64, result: Result<(), String>) -> bool {
        let entry = self.0.entry(number).or_default();
        entry.pending = None;
        match result {
            Ok(()) => {
                entry.comment.clear();
                entry.error = None;
                entry.stale = false;
                true
            }
            Err(error) => {
                entry.stale = true;
                entry.error = Some(ActionError::Comment(error));
                false
            }
        }
    }

    fn finish_close(&mut self, number: u64, result: Result<(), String>) -> bool {
        let entry = self.0.entry(number).or_default();
        entry.pending = None;
        match result {
            Ok(()) => {
                entry.error = None;
                entry.stale = false;
                true
            }
            Err(error) => {
                entry.stale = true;
                entry.error = Some(ActionError::Close(error));
                false
            }
        }
    }

    fn refreshed(&mut self, number: u64) {
        if let Some(entry) = self.0.get_mut(&number) {
            entry.stale = false;
        }
    }

    fn refreshed_all(&mut self) {
        for entry in self.0.values_mut() {
            entry.stale = false;
        }
    }
}

/// Comment and close controller for the selected issue in the Issues sub-tab.
pub(crate) struct IssueActions {
    map: IssueActionMap,
    comment_focus: FocusHandle,
    comment_active: bool,
    tasks: HashMap<u64, Task<()>>,
}

impl IssueActions {
    pub(crate) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            map: IssueActionMap::default(),
            comment_focus: cx.focus_handle(),
            comment_active: false,
            tasks: HashMap::new(),
        }
    }

    pub(crate) fn reset(&mut self) {
        self.map = IssueActionMap::default();
        self.comment_active = false;
        self.tasks.clear();
    }

    pub(crate) fn blur_comment(&mut self) {
        self.comment_active = false;
    }

    pub(crate) fn cancel_confirm(&mut self, number: u64) -> bool {
        self.map.cancel_confirm(number)
    }

    pub(crate) fn begin_comment(&mut self, number: u64) -> Option<String> {
        self.map.begin_comment(number)
    }

    pub(crate) fn begin_close(&mut self, number: u64) -> bool {
        self.map.begin_close(number)
    }

    pub(crate) fn set_task(&mut self, number: u64, task: Task<()>) {
        self.tasks.insert(number, task);
    }

    pub(crate) fn set_comment_error(&mut self, number: u64, error: String) {
        self.map.set_error(number, ActionError::Comment(error));
    }

    pub(crate) fn set_close_error(&mut self, number: u64, error: String) {
        self.map.set_error(number, ActionError::Close(error));
    }

    pub(crate) fn finish_comment(&mut self, number: u64, result: Result<(), String>) -> bool {
        self.tasks.remove(&number);
        self.map.finish_comment(number, result)
    }

    pub(crate) fn finish_close(&mut self, number: u64, result: Result<(), String>) -> bool {
        self.tasks.remove(&number);
        self.map.finish_close(number, result)
    }

    pub(crate) fn refreshed(&mut self, number: u64) {
        self.map.refreshed(number);
    }

    pub(crate) fn refreshed_all(&mut self) {
        self.map.refreshed_all();
    }

    fn key_comment(
        &mut self,
        number: u64,
        stroke: &Keystroke,
        cx: &mut Context<ProjectView>,
    ) -> bool {
        let mods = stroke.modifiers;
        if (mods.control || mods.platform) && !mods.alt && stroke.key == "v" {
            if let Some(text) = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text())
            {
                self.map.paste_comment(number, &text);
                cx.notify();
            }
            return true;
        }
        if mods.control || mods.alt || mods.platform {
            return false;
        }
        if stroke.key == "escape" {
            self.comment_active = false;
            self.map.cancel_confirm(number);
            cx.notify();
            return true;
        }
        // Enter inserts a newline; never submits without an explicit click.
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        self.map.key_comment(number, &stroke.key, typed);
        cx.notify();
        true
    }

    pub(crate) fn render(
        &self,
        theme: &Theme,
        number: u64,
        open: bool,
        has_repo: bool,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let entry = self.map.0.get(&number);
        let (before, after) = entry.map(|entry| entry.comment.split()).unwrap_or_default();
        let empty = entry.is_none_or(|entry| entry.comment.is_empty());
        let blank = entry.is_none_or(|entry| entry.comment.text().trim().is_empty());
        let pending = entry.and_then(|entry| entry.pending);
        let stale = entry.is_some_and(|entry| entry.stale);
        let confirm = entry.and_then(|entry| entry.confirm);
        let error = entry.and_then(|entry| entry.error.as_ref());
        let active = self.comment_active && pending.is_none();

        let focus = self.comment_focus.clone();
        let reply_box = div()
            .id(("issue-comment-input", number))
            .track_focus(&self.comment_focus)
            .w_full()
            .min_h(px(COMMENT_MIN_HEIGHT))
            .max_h(px(COMMENT_MAX_HEIGHT))
            .overflow_y_scroll()
            .p(px(s.pad_small))
            .rounded(px(theme.radii.input))
            .border_1()
            .border_color(hsla(if active { c.accent } else { c.line }))
            .bg(hsla(c.raised))
            .cursor_text()
            .text_size(px(s.text_label))
            .text_color(hsla(c.text))
            .map(|el| {
                if empty {
                    el.child(if active {
                        div()
                            .flex()
                            .child(div().text_color(hsla(c.accent)).child("▏"))
                            .child(
                                div()
                                    .text_color(hsla(c.faint))
                                    .child(words::comment_placeholder()),
                            )
                    } else {
                        div()
                            .text_color(hsla(c.faint))
                            .child(words::comment_placeholder())
                    })
                } else if active {
                    el.child(format!("{before}▏{after}"))
                } else {
                    el.child(format!("{before}{after}"))
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    view.issues.actions.comment_active = true;
                    focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                if view
                    .issues
                    .actions
                    .key_comment(number, &event.keystroke, cx)
                {
                    if !view.issues.actions.comment_active {
                        view.focus(window, cx);
                    }
                    cx.stop_propagation();
                }
            }));

        let error_banner = error.map(|error| {
            let text = match error {
                ActionError::Comment(msg) => words::comment_failed(msg),
                ActionError::Close(msg) => words::close_failed(msg),
            };
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(text)
        });

        let controls = if let Some(confirm) = confirm {
            let (prompt, confirm_label) = match confirm {
                ConfirmAction::Comment => (
                    words::comment_confirm(number),
                    words::comment_confirm_button(),
                ),
                ConfirmAction::Close => {
                    (words::close_confirm(number), words::close_confirm_button())
                }
            };
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(s.pad_small))
                .p(px(s.pad_small))
                .rounded(px(theme.radii.button))
                .bg(hsla(c.raised))
                .border_1()
                .border_color(hsla(c.line))
                .child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(prompt),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(
                            button(
                                theme,
                                ("issue-confirm-cancel", number),
                                words::cancel(),
                                false,
                            )
                            .on_click(cx.listener(
                                move |view, _, window, cx| {
                                    view.issues.actions.cancel_confirm(number);
                                    view.focus(window, cx);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            button(theme, ("issue-confirm-ok", number), confirm_label, true)
                                .on_click(cx.listener(move |view, _, window, cx| {
                                    view.issues.actions.blur_comment();
                                    view.focus(window, cx);
                                    match confirm {
                                        ConfirmAction::Comment => {
                                            view.issues.confirm_comment(number, &view.repo, cx);
                                        }
                                        ConfirmAction::Close => {
                                            view.issues.confirm_close(number, &view.repo, cx);
                                        }
                                    }
                                })),
                        ),
                )
        } else {
            let can_comment = has_repo && pending.is_none() && !stale && !blank;
            let can_close = has_repo && open && pending.is_none() && !stale;
            let comment_label = if pending == Some(PendingAction::Comment) {
                words::commenting()
            } else {
                words::comment()
            };
            let close_label = if pending == Some(PendingAction::Close) {
                words::closing()
            } else {
                words::close_issue()
            };
            let comment_btn = button(theme, ("issue-comment", number), comment_label, false)
                .when(!can_comment, |el| {
                    el.cursor_default().opacity(theme.opacity.stopped)
                })
                .when(can_comment, |el| {
                    el.on_click(cx.listener(move |view, _, window, cx| {
                        view.issues.actions.blur_comment();
                        view.focus(window, cx);
                        view.issues.actions.map.request_comment_confirm(number);
                        cx.notify();
                    }))
                });
            let close_btn = open.then(|| {
                button(theme, ("issue-close", number), close_label, false)
                    .when(!can_close, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(can_close, |el| {
                        el.on_click(cx.listener(move |view, _, window, cx| {
                            view.issues.actions.blur_comment();
                            view.focus(window, cx);
                            view.issues.actions.map.request_close_confirm(number);
                            cx.notify();
                        }))
                    })
            });
            div()
                .flex()
                .items_center()
                .gap(px(s.pad_small))
                .child(comment_btn)
                .children(close_btn)
        };

        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .pt(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line_soft))
            .child(reply_box)
            .children(error_banner)
            .child(controls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_input_inserts_newlines_and_normalizes_paste() {
        let mut input = MultilineInput::default();
        input.key("a", Some("a"));
        input.key("enter", None);
        input.paste("b\r\nc\rd");
        assert_eq!(input.text(), "a\nb\nc\nd");
        input.clear();
        assert!(input.is_empty());
    }

    #[test]
    fn new_issue_draft_creates_once_keeps_draft_on_failure_and_clears_on_success() {
        let mut draft = NewIssueDraft {
            open: true,
            ..Default::default()
        };
        assert_eq!(draft.begin_create(), None);
        draft.title = LineInput::new("Fix crash");
        draft.body.paste("Steps to reproduce");
        assert_eq!(
            draft.begin_create(),
            Some(("Fix crash".to_owned(), "Steps to reproduce".to_owned()))
        );
        // Create once: a second click while pending does nothing.
        assert_eq!(draft.begin_create(), None);
        // Failure preserves drafts and waits for a refresh before retrying.
        assert_eq!(draft.finish_create(Err("network".into())), None);
        assert_eq!(draft.title.text(), "Fix crash");
        assert_eq!(draft.body.text(), "Steps to reproduce");
        assert!(draft.open);
        assert_eq!(draft.begin_create(), None);
        draft.refreshed();
        assert_eq!(
            draft.begin_create(),
            Some(("Fix crash".to_owned(), "Steps to reproduce".to_owned()))
        );
        assert_eq!(draft.finish_create(Ok(42)), Some(42));
        assert!(!draft.open);
        assert!(draft.title.text().is_empty());
        assert!(draft.body.is_empty());
    }

    #[test]
    fn comment_and_close_require_confirmation_and_keep_drafts_on_failure() {
        let mut map = IssueActionMap::default();
        map.paste_comment(7, "Looks good");
        // Cannot begin without explicit confirmation.
        assert_eq!(map.begin_comment(7), None);
        assert!(map.request_comment_confirm(7));
        assert_eq!(map.begin_comment(7).as_deref(), Some("Looks good"));
        // Frozen while pending.
        map.paste_comment(7, " ignored");
        assert_eq!(map.begin_comment(7), None);
        assert!(!map.finish_comment(7, Err("timeout".into())));
        assert_eq!(map.0[&7].comment.text(), "Looks good");
        // Waiting for refresh before retrying.
        assert!(!map.request_comment_confirm(7));
        map.refreshed(7);
        assert!(map.request_comment_confirm(7));
        assert_eq!(map.begin_comment(7).as_deref(), Some("Looks good"));
        assert!(map.finish_comment(7, Ok(())));
        assert!(map.0[&7].comment.is_empty());

        // Close requires explicit confirmation too.
        assert!(!map.begin_close(7));
        assert!(map.request_close_confirm(7));
        assert!(map.begin_close(7));
        assert!(!map.begin_close(7));
        assert!(map.finish_close(7, Ok(())));
    }
}
