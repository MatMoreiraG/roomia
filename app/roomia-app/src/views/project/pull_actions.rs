//! Write actions and forms for the Project tab's PRs sub-tab: opening a pull request with
//! explicit base/head and title/body validation, posting a general comment (keeping the draft on
//! failure), and closing, merging, or squashing with an explicit confirmation that revalidates
//! the head commit and eligibility before acting. Nothing is sent without the person's click.

use std::collections::HashMap;

use gpui::{
    Context, Div, FocusHandle, KeyDownEvent, Keystroke, MouseButton, ParentElement, Stateful,
    Styled, Task, Window, div, prelude::*, px,
};
use roomia_core::github;

use super::{ProjectView, issue_form::MultilineInput};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        project_pulls::{PullDetailData, PullState},
    },
    theme::Theme,
    views::widgets::{button, hsla, modal_backdrop, modal_buttons, modal_card, modal_title},
};

/// Minimum height for the new-PR description box.
const BODY_MIN_HEIGHT: f32 = 110.0;
/// Maximum height for the new-PR description box before scrolling.
const BODY_MAX_HEIGHT: f32 = 220.0;
/// Minimum height for the PR general comment reply box.
const COMMENT_MIN_HEIGHT: f32 = 68.0;
/// Maximum height for the PR general comment reply box before scrolling.
const COMMENT_MAX_HEIGHT: f32 = 150.0;
/// Maximum length accepted for a pull request title.
const MAX_TITLE_CHARS: usize = 256;
/// Maximum length accepted for a pull request description.
const MAX_BODY_CHARS: usize = 65_536;

pub(super) mod words {
    use roomia_i18n::t;

    pub fn base_label() -> &'static str {
        t("pull_actions.base_label", "Base")
    }
    pub fn base_placeholder() -> &'static str {
        t("pull_actions.base_placeholder", "main")
    }
    pub fn body_placeholder() -> &'static str {
        t("pull_actions.body_placeholder", "Description")
    }
    pub fn branch_hint() -> &'static str {
        t(
            "pull_actions.branch_hint",
            "Head branch must already be pushed to GitHub.",
        )
    }
    pub fn cancel() -> &'static str {
        t("pull_actions.cancel", "Cancel")
    }
    pub fn close() -> &'static str {
        t("pull_actions.close", "Close")
    }
    pub fn close_confirm(number: u64, sha: &str) -> String {
        t(
            "pull_actions.close_confirm",
            "Close pull request #{number} at commit {sha}? Head commit and state will be revalidated before closing.",
        )
        .replace("{number}", &number.to_string())
        .replace("{sha}", sha)
    }
    pub fn close_confirm_button() -> &'static str {
        t("pull_actions.close_confirm_button", "Confirm close")
    }
    pub fn close_failed(error: &str) -> String {
        t(
            "pull_actions.close_failed",
            "Could not close the pull request: {error}",
        )
        .replace("{error}", error)
    }
    pub fn closing() -> &'static str {
        t("pull_actions.closing", "Closing…")
    }
    pub fn comment() -> &'static str {
        t("pull_actions.comment", "Comment")
    }
    pub fn comment_failed(error: &str) -> String {
        t(
            "pull_actions.comment_failed",
            "Could not post the comment: {error}. Your draft is kept.",
        )
        .replace("{error}", error)
    }
    pub fn comment_placeholder() -> &'static str {
        t(
            "pull_actions.comment_placeholder",
            "Reply to this pull request",
        )
    }
    pub fn commenting() -> &'static str {
        t("pull_actions.commenting", "Posting…")
    }
    pub fn create() -> &'static str {
        t("pull_actions.create", "Create")
    }
    pub fn create_failed(error: &str) -> String {
        t(
            "pull_actions.create_failed",
            "Could not create the pull request: {error}. Your draft is kept.",
        )
        .replace("{error}", error)
    }
    pub fn creating() -> &'static str {
        t("pull_actions.creating", "Creating…")
    }
    pub fn err_blocked() -> &'static str {
        t(
            "pull_actions.err_blocked",
            "Merge is blocked by branch protection, required reviews, or checks.",
        )
    }
    pub fn err_conflicting() -> &'static str {
        t(
            "pull_actions.err_conflicting",
            "Pull request has merge conflicts that must be resolved before merging.",
        )
    }
    pub fn err_draft() -> &'static str {
        t(
            "pull_actions.err_draft",
            "Draft pull requests cannot be merged until marked ready for review.",
        )
    }
    pub fn err_head_changed(expected: &str, current: &str) -> String {
        t(
            "pull_actions.err_head_changed",
            "Head commit changed from {expected} to {current}. Review the updated diff before acting.",
        )
        .replace("{expected}", expected)
        .replace("{current}", current)
    }
    pub fn err_merge_disabled() -> &'static str {
        t(
            "pull_actions.err_merge_disabled",
            "Merge commits are disabled for this repository.",
        )
    }
    pub fn err_missing_sha() -> &'static str {
        t(
            "pull_actions.err_missing_sha",
            "Pull request head commit SHA is missing. Refresh before acting.",
        )
    }
    pub fn err_not_open(state: &str) -> String {
        t(
            "pull_actions.err_not_open",
            "Pull request is no longer open (current state: {state}).",
        )
        .replace("{state}", state)
    }
    pub fn err_squash_disabled() -> &'static str {
        t(
            "pull_actions.err_squash_disabled",
            "Squash and merge is disabled for this repository.",
        )
    }
    pub fn head_label() -> &'static str {
        t("pull_actions.head_label", "Head")
    }
    pub fn head_placeholder() -> &'static str {
        t("pull_actions.head_placeholder", "feature-branch")
    }
    pub fn merge_commit() -> &'static str {
        t("pull_actions.merge_commit", "Merge commit")
    }
    pub fn merge_confirm(number: u64, head: &str, base: &str, sha: &str) -> String {
        t(
            "pull_actions.merge_confirm",
            "Merge #{number} ({head} → {base}) at commit {sha}? Head commit and eligibility will be revalidated before merging.",
        )
        .replace("{number}", &number.to_string())
        .replace("{head}", head)
        .replace("{base}", base)
        .replace("{sha}", sha)
    }
    pub fn merge_confirm_button() -> &'static str {
        t("pull_actions.merge_confirm_button", "Confirm merge")
    }
    pub fn merge_failed(error: &str) -> String {
        t(
            "pull_actions.merge_failed",
            "Could not merge the pull request: {error}",
        )
        .replace("{error}", error)
    }
    pub fn merging() -> &'static str {
        t("pull_actions.merging", "Merging…")
    }
    pub fn new_pull() -> &'static str {
        t("pull_actions.new_pull", "New pull request")
    }
    pub fn squash_and_merge() -> &'static str {
        t("pull_actions.squash_and_merge", "Squash and merge")
    }
    pub fn squash_confirm(number: u64, head: &str, base: &str, sha: &str) -> String {
        t(
            "pull_actions.squash_confirm",
            "Squash and merge #{number} ({head} → {base}) at commit {sha}? Head commit and eligibility will be revalidated before merging.",
        )
        .replace("{number}", &number.to_string())
        .replace("{head}", head)
        .replace("{base}", base)
        .replace("{sha}", sha)
    }
    pub fn squash_confirm_button() -> &'static str {
        t(
            "pull_actions.squash_confirm_button",
            "Confirm squash and merge",
        )
    }
    pub fn squash_failed(error: &str) -> String {
        t(
            "pull_actions.squash_failed",
            "Could not squash and merge the pull request: {error}",
        )
        .replace("{error}", error)
    }
    pub fn squashing() -> &'static str {
        t("pull_actions.squashing", "Squashing…")
    }
    pub fn title_placeholder() -> &'static str {
        t("pull_actions.title_placeholder", "Title")
    }
    pub fn validate_base_empty() -> &'static str {
        t("pull_actions.validate_base_empty", "Enter a base branch.")
    }
    pub fn validate_body_empty() -> &'static str {
        t(
            "pull_actions.validate_body_empty",
            "Enter a pull request description.",
        )
    }
    pub fn validate_body_too_long() -> &'static str {
        t(
            "pull_actions.validate_body_too_long",
            "Description exceeds the 65,536-character limit.",
        )
    }
    pub fn validate_branch_invalid() -> &'static str {
        t(
            "pull_actions.validate_branch_invalid",
            "Branch names cannot contain spaces or start with '-'.",
        )
    }
    pub fn validate_head_empty() -> &'static str {
        t("pull_actions.validate_head_empty", "Enter a head branch.")
    }
    pub fn validate_same_branch() -> &'static str {
        t(
            "pull_actions.validate_same_branch",
            "Head and base branches must be different.",
        )
    }
    pub fn validate_title_empty() -> &'static str {
        t(
            "pull_actions.validate_title_empty",
            "Enter a pull request title.",
        )
    }
    pub fn validate_title_too_long() -> &'static str {
        t(
            "pull_actions.validate_title_too_long",
            "Title exceeds the 256-character limit.",
        )
    }
}

/// Validated parameters for opening a pull request on GitHub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NewPullParams {
    pub base: String,
    pub head: String,
    pub title: String,
    pub body: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewPullValidation {
    TitleEmpty,
    TitleTooLong,
    HeadEmpty,
    BaseEmpty,
    BranchInvalid,
    SameBranch,
    BodyEmpty,
    BodyTooLong,
}

impl NewPullValidation {
    fn message(self) -> &'static str {
        match self {
            Self::TitleEmpty => words::validate_title_empty(),
            Self::TitleTooLong => words::validate_title_too_long(),
            Self::HeadEmpty => words::validate_head_empty(),
            Self::BaseEmpty => words::validate_base_empty(),
            Self::BranchInvalid => words::validate_branch_invalid(),
            Self::SameBranch => words::validate_same_branch(),
            Self::BodyEmpty => words::validate_body_empty(),
            Self::BodyTooLong => words::validate_body_too_long(),
        }
    }
}

fn valid_branch_ref(branch: &str) -> bool {
    !branch.is_empty()
        && !branch.starts_with('-')
        && !branch
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NewPullField {
    Title,
    Head,
    Base,
    Body,
}

impl NewPullField {
    fn next(self) -> Self {
        match self {
            Self::Title => Self::Head,
            Self::Head => Self::Base,
            Self::Base => Self::Body,
            Self::Body => Self::Title,
        }
    }
}

/// Pure draft and request state for the "New pull request" modal.
#[derive(Default)]
struct NewPullDraft {
    open: bool,
    title: LineInput,
    head: LineInput,
    base: LineInput,
    body: MultilineInput,
    pending: bool,
    /// Set after a create failure; cleared once the PR list refreshes.
    stale: bool,
    error: Option<String>,
}

impl NewPullDraft {
    fn validate(&self) -> Result<NewPullParams, NewPullValidation> {
        let title = self.title.text().trim().to_owned();
        if title.is_empty() {
            return Err(NewPullValidation::TitleEmpty);
        }
        if title.chars().count() > MAX_TITLE_CHARS {
            return Err(NewPullValidation::TitleTooLong);
        }
        let head = self.head.text().trim().to_owned();
        if head.is_empty() {
            return Err(NewPullValidation::HeadEmpty);
        }
        let base = self.base.text().trim().to_owned();
        if base.is_empty() {
            return Err(NewPullValidation::BaseEmpty);
        }
        if !valid_branch_ref(&head) || !valid_branch_ref(&base) {
            return Err(NewPullValidation::BranchInvalid);
        }
        if head == base {
            return Err(NewPullValidation::SameBranch);
        }
        let body = self.body.text();
        if body.trim().is_empty() {
            return Err(NewPullValidation::BodyEmpty);
        }
        if body.chars().count() > MAX_BODY_CHARS {
            return Err(NewPullValidation::BodyTooLong);
        }
        Ok(NewPullParams {
            base,
            head,
            title,
            body,
        })
    }

    fn can_submit(&self) -> bool {
        !self.pending && !self.stale && self.validate().is_ok()
    }

    fn begin_create(&mut self) -> Option<NewPullParams> {
        if self.pending || self.stale {
            return None;
        }
        let params = self.validate().ok()?;
        self.pending = true;
        self.error = None;
        Some(params)
    }

    fn finish_create(&mut self, result: Result<u64, String>) -> Option<u64> {
        self.pending = false;
        match result {
            Ok(number) => {
                self.title = LineInput::default();
                self.head = LineInput::default();
                self.base = LineInput::default();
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

/// Controller for the "New pull request" modal owned by [`super::pulls::ProjectPrs`].
pub(super) struct NewPullForm {
    draft: NewPullDraft,
    active: NewPullField,
    title_focus: FocusHandle,
    head_focus: FocusHandle,
    base_focus: FocusHandle,
    body_focus: FocusHandle,
    task: Option<Task<()>>,
}

impl NewPullForm {
    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            draft: NewPullDraft::default(),
            active: NewPullField::Title,
            title_focus: cx.focus_handle(),
            head_focus: cx.focus_handle(),
            base_focus: cx.focus_handle(),
            body_focus: cx.focus_handle(),
            task: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.draft = NewPullDraft::default();
        self.active = NewPullField::Title;
        self.task = None;
    }

    pub(super) fn is_open(&self) -> bool {
        self.draft.open
    }

    pub(super) fn open(
        &mut self,
        default_head: Option<&str>,
        default_base: &str,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) {
        if self.draft.head.text().trim().is_empty()
            && let Some(head) = default_head
            && !head.trim().is_empty()
        {
            self.draft.head = LineInput::new(head);
        }
        if self.draft.base.text().trim().is_empty() && !default_base.trim().is_empty() {
            self.draft.base = LineInput::new(default_base);
        }
        self.draft.open = true;
        self.active = NewPullField::Title;
        self.title_focus.focus(window, cx);
        cx.notify();
    }

    /// Closes the modal while preserving drafts, unless a create request is in flight.
    pub(super) fn close(&mut self) -> bool {
        if !self.draft.open || self.draft.pending {
            return false;
        }
        self.draft.open = false;
        true
    }

    pub(super) fn begin_create(&mut self) -> Option<NewPullParams> {
        self.draft.begin_create()
    }

    pub(super) fn set_task(&mut self, task: Task<()>) {
        self.task = Some(task);
    }

    pub(super) fn set_error(&mut self, error: String) {
        self.draft.error = Some(error);
    }

    pub(super) fn finish_create(&mut self, result: Result<u64, String>) -> Option<u64> {
        self.task = None;
        self.draft.finish_create(result)
    }

    pub(super) fn refreshed(&mut self) {
        self.draft.refreshed();
    }

    fn focus_field(
        &mut self,
        field: NewPullField,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) {
        self.active = field;
        let handle = match field {
            NewPullField::Title => &self.title_focus,
            NewPullField::Head => &self.head_focus,
            NewPullField::Base => &self.base_focus,
            NewPullField::Body => &self.body_focus,
        };
        handle.focus(window, cx);
    }

    fn key_line_field(
        &mut self,
        field: NewPullField,
        stroke: &Keystroke,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) -> bool {
        if self.draft.pending {
            return false;
        }
        let mods = stroke.modifiers;
        if (mods.control || mods.platform) && !mods.alt && stroke.key == "v" {
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                let single_line = text.replace(['\r', '\n'], " ");
                let input = match field {
                    NewPullField::Title => &mut self.draft.title,
                    NewPullField::Head => &mut self.draft.head,
                    NewPullField::Base => &mut self.draft.base,
                    NewPullField::Body => return false,
                };
                for ch in single_line.chars() {
                    if !ch.is_control() {
                        let s = ch.to_string();
                        input.key(&s, Some(&s));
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
            self.focus_field(field.next(), window, cx);
            cx.notify();
            return true;
        }
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        let outcome = match field {
            NewPullField::Title => self.draft.title.key(&stroke.key, typed),
            NewPullField::Head => self.draft.head.key(&stroke.key, typed),
            NewPullField::Base => self.draft.base.key(&stroke.key, typed),
            NewPullField::Body => return false,
        };
        match outcome {
            Outcome::Edited => {}
            // Never submit on Enter; move to the next field instead.
            Outcome::Submit => self.focus_field(field.next(), window, cx),
            Outcome::Cancel => {
                self.close();
            }
        }
        cx.notify();
        true
    }

    fn key_body(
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
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                self.draft.body.paste(&text);
                cx.notify();
            }
            return true;
        }
        if mods.control || mods.alt || mods.platform {
            return false;
        }
        if stroke.key == "tab" {
            self.focus_field(NewPullField::Title, window, cx);
            cx.notify();
            return true;
        }
        if stroke.key == "escape" {
            self.close();
            cx.notify();
            return true;
        }
        // Enter inserts a newline; never submits without an explicit click.
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        self.draft.body.key(&stroke.key, typed);
        cx.notify();
        true
    }

    fn render_line_input(
        &self,
        theme: &Theme,
        id: &'static str,
        field: NewPullField,
        input: &LineInput,
        focus: &FocusHandle,
        placeholder: &'static str,
        cx: &mut Context<ProjectView>,
    ) -> Stateful<Div> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let (before, after) = input.split();
        let empty = before.is_empty() && after.is_empty();
        let active = self.active == field && !self.draft.pending;
        let focus_click = focus.clone();

        div()
            .id(id)
            .track_focus(focus)
            .w_full()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if active { c.accent } else { c.line }))
            .cursor_text()
            .text_size(px(s.text_label))
            .text_color(hsla(c.text))
            .map(|el| {
                if empty {
                    el.when(active, |el| {
                        el.child(div().text_color(hsla(c.accent)).child("▏"))
                    })
                    .child(div().text_color(hsla(c.faint)).child(placeholder))
                } else if active {
                    el.child(before)
                        .child(div().text_color(hsla(c.accent)).child("▏"))
                        .child(after)
                } else {
                    el.child(format!("{before}{after}"))
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |view, _, window, cx| {
                    view.prs.new_form.active = field;
                    focus_click.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                if view
                    .prs
                    .new_form
                    .key_line_field(field, &event.keystroke, window, cx)
                {
                    if !view.prs.new_form.is_open() {
                        view.focus(window, cx);
                    }
                    cx.stop_propagation();
                }
            }))
    }

    pub(super) fn render(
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
        let validation = self.draft.validate().err();
        let can_create = has_repo && self.draft.can_submit();

        let title_input = self.render_line_input(
            theme,
            "new-pr-title",
            NewPullField::Title,
            &self.draft.title,
            &self.title_focus,
            words::title_placeholder(),
            cx,
        );

        let head_input = self.render_line_input(
            theme,
            "new-pr-head",
            NewPullField::Head,
            &self.draft.head,
            &self.head_focus,
            words::head_placeholder(),
            cx,
        );

        let base_input = self.render_line_input(
            theme,
            "new-pr-base",
            NewPullField::Base,
            &self.draft.base,
            &self.base_focus,
            words::base_placeholder(),
            cx,
        );

        let branch_row = div()
            .w_full()
            .flex()
            .items_end()
            .gap(px(s.pad_small))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(words::head_label()),
                    )
                    .child(head_input),
            )
            .child(
                div()
                    .flex_none()
                    .pb(px(s.tiny + 2.0))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child("→"),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.muted))
                            .child(words::base_label()),
                    )
                    .child(base_input),
            );

        let (body_before, body_after) = self.draft.body.split();
        let body_empty = self.draft.body.is_empty();
        let body_active = self.active == NewPullField::Body && !pending;
        let body_focus = self.body_focus.clone();
        let body_input = div()
            .id("new-pr-body")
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
                    view.prs.new_form.active = NewPullField::Body;
                    body_focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                if view.prs.new_form.key_body(&event.keystroke, window, cx) {
                    if !view.prs.new_form.is_open() {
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

        let cancel_btn = button(theme, "new-pr-cancel", words::cancel(), false)
            .when(pending, |el| {
                el.cursor_default().opacity(theme.opacity.stopped)
            })
            .when(!pending, |el| {
                el.on_click(cx.listener(|view, _, window, cx| {
                    view.prs.new_form.close();
                    view.focus(window, cx);
                    cx.notify();
                }))
            });

        let create_btn = button(theme, "new-pr-create", create_label, true)
            .when(!can_create, |el| {
                el.cursor_default().opacity(theme.opacity.stopped)
            })
            .when(can_create, |el| {
                el.on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    view.prs.submit_new_pull(&view.repo, cx);
                }))
            });

        let validation_note = validation.map(|issue| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.muted))
                .child(issue.message())
        });

        let card = modal_card(theme, s.dialog_width)
            .max_w_full()
            .max_h_full()
            .overflow_hidden()
            .child(modal_title(theme, words::new_pull()))
            .child(title_input)
            .child(branch_row)
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(words::branch_hint()),
            )
            .child(body_input)
            .children(validation_note)
            .children(self.draft.error.as_deref().map(|error| {
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.warn))
                    .child(words::create_failed(error))
            }))
            .child(modal_buttons(theme).child(cancel_btn).child(create_btn));

        Some(
            modal_backdrop(theme, "new-pr-modal")
                .occlude()
                .p(px(s.pad))
                .child(card),
        )
    }
}

/// Destructive or state-changing PR action requiring explicit confirmation and revalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PullActionKind {
    Close,
    Merge,
    Squash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingPullWrite {
    Comment,
    Close,
    Merge,
    Squash,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum PullWriteError {
    Comment(String),
    Close(String),
    Merge(String),
    Squash(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingConfirm {
    kind: PullActionKind,
    expected_sha: String,
    head_ref: String,
    base_ref: String,
}

fn short_sha(sha: &str) -> String {
    sha.chars().take(7).collect()
}

fn is_full_sha(sha: &str) -> bool {
    sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Revalidates a freshly loaded GitHub PR detail against the reviewed head commit SHA and merge
/// eligibility before executing Close, Merge, or Squash.
pub(super) fn revalidate_pull_action(
    fresh: &github::PullDetail,
    expected_sha: &str,
    kind: PullActionKind,
    merge_options: Option<&github::MergeOptions>,
) -> Result<(), String> {
    if !fresh.pull.state.eq_ignore_ascii_case("OPEN") {
        return Err(words::err_not_open(&fresh.pull.state));
    }
    if !is_full_sha(expected_sha) {
        return Err(words::err_missing_sha().to_owned());
    }
    if !fresh.pull.head_ref_oid.eq_ignore_ascii_case(expected_sha) {
        return Err(words::err_head_changed(
            &short_sha(expected_sha),
            &short_sha(&fresh.pull.head_ref_oid),
        ));
    }
    if matches!(kind, PullActionKind::Merge | PullActionKind::Squash) {
        if fresh.pull.is_draft || fresh.merge_state_status.eq_ignore_ascii_case("DRAFT") {
            return Err(words::err_draft().to_owned());
        }
        if fresh.mergeable.eq_ignore_ascii_case("CONFLICTING")
            || fresh.merge_state_status.eq_ignore_ascii_case("DIRTY")
        {
            return Err(words::err_conflicting().to_owned());
        }
        if fresh.merge_state_status.eq_ignore_ascii_case("BLOCKED") {
            return Err(words::err_blocked().to_owned());
        }
        if let Some(opts) = merge_options {
            match kind {
                PullActionKind::Merge if !opts.allow_merge_commit => {
                    return Err(words::err_merge_disabled().to_owned());
                }
                PullActionKind::Squash if !opts.allow_squash_merge => {
                    return Err(words::err_squash_disabled().to_owned());
                }
                _ => {}
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct PullDraft {
    comment: MultilineInput,
    confirm: Option<PendingConfirm>,
    pending: Option<PendingPullWrite>,
    /// Set after a write failure; cleared once the PR detail refreshes.
    stale: bool,
    error: Option<PullWriteError>,
}

/// Pure per-PR state machine for general comments and confirmed close/merge/squash actions.
#[derive(Default)]
struct PullActionMap(HashMap<u64, PullDraft>);

impl PullActionMap {
    fn key_comment(&mut self, number: u64, key: &str, typed: Option<&str>) {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() {
            return;
        }
        entry.comment.key(key, typed);
    }

    fn paste_comment(&mut self, number: u64, text: &str) {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() {
            return;
        }
        entry.comment.paste(text);
    }

    fn begin_comment(&mut self, number: u64) -> Option<String> {
        let entry = self.0.get_mut(&number)?;
        if entry.pending.is_some() || entry.stale {
            return None;
        }
        let body = entry.comment.text();
        if body.trim().is_empty() {
            return None;
        }
        entry.confirm = None;
        entry.pending = Some(PendingPullWrite::Comment);
        entry.error = None;
        Some(body)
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
                entry.error = Some(PullWriteError::Comment(error));
                false
            }
        }
    }

    fn request_confirm(
        &mut self,
        number: u64,
        kind: PullActionKind,
        detail: &PullDetailData,
    ) -> bool {
        let entry = self.0.entry(number).or_default();
        if entry.pending.is_some() || entry.stale {
            return false;
        }
        match detail.pull.state {
            PullState::Open => {}
            PullState::Draft if kind == PullActionKind::Close => {}
            PullState::Draft | PullState::Merged | PullState::Closed => return false,
        }
        entry.confirm = Some(PendingConfirm {
            kind,
            expected_sha: detail.pull.head_oid.clone(),
            head_ref: detail.pull.head_ref.clone(),
            base_ref: detail.pull.base_ref.clone(),
        });
        entry.error = None;
        true
    }

    fn cancel_confirm(&mut self, number: u64) -> bool {
        self.0
            .get_mut(&number)
            .and_then(|entry| entry.confirm.take())
            .is_some()
    }

    fn begin_confirmed_action(&mut self, number: u64) -> Option<(PullActionKind, String)> {
        let entry = self.0.get_mut(&number)?;
        if entry.pending.is_some() || entry.stale {
            return None;
        }
        let confirm = entry.confirm.take()?;
        entry.pending = Some(match confirm.kind {
            PullActionKind::Close => PendingPullWrite::Close,
            PullActionKind::Merge => PendingPullWrite::Merge,
            PullActionKind::Squash => PendingPullWrite::Squash,
        });
        entry.error = None;
        Some((confirm.kind, confirm.expected_sha))
    }

    fn finish_action(
        &mut self,
        number: u64,
        kind: PullActionKind,
        result: Result<(), String>,
    ) -> bool {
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
                entry.error = Some(match kind {
                    PullActionKind::Close => PullWriteError::Close(error),
                    PullActionKind::Merge => PullWriteError::Merge(error),
                    PullActionKind::Squash => PullWriteError::Squash(error),
                });
                false
            }
        }
    }

    fn set_error(&mut self, number: u64, error: PullWriteError) {
        let entry = self.0.entry(number).or_default();
        entry.confirm = None;
        entry.error = Some(error);
    }

    fn refreshed(&mut self, number: u64, fresh_head_oid: Option<&str>, is_open: bool) {
        if let Some(entry) = self.0.get_mut(&number) {
            entry.stale = false;
            if let Some(confirm) = &entry.confirm {
                let head_mismatch = fresh_head_oid
                    .is_some_and(|oid| !oid.eq_ignore_ascii_case(&confirm.expected_sha));
                if !is_open || head_mismatch {
                    entry.confirm = None;
                }
            }
        }
    }

    fn refreshed_all(&mut self) {
        for entry in self.0.values_mut() {
            entry.stale = false;
        }
    }
}

/// Controller for general PR comments and confirmed close/merge/squash actions.
pub(super) struct PullActions {
    map: PullActionMap,
    comment_focus: FocusHandle,
    comment_active: bool,
    tasks: HashMap<u64, Task<()>>,
}

impl PullActions {
    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            map: PullActionMap::default(),
            comment_focus: cx.focus_handle(),
            comment_active: false,
            tasks: HashMap::new(),
        }
    }

    pub(super) fn reset(&mut self) {
        self.map = PullActionMap::default();
        self.comment_active = false;
        self.tasks.clear();
    }

    pub(super) fn blur_comment(&mut self) {
        self.comment_active = false;
    }

    pub(super) fn cancel_confirm(&mut self, number: u64) -> bool {
        self.map.cancel_confirm(number)
    }

    pub(super) fn begin_comment(&mut self, number: u64) -> Option<String> {
        self.map.begin_comment(number)
    }

    pub(super) fn begin_confirmed_action(
        &mut self,
        number: u64,
    ) -> Option<(PullActionKind, String)> {
        self.map.begin_confirmed_action(number)
    }

    pub(super) fn set_task(&mut self, number: u64, task: Task<()>) {
        self.tasks.insert(number, task);
    }

    pub(super) fn set_comment_error(&mut self, number: u64, error: String) {
        self.map.set_error(number, PullWriteError::Comment(error));
    }

    pub(super) fn finish_comment(&mut self, number: u64, result: Result<(), String>) -> bool {
        self.tasks.remove(&number);
        self.map.finish_comment(number, result)
    }

    pub(super) fn finish_action(
        &mut self,
        number: u64,
        kind: PullActionKind,
        result: Result<(), String>,
    ) -> bool {
        self.tasks.remove(&number);
        self.map.finish_action(number, kind, result)
    }

    pub(super) fn refreshed(&mut self, number: u64, fresh_head_oid: Option<&str>, is_open: bool) {
        self.map.refreshed(number, fresh_head_oid, is_open);
    }

    pub(super) fn refreshed_all(&mut self) {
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
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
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

    pub(super) fn render(
        &self,
        theme: &Theme,
        detail: &PullDetailData,
        has_repo: bool,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let number = detail.pull.number;
        let state = detail.pull.state;
        let entry = self.map.0.get(&number);
        let (before, after) = entry.map(|entry| entry.comment.split()).unwrap_or_default();
        let empty = entry.is_none_or(|entry| entry.comment.is_empty());
        let blank = entry.is_none_or(|entry| entry.comment.text().trim().is_empty());
        let pending = entry.and_then(|entry| entry.pending);
        let stale = entry.is_some_and(|entry| entry.stale);
        let confirm = entry.and_then(|entry| entry.confirm.as_ref());
        let error = entry.and_then(|entry| entry.error.as_ref());
        let active = self.comment_active && pending.is_none();

        let focus = self.comment_focus.clone();
        let reply_box = div()
            .id(("pr-comment-input", number))
            .track_focus(&self.comment_focus)
            .w_full()
            .min_h(px(COMMENT_MIN_HEIGHT))
            .max_h(px(COMMENT_MAX_HEIGHT))
            .overflow_y_scroll()
            .p(px(s.pad_small))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if active { c.accent } else { c.line }))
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
                    view.prs.actions.comment_active = true;
                    focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(move |view, event: &KeyDownEvent, window, cx| {
                if view.prs.actions.key_comment(number, &event.keystroke, cx) {
                    if !view.prs.actions.comment_active {
                        view.focus(window, cx);
                    }
                    cx.stop_propagation();
                }
            }));

        let error_banner = error.map(|error| {
            let text = match error {
                PullWriteError::Comment(msg) => words::comment_failed(msg),
                PullWriteError::Close(msg) => words::close_failed(msg),
                PullWriteError::Merge(msg) => words::merge_failed(msg),
                PullWriteError::Squash(msg) => words::squash_failed(msg),
            };
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.warn))
                .child(text)
        });

        let controls = if let Some(confirm) = confirm {
            let sha = short_sha(&confirm.expected_sha);
            let (prompt, confirm_label) = match confirm.kind {
                PullActionKind::Close => (
                    words::close_confirm(number, &sha),
                    words::close_confirm_button(),
                ),
                PullActionKind::Merge => (
                    words::merge_confirm(number, &confirm.head_ref, &confirm.base_ref, &sha),
                    words::merge_confirm_button(),
                ),
                PullActionKind::Squash => (
                    words::squash_confirm(number, &confirm.head_ref, &confirm.base_ref, &sha),
                    words::squash_confirm_button(),
                ),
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
                        .flex_1()
                        .min_w_0()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(prompt),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .child(
                            button(
                                theme,
                                ("pr-confirm-cancel", number),
                                words::cancel(),
                                false,
                            )
                            .on_click(cx.listener(
                                move |view, _, window, cx| {
                                    view.prs.actions.cancel_confirm(number);
                                    view.focus(window, cx);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            button(theme, ("pr-confirm-ok", number), confirm_label, true).on_click(
                                cx.listener(move |view, _, window, cx| {
                                    view.prs.actions.blur_comment();
                                    view.focus(window, cx);
                                    view.prs.confirm_pull_action(number, &view.repo, cx);
                                }),
                            ),
                        ),
                )
        } else {
            let can_comment = has_repo && pending.is_none() && !stale && !blank;
            let show_state_actions = matches!(state, PullState::Open | PullState::Draft);
            let can_close = has_repo && show_state_actions && pending.is_none() && !stale;
            let can_merge = has_repo && state == PullState::Open && pending.is_none() && !stale;

            let comment_label = if pending == Some(PendingPullWrite::Comment) {
                words::commenting()
            } else {
                words::comment()
            };
            let close_label = if pending == Some(PendingPullWrite::Close) {
                words::closing()
            } else {
                words::close()
            };
            let merge_label = if pending == Some(PendingPullWrite::Merge) {
                words::merging()
            } else {
                words::merge_commit()
            };
            let squash_label = if pending == Some(PendingPullWrite::Squash) {
                words::squashing()
            } else {
                words::squash_and_merge()
            };

            let comment_btn = button(theme, ("pr-comment", number), comment_label, false)
                .when(!can_comment, |el| {
                    el.cursor_default().opacity(theme.opacity.stopped)
                })
                .when(can_comment, |el| {
                    el.on_click(cx.listener(move |view, _, window, cx| {
                        view.prs.actions.blur_comment();
                        view.focus(window, cx);
                        view.prs.submit_comment(number, &view.repo, cx);
                    }))
                });

            let detail_for_close = detail.clone();
            let detail_for_merge = detail.clone();
            let detail_for_squash = detail.clone();

            let state_buttons = show_state_actions.then(|| {
                let close_btn = button(theme, ("pr-close", number), close_label, false)
                    .when(!can_close, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(can_close, |el| {
                        el.on_click(cx.listener(move |view, _, window, cx| {
                            view.prs.actions.blur_comment();
                            view.focus(window, cx);
                            view.prs.actions.map.request_confirm(
                                number,
                                PullActionKind::Close,
                                &detail_for_close,
                            );
                            cx.notify();
                        }))
                    });
                let merge_btn = button(theme, ("pr-merge", number), merge_label, false)
                    .when(!can_merge, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(can_merge, |el| {
                        el.on_click(cx.listener(move |view, _, window, cx| {
                            view.prs.actions.blur_comment();
                            view.focus(window, cx);
                            view.prs.actions.map.request_confirm(
                                number,
                                PullActionKind::Merge,
                                &detail_for_merge,
                            );
                            cx.notify();
                        }))
                    });
                let squash_btn = button(theme, ("pr-squash", number), squash_label, true)
                    .when(!can_merge, |el| {
                        el.cursor_default().opacity(theme.opacity.stopped)
                    })
                    .when(can_merge, |el| {
                        el.on_click(cx.listener(move |view, _, window, cx| {
                            view.prs.actions.blur_comment();
                            view.focus(window, cx);
                            view.prs.actions.map.request_confirm(
                                number,
                                PullActionKind::Squash,
                                &detail_for_squash,
                            );
                            cx.notify();
                        }))
                    });

                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(close_btn)
                    .child(merge_btn)
                    .child(squash_btn)
            });

            div()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(s.pad_small))
                .child(comment_btn)
                .children(state_buttons)
        };

        div()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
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
    use crate::state::project_pulls::{CheckSummary, PullSummary};

    const SHA_A: &str = "0123456789abcdef0123456789abcdef01234567";
    const SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba98";

    fn sample_detail_data(state: PullState, head_oid: &str) -> PullDetailData {
        PullDetailData {
            pull: PullSummary {
                number: 42,
                title: "Fix diff".to_owned(),
                state,
                url: "https://github.com/example/repo/pull/42".to_owned(),
                author: Some("alice".to_owned()),
                base_ref: "main".to_owned(),
                head_ref: "feat/fix".to_owned(),
                head_oid: head_oid.to_owned(),
                updated_at: "2026-03-01T10:00:00Z".to_owned(),
                checks: None,
            },
            body: "Details".to_owned(),
            mergeable: "MERGEABLE".to_owned(),
            merge_state_status: "CLEAN".to_owned(),
            review_decision: Some("APPROVED".to_owned()),
            changed_files: 1,
            files: Vec::new(),
            comments: Vec::new(),
            reviews: Vec::new(),
            checks: Vec::new(),
            check_summary: CheckSummary::default(),
        }
    }

    fn raw_github_detail(
        state: &str,
        is_draft: bool,
        head_oid: &str,
        mergeable: &str,
        merge_state_status: &str,
    ) -> github::PullDetail {
        github::PullDetail {
            pull: github::Pull {
                number: 42,
                title: "Fix diff".to_owned(),
                state: state.to_owned(),
                url: "https://github.com/example/repo/pull/42".to_owned(),
                author: None,
                is_draft,
                base_ref_name: "main".to_owned(),
                head_ref_name: "feat/fix".to_owned(),
                head_ref_oid: head_oid.to_owned(),
                updated_at: "2026-03-01T10:00:00Z".to_owned(),
            },
            body: "Details".to_owned(),
            mergeable: mergeable.to_owned(),
            merge_state_status: merge_state_status.to_owned(),
            review_decision: None,
            changed_files: 1,
            files: Vec::new(),
            comments: Vec::new(),
            reviews: Vec::new(),
            status_check_rollup: Vec::new(),
        }
    }

    #[test]
    fn new_pull_draft_validates_fields_and_preserves_draft_on_failure() {
        let mut draft = NewPullDraft {
            open: true,
            ..Default::default()
        };
        assert_eq!(draft.validate(), Err(NewPullValidation::TitleEmpty));

        draft.title = LineInput::new("Add PR actions");
        assert_eq!(draft.validate(), Err(NewPullValidation::HeadEmpty));

        draft.head = LineInput::new("main");
        assert_eq!(draft.validate(), Err(NewPullValidation::BaseEmpty));

        draft.base = LineInput::new("main");
        assert_eq!(draft.validate(), Err(NewPullValidation::SameBranch));

        draft.head = LineInput::new("bad branch");
        assert_eq!(draft.validate(), Err(NewPullValidation::BranchInvalid));

        draft.head = LineInput::new("feat/pr-actions");
        assert_eq!(draft.validate(), Err(NewPullValidation::BodyEmpty));

        draft.body.paste("Implements comment, create, close, merge, squash.");
        let params = draft.begin_create().unwrap();
        assert_eq!(params.head, "feat/pr-actions");
        assert_eq!(params.base, "main");
        assert_eq!(params.title, "Add PR actions");
        // Cannot submit twice while pending.
        assert_eq!(draft.begin_create(), None);

        // Failure keeps draft and blocks retry until list refreshes.
        assert_eq!(draft.finish_create(Err("network".into())), None);
        assert!(draft.open);
        assert_eq!(draft.title.text(), "Add PR actions");
        assert_eq!(draft.head.text(), "feat/pr-actions");
        assert_eq!(draft.base.text(), "main");
        assert!(!draft.body.is_empty());
        assert_eq!(draft.begin_create(), None);

        draft.refreshed();
        assert!(draft.begin_create().is_some());
        assert_eq!(draft.finish_create(Ok(99)), Some(99));
        assert!(!draft.open);
        assert!(draft.title.text().is_empty());
        assert!(draft.body.is_empty());
    }

    #[test]
    fn comment_keeps_draft_on_failure_and_clears_on_success() {
        let mut map = PullActionMap::default();
        assert_eq!(map.begin_comment(42), None);
        map.paste_comment(42, "Looks solid");
        assert_eq!(map.begin_comment(42).as_deref(), Some("Looks solid"));
        // Frozen while in flight.
        map.paste_comment(42, " extra");
        assert_eq!(map.begin_comment(42), None);

        assert!(!map.finish_comment(42, Err("timeout".into())));
        assert_eq!(map.0[&42].comment.text(), "Looks solid");
        // Must refresh before retrying.
        assert_eq!(map.begin_comment(42), None);

        map.refreshed(42, Some(SHA_A), true);
        assert_eq!(map.begin_comment(42).as_deref(), Some("Looks solid"));
        assert!(map.finish_comment(42, Ok(())));
        assert!(map.0[&42].comment.is_empty());
    }

    #[test]
    fn close_merge_squash_require_confirm_and_invalidate_when_head_changes() {
        let mut map = PullActionMap::default();
        let open_detail = sample_detail_data(PullState::Open, SHA_A);
        let draft_detail = sample_detail_data(PullState::Draft, SHA_A);

        // Cannot act without explicit confirmation.
        assert_eq!(map.begin_confirmed_action(42), None);

        // Draft allows close, but not merge or squash.
        assert!(!map.request_confirm(42, PullActionKind::Merge, &draft_detail));
        assert!(!map.request_confirm(42, PullActionKind::Squash, &draft_detail));
        assert!(map.request_confirm(42, PullActionKind::Close, &draft_detail));
        assert!(map.cancel_confirm(42));

        // Open allows squash, and head change during refresh invalidates confirmation.
        assert!(map.request_confirm(42, PullActionKind::Squash, &open_detail));
        map.refreshed(42, Some(SHA_B), true);
        assert_eq!(map.begin_confirmed_action(42), None);

        // Re-requesting and confirming succeeds once.
        assert!(map.request_confirm(42, PullActionKind::Merge, &open_detail));
        assert_eq!(
            map.begin_confirmed_action(42),
            Some((PullActionKind::Merge, SHA_A.to_owned()))
        );
        assert_eq!(map.begin_confirmed_action(42), None);
        assert!(map.finish_action(42, PullActionKind::Merge, Ok(())));
    }

    #[test]
    fn revalidate_pull_action_enforces_state_head_sha_and_eligibility() {
        let opts = github::MergeOptions {
            allow_merge_commit: true,
            allow_squash_merge: true,
        };
        let clean = raw_github_detail("OPEN", false, SHA_A, "MERGEABLE", "CLEAN");
        assert!(revalidate_pull_action(&clean, SHA_A, PullActionKind::Merge, Some(&opts)).is_ok());
        assert!(revalidate_pull_action(&clean, SHA_A, PullActionKind::Squash, Some(&opts)).is_ok());
        assert!(revalidate_pull_action(&clean, SHA_A, PullActionKind::Close, None).is_ok());

        // Head SHA mismatch rejected for close and merge.
        assert!(revalidate_pull_action(&clean, SHA_B, PullActionKind::Close, None).is_err());
        assert!(revalidate_pull_action(&clean, SHA_B, PullActionKind::Merge, Some(&opts)).is_err());

        // Closed / merged PR rejected.
        let closed = raw_github_detail("CLOSED", false, SHA_A, "MERGEABLE", "CLEAN");
        assert!(revalidate_pull_action(&closed, SHA_A, PullActionKind::Close, None).is_err());

        // Draft, conflicting, blocked rejected for merge/squash.
        let draft = raw_github_detail("OPEN", true, SHA_A, "MERGEABLE", "DRAFT");
        assert!(revalidate_pull_action(&draft, SHA_A, PullActionKind::Close, None).is_ok());
        assert!(revalidate_pull_action(&draft, SHA_A, PullActionKind::Merge, Some(&opts)).is_err());

        let conflicting = raw_github_detail("OPEN", false, SHA_A, "CONFLICTING", "DIRTY");
        assert!(
            revalidate_pull_action(&conflicting, SHA_A, PullActionKind::Squash, Some(&opts))
                .is_err()
        );

        let blocked = raw_github_detail("OPEN", false, SHA_A, "MERGEABLE", "BLOCKED");
        assert!(
            revalidate_pull_action(&blocked, SHA_A, PullActionKind::Merge, Some(&opts)).is_err()
        );

        // Disabled merge method rejected.
        let no_squash = github::MergeOptions {
            allow_merge_commit: true,
            allow_squash_merge: false,
        };
        assert!(
            revalidate_pull_action(&clean, SHA_A, PullActionKind::Squash, Some(&no_squash))
                .is_err()
        );
        assert!(
            revalidate_pull_action(&clean, SHA_A, PullActionKind::Merge, Some(&no_squash)).is_ok()
        );
    }
}
