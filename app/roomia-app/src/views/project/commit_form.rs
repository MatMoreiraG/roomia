//! Commit form and preview modal for the Project tab's Changes sub-tab.
//!
//! Prepares a [`CommitPlan`] off-thread from the exact checked rows, shows the commit message and
//! bounded diff for review, then commits once through [`project_git::commit::execute`] (workspace
//! lock, hooks, and signing). Failures and conflicts are shown without destructive recovery, and
//! the draft message is kept on failure.

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};

use gpui::{
    AnyElement, ClipboardItem, Context, Div, FocusHandle, FontWeight, HighlightStyle, KeyDownEvent,
    ListHorizontalSizingBehavior, MouseButton, MouseDownEvent, ParentElement, SharedString,
    Stateful, Styled, StyledText, Task, UniformListScrollHandle, Window, div, prelude::*, px,
    uniform_list,
};
use roomia_core::{
    project_git::{
        DEFAULT_MAX_DIFF_BYTES, WorkingTreeChanges,
        commit::{self, CommitResult},
        commit_plan::{self, CommitPlan},
    },
    room::Room,
};

use super::{
    ProjectView,
    commit_detail::{ParsedDiff, parse_diff, render_diff_rows, render_truncated_banner},
    commit_message::{self, CommitDraft, DraftUpdate},
    file_view::Code,
};
use crate::{
    state::{
        composer::{ComposerAction, ComposerState, KeyModifiers},
        line_input,
        project_changes::{self as state, ChangeSection},
        project_commits::short_sha,
        project_file,
    },
    theme::Theme,
    views::widgets::{
        button, hsla, modal_backdrop, modal_buttons, modal_card, modal_title, no_ligatures,
    },
};

/// Minimum height of the multiline commit message box.
const INPUT_MIN_HEIGHT: f32 = 64.0;
/// Maximum height of the multiline commit message box before scrolling.
const INPUT_MAX_HEIGHT: f32 = 120.0;
/// Height of the error or warning list before it scrolls.
const REASON_MAX_HEIGHT: f32 = 220.0;
/// Maximum height of the selected file list in the preview modal.
const PATHS_MAX_HEIGHT: f32 = 96.0;
/// Height of the diff preview viewport in the preview modal.
const PREVIEW_DIFF_HEIGHT: f32 = 240.0;
/// Selection highlight alpha in the commit message box.
const SELECTION_ALPHA: f32 = 0.30;

mod labels {
    use roomia_i18n::t;

    pub fn commit() -> &'static str {
        t("changes.commit", "Commit")
    }
    pub fn binary_notice() -> &'static str {
        t("changes.commit_binary", "Binary changes — diff not shown.")
    }
    pub fn cancel() -> &'static str {
        t("changes.commit_cancel", "Cancel")
    }
    pub fn close() -> &'static str {
        t("changes.commit_close", "Close")
    }
    pub fn committed(sha: &str) -> String {
        t("changes.commit_committed", "Committed {sha}").replace("{sha}", sha)
    }
    pub fn committed_warnings(sha: &str) -> String {
        t(
            "changes.commit_committed_warnings",
            "Committed {sha}, with warnings (do not retry):",
        )
        .replace("{sha}", sha)
    }
    pub fn committing() -> &'static str {
        t("changes.commit_committing", "Committing…")
    }
    pub fn confirm() -> &'static str {
        t("changes.commit_confirm", "Confirm commit")
    }
    pub fn conflicts() -> &'static str {
        t(
            "changes.commit_conflicts",
            "Resolve conflicts before committing.",
        )
    }
    pub fn diff_empty() -> &'static str {
        t("changes.commit_diff_empty", "No text diff to preview.")
    }
    pub fn diff_label() -> &'static str {
        t("changes.commit_diff_label", "Selected changes")
    }
    pub fn diff_truncated(limit: &str) -> String {
        t(
            "changes.commit_diff_truncated",
            "Preview diff truncated at {limit}.",
        )
        .replace("{limit}", limit)
    }
    pub fn failed() -> &'static str {
        t(
            "changes.commit_failed",
            "Commit failed. Your message was kept.",
        )
    }
    pub fn files_title(count: usize) -> String {
        if count == 1 {
            t("changes.commit_files_one", "Commit 1 file").to_owned()
        } else {
            t("changes.commit_files_many", "Commit {count} files")
                .replace("{count}", &count.to_string())
        }
    }
    pub fn message_label() -> &'static str {
        t("changes.commit_message_label", "Commit message")
    }
    pub fn placeholder() -> &'static str {
        t("changes.commit_placeholder", "Commit message")
    }
    pub fn preparing() -> &'static str {
        t("changes.commit_preparing", "Preparing commit preview…")
    }
}

/// Prepared commit waiting for the user's single confirmation click.
struct PreparedCommit {
    room: Room,
    plan: CommitPlan,
    message: String,
    parsed_diff: ParsedDiff,
    diff_scroll: UniformListScrollHandle,
}

enum Phase {
    Idle,
    /// Preparing the [`CommitPlan`] off-thread against the checked rows.
    Preparing {
        message: String,
        count: usize,
    },
    /// Previewing the exact message and selected tree diff; ready to commit once.
    Ready(Box<PreparedCommit>),
    /// Executing the commit once; cannot be cancelled or re-triggered.
    Committing,
    /// Commit succeeded (HEAD moved), but post-commit hooks or index reconciliation warned.
    CommittedWithWarnings {
        oid: String,
        warnings: Vec<String>,
    },
    /// Preparation or execution failed; the draft message is preserved.
    Failed(String),
}

/// Controller for the Changes sub-tab's commit message box, preview modal, and guarded commit.
pub(super) struct CommitForm {
    message: ComposerState,
    input_focus: FocusHandle,
    phase: Phase,
    /// In-flight prepare or commit task.
    task: Option<Task<()>>,
    /// Brief non-modal confirmation shown after a clean commit or an applied leader draft.
    notice: Option<String>,
    /// Counts changes to `message`, so a leader draft never replaces later typing.
    edit_version: u64,
    /// "Ask the leader to write it" request.
    pub(super) draft: CommitDraft,
}

impl CommitForm {
    pub(super) fn new(cx: &mut Context<ProjectView>) -> Self {
        Self {
            message: ComposerState::new(),
            input_focus: cx.focus_handle(),
            phase: Phase::Idle,
            task: None,
            notice: None,
            edit_version: 0,
            draft: CommitDraft::default(),
        }
    }

    /// Resets everything when switching to another workspace.
    pub(super) fn reset(&mut self) {
        self.message = ComposerState::new();
        self.phase = Phase::Idle;
        self.task = None;
        self.notice = None;
        self.draft.reset();
    }

    /// Called when the Changes sub-tab leaves the screen. Keeps a running commit so it finishes
    /// and reports its result, and preserves the draft message.
    pub(super) fn on_hide(&mut self) {
        if !matches!(self.phase, Phase::Committing) {
            self.phase = Phase::Idle;
            self.task = None;
        }
        self.draft.on_hide();
    }

    pub(super) fn is_modal_open(&self) -> bool {
        !matches!(self.phase, Phase::Idle) || self.draft.is_modal_open()
    }

    /// Closes the modal unless a commit is actively executing.
    pub(super) fn close_modal(&mut self, cx: &mut Context<ProjectView>) {
        self.draft.close_modal(cx);
        if !matches!(self.phase, Phase::Idle | Phase::Committing) {
            self.phase = Phase::Idle;
            self.task = None;
            cx.notify();
        }
    }

    /// Opens the review of the checked files' diff before asking the leader for a message.
    pub(super) fn start_draft(
        &mut self,
        state: &state::ProjectChanges,
        room_dir: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        self.notice = None;
        self.draft.start_prepare(state, room_dir, cx);
    }

    pub(super) fn confirm_draft_send(
        &mut self,
        room: Option<PathBuf>,
        cx: &mut Context<ProjectView>,
    ) {
        self.draft.confirm_send(room, self.edit_version, cx);
    }

    /// Applies a leader request update. The draft goes into the message box only if the box is
    /// empty and untouched since the request was sent.
    pub(super) fn apply_draft_update(&mut self, generation: u64, update: DraftUpdate) -> bool {
        let can_apply = matches!(self.phase, Phase::Idle) && self.message.text().trim().is_empty();
        let (changed, draft) =
            self.draft
                .apply_update(generation, update, self.edit_version, can_apply);
        if let Some(draft) = draft {
            self.set_draft_message(draft);
        }
        changed
    }

    /// Replaces the message with a kept draft, on the person's explicit request.
    pub(super) fn apply_deferred_draft(&mut self, cx: &mut Context<ProjectView>) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        if let Some(draft) = self.draft.take_deferred() {
            self.set_draft_message(draft);
            cx.notify();
        }
    }

    fn set_draft_message(&mut self, draft: String) {
        self.message.set_text(draft);
        self.edit_version = self.edit_version.wrapping_add(1);
        self.notice = Some(commit_message::labels::ready().to_owned());
    }

    /// Builds a [`CommitPlan`] off-thread from the exact checked rows and opens the preview modal.
    pub(super) fn start_preview(
        &mut self,
        state: &state::ProjectChanges,
        room_dir: PathBuf,
        cx: &mut Context<ProjectView>,
    ) {
        if !matches!(self.phase, Phase::Idle) {
            return;
        }
        let message = self.message.text().to_owned();
        if message.trim().is_empty() || state.checked_count() == 0 || has_conflicts(state) {
            return;
        }
        let selected = selected_changes(state);
        let count = state.checked_count();
        self.notice = None;
        self.phase = Phase::Preparing {
            message: message.clone(),
            count,
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let prepared = cx
                .background_spawn(async move {
                    let room = Room::open(&room_dir)?;
                    let plan = commit_plan::prepare(&room, &selected)?;
                    Ok::<_, anyhow::Error>((room, plan))
                })
                .await
                .map_err(|error| format!("{error:#}"));
            this.update(cx, |view, cx| {
                view.changes.commit.finish_prepare(message, prepared);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn finish_prepare(&mut self, message: String, result: Result<(Room, CommitPlan), String>) {
        if !matches!(self.phase, Phase::Preparing { .. }) {
            return;
        }
        self.task = None;
        self.phase = match result {
            Ok((room, plan)) => {
                let parsed_diff = parse_diff(plan.diff());
                Phase::Ready(Box::new(PreparedCommit {
                    room,
                    plan,
                    message,
                    parsed_diff,
                    diff_scroll: UniformListScrollHandle::new(),
                }))
            }
            Err(error) => Phase::Failed(error),
        };
    }

    /// Consumes `Phase::Ready` and executes the commit exactly once off-thread.
    fn confirm_commit(&mut self, cx: &mut Context<ProjectView>) {
        let Some(prepared) = self.take_ready() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    commit::execute(&prepared.room, &prepared.plan, &prepared.message)
                        .map_err(|error| format!("{error:#}"))
                })
                .await;
            this.update(cx, |view, cx| {
                view.changes.commit.finish_commit(result);
                // Refresh Changes, Commits, and the repository header after every commit attempt.
                view.changes.refresh(cx);
                view.commits.list_task = None;
                view.commits.refresh(cx);
                view.reread_repo(cx);
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Transitions `Phase::Ready` -> `Phase::Committing` so the plan can never be executed twice.
    fn take_ready(&mut self) -> Option<PreparedCommit> {
        match std::mem::replace(&mut self.phase, Phase::Committing) {
            Phase::Ready(prepared) => Some(*prepared),
            other => {
                self.phase = other;
                None
            }
        }
    }

    fn finish_commit(&mut self, result: Result<CommitResult, String>) {
        self.task = None;
        match result {
            Ok(committed) => {
                self.message = ComposerState::new();
                // A draft asked for the committed changes is stale.
                self.draft.reset();
                if committed.warnings.is_empty() {
                    self.phase = Phase::Idle;
                    self.notice = Some(labels::committed(short_sha(&committed.oid)));
                } else {
                    self.phase = Phase::CommittedWithWarnings {
                        oid: committed.oid,
                        warnings: committed.warnings,
                    };
                }
            }
            Err(error) => {
                // Keep the draft message intact on failure.
                self.phase = Phase::Failed(error);
            }
        }
    }

    pub(super) fn preview_diff_rows(
        &self,
        theme: &Theme,
        code: &Code,
        range: Range<usize>,
    ) -> Vec<AnyElement> {
        let Phase::Ready(prepared) = &self.phase else {
            return Vec::new();
        };
        render_diff_rows(
            theme,
            code,
            &prepared.parsed_diff,
            range,
            "commit-preview-diff-line",
        )
    }

    /// Handles keyboard input inside the commit message box.
    fn on_input_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) -> InputKeyEffect {
        let stroke = &event.keystroke;
        let mods = KeyModifiers {
            shift: stroke.modifiers.shift,
            control: stroke.modifiers.control,
            alt: stroke.modifiers.alt,
            platform: stroke.modifiers.platform,
        };
        let key = stroke.key.as_str();
        if key == "escape" && mods.is_empty() {
            return InputKeyEffect::Blur;
        }
        if key == "enter" && mods.primary() {
            return InputKeyEffect::StartPreview;
        }
        // Freeze the draft while preparing or committing so success cannot discard later typing.
        if !matches!(self.phase, Phase::Idle) {
            return InputKeyEffect::Handled;
        }
        self.notice = None;
        let before = self.message.text().to_owned();
        match key {
            "enter" => {
                self.message.insert_newline();
            }
            _ => match self.message.handle_key(key, mods) {
                ComposerAction::Changed => {}
                ComposerAction::Copy(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                ComposerAction::Cut(text) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
                ComposerAction::PasteRequested => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        self.message.paste(&text);
                    }
                }
                ComposerAction::Ignored | ComposerAction::Send(_) => {
                    let Some(typed) =
                        line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform)
                    else {
                        let _ = window;
                        return InputKeyEffect::Ignored;
                    };
                    self.message.insert_text(typed);
                }
            },
        }
        if self.message.text() != before {
            self.edit_version = self.edit_version.wrapping_add(1);
        }
        InputKeyEffect::Handled
    }

    // ---- drawing ----

    /// Renders the commit message box and Commit button at the bottom of the Changes list.
    pub(super) fn render_form(
        &self,
        theme: &Theme,
        state: &state::ProjectChanges,
        window: &Window,
        cx: &mut Context<ProjectView>,
    ) -> Option<Div> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let has_rows = !state.rows().is_empty();
        if !has_rows {
            let notice = self.notice.clone()?;
            return Some(
                div()
                    .flex_none()
                    .px(px(s.pad))
                    .py(px(s.pad_small))
                    .border_t_1()
                    .border_color(hsla(c.line_soft))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.good))
                    .child(notice),
            );
        }

        let conflicts = has_conflicts(state);
        let checked = state.checked_count();
        let busy = !matches!(self.phase, Phase::Idle);
        let can_commit =
            !busy && !conflicts && checked > 0 && !self.message.text().trim().is_empty();
        let focused = self.input_focus.is_focused(window);
        let input_focus = self.input_focus.clone();

        let input = commit_input_box(theme, &self.message, focused)
            .track_focus(&self.input_focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _: &MouseDownEvent, window, cx| {
                    input_focus.focus(window, cx);
                    window.prevent_default();
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, window, cx| {
                match view.changes.commit.on_input_key(event, window, cx) {
                    InputKeyEffect::Ignored => return,
                    InputKeyEffect::Handled => {}
                    InputKeyEffect::Blur => view.focus(window, cx),
                    InputKeyEffect::StartPreview => {
                        if let Some(root) = view.changes.root().map(Path::to_owned) {
                            let room_dir = view.room_dir(&root);
                            view.changes.start_commit_preview(room_dir, cx);
                        }
                    }
                }
                cx.notify();
                cx.stop_propagation();
            }));

        let commit_btn = button(theme, "changes-commit", labels::commit(), true)
            .when(!can_commit, |el| {
                el.cursor_default().opacity(theme.opacity.stopped)
            })
            .when(can_commit, |el| {
                el.on_click(cx.listener(|view, _, window, cx| {
                    view.focus(window, cx);
                    if let Some(root) = view.changes.root().map(Path::to_owned) {
                        let room_dir = view.room_dir(&root);
                        view.changes.start_commit_preview(room_dir, cx);
                    }
                }))
            });

        let can_ask = !busy && !self.draft.is_busy() && !conflicts && checked > 0;
        let ask_btn = button(
            theme,
            "changes-draft-ask",
            commit_message::labels::ask(),
            false,
        )
        .when(!can_ask, |el| {
            el.cursor_default().opacity(theme.opacity.stopped)
        })
        .when(can_ask, |el| {
            el.on_click(cx.listener(|view, _, window, cx| {
                view.focus(window, cx);
                if let Some(root) = view.changes.root().map(Path::to_owned) {
                    let room_dir = view.room_dir(&root);
                    view.changes.start_commit_message_draft(room_dir, cx);
                }
            }))
        });

        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(s.pad_small))
                .px(px(s.pad))
                .py(px(s.pad_small))
                .border_t_1()
                .border_color(hsla(c.line_soft))
                .when(conflicts, |el| {
                    el.child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.bad))
                            .child(labels::conflicts()),
                    )
                })
                .children(self.notice.clone().map(|notice| {
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.good))
                        .child(notice)
                }))
                .child(input)
                .children(self.draft.render_status(theme, cx))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap(px(s.pad_small))
                        .child(ask_btn)
                        .child(commit_btn),
                ),
        )
    }

    /// Renders the preview / progress / error modal over the Changes pane while open.
    pub(super) fn render_modal(
        &self,
        theme: &Arc<Theme>,
        code: &Code,
        cx: &mut Context<ProjectView>,
    ) -> Option<Stateful<Div>> {
        if matches!(self.phase, Phase::Idle) {
            return self.draft.render_modal(theme, code, cx);
        }
        let s = &theme.sizes;
        let c = &theme.colors;
        let width = match self.phase {
            Phase::Ready(_) => (s.dialog_width * 1.45).max(640.0),
            _ => s.dialog_width,
        };
        let mut card = modal_card(theme, width)
            .max_w_full()
            .max_h_full()
            .overflow_hidden();

        let dismiss = |label: &'static str, cx: &mut Context<ProjectView>| {
            button(theme, "changes-commit-cancel", label, false).on_click(cx.listener(
                |view, _, window, cx| {
                    view.focus(window, cx);
                    view.changes.commit.close_modal(cx);
                },
            ))
        };

        let buttons = match &self.phase {
            Phase::Idle => return None,
            Phase::Preparing { message, count } => {
                card = card
                    .child(modal_title(theme, labels::files_title(*count)))
                    .child(message_preview(theme, message))
                    .child(div().text_color(hsla(c.faint)).child(labels::preparing()));
                modal_buttons(theme).child(dismiss(labels::cancel(), cx))
            }
            Phase::Ready(prepared) => {
                // Only the preview scrolls, so a short window never clips the confirm button.
                // The inner column keeps its natural height inside the scrolling block.
                let preview = div()
                    .flex()
                    .flex_col()
                    .gap(px(s.pad_small))
                    .child(message_preview(theme, &prepared.message))
                    .child(paths_preview(theme, prepared.plan.paths()))
                    .child(diff_preview(theme, code, prepared, cx));
                card = card
                    .child(modal_title(
                        theme,
                        labels::files_title(prepared.plan.paths().len()),
                    ))
                    .child(
                        div()
                            .id("changes-commit-preview")
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(preview),
                    );
                modal_buttons(theme)
                    .child(dismiss(labels::cancel(), cx))
                    .child(
                        button(theme, "changes-commit-confirm", labels::confirm(), true).on_click(
                            cx.listener(|view, _, window, cx| {
                                view.focus(window, cx);
                                view.changes.commit.confirm_commit(cx);
                            }),
                        ),
                    )
            }
            Phase::Committing => {
                card = card
                    .child(modal_title(theme, labels::commit()))
                    .child(div().text_color(hsla(c.faint)).child(labels::committing()));
                modal_buttons(theme)
            }
            Phase::CommittedWithWarnings { oid, warnings } => {
                card = card
                    .child(modal_title(theme, labels::committed(short_sha(oid))))
                    .child(
                        div()
                            .text_color(hsla(c.warn))
                            .child(labels::committed_warnings(short_sha(oid))),
                    )
                    .child(
                        div()
                            .id("changes-commit-warnings")
                            .max_h(px(REASON_MAX_HEIGHT))
                            .overflow_y_scroll()
                            .text_color(hsla(c.text))
                            .children(warnings.iter().cloned().map(|line| div().child(line))),
                    );
                modal_buttons(theme).child(dismiss(labels::close(), cx))
            }
            Phase::Failed(error) => {
                card = card
                    .child(modal_title(theme, labels::commit()))
                    .child(div().text_color(hsla(c.warn)).child(labels::failed()))
                    .child(
                        div()
                            .id("changes-commit-error")
                            .max_h(px(REASON_MAX_HEIGHT))
                            .overflow_y_scroll()
                            .text_color(hsla(c.text))
                            .child(error.clone()),
                    );
                modal_buttons(theme).child(dismiss(labels::close(), cx))
            }
        };

        Some(
            modal_backdrop(theme, "changes-commit-modal")
                .occlude()
                .p(px(s.pad))
                .child(card.child(buttons)),
        )
    }
}

enum InputKeyEffect {
    Ignored,
    Handled,
    Blur,
    StartPreview,
}

/// True when any working-tree change is conflicted.
pub(super) fn has_conflicts(state: &state::ProjectChanges) -> bool {
    state
        .rows()
        .iter()
        .any(|row| row.kind.section() == ChangeSection::Conflicted)
}

/// Collects the checked rows into a [`WorkingTreeChanges`] preserving staged/unstaged/conflict
/// sides for [`commit_plan::prepare`].
pub(super) fn selected_changes(state: &state::ProjectChanges) -> WorkingTreeChanges {
    let mut selected = WorkingTreeChanges::default();
    for (ix, row) in state.rows().iter().enumerate() {
        if !state.is_checked(ix) {
            continue;
        }
        match row.kind.section() {
            ChangeSection::Staged => selected.staged.push(row.change.clone()),
            ChangeSection::Unstaged => selected.unstaged.push(row.change.clone()),
            ChangeSection::Conflicted => selected.conflicts.push(row.change.clone()),
        }
    }
    selected
}

/// Multiline commit message box with caret, selection highlight, and placeholder.
fn commit_input_box(theme: &Theme, text: &ComposerState, focused: bool) -> Stateful<Div> {
    let c = &theme.colors;
    let s = &theme.sizes;
    let empty = text.is_empty();
    let content = if empty && !focused {
        div()
            .w_full()
            .text_color(hsla(c.faint))
            .child(labels::placeholder())
    } else {
        let mut shown = text.text().to_owned();
        let mut selection = text.selected_range();
        if focused {
            const CARET: &str = "▏";
            let cursor = text.cursor();
            shown.insert_str(cursor, CARET);
            if cursor <= selection.start {
                selection = selection.start + CARET.len()..selection.end + CARET.len();
            }
        }
        let highlights = (focused && !selection.is_empty()).then(|| {
            let style = HighlightStyle {
                background_color: Some(hsla(c.accent.alpha(SELECTION_ALPHA))),
                ..HighlightStyle::default()
            };
            (selection, style)
        });
        div()
            .w_full()
            .child(StyledText::new(shown).with_highlights(highlights))
            .when(empty, |el| {
                el.child(div().text_color(hsla(c.faint)).child(labels::placeholder()))
            })
    };

    div()
        .id("changes-commit-input")
        .w_full()
        .min_h(px(INPUT_MIN_HEIGHT))
        .max_h(px(INPUT_MAX_HEIGHT))
        .overflow_y_scroll()
        .px(px(s.pad_small))
        .py(px(s.pad_small))
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(if focused { c.accent } else { c.line }))
        .bg(hsla(c.raised))
        .cursor_text()
        .text_size(px(s.text_label))
        .text_color(hsla(c.text))
        .child(content)
}

fn message_preview(theme: &Theme, message: &str) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    div()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .child(
            div()
                .text_size(px(s.text_small))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.muted))
                .child(labels::message_label()),
        )
        .child(
            div()
                .id("changes-commit-message-preview")
                .max_h(px(INPUT_MAX_HEIGHT))
                .overflow_y_scroll()
                .px(px(s.pad_small))
                .py(px(s.pad_small))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.raised))
                .text_size(px(s.text_label))
                .text_color(hsla(c.text))
                .child(message.trim_end().to_owned()),
        )
}

fn paths_preview(theme: &Theme, paths: &[PathBuf]) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    div()
        .flex()
        .flex_col()
        .gap(px(s.tiny))
        .child(
            div()
                .text_size(px(s.text_small))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.muted))
                .child(labels::diff_label()),
        )
        .child(
            div()
                .id("changes-commit-paths-preview")
                .max_h(px(PATHS_MAX_HEIGHT))
                .overflow_y_scroll()
                .px(px(s.pad_small))
                .py(px(s.tiny))
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line_soft))
                .bg(hsla(c.raised))
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .children(
                    paths
                        .iter()
                        .map(|path| div().truncate().child(path.display().to_string())),
                ),
        )
}

fn diff_preview(
    theme: &Arc<Theme>,
    code: &Code,
    prepared: &PreparedCommit,
    cx: &mut Context<ProjectView>,
) -> Div {
    let s = &theme.sizes;
    let c = &theme.colors;
    let parsed = &prepared.parsed_diff;
    let notice = |text: SharedString, color| {
        div()
            .px(px(s.pad_small))
            .py(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(color))
            .child(text)
    };
    let box_frame = div()
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(px(theme.radii.button))
        .border_1()
        .border_color(hsla(c.line_soft))
        .bg(hsla(c.base));

    if parsed.is_binary_only() {
        return box_frame.child(notice(labels::binary_notice().into(), c.warn));
    }
    let truncated_banner = parsed.truncated().then(|| {
        let limit = project_file::human_bytes(DEFAULT_MAX_DIFF_BYTES as u64);
        render_truncated_banner(theme, labels::diff_truncated(&limit))
    });
    if parsed.is_empty() {
        return box_frame
            .children(truncated_banner)
            .child(notice(labels::diff_empty().into(), c.faint));
    }

    let mut font = code.font.clone();
    font.features = no_ligatures();
    let font_size = theme.terminal.font_size;
    let theme = theme.clone();
    let list = uniform_list(
        "commit-preview-diff",
        parsed.len(),
        cx.processor(move |view, range, _, _| {
            view.changes
                .commit
                .preview_diff_rows(&theme, &view.code, range)
        }),
    )
    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
    .track_scroll(&prepared.diff_scroll)
    .h(px(PREVIEW_DIFF_HEIGHT))
    .w_full()
    .font(font)
    .text_size(px(font_size));

    box_frame.children(truncated_banner).child(list)
}

#[cfg(test)]
mod tests {
    use roomia_core::project_git::{FileStatus, WorkingChange};

    use super::*;

    fn entry(path: &str, status: FileStatus) -> WorkingChange {
        WorkingChange {
            path: path.into(),
            old_path: None,
            status,
            added: Some(1),
            removed: Some(0),
        }
    }

    #[test]
    fn selected_changes_partitions_checked_rows_by_section() {
        let mut state = state::ProjectChanges::default();
        state.refresh(WorkingTreeChanges {
            staged: vec![entry("staged.rs", FileStatus::Modified)],
            unstaged: vec![
                entry("unstaged.rs", FileStatus::Modified),
                entry("unchecked.rs", FileStatus::Untracked),
            ],
            conflicts: vec![entry("conflict.rs", FileStatus::Unmerged)],
        });
        state.toggle_checked(0); // staged.rs
        state.toggle_checked(1); // unstaged.rs
        state.toggle_checked(3); // conflict.rs

        let selected = selected_changes(&state);
        assert_eq!(selected.staged.len(), 1);
        assert_eq!(selected.staged[0].path, PathBuf::from("staged.rs"));
        assert_eq!(selected.unstaged.len(), 1);
        assert_eq!(selected.unstaged[0].path, PathBuf::from("unstaged.rs"));
        assert_eq!(selected.conflicts.len(), 1);
        assert_eq!(selected.conflicts[0].path, PathBuf::from("conflict.rs"));
        assert!(has_conflicts(&state));
    }
}
