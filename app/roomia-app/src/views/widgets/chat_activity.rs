//! Drawing of the chat activity fold: a collapsed row such as "2 commands · 3 files · 0:14" and,
//! when opened, its observed commands and file actions. A failed, denied or unexpected command
//! stands out and shows its exit code once expanded. Stateless over [`ActivityBlock`] and the
//! caller's expansion state; clicks emit [`ActivityEvent`]s through [`ActivityEmit`].
//! Colours and sizes come from the theme and every string goes through `t()`.

#![allow(dead_code)]

use std::{collections::HashSet, rc::Rc};

use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px,
};

use super::{
    Fonts,
    chat::{diff_stat, op_glyph, status_glyph, status_label},
    hsla,
};
use crate::{
    state::chat_activity::{
        ActivityBlock, ActivityEntry, ActivityStatus, CommandActivity, FileActivity,
    },
    theme::{Color, Theme},
};
use roomia_core::chat::{CommandStatus, FileOp};

mod words {
    use roomia_i18n::t;

    pub fn commands(n: usize) -> String {
        t("widget_activity.commands", "{n} commands").replace("{n}", &n.to_string())
    }
    pub fn files(n: usize) -> String {
        t("widget_activity.files", "{n} files").replace("{n}", &n.to_string())
    }
    pub fn problems(n: usize) -> String {
        t("widget_activity.problems", "{n} failed or denied").replace("{n}", &n.to_string())
    }
    pub fn unexpected(n: usize) -> String {
        t("widget_activity.unexpected", "{n} unexpected").replace("{n}", &n.to_string())
    }
    pub fn exit_code(code: i32) -> String {
        t("widget_activity.exit_code", "exit {code}").replace("{code}", &code.to_string())
    }
    pub fn unexpected_tag() -> &'static str {
        t("widget_activity.unexpected_tag", "• unexpected")
    }
    pub fn op_added() -> &'static str {
        t("widget_activity.op.added", "added")
    }
    pub fn op_modified() -> &'static str {
        t("widget_activity.op.modified", "modified")
    }
    pub fn op_deleted() -> &'static str {
        t("widget_activity.op.deleted", "deleted")
    }
    pub fn no_timing() -> &'static str {
        t("widget_activity.no_timing", "no timing observed")
    }
}

/// What a click in the activity fold asks for. The owner of the view handles it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivityEvent {
    /// Open or close the whole fold (keyed by [`ActivityBlock::id`]).
    ToggleBlock(String),
    /// Open or close one command or file row (keyed by [`ActivityEntry::id`]).
    ToggleEntry(String),
}

pub type ActivityEmit = Rc<dyn Fn(ActivityEvent, &mut Window, &mut App)>;

/// Which parts of a fold the owner has opened.
#[derive(Debug, Clone, Copy)]
pub struct ActivityExpansion<'a> {
    pub block_open: bool,
    pub open_entries: &'a HashSet<String>,
}

/// Renders one folded activity block: the collapsed summary row, and its entries when open.
pub fn activity_fold(
    theme: &Theme,
    fonts: &Fonts,
    block: &ActivityBlock,
    expansion: ActivityExpansion,
    emit: &ActivityEmit,
) -> AnyElement {
    let c = &theme.colors;
    let s = &theme.sizes;
    let tone = status_tone(theme, block.status);

    let head = {
        let emit = emit.clone();
        let id = block.id.clone();
        div()
            .id(SharedString::from(format!("activity-fold-{}", block.id)))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.button))
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(tone))
            .hover(|style| style.bg(hsla(c.hover)))
            .on_click(move |_, window, cx| emit(ActivityEvent::ToggleBlock(id.clone()), window, cx))
            .child(
                div()
                    .flex_none()
                    .child(if expansion.block_open { "▾" } else { "▸" }),
            )
            .child(div().flex_none().child(block_glyph(block.status)))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(SharedString::from(fold_label(block))),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(c.faint))
                    .child(SharedString::from(match block.elapsed_display() {
                        Some(elapsed) => elapsed,
                        None => words::no_timing().to_owned(),
                    })),
            )
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .child(head)
        .when(expansion.block_open, |el| {
            el.child(
                div()
                    .pl(px(s.pad))
                    .pt(px(s.pad_small))
                    .flex()
                    .flex_col()
                    .gap(px(s.small))
                    .children(block.entries.iter().map(|entry| {
                        entry_row(
                            theme,
                            fonts,
                            entry,
                            expansion.open_entries.contains(entry.id()),
                            emit,
                        )
                    })),
            )
        })
        .into_any_element()
}

/// One command or file row. Its head is clickable; when open it shows the full command or path,
/// its status and, for a command with an observed exit code, that exit code.
fn entry_row(
    theme: &Theme,
    fonts: &Fonts,
    entry: &ActivityEntry,
    open: bool,
    emit: &ActivityEmit,
) -> AnyElement {
    let c = &theme.colors;
    let s = &theme.sizes;
    let id = entry.id().to_owned();
    let (glyph, text, meta, tone, details, stands_out) = match entry {
        ActivityEntry::Command(cmd) => command_parts(theme, cmd),
        ActivityEntry::File(file) => file_parts(theme, file),
    };
    let emit = emit.clone();

    let head = div()
        .id(SharedString::from(format!("activity-entry-{id}")))
        .flex()
        .items_center()
        .gap(px(s.icon_gap))
        .px(px(s.pad_small))
        .py(px(s.tiny))
        .rounded(px(theme.radii.button))
        .cursor_pointer()
        .text_color(hsla(tone))
        .hover(|style| style.bg(hsla(c.hover)))
        .on_click(move |_, window, cx| emit(ActivityEvent::ToggleEntry(id.clone()), window, cx))
        .child(div().flex_none().child(glyph))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .child(SharedString::from(text)),
        )
        .when(!meta.is_empty(), |el| {
            el.child(
                div()
                    .flex_none()
                    .text_color(hsla(c.faint))
                    .child(SharedString::from(meta)),
            )
        });

    div()
        .w_full()
        .flex()
        .flex_col()
        .text_size(px(s.text_small))
        .rounded(px(theme.radii.button))
        .when(stands_out, |el| {
            el.bg(hsla(c.raised)).border_1().border_color(hsla(tone))
        })
        .when(open && !stands_out, |el| {
            el.rounded_none()
                .px(px(4.))
                .py(px(6.))
                .bg(hsla(c.quiet))
                .border_l_2()
                .border_color(hsla(c.accent_2))
        })
        .child(head)
        .when(open, |el| {
            el.gap(px(5.)).line_height(gpui::relative(1.55)).child(
                div()
                    .px(px(s.pad_small))
                    .pb(px(s.tiny))
                    .flex()
                    .flex_col()
                    .gap(px(s.tiny))
                    .children(details.into_iter().map(|line| {
                        div()
                            .font(fonts.mono.clone())
                            .text_color(hsla(c.text))
                            .whitespace_normal()
                            .child(SharedString::from(line))
                    })),
            )
        })
        .into_any_element()
}

/// Glyph, head text, meta text, tone, expanded lines and whether the row stands out for a command.
type EntryParts = (&'static str, String, String, Color, Vec<String>, bool);

fn command_parts(theme: &Theme, cmd: &CommandActivity) -> EntryParts {
    let c = &theme.colors;
    let mut meta = vec![status_label(cmd.status).to_owned()];
    if let Some(code) = cmd.exit_code {
        meta.push(words::exit_code(code));
    }
    if cmd.deviation {
        meta.push(words::unexpected_tag().to_owned());
    }
    let details = vec![cmd.command.clone(), status_label(cmd.status).to_owned()];
    let failed = matches!(cmd.status, CommandStatus::Failed | CommandStatus::Denied);
    let stands_out = failed || cmd.deviation;
    let tone = if failed || cmd.deviation {
        c.bad
    } else if matches!(cmd.status, CommandStatus::Unknown) {
        c.warn
    } else if matches!(cmd.status, CommandStatus::Completed) {
        c.muted
    } else {
        c.accent
    };
    (
        status_glyph(cmd.status),
        cmd.command.clone(),
        meta.join(" · "),
        tone,
        details,
        stands_out,
    )
}

fn file_parts(theme: &Theme, file: &FileActivity) -> EntryParts {
    let op = match file.op {
        FileOp::Add => words::op_added(),
        FileOp::Modify => words::op_modified(),
        FileOp::Delete => words::op_deleted(),
    };
    let meta = diff_stat(file.additions, file.deletions);
    let details = vec![file.path.clone(), op.to_owned()];
    (
        op_glyph(file.op),
        file.path.clone(),
        meta,
        theme.colors.muted,
        details,
        false,
    )
}

fn status_tone(theme: &Theme, status: ActivityStatus) -> Color {
    let c = &theme.colors;
    match status {
        ActivityStatus::Running => c.accent,
        ActivityStatus::Denied | ActivityStatus::Failed => c.bad,
        ActivityStatus::Unknown => c.warn,
        ActivityStatus::Completed => c.muted,
    }
}

fn block_glyph(status: ActivityStatus) -> &'static str {
    match status {
        ActivityStatus::Running => "▶",
        ActivityStatus::Denied => "⊘",
        ActivityStatus::Failed => "✗",
        ActivityStatus::Unknown => "?",
        ActivityStatus::Completed => "✓",
    }
}

/// "2 commands · 3 files +35 -5 · 1 failed or denied", only counts that are observed.
fn fold_label(block: &ActivityBlock) -> String {
    let counts = &block.counts;
    let mut parts = Vec::new();
    if counts.commands > 0 {
        parts.push(words::commands(counts.commands));
    }
    if counts.file_actions > 0 {
        let stat = diff_stat(Some(counts.additions), Some(counts.deletions));
        parts.push(if stat.is_empty() {
            words::files(counts.file_actions)
        } else {
            format!("{} {stat}", words::files(counts.file_actions))
        });
    }
    let problems = counts.failed_commands + counts.denied_commands;
    if problems > 0 {
        parts.push(words::problems(problems));
    }
    if counts.deviations > 0 {
        parts.push(words::unexpected(counts.deviations));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_glyphs_and_tones_without_panicking() {
        for status in [
            ActivityStatus::Running,
            ActivityStatus::Denied,
            ActivityStatus::Failed,
            ActivityStatus::Unknown,
            ActivityStatus::Completed,
        ] {
            assert!(!block_glyph(status).is_empty());
        }
    }

    #[test]
    fn file_ops_have_glyphs() {
        assert_eq!(op_glyph(FileOp::Add), "+");
        assert_eq!(op_glyph(FileOp::Modify), "~");
        assert_eq!(op_glyph(FileOp::Delete), "−");
    }
}
