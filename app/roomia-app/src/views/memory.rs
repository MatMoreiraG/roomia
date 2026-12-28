//! The room vault's notes, backlinks, search, graph and plain user-note editor.

use std::{ops::Range, path::Path, sync::Arc, time::Instant};

type RunOutcome = Arc<std::sync::Mutex<Option<Result<(usize, usize), String>>>>;

use gpui::{
    AnyElement, Context, ElementId, Font, FontWeight, HighlightStyle, InteractiveElement,
    InteractiveText, IntoElement, KeyDownEvent, MouseButton, ParentElement, SharedString, Styled,
    StyledText, Window, deferred, div, prelude::*, px, uniform_list,
};
use roomia_core::vault::{
    affects::Look,
    garden::ReviewAgent,
    note::Value,
    obsidian::{self, ObsidianVault},
    schema::Kind,
    stale::Staleness,
};

use super::{
    RoomiaApp,
    graph_scene::note_stem,
    widgets::{button, hsla, note as note_message, pill, tip},
};
use crate::state::line_input::{LineInput, Outcome, edit_chars, typed};
use crate::{
    state::dropdown::TopCard,
    state::lands::is_wiki,
    state::memory::{
        self, AffectsRequest, AffectsView, BodyRequest, BodyView, MemoryNote, MemoryView,
        NoteRefresh, NoteReview, OutcomeTone, VaultResultKind, is_proposed, is_unverified,
        note_title, outcome_tone, thousands,
    },
    state::memory_index::Backlinks,
    state::memory_read,
    state::note_blocks::{Block, Span, code_place},
    state::note_body::{self, SearchJob},
    theme::Color,
};

/// Width of the "Refresh notes with AI" card.
const NOTE_REFRESH_CARD_WIDTH: f32 = 340.;
/// How often a running refresh reads the garden log for its progress.
pub(super) const NOTE_REFRESH_POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// User-facing strings for the Memory view, routed through `roomia_i18n::t`.
pub(super) mod words {
    use roomia_i18n::t;

    pub fn title() -> &'static str {
        t("memory.title", "Memory")
    }
    pub fn view_notes() -> &'static str {
        t("memory.view_notes", "Notes")
    }
    pub fn view_bulletin() -> &'static str {
        t("memory.view_bulletin", "Bulletin")
    }
    pub fn view_graph() -> &'static str {
        t("memory.view_graph", "Graph")
    }
    pub fn view_wiki() -> &'static str {
        t("memory.view_wiki", "Wiki")
    }
    pub fn list() -> &'static str {
        t("memory.list", "List")
    }
    pub fn new_note() -> &'static str {
        t("memory.new_note", "New note")
    }
    pub fn new_note_disabled_tip() -> &'static str {
        t(
            "memory.new_note_disabled_tip",
            "Save or close the current editor first.",
        )
    }
    pub fn note_title_placeholder() -> &'static str {
        t("memory.note_title_placeholder", "Title of the new note")
    }
    pub fn note_title_hint() -> &'static str {
        t(
            "memory.note_title_hint",
            "Enter creates the note, Esc cancels.",
        )
    }
    pub fn reading_vault() -> &'static str {
        t("memory.reading_vault", "Reading vault…")
    }
    pub fn copy_path() -> &'static str {
        t("memory.copy_path", "Copy path")
    }
    pub fn close() -> &'static str {
        t("memory.close", "Close")
    }
    pub fn vault_actions() -> &'static str {
        t("memory.vault_actions", "Vault actions")
    }
    pub fn open_obsidian() -> &'static str {
        t("memory.open_obsidian", "Open this vault in Obsidian")
    }
    pub fn obsidian_not_installed() -> &'static str {
        t(
            "memory.obsidian_not_installed",
            "Obsidian is not installed.",
        )
    }
    pub fn computing_plan() -> &'static str {
        t(
            "memory.computing_plan",
            "Computing the plan (no agent is called)...",
        )
    }
    pub fn refreshing_progress(done: &str, count: &str) -> String {
        t(
            "memory.refreshing_progress",
            "Refreshing: {done} of {count} notes done",
        )
        .replace("{done}", done)
        .replace("{count}", count)
    }
    pub fn tokens_spent(tokens: &str) -> String {
        t("memory.tokens_spent", "{tokens} tokens spent so far").replace("{tokens}", tokens)
    }
    pub fn nothing_to_refresh() -> &'static str {
        t("memory.nothing_to_refresh", "Nothing to refresh")
    }
    pub fn cancel() -> &'static str {
        t("memory.cancel", "Cancel")
    }
    pub fn refresh_estimate(tokens: &str, calls: &str) -> String {
        t(
            "memory.refresh_estimate",
            "Estimated: {tokens} tokens in {calls} calls",
        )
        .replace("{tokens}", tokens)
        .replace("{calls}", calls)
    }
    pub fn refresh_estimate_over_budget(tokens: &str, calls: &str) -> String {
        t(
            "memory.refresh_estimate_over_budget",
            "Estimated: {tokens} tokens in {calls} calls, over today's budget",
        )
        .replace("{tokens}", tokens)
        .replace("{calls}", calls)
    }
    pub fn no_vault_route_agent() -> &'static str {
        t(
            "memory.no_vault_route_agent",
            "No agent lists routes = [\"vault\"] in routing.toml",
        )
    }
    pub fn agents_route_vault(agents: &str) -> String {
        t(
            "memory.agents_route_vault",
            "Agents (route vault): {agents}",
        )
        .replace("{agents}", agents)
    }
    pub fn run() -> &'static str {
        t("memory.run", "Run")
    }
    pub fn notes_need_writing(count: &str) -> String {
        t("memory.notes_need_writing", "{count} notes need writing").replace("{count}", count)
    }
    pub fn how_many_refresh() -> &'static str {
        t("memory.how_many_refresh", "How many to refresh now:")
    }
    pub fn today_budget(spent: &str, limit: &str, left: &str) -> String {
        t(
            "memory.today_budget",
            "Today: {spent} of {limit} tokens used, {left} left after this",
        )
        .replace("{spent}", spent)
        .replace("{limit}", limit)
        .replace("{left}", left)
    }
    pub fn all() -> &'static str {
        t("memory.all", "All")
    }
    pub fn stale_section(section: &str, count: &str) -> String {
        t(
            "memory.stale_section",
            "Stale section: {section} ({count} notes maybe outdated)",
        )
        .replace("{section}", section)
        .replace("{count}", count)
    }
    pub fn anchor_lost() -> &'static str {
        t(
            "memory.stale_anchor_lost",
            "anchor lost: the code it points to is gone",
        )
    }
    pub fn staleness_unknown() -> &'static str {
        t(
            "memory.stale_unknown",
            "unknown: nothing to compare its code with",
        )
    }
    pub fn not_tied_to_code() -> &'static str {
        t(
            "memory.not_tied_to_code",
            "not tied to code, nothing checks it",
        )
    }
    pub fn rebuild_local() -> &'static str {
        t(
            "memory.rebuild_local",
            "Rebuild day and agent pages (free, no agent)",
        )
    }
    pub fn redo_with_agent() -> &'static str {
        t(
            "memory.redo_with_agent",
            "Or redo the notes with an agent (default: a cheap one, never the leader's account):",
        )
    }
    pub fn reviewing_progress(done: &str, count: &str) -> String {
        t(
            "memory.reviewing_progress",
            "Reviewing: {done} of {count} notes reviewed",
        )
        .replace("{done}", done)
        .replace("{count}", count)
    }
    pub fn review_counts(current: &str, never: &str, changed: &str) -> String {
        t(
            "memory.review_counts",
            "Reviewed and current: {current} · never reviewed: {never} · changed since the last review: {changed}",
        )
        .replace("{current}", current)
        .replace("{never}", never)
        .replace("{changed}", changed)
    }
    pub fn nothing_to_review() -> &'static str {
        t("memory.nothing_to_review", "Nothing to review")
    }
    pub fn agent_no_quota(agent: &str) -> String {
        t("memory.agent_no_quota", "{agent} (no quota)").replace("{agent}", agent)
    }
    pub fn agent_leader_suffix() -> &'static str {
        t("memory.agent_leader_suffix", " (leader)")
    }
    pub fn agent_tokens_suffix(tokens: &str) -> String {
        t("memory.agent_tokens_suffix", " · ~{tokens} tokens").replace("{tokens}", tokens)
    }
    pub fn model_default() -> &'static str {
        t("memory.model_default", "Default")
    }
    pub fn model_cli_default() -> &'static str {
        t("memory.model_cli_default", "CLI default")
    }
    pub fn writer() -> &'static str {
        t("memory.writer", "Writer:")
    }
    pub fn writer_routed() -> &'static str {
        t("memory.writer_routed", "Routed")
    }
    pub fn model_needs_writer() -> &'static str {
        t(
            "memory.model_needs_writer",
            "Model: CLI default. Pick a writer to choose one.",
        )
    }
    pub fn review_estimate(notes: &str, calls: &str, tokens: &str) -> String {
        t(
            "memory.review_estimate",
            "Estimated: {notes} notes in {calls} calls, {tokens} tokens",
        )
        .replace("{notes}", notes)
        .replace("{calls}", calls)
        .replace("{tokens}", tokens)
    }
    pub fn review_estimate_over_budget(notes: &str, calls: &str, tokens: &str) -> String {
        t(
            "memory.review_estimate_over_budget",
            "Estimated: {notes} notes in {calls} calls, {tokens} tokens, over today's budget",
        )
        .replace("{notes}", notes)
        .replace("{calls}", calls)
        .replace("{tokens}", tokens)
    }
    pub fn notes_pending(count: &str) -> String {
        t("memory.notes_pending", "{count} notes pending").replace("{count}", count)
    }
    pub fn how_many_review() -> &'static str {
        t("memory.how_many_review", "How many to review now:")
    }
    pub fn reviewer() -> &'static str {
        t("memory.reviewer", "Reviewer:")
    }
    pub fn no_reviewer_agent() -> &'static str {
        t(
            "memory.no_reviewer_agent",
            "No installed, enabled agent to review with",
        )
    }
    pub fn model() -> &'static str {
        t("memory.model", "Model:")
    }
    pub fn find_note_placeholder() -> &'static str {
        t("memory.find_note_placeholder", "Find a note")
    }
    pub fn recent_notes() -> &'static str {
        t("memory.recent_notes", "Recent notes")
    }
    pub fn no_notes_opened() -> &'static str {
        t("memory.no_notes_opened", "No notes opened yet.")
    }
    pub fn no_note_matches() -> &'static str {
        t("memory.no_note_matches", "No note matches.")
    }
    pub fn missing_notes() -> &'static str {
        t("memory.missing_notes", "Missing notes")
    }
    pub fn missing_note_detail(count: &dyn std::fmt::Display) -> String {
        t(
            "memory.missing_note_detail",
            "linked from {count} notes, no note explains it",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn search_notes_placeholder() -> &'static str {
        t("memory.search_notes_placeholder", "Search notes")
    }
    pub fn searching_bodies() -> &'static str {
        t("memory.searching_bodies", "Searching note bodies…")
    }
    pub fn filter_about_placeholder() -> &'static str {
        t(
            "memory.filter_about_placeholder",
            "Filter about (file, concept, term)…",
        )
    }
    pub fn agent_label() -> &'static str {
        t("memory.agent_label", "Agent:")
    }
    pub fn outcome_label() -> &'static str {
        t("memory.outcome_label", "Outcome:")
    }
    pub fn clear() -> &'static str {
        t("memory.clear", "Clear")
    }
    pub fn no_sessions() -> &'static str {
        t("memory.no_sessions", "No sessions recorded yet.")
    }
    pub fn no_matching_sessions() -> &'static str {
        t(
            "memory.no_matching_sessions",
            "No sessions match these filters.",
        )
    }
    pub fn select_or_create() -> &'static str {
        t(
            "memory.select_or_create",
            "Select a note or create a new one.",
        )
    }
    pub fn reading_note() -> &'static str {
        t("memory.reading_note", "Reading note…")
    }
    pub fn edit_note() -> &'static str {
        t("memory.edit_note", "Edit note")
    }
    pub fn no_backlinks() -> &'static str {
        t("memory.no_backlinks", "No backlinks.")
    }
    pub fn back() -> &'static str {
        t("memory.back", "← Back")
    }
    pub fn unverified() -> &'static str {
        t("memory.unverified", "unverified")
    }
    pub fn linked_from() -> &'static str {
        t("memory.linked_from", "Linked from")
    }
    pub fn affects_title() -> &'static str {
        t("memory.affects_title", "What this affects")
    }
    pub fn affects_title_of(file: &str) -> String {
        t("memory.affects_title_of", "What this affects: {file}").replace("{file}", file)
    }
    pub fn affects_reading() -> &'static str {
        t("memory.affects_reading", "Reading the project…")
    }
    pub fn affects_failed(error: &str) -> String {
        t("memory.affects_failed", "Could not be read: {error}").replace("{error}", error)
    }
    pub fn affects_untied() -> &'static str {
        t(
            "memory.affects_untied",
            "Not tied to code, nothing checks it",
        )
    }
    pub fn affects_little(lines: Option<usize>) -> String {
        match lines {
            Some(1) => t("memory.affects_little_line", "Changed a little: 1 line").to_owned(),
            Some(count) => t(
                "memory.affects_little_lines",
                "Changed a little: {count} lines",
            )
            .replace("{count}", &count.to_string()),
            None => t("memory.affects_little", "Changed a little").to_owned(),
        }
    }
    pub fn affects_needs_look(reason: &str) -> String {
        t("memory.affects_needs_look", "Needs a look: {reason}").replace("{reason}", reason)
    }
    pub fn affects_changed(path: &str, lines: Option<usize>) -> String {
        match lines {
            Some(1) => t("memory.affects_changed_line", "1 line of {path} changed").to_owned(),
            Some(count) => t(
                "memory.affects_changed_lines",
                "{count} lines of {path} changed",
            )
            .replace("{count}", &count.to_string()),
            None => t("memory.affects_changed", "{path} changed").to_owned(),
        }
        .replace("{path}", path)
    }
    pub fn affects_gone(path: &str) -> String {
        t("memory.affects_gone", "{path} is gone").replace("{path}", path)
    }
    pub fn affects_unknown(path: &str) -> String {
        t(
            "memory.affects_unknown",
            "nothing to compare {path} with, so changes are not seen",
        )
        .replace("{path}", path)
    }
    pub fn affects_used_by() -> &'static str {
        t(
            "memory.affects_used_by",
            "Used by (imports only; other kinds of use are not seen)",
        )
    }
    pub fn affects_further(count: usize) -> String {
        match count {
            1 => t("memory.affects_further_one", "and 1 more file uses those").to_owned(),
            _ => t("memory.affects_further", "and {count} more files use those")
                .replace("{count}", &count.to_string()),
        }
    }
    pub fn affects_tests() -> &'static str {
        t(
            "memory.affects_tests",
            "Tests that use it (not a coverage measure)",
        )
    }
    pub fn affects_inside() -> &'static str {
        t("memory.affects_inside", "Inside this file")
    }
    pub fn affects_command(command: &str) -> String {
        t(
            "memory.affects_command",
            "A job that changes this file is tested with: {command}",
        )
        .replace("{command}", command)
    }
    pub fn affects_no_command() -> &'static str {
        t(
            "memory.affects_no_command",
            "Test command for a job that changes this file: none found",
        )
    }
    pub fn affects_untrusted() -> &'static str {
        t(
            "memory.affects_untrusted",
            "The workspace is not trusted, so jobs land without running it",
        )
    }
    pub fn affects_decisions() -> &'static str {
        t("memory.affects_decisions", "Decisions, rules and problems")
    }
    pub fn affects_tied() -> &'static str {
        t("memory.affects_tied", "Tied to or linking to this file")
    }
    pub fn affects_room_rules() -> &'static str {
        t("memory.affects_room_rules", "Room rules (apply everywhere)")
    }
    pub fn affects_none(what: &str) -> String {
        t("memory.affects_none", "{what}: none found").replace("{what}", what)
    }
    pub fn affects_none_found() -> &'static str {
        t("memory.affects_none_found", "none found")
    }
    pub fn saving() -> &'static str {
        t("memory.saving", "Saving…")
    }
    pub fn save() -> &'static str {
        t("memory.save", "Save")
    }
    pub fn no_notes_yet() -> &'static str {
        t("memory.no_notes_yet", "No notes yet")
    }
    pub fn select_room_before_creating() -> &'static str {
        t(
            "memory.select_room_before_creating",
            "Select a room before creating a note.",
        )
    }
    pub fn mark_wrong() -> &'static str {
        t("memory.mark_wrong", "Mark wrong")
    }
    pub fn mark_outdated() -> &'static str {
        t("memory.mark_outdated", "Mark outdated")
    }
    pub fn comment() -> &'static str {
        t("memory.comment", "Comment")
    }
    pub fn copy_to_user_note() -> &'static str {
        t("memory.copy_to_user_note", "Copy to user note")
    }
    pub fn action_unavailable() -> &'static str {
        t(
            "memory.action_unavailable",
            "This action is not available yet.",
        )
    }
}

impl RoomiaApp {
    pub(super) fn memory_view(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let view = self.memory.view;
        let graph = view == MemoryView::Graph;
        // The graph view advances the physics and camera, so it is built before the borrows
        // below.
        let graph_view = graph.then(|| self.memory_graph_view(cx));
        let search = &self.memory.search;
        let list_open = theme.layout.memory_list_open;
        let editor_open = self.memory.editor.is_some();

        let heading = div()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_1()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_title))
                    .child(words::title()),
            )
            // Right after the title, which takes the free space, so no other button moves.
            .child(
                button(
                    &theme,
                    "memory-view-wiki",
                    words::view_wiki(),
                    view == MemoryView::Wiki,
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_wiki_parts(cx))),
            )
            .child(
                button(
                    &theme,
                    "memory-view-notes",
                    words::view_notes(),
                    view == MemoryView::Notes,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.set_view(MemoryView::Notes);
                    cx.notify();
                })),
            )
            .child(
                button(
                    &theme,
                    "memory-view-bulletin",
                    words::view_bulletin(),
                    view == MemoryView::Bulletin,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.set_view(MemoryView::Bulletin);
                    cx.notify();
                })),
            )
            .child(
                button(&theme, "memory-view-graph", words::view_graph(), graph).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.memory.set_view(MemoryView::Graph);
                        cx.notify();
                    }),
                ),
            )
            .child(
                button(&theme, "memory-list-toggle", words::list(), list_open)
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_memory_list(cx))),
            )
            .child(self.vault_actions(cx))
            .child(if self.memory.saving || editor_open {
                button(&theme, "memory-new", words::new_note(), false)
                    .text_color(hsla(c.faint))
                    .tooltip(tip(
                        words::new_note_disabled_tip().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
            } else {
                button(&theme, "memory-new", words::new_note(), true).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.memory_input = super::MemoryInput::Title;
                        this.memory_title = LineInput::default();
                        this.memory.set_view(MemoryView::Notes);
                        this.memory_title_focus.focus(window, cx);
                        cx.notify();
                    },
                ))
            });

        let finder_box = self.memory_finder_box(cx);
        let finder_list =
            (self.memory_input == super::MemoryInput::Finder).then(|| self.memory_finder_list(cx));
        let search_box = self.memory_search(search, cx);
        let tree_view = list_open.then(|| self.memory_tree_view(cx));
        let center = if let Some(graph_view) = graph_view {
            graph_view
        } else if view == MemoryView::Wiki {
            self.wiki_parts_view(cx)
        } else if editor_open {
            self.memory_editor_view(cx)
        } else if self.memory_input == super::MemoryInput::Title {
            self.memory_title_view(cx)
        } else if view == MemoryView::Bulletin {
            self.memory_bulletin_view(cx)
        } else {
            self.memory_note_view(cx)
        };
        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .bg(hsla(theme.backdrop(c.base)))
            .when_some(tree_view, |el, tree_view| {
                el.child(
                    div()
                        .w(px(s.sidebar_width))
                        .flex_none()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .border_r_1()
                        .border_color(hsla(c.line))
                        .child(finder_box)
                        .map(|el| match finder_list {
                            Some(list) => el.child(list),
                            None => el.child(search_box).child(tree_view),
                        }),
                )
            })
            .child(center);

        let message: Option<(String, Color)> = match self.memory.snapshot() {
            None => Some((words::reading_vault().to_owned(), c.faint)),
            Some(Err(error)) => Some((error.clone(), c.bad)),
            _ => None,
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(c.base)))
            .child(heading)
            .when_some(self.memory.vault_result.as_ref(), |el, result| {
                let id = match result.kind {
                    VaultResultKind::Rebuild => "memory-rebuild-result",
                    VaultResultKind::Refresh => "memory-refresh-result",
                    VaultResultKind::Review => "memory-review-result",
                };
                el.child(
                    div()
                        .id(id)
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(if result.failed { c.bad } else { c.faint }))
                        .child(result.text.clone()),
                )
            })
            .when_some(self.memory.obsidian_help.clone(), |el, vault| {
                let text = obsidian::help_text(&vault);
                let copy = vault.display().to_string();
                el.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.text))
                        .child(div().flex_1().child(text))
                        .child(
                            button(&theme, "memory-obsidian-copy", words::copy_path(), false)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        copy.clone(),
                                    ))
                                })),
                        )
                        .child(
                            button(&theme, "memory-obsidian-close", words::close(), false)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.obsidian_help = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(message, |el, (text, color)| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
            .child(body)
    }

    fn vault_actions(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.dropdown.open() == Some(TopCard::VaultActions);
        div()
            .relative()
            .flex_none()
            .child(
                button(
                    &self.theme,
                    "memory-vault-actions",
                    words::vault_actions(),
                    open,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_dropdown(TopCard::VaultActions, true, window, cx);
                })),
            )
            .when(self.memory.note_refresh.card_open(), |el| {
                el.child(deferred(self.note_refresh_card(cx)).with_priority(1))
            })
            .when(self.memory.note_review.card_open(), |el| {
                el.child(deferred(self.note_review_card(cx)).with_priority(1))
            })
            .when(open, |el| {
                // A running refresh or review can still have its card open.
                el.child(deferred(self.vault_actions_menu(cx)).with_priority(1))
            })
    }

    fn vault_actions_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let installed = self.memory.obsidian_installed();
        let obsidian = self.vault_action_row("memory-obsidian", words::open_obsidian(), installed);
        let obsidian = if installed {
            obsidian.on_click(cx.listener(|this, _, _, cx| {
                this.close_dropdown(cx);
                this.open_obsidian(cx);
            }))
        } else {
            obsidian.tooltip(tip(
                words::obsidian_not_installed().into(),
                self.theme.clone(),
                self.fonts.ui.clone(),
            ))
        };

        let rebuild = &self.memory.page_rebuild;
        let refresh = &self.memory.note_refresh;
        let review = &self.memory.note_review;
        self.note_card("memory-vault-actions-menu")
            .w(px(260.))
            .px_0()
            .py(px(self.theme.sizes.tiny))
            .gap_0()
            .child(obsidian)
            .child(
                self.vault_action_row(
                    "memory-rebuild-pages",
                    rebuild.label(),
                    !rebuild.is_running(),
                )
                .when(!rebuild.is_running(), |el| {
                    el.on_click(cx.listener(|this, _, window, cx| {
                        this.dropdown.close();
                        this.rebuild_or_choose(window, cx);
                    }))
                }),
            )
            .child(
                self.vault_action_row(
                    "memory-refresh-notes",
                    refresh.label(),
                    !refresh.is_running(),
                )
                .when(!refresh.is_running(), |el| {
                    el.on_click(cx.listener(|this, _, window, cx| {
                        this.dropdown.close();
                        this.open_note_refresh(window, cx);
                        cx.notify();
                    }))
                }),
            )
            .child(
                self.vault_action_row("memory-review-notes", review.label(), !review.is_running())
                    .when(!review.is_running(), |el| {
                        el.on_click(cx.listener(|this, _, window, cx| {
                            this.dropdown.close();
                            this.open_note_review(window, cx);
                            cx.notify();
                        }))
                    }),
            )
    }

    fn vault_action_row(
        &self,
        id: &'static str,
        label: &'static str,
        enabled: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let s = &self.theme.sizes;
        let c = &self.theme.colors;
        div()
            .id(id)
            .px(px(s.pad))
            .py(px(s.tiny))
            .text_size(px(s.text_label))
            .when(enabled, |el| {
                el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
            })
            .when(!enabled, |el| el.text_color(hsla(c.faint)))
            .child(label)
    }

    fn open_obsidian(&mut self, cx: &mut Context<Self>) {
        let Some(vault) = self.memory.vault_root().map(Path::to_path_buf) else {
            return;
        };
        // Open the link only if Obsidian already knows the vault, to avoid "Vault not found".
        if obsidian::status(&vault) == ObsidianVault::Known {
            self.memory.obsidian_help = None;
            cx.open_url(&obsidian::open_link(&vault));
        } else {
            self.memory.obsidian_help = Some(vault);
        }
        cx.notify();
    }

    /// A click on the rebuild button: when some section is stale, opens the review card with the
    /// stale section named, the free local rebuild and the agents to redo it; otherwise rebuilds
    /// the pages at once.
    fn rebuild_or_choose(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let stale = self
            .memory
            .snapshot()
            .and_then(|snapshot| snapshot.as_ref().ok())
            .and_then(|snapshot| memory::stale_section(&snapshot.notes));
        if stale.is_none() {
            self.close_dropdown(cx);
            self.rebuild_memory_pages(cx);
            return;
        }
        self.open_note_review(window, cx);
        self.memory.rebuild_choice = self.memory.note_review.card_open();
        cx.notify();
    }

    /// `Vault::rebuild` on a background thread, then reads the notes again.
    fn rebuild_memory_pages(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        if !self.memory.page_rebuild.start() {
            return;
        }
        let rebuild_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::rebuild_pages(&rebuild_room) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.page_rebuild.finish(result);
                if app.shell.selected() == Some(room.as_path()) {
                    app.memory.record_vault_result(VaultResultKind::Rebuild);
                    app.read_memory(cx);
                } else {
                    // The result belongs to a room no longer shown.
                    app.memory.page_rebuild.clear();
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// While the card is open and nothing runs yet: an invisible layer over the window that
    /// closes it on a click outside the card or on Escape, as the dropdowns do.
    pub(super) fn note_refresh_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.memory.note_refresh;
        if !state.card_open() || state.is_running() {
            return None;
        }
        Some(
            div()
                .id("memory-refresh-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.note_refresh_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_note_refresh(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_note_refresh(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    fn close_note_refresh(&mut self, cx: &mut Context<Self>) {
        self.memory.note_refresh.close();
        cx.notify();
    }

    fn note_refresh_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = &self.memory.note_refresh;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        let mut card = self.note_card("memory-refresh-card");
        match state {
            NoteRefresh::Planning => {
                card = card.child(faint(words::computing_plan().into()));
            }
            NoteRefresh::Running {
                count,
                done,
                tokens,
            } => {
                card = card
                    .child(line(words::refreshing_progress(
                        &thousands(*done as u64),
                        &thousands(*count as u64),
                    )))
                    .child(faint(words::tokens_spent(&thousands(*tokens))));
            }
            NoteRefresh::Planned { .. } if state.nothing_to_refresh() => {
                card = card.child(line(words::nothing_to_refresh().into())).child(
                    div().flex().justify_end().child(
                        button(&theme, "memory-refresh-cancel", words::cancel(), false)
                            .on_click(cx.listener(|this, _, _, cx| this.close_note_refresh(cx))),
                    ),
                );
            }
            NoteRefresh::Planned { plan, .. } => {
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let notes = plan.notes();
                let (stepper, choices) = self.count_controls(
                    "memory-refresh",
                    count,
                    notes,
                    &NoteRefresh::CHOICES,
                    |this, by| this.memory.note_refresh.step_count(by),
                    |this, choice| this.memory.note_refresh.set_count(choice),
                    cx,
                );
                let estimate = if summary.over_budget {
                    words::refresh_estimate_over_budget(
                        &thousands(summary.tokens),
                        &thousands(summary.batches as u64),
                    )
                } else {
                    words::refresh_estimate(
                        &thousands(summary.tokens),
                        &thousands(summary.batches as u64),
                    )
                };
                let agents = if plan.agents.is_empty() {
                    line(words::no_vault_route_agent().into()).text_color(hsla(c.warn))
                } else {
                    faint(words::agents_route_vault(&plan.agents.join(", ")))
                };
                let run = button(&theme, "memory-refresh-run", words::run(), state.can_run());
                let run = if state.can_run() {
                    run.on_click(cx.listener(|this, _, _, cx| this.run_note_refresh(cx)))
                } else {
                    run.text_color(hsla(c.faint))
                };
                let pick = &self.memory.garden_pick;
                let writers = (!pick.agents.is_empty()).then(|| {
                    let picked = pick.agent().map(|agent| agent.agent.as_str());
                    let routed = button(
                        &theme,
                        "memory-refresh-writer-routed",
                        words::writer_routed(),
                        picked.is_none(),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.pick_garden_agent(None, cx)));
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(s.tiny))
                        .child(routed)
                        .children(pick.agents.iter().enumerate().map(|(index, agent)| {
                            let mut label = if agent.quota_left {
                                agent.agent.clone()
                            } else {
                                words::agent_no_quota(&agent.agent)
                            };
                            if agent.leader {
                                label.push_str(words::agent_leader_suffix());
                            }
                            let name = agent.agent.clone();
                            button(
                                &theme,
                                ElementId::NamedInteger(
                                    "memory-refresh-writer".into(),
                                    index as u64,
                                ),
                                label,
                                picked == Some(agent.agent.as_str()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.pick_garden_agent(Some(&name), cx)
                            }))
                        }))
                });
                let models = pick.agent().map(|agent| {
                    self.model_picks(
                        "memory-refresh-model",
                        agent,
                        pick.model(),
                        Self::pick_garden_model,
                        cx,
                    )
                });
                card = card
                    .child(line(words::notes_need_writing(&thousands(notes as u64))))
                    .child(faint(words::how_many_refresh().into()))
                    .child(stepper)
                    .child(choices)
                    .child(
                        line(estimate).when(summary.over_budget, |el| el.text_color(hsla(c.warn))),
                    )
                    .child(faint(words::today_budget(
                        &thousands(plan.spent),
                        &thousands(plan.limit),
                        &thousands(summary.budget_left),
                    )))
                    .child(agents)
                    .when_some(writers, |el, writers| {
                        el.child(faint(words::writer().into()))
                            .child(writers)
                            .map(|el| match models {
                                Some(models) => el.child(models),
                                None => el.child(faint(words::model_needs_writer().into())),
                            })
                    })
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s.small))
                            .child(
                                button(&theme, "memory-refresh-cancel", words::cancel(), false)
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.close_note_refresh(cx)),
                                    ),
                            )
                            .child(run),
                    );
            }
            NoteRefresh::Idle | NoteRefresh::Done { .. } | NoteRefresh::Failed(_) => {}
        }
        card.into_any_element()
    }

    /// The model row of a writer: the CLI's own default, then the models listed for `agent`.
    pub(super) fn model_picks(
        &self,
        id: &'static str,
        agent: &ReviewAgent,
        current: Option<&str>,
        pick: fn(&mut Self, Option<String>, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .pr(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::model()),
            )
            .children(
                memory::model_choices(agent, current)
                    .into_iter()
                    .enumerate()
                    .map(|(index, choice)| {
                        let label = choice
                            .clone()
                            .unwrap_or_else(|| words::model_cli_default().to_owned());
                        let picked = choice.as_deref() == current;
                        button(
                            &theme,
                            ElementId::NamedInteger(id.into(), index as u64),
                            label,
                            picked,
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| pick(this, choice.clone(), cx)),
                        )
                    }),
            )
    }

    fn pick_garden_agent(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        self.memory.garden_pick.pick_agent(name);
        self.save_garden_writer(cx);
    }

    fn pick_garden_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        self.memory.garden_pick.pick_model(model);
        self.save_garden_writer(cx);
    }

    /// Saves the refresh card's writer and model for the room.
    fn save_garden_writer(&mut self, cx: &mut Context<Self>) {
        if let Some(room) = self.shell.selected().map(Path::to_owned) {
            let pick = &self.memory.garden_pick;
            let agent = pick.agent().map(|agent| agent.agent.clone());
            let model = pick.model().map(str::to_owned);
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = crate::state::memory_read::set_garden_writer(
                        &room,
                        agent.as_deref(),
                        model.as_deref(),
                    ) {
                        eprintln!("Warning: could not save the note writer: {error}");
                    }
                })
                .detach();
        }
        cx.notify();
    }

    /// A click on "Refresh notes with AI": opens the card and computes the plan on a background
    /// thread. No agent is called.
    fn open_note_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // One card at a time: the review card's run or plan keeps this one shut.
        if self.memory.note_review.card_open() || !self.memory.note_refresh.open() {
            return;
        }
        self.note_refresh_focus.focus(window, cx);
        let plan_room = room.clone();
        cx.spawn(async move |this, cx| {
            let (result, pick) = cx
                .background_executor()
                .spawn(async move {
                    let plan = crate::state::memory_read::garden_plan(&plan_room);
                    let pick = crate::state::memory_read::garden_pick(&plan_room)
                        .inspect_err(|error| {
                            eprintln!("Warning: could not list the note writers: {error}");
                        })
                        .unwrap_or_default();
                    (plan, pick)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                // A plan for a room no longer shown is dropped.
                if app.shell.selected() == Some(room.as_path())
                    && matches!(app.memory.note_refresh, NoteRefresh::Planning)
                {
                    app.memory.garden_pick = pick;
                    app.memory.note_refresh.planned(result);
                    app.memory.record_vault_result(VaultResultKind::Refresh);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Run: `roomia vault garden --apply --count N` on a background thread, the garden log
    /// read each second for the notes done and tokens spent, the notes read again at the end.
    fn run_note_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(count) = self.memory.note_refresh.run() else {
            return;
        };
        let binary = self.roomia.clone();
        let writer = self
            .memory
            .garden_pick
            .writer()
            .map(|(agent, model)| (agent.to_owned(), model.map(str::to_owned)));
        cx.spawn(async move |this, cx| {
            let log_room = room.clone();
            let log_start = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::garden_log_len(&log_room) })
                .await;
            let outcome: RunOutcome = Arc::default();
            let run_room = room.clone();
            let run_outcome = outcome.clone();
            cx.background_executor()
                .spawn(async move {
                    let writer = writer
                        .as_ref()
                        .map(|(agent, model)| (agent.as_str(), model.as_deref()));
                    let result = crate::state::memory_read::run_garden(
                        binary, &run_room, count, writer, log_start,
                    );
                    if let Ok(mut slot) = run_outcome.lock() {
                        *slot = Some(result);
                    }
                })
                .detach();
            loop {
                cx.background_executor().timer(NOTE_REFRESH_POLL).await;
                let ended = outcome.lock().ok().and_then(|mut slot| slot.take());
                let read_room = room.clone();
                let runs = cx
                    .background_executor()
                    .spawn(async move {
                        crate::state::memory_read::garden_runs_since(&read_room, log_start)
                    })
                    .await;
                let (done, tokens) = memory::refresh_progress(&runs);
                let alive = this.update(cx, |app, cx| {
                    app.memory.note_refresh.progress(done, tokens);
                    if let Some(result) = ended {
                        app.memory.note_refresh.finish(result);
                        if app.shell.selected() == Some(room.as_path()) {
                            app.memory.record_vault_result(VaultResultKind::Refresh);
                            app.read_memory(cx);
                        } else {
                            // The result belongs to a room no longer shown.
                            app.memory.note_refresh.clear();
                        }
                        cx.notify();
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The floating card under a header button, as the refresh and review cards draw it.
    fn note_card(&self, id: &'static str) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        div()
            .id(id)
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(s.tiny))
            .w(px(NOTE_REFRESH_CARD_WIDTH))
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .when(super::motion::shadow(), |el| {
                el.shadow(vec![
                    gpui::BoxShadow::new(px(0.), px(theme.card.shadow_offset), hsla(c.shadow))
                        .blur_radius(px(theme.card.shadow_blur)),
                ])
            })
            .occlude()
    }

    /// The count stepper (−10, −1, +1, +10) and the quick counts (`None` is "All") both cards
    /// share; ids start with `prefix`.
    #[allow(clippy::too_many_arguments)]
    fn count_controls(
        &self,
        prefix: &'static str,
        count: usize,
        notes: usize,
        choices: &[Option<usize>],
        step: fn(&mut Self, isize),
        set: fn(&mut Self, Option<usize>),
        cx: &mut Context<Self>,
    ) -> (gpui::Div, gpui::Div) {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let step_button = |name: &str, label: &'static str, by: isize| {
            button(
                &theme,
                ElementId::Name(format!("{prefix}-{name}").into()),
                label,
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                step(this, by);
                cx.notify();
            }))
        };
        let stepper = div()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .child(step_button("minus-10", "−10", -10))
            .child(step_button("minus-1", "−1", -1))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(thousands(count as u64)),
            )
            .child(step_button("plus-1", "+1", 1))
            .child(step_button("plus-10", "+10", 10));
        let quick = div()
            .flex()
            .gap(px(s.tiny))
            .children(choices.iter().enumerate().map(|(index, choice)| {
                let label = choice
                    .map(|n| thousands(n as u64))
                    .unwrap_or_else(|| words::all().to_owned());
                let picked = choice.unwrap_or(notes).min(notes) == count;
                let choice = *choice;
                button(
                    &theme,
                    ElementId::NamedInteger(format!("{prefix}-choice").into(), index as u64),
                    label,
                    picked,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    set(this, choice);
                    cx.notify();
                }))
            }));
        (stepper, quick)
    }

    /// The review card's click-outside and Escape layer, as the refresh card's.
    pub(super) fn note_review_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = &self.memory.note_review;
        if !state.card_open() || state.is_running() {
            return None;
        }
        Some(
            div()
                .id("memory-review-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.note_review_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_note_review(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_note_review(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    fn close_note_review(&mut self, cx: &mut Context<Self>) {
        self.memory.rebuild_choice = false;
        self.memory.note_review.close();
        cx.notify();
    }

    fn note_review_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = &self.memory.note_review;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        let cancel = |cx: &mut Context<Self>| {
            button(&theme, "memory-review-cancel", words::cancel(), false)
                .on_click(cx.listener(|this, _, _, cx| this.close_note_review(cx)))
        };
        let mut card = self.note_card("memory-review-card");
        if self.memory.rebuild_choice
            && let Some((section, count)) = self
                .memory
                .snapshot()
                .and_then(|snapshot| snapshot.as_ref().ok())
                .and_then(|snapshot| memory::stale_section(&snapshot.notes))
        {
            card = card
                .child(line(words::stale_section(
                    &section,
                    &thousands(count as u64),
                )))
                .child(
                    button(
                        &theme,
                        "memory-rebuild-local",
                        words::rebuild_local(),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_note_review(cx);
                        this.rebuild_memory_pages(cx);
                    })),
                )
                .child(faint(words::redo_with_agent().into()));
        }
        match state {
            NoteReview::Planning => {
                card = card.child(faint(words::computing_plan().into()));
            }
            NoteReview::Running {
                count,
                done,
                tokens,
            } => {
                card = card
                    .child(line(words::reviewing_progress(
                        &thousands(*done as u64),
                        &thousands(*count as u64),
                    )))
                    .child(faint(words::tokens_spent(&thousands(*tokens))));
            }
            NoteReview::Planned { plan, .. } => {
                let counts = faint(words::review_counts(
                    &thousands(plan.current as u64),
                    &thousands(plan.never as u64),
                    &thousands(plan.changed as u64),
                ));
                if state.nothing_to_review() {
                    card = card
                        .child(line(words::nothing_to_review().into()))
                        .child(counts)
                        .child(div().flex().justify_end().child(cancel(cx)));
                    return card.into_any_element();
                }
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let notes = plan.notes();
                let (stepper, choices) = self.count_controls(
                    "memory-review",
                    count,
                    notes,
                    &NoteReview::CHOICES,
                    |this, by| this.memory.note_review.step_count(by),
                    |this, choice| this.memory.note_review.set_count(choice),
                    cx,
                );
                let chosen = state.reviewer();
                let picked_agent = chosen.map(|(agent, _)| agent.agent.clone());
                let agents = div().flex().flex_wrap().gap(px(s.tiny)).children(
                    plan.agents.iter().enumerate().map(|(index, agent)| {
                        let mut label = if agent.quota_left {
                            agent.agent.clone()
                        } else {
                            words::agent_no_quota(&agent.agent)
                        };
                        if agent.leader {
                            label.push_str(words::agent_leader_suffix());
                        }
                        // The estimate counts packet tokens, the same for every agent.
                        label.push_str(&words::agent_tokens_suffix(&thousands(summary.tokens)));
                        button(
                            &theme,
                            ElementId::NamedInteger("memory-review-agent".into(), index as u64),
                            label,
                            picked_agent.as_deref() == Some(agent.agent.as_str()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.note_review.set_reviewer(index);
                            cx.notify();
                        }))
                    }),
                );
                let models = chosen.map(|(agent, model)| {
                    let mut listed: Vec<Option<String>> = vec![None];
                    for model in agent.model.iter().chain(&agent.models) {
                        if !listed.iter().flatten().any(|seen| seen == model) {
                            listed.push(Some(model.clone()));
                        }
                    }
                    let current = model.map(str::to_owned);
                    div().flex().flex_wrap().gap(px(s.tiny)).children(
                        listed.into_iter().enumerate().map(|(index, choice)| {
                            let label = choice
                                .clone()
                                .unwrap_or_else(|| words::model_default().to_owned());
                            let picked = choice == current;
                            button(
                                &theme,
                                ElementId::NamedInteger("memory-review-model".into(), index as u64),
                                label,
                                picked,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.memory.note_review.set_model(choice.clone());
                                    cx.notify();
                                },
                            ))
                        }),
                    )
                });
                let estimate = if summary.over_budget {
                    words::review_estimate_over_budget(
                        &thousands(summary.notes as u64),
                        &thousands(summary.batches as u64),
                        &thousands(summary.tokens),
                    )
                } else {
                    words::review_estimate(
                        &thousands(summary.notes as u64),
                        &thousands(summary.batches as u64),
                        &thousands(summary.tokens),
                    )
                };
                let run = button(&theme, "memory-review-run", words::run(), state.can_run());
                let run = if state.can_run() {
                    run.on_click(cx.listener(|this, _, _, cx| this.run_note_review(cx)))
                } else {
                    run.text_color(hsla(c.faint))
                };
                card = card
                    .child(line(words::notes_pending(&thousands(notes as u64))))
                    .child(counts)
                    .child(faint(words::how_many_review().into()))
                    .child(stepper)
                    .child(choices)
                    .child(faint(words::reviewer().into()))
                    .map(|el| {
                        if plan.agents.is_empty() {
                            el.child(
                                line(words::no_reviewer_agent().into()).text_color(hsla(c.warn)),
                            )
                        } else {
                            el.child(agents)
                        }
                    })
                    .when_some(models, |el, models| {
                        el.child(faint(words::model().into())).child(models)
                    })
                    .child(
                        line(estimate).when(summary.over_budget, |el| el.text_color(hsla(c.warn))),
                    )
                    .child(faint(words::today_budget(
                        &thousands(plan.spent),
                        &thousands(plan.limit),
                        &thousands(summary.budget_left),
                    )))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s.small))
                            .child(cancel(cx))
                            .child(run),
                    );
            }
            NoteReview::Idle | NoteReview::Done { .. } | NoteReview::Failed(_) => {}
        }
        card.into_any_element()
    }

    /// A click on "Review pending notes": opens the card and computes the review plan on a
    /// background thread. No agent is called.
    fn open_note_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // One card at a time: the refresh card's run or plan keeps this one shut.
        if self.memory.note_refresh.card_open() || !self.memory.note_review.open() {
            return;
        }
        self.note_review_focus.focus(window, cx);
        let plan_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::review_plan(&plan_room) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() == Some(room.as_path())
                    && matches!(app.memory.note_review, NoteReview::Planning)
                {
                    app.memory.note_review.planned(result);
                    app.memory.record_vault_result(VaultResultKind::Review);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Run: `roomia vault review --apply --count N --agent A [--model M]` on a background
    /// thread, `vault-reviews.jsonl` read each second for the notes reviewed and tokens spent,
    /// the notes read again at the end.
    fn run_note_review(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(run) = self.memory.note_review.run() else {
            return;
        };
        self.memory.rebuild_choice = false;
        let binary = self.roomia.clone();
        cx.spawn(async move |this, cx| {
            let log_room = room.clone();
            let log_start = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::review_log_len(&log_room) })
                .await;
            let outcome: RunOutcome = Arc::default();
            let run_room = room.clone();
            let run_outcome = outcome.clone();
            cx.background_executor()
                .spawn(async move {
                    let result =
                        crate::state::memory_read::run_review(binary, &run_room, &run, log_start);
                    if let Ok(mut slot) = run_outcome.lock() {
                        *slot = Some(result);
                    }
                })
                .detach();
            loop {
                cx.background_executor().timer(NOTE_REFRESH_POLL).await;
                let ended = outcome.lock().ok().and_then(|mut slot| slot.take());
                let read_room = room.clone();
                let reviews = cx
                    .background_executor()
                    .spawn(async move {
                        crate::state::memory_read::reviews_since(&read_room, log_start)
                    })
                    .await;
                let (done, tokens) = memory::review_progress(&reviews);
                let alive = this.update(cx, |app, cx| {
                    app.memory.note_review.progress(done, tokens);
                    if let Some(result) = ended {
                        app.memory.note_review.finish(result);
                        if app.shell.selected() == Some(room.as_path()) {
                            app.memory.record_vault_result(VaultResultKind::Review);
                            app.read_memory(cx);
                        } else {
                            app.memory.note_review.clear();
                        }
                        cx.notify();
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The Finder box that sits on top of the sidebar.
    fn memory_finder_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.memory_input == super::MemoryInput::Finder;
        let query = &self.memory.finder_query;
        div()
            .id("memory-finder")
            .track_focus(&self.memory_finder_focus)
            .flex_none()
            .m(px(s.pad_small))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .rounded(px(theme.radii.button))
            .text_size(px(s.text_small))
            .text_color(hsla(if query.is_empty() { c.faint } else { c.text }))
            .child(if query.is_empty() {
                words::find_note_placeholder().to_owned()
            } else {
                query.clone()
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory_input = super::MemoryInput::Finder;
                    this.memory_cursor = this.memory.finder_query.chars().count();
                    this.memory_finder_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_finder_key(event, cx);
            }))
            .into_any_element()
    }

    /// The Finder rows: the hits for the box text, or the recent notes when it is empty.
    fn memory_finder_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let f = &theme.finder;
        let hits = self.memory.finder_hits();
        let concepts = self.memory.finder_concepts();
        let row = self.memory.finder_row.min(hits.len().saturating_sub(1));
        let heading = if self.memory.finder_query.trim().is_empty() {
            words::recent_notes()
        } else {
            words::view_notes()
        };
        let empty = hits.is_empty().then(|| {
            if self.memory.finder_query.trim().is_empty() {
                words::no_notes_opened()
            } else {
                words::no_note_matches()
            }
        });
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_y_hidden()
            .child(
                div()
                    .flex_none()
                    .px(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(heading),
            )
            .when_some(empty, |el, text| {
                el.child(
                    div()
                        .px(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text),
                )
            })
            .children(hits.into_iter().enumerate().map(|(position, hit)| {
                let path = hit.path.clone();
                let selected = position == row;
                let mut labels = crate::state::finder::reason_labels(&hit);
                let tag = hit
                    .strongest()
                    .zip(labels.next())
                    .map(|(reason, label)| (label, f.color(reason)));
                let others = labels.collect::<Vec<_>>().join(", ");
                let others = (!others.is_empty()).then(|| SharedString::from(others));
                div()
                    .id(ElementId::NamedInteger(
                        "memory-finder-hit".into(),
                        position as u64,
                    ))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .px(px(s.pad_small))
                    .py(px(s.pad_small / 2.0))
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(hsla(c.raised)))
                    .when(!selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.text))
                                    .child(hit.title),
                            )
                            .when_some(tag, |el, (label, color)| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .px(px(f.tag_pad))
                                        .rounded(px(f.tag_radius))
                                        .bg(hsla(color.fade(f.tag_fill_alpha)))
                                        .text_size(px(f.tag_size))
                                        .text_color(hsla(color))
                                        .child(label),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.pad_small))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(hit.summary),
                            )
                            .when_some(others, |el, labels| {
                                el.child(
                                    div()
                                        .id("memory-finder-other-reasons")
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(f.tag_size.min(s.text_small)))
                                        .text_color(hsla(c.muted))
                                        .tooltip(tip(
                                            labels.clone(),
                                            theme.clone(),
                                            self.fonts.ui.clone(),
                                        ))
                                        .child(labels),
                                )
                            }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.open_finder_note(&path, cx);
                    }))
            }))
            .when(!concepts.is_empty(), |el| {
                el.child(
                    div()
                        .flex_none()
                        .px(px(s.pad_small))
                        .pt(px(s.pad_small))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(words::missing_notes()),
                )
                .children(concepts.into_iter().map(|concept| {
                    div()
                        .flex_none()
                        .flex()
                        .flex_col()
                        .px(px(s.pad_small))
                        .py(px(s.pad_small / 2.0))
                        .child(
                            div()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.text))
                                .child(concept.term),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(words::missing_note_detail(&concept.notes)),
                        )
                }))
            })
            .into_any_element()
    }

    /// Opens a Finder hit in the note view and leaves the box.
    fn open_finder_note(&mut self, path: &str, cx: &mut Context<Self>) {
        self.memory.select(path);
        self.memory.finder_query.clear();
        self.memory.finder_row = 0;
        self.memory_input = super::MemoryInput::None;
        cx.notify();
    }

    /// Keys in the Finder box: type, up and down move the row, enter opens it, escape leaves.
    fn memory_finder_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        match keystroke.key.as_str() {
            "up" | "down" => {
                let len = self.memory.finder_hits().len();
                let by = if keystroke.key == "up" { -1 } else { 1 };
                self.memory.finder_row =
                    crate::state::finder::step(self.memory.finder_row, by, len);
            }
            "enter" => {
                let hits = self.memory.finder_hits();
                let row = self.memory.finder_row.min(hits.len().saturating_sub(1));
                if let Some(hit) = hits.get(row) {
                    self.open_finder_note(&hit.path, cx);
                }
                return;
            }
            "escape" => {
                self.memory.finder_query.clear();
                self.memory.finder_row = 0;
                self.memory_input = super::MemoryInput::None;
            }
            key => {
                let typed = typed(
                    keystroke.key_char.as_deref(),
                    keystroke.modifiers.control,
                    keystroke.modifiers.platform,
                );
                let before = self.memory.finder_query.clone();
                let mut chars: Vec<char> = before.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, key, typed);
                self.memory.finder_query = chars.into_iter().collect();
                if self.memory.finder_query != before {
                    self.memory.finder_row = 0;
                }
            }
        }
        cx.notify();
    }

    fn memory_search(&self, search: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.memory_input == super::MemoryInput::Search && !self.memory.about_focused;
        div()
            .id("memory-search")
            .when(!self.memory.about_focused, |el| {
                el.track_focus(&self.memory_search_focus)
            })
            .flex_none()
            .m(px(s.pad_small))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .rounded(px(theme.radii.button))
            .text_size(px(s.text_small))
            .text_color(hsla(if search.is_empty() { c.faint } else { c.text }))
            .child(if search.is_empty() {
                words::search_notes_placeholder().to_owned()
            } else {
                search.to_owned()
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory.about_focused = false;
                    this.memory_input = super::MemoryInput::Search;
                    this.memory_cursor = this.memory.search.chars().count();
                    this.memory_search_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
            }))
            .into_any_element()
    }

    /// Shows or hides the note list, and saves the choice in the theme file (`layout.
    /// memory_list_open`) the way the Settings window saves any layout key.
    fn toggle_memory_list(&mut self, cx: &mut Context<Self>) {
        let open = !self.theme.layout.memory_list_open;
        let mut theme = (*self.theme).clone();
        theme.layout.memory_list_open = open;
        self.theme = std::sync::Arc::new(theme);
        cx.notify();
        let Some(path) = self.theme_path.clone() else {
            return;
        };
        cx.background_executor()
            .spawn(async move {
                let check = |text: &str| crate::theme::Theme::parse(text).map(drop);
                let saved = roomia_core::settings::TomlFile::load(&path)
                    .map_err(|error| format!("{error:#}"))
                    .and_then(|mut file| {
                        file.set(
                            "layout.memory_list_open",
                            toml_edit::Value::from(open),
                            check,
                        )
                        .map_err(|error| format!("{error:?}"))
                    });
                if let Err(error) = saved {
                    eprintln!("theme: could not save layout.memory_list_open: {error}");
                }
            })
            .detach();
    }

    fn memory_tree_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if let Some(job) = self.memory.search_job() {
            Self::search_note_bodies(job, cx);
        }
        let count = self.memory.tree_rows().len();
        let list = uniform_list(
            "memory-tree",
            count,
            cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                this.memory_tree_rows(range, cx)
            }),
        )
        .track_scroll(&self.memory_scroll)
        .flex_1()
        .min_h_0();
        if !self.memory.searching_bodies() {
            return list.into_any_element();
        }
        // Body hits stream in: say so while the background scan runs.
        let s = &self.theme.sizes;
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex_none()
                    .px(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(self.theme.colors.faint))
                    .child(words::searching_bodies()),
            )
            .child(list)
            .into_any_element()
    }

    fn memory_tree_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let rows = self.memory.tree_rows();
        rows.iter()
            .enumerate()
            .skip(range.start)
            .take(range.len())
            .map(|(position, row)| {
                let indent = px(s.pad_small + row.depth as f32 * s.pad_small);
                let path = row.path.clone();
                if row.is_folder {
                    return div()
                        .id(ElementId::NamedInteger(
                            "memory-folder".into(),
                            position as u64,
                        ))
                        .h(px(s.row_height))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .pl(indent)
                        .pr(px(s.pad_small))
                        .rounded(px(theme.radii.row))
                        .cursor_pointer()
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.muted))
                        .hover(|style| style.bg(hsla(c.hover)))
                        .child(if row.open { "▾" } else { "▸" })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(row.name.clone()),
                        )
                        .child(
                            div()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(hsla(c.faint))
                                .child(row.count.to_string()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.toggle_folder(&path);
                            cx.notify();
                        }))
                        .into_any_element();
                }
                let Some(note) = self.memory.notes().iter().find(|note| note.path == path) else {
                    return div().into_any_element();
                };
                let selected = self.memory.selected_path() == Some(path.as_str());
                // A page's title is its file's whole path, which its folders already say.
                let title = if is_wiki(&path) {
                    note_stem(note).to_owned()
                } else {
                    note_title(note)
                };
                div()
                    .id(ElementId::NamedInteger(
                        "memory-note".into(),
                        position as u64,
                    ))
                    .h(px(s.row_height))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(indent)
                    .pr(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_size(px(s.text_small))
                    .text_color(hsla(if selected { c.text } else { c.faint }))
                    .when(selected, |el| el.bg(hsla(c.raised)))
                    .when(!selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.memory.select(&path);
                        this.memory_input = super::MemoryInput::None;
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }

    fn memory_bulletin_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let all_entries = self.memory.all_bulletin_entries();
        let entries = self.memory.bulletin_entries();
        let agents = self.memory.bulletin_agents();
        let outcomes = self.memory.bulletin_outcomes();
        let filter = &self.memory.bulletin_filter;
        let about = filter.about.clone();
        let about_focused =
            self.memory_input == super::MemoryInput::Search && self.memory.about_focused;

        let about_input = div()
            .id("memory-bulletin-about")
            .when(self.memory.about_focused, |el| {
                el.track_focus(&self.memory_search_focus)
            })
            .flex_1()
            .min_w(px(160.0))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .border_1()
            .border_color(hsla(if about_focused { c.accent } else { c.line }))
            .rounded(px(theme.radii.button))
            .text_size(px(s.text_small))
            .text_color(hsla(if about.is_empty() { c.faint } else { c.text }))
            .child(if about.is_empty() {
                words::filter_about_placeholder().to_owned()
            } else {
                about
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory.about_focused = true;
                    this.memory_input = super::MemoryInput::Search;
                    this.memory_cursor = this.memory.bulletin_filter.about.chars().count();
                    this.memory_search_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
            }));

        let agent_chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .pr(px(s.tiny))
                    .child(words::agent_label()),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-agent-all",
                    words::all(),
                    filter.agent.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.agent = None;
                    cx.notify();
                })),
            )
            .children(agents.iter().enumerate().map(|(i, agent)| {
                let active = filter
                    .agent
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(agent));
                let target = agent.clone();
                button(
                    &theme,
                    ElementId::NamedInteger("memory-bulletin-agent".into(), i as u64),
                    agent,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if active {
                        this.memory.bulletin_filter.agent = None;
                    } else {
                        this.memory.bulletin_filter.agent = Some(target.clone());
                    }
                    cx.notify();
                }))
            }));

        let outcome_chips = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .pr(px(s.tiny))
                    .child(words::outcome_label()),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-outcome-all",
                    words::all(),
                    filter.outcome.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.outcome = None;
                    cx.notify();
                })),
            )
            .children(outcomes.iter().enumerate().map(|(i, outcome)| {
                let active = filter
                    .outcome
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(outcome));
                let target = outcome.clone();
                button(
                    &theme,
                    ElementId::NamedInteger("memory-bulletin-outcome".into(), i as u64),
                    outcome,
                    active,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if active {
                        this.memory.bulletin_filter.outcome = None;
                    } else {
                        this.memory.bulletin_filter.outcome = Some(target.clone());
                    }
                    cx.notify();
                }))
            }));

        let filters_bar = div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.small))
                    .child(about_input)
                    .when(filter.is_active(), |el| {
                        el.child(
                            button(&theme, "memory-bulletin-clear", words::clear(), false)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.memory.bulletin_filter.clear();
                                    this.memory_cursor = 0;
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .child(agent_chips)
            .child(outcome_chips);

        let content = if all_entries.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::no_sessions()))
                .into_any_element()
        } else if entries.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::no_matching_sessions()))
                .into_any_element()
        } else {
            let notes = self.memory.notes();
            div()
                .id("memory-bulletin-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(entries.iter().cloned().map(|entry| {
                    let path = entry.path.clone();
                    let tone = if entry.is_leader {
                        c.accent
                    } else {
                        outcome_color(outcome_tone(&entry.outcome), &theme)
                    };
                    let outcome_label = if entry.outcome.is_empty() {
                        "—".to_owned()
                    } else {
                        entry.outcome.clone()
                    };
                    let summary_el = linked_inline(
                        &entry.summary,
                        entry.index,
                        self.memory.note_links(),
                        notes,
                        &theme,
                        cx,
                    );
                    div()
                        .id(ElementId::NamedInteger(
                            "memory-bulletin-row".into(),
                            entry.index as u64,
                        ))
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.pad_small))
                        .px(px(s.pad))
                        .py(px(s.pad_small))
                        .border_b_1()
                        .border_color(hsla(c.line_soft))
                        .cursor_pointer()
                        .hover(|style| style.bg(hsla(c.hover)))
                        .child(
                            div()
                                .flex_none()
                                .w(px(86.0))
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(entry.date),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(90.0))
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(if entry.agent.is_empty() {
                                    "—".to_owned()
                                } else {
                                    entry.agent
                                }),
                        )
                        .child(pill(
                            &theme,
                            outcome_label,
                            tone,
                            tone.alpha(theme.opacity.pill_soft),
                        ))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.text))
                                .child(summary_el),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.open_link(&path);
                            this.memory_input = super::MemoryInput::None;
                            cx.notify();
                        }))
                }))
                .into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(filters_bar)
            .child(content)
            .into_any_element()
    }

    fn memory_note_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some((selected, links)) = self.memory.selected().zip(self.memory.note_links()) else {
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, words::select_or_create()))
                .into_any_element();
        };
        // The snapshot keeps stubs (plan H13): the body is read from disk now, once, and kept in
        // the tab's small cache until an edit or the cache's limit drops it.
        let loaded = match self.memory.body(&selected.path) {
            BodyView::Loaded(loaded) => loaded,
            BodyView::Reading => {
                if let Some(request) = self.memory.request_body(&selected.path) {
                    Self::load_note_body(request, cx);
                }
                return div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(note_message(&theme, words::reading_note()))
                    .into_any_element();
            }
            BodyView::Failed(error) => {
                return div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(note_message(&theme, &error))
                    .into_any_element();
            }
        };
        let can_back = self.memory.can_go_back();
        let backlinks = links.to(&selected.path);
        let status = selected.note.status();
        // A wiki page is not a note: nothing checks it, and there is nothing to mark on it.
        let page = is_wiki(&selected.path);
        let mark = (!page)
            .then(|| staleness_mark(selected.state, !loaded.note.paths().is_empty()))
            .flatten();
        let show_unverified = is_unverified(selected);
        let mut actions = div().flex().flex_wrap().gap(px(s.small)).when(!page, |el| {
            el.child(self.mark_wrong_button(&theme))
                .child(self.mark_outdated_button(&theme))
                .child(self.comment_button(&theme))
                .child(self.copy_to_user_button(&theme))
        });
        if selected.path.starts_with("user/") {
            let editable = Arc::clone(&loaded);
            let path = selected.path.clone();
            actions = actions.child(
                button(&theme, "memory-edit", words::edit_note(), false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.memory_input = super::MemoryInput::Editor;
                        this.memory_cursor = editable.note.body.chars().count();
                        this.memory
                            .begin_edit(path.clone(), editable.note.body.clone(), false);
                        this.memory_editor_focus.focus(window, cx);
                        cx.notify();
                    },
                )),
            );
        }
        let body = linked_body(
            &loaded.blocks,
            &Reader {
                links,
                notes: self.memory.notes(),
                theme: &theme,
                mono: &self.fonts.mono,
                code_links: page && self.tabs().contains(&super::Tab::Project),
            },
            cx,
        );
        let linked_from = if backlinks.is_empty() {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(words::no_backlinks())
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .children(backlinks.iter().filter_map(|&index| {
                    self.memory.notes().get(index).map(|backlink| {
                        let path = backlink.path.clone();
                        div()
                            .id(SharedString::from(format!("backlink-{path}")))
                            .flex_none()
                            .cursor_pointer()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.accent_2))
                            .hover(|style| style.text_color(hsla(c.text)))
                            .child(note_title(backlink))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.memory.open_link(&path);
                                this.memory_input = super::MemoryInput::None;
                                cx.notify();
                            }))
                            .into_any_element()
                    })
                }))
                .into_any_element()
        };
        let mut body_el = div()
            .id("memory-note-body")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(s.pad * 2.0))
            .py(px(s.pad))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .when(can_back, |el| {
                        el.child(
                            button(&theme, "memory-back", words::back(), false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.memory.go_back();
                                    this.memory_input = super::MemoryInput::None;
                                    cx.notify();
                                }),
                            ),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_title))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(note_title(selected)),
                    ),
            )
            .when(
                status.is_some() || mark.is_some() || show_unverified,
                |el| {
                    el.child(
                        div()
                            .flex_none()
                            .flex()
                            .flex_wrap()
                            .gap(px(s.small))
                            .when_some(status, |row, status| {
                                let (text, background) = if is_proposed(selected) {
                                    (c.accent_2, c.accent.alpha(theme.opacity.pill_soft))
                                } else {
                                    (c.muted, c.raised)
                                };
                                row.child(pill(&theme, status.to_owned(), text, background))
                            })
                            .when_some(mark, |row, mark| {
                                let color = mark.color(&theme);
                                row.child(pill(
                                    &theme,
                                    mark.text(),
                                    color,
                                    color.alpha(theme.opacity.pill_soft),
                                ))
                            })
                            .when(show_unverified, |el| {
                                el.child(pill(
                                    &theme,
                                    words::unverified(),
                                    c.warn,
                                    c.warn.alpha(theme.opacity.pill_soft),
                                ))
                            }),
                    )
                },
            )
            .child(actions)
            .child(
                div()
                    .flex_none()
                    .min_w_0()
                    .text_size(px(s.text - 1.0))
                    .whitespace_normal()
                    .text_color(hsla(c.muted))
                    .child(note_metadata(selected)),
            )
            .child(body)
            .when_some(self.memory_affects_section(selected, cx), |el, section| {
                el.child(section)
            })
            .child(
                div()
                    .flex_none()
                    .pt(px(s.pad_small))
                    .border_t_1()
                    .border_color(hsla(c.line))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child(words::linked_from()),
            )
            .child(linked_from);
        if let Some(error) = &self.memory.error {
            body_el = body_el.child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            );
        }
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body_el)
            .into_any_element()
    }

    /// "What this affects", above "Linked from" on a file note: who uses the file, its tests,
    /// and the decisions, rules and problems about it. `None` for any other note.
    fn memory_affects_section(
        &self,
        selected: &MemoryNote,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if selected.note.kind() != Some(Kind::File) {
            return None;
        }
        if let Some(request) = self.memory.request_affects(&selected.path, Instant::now()) {
            Self::load_affects(request, cx);
        }
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let line = |text: String, color: Color| {
            div()
                .flex_none()
                .min_w_0()
                .whitespace_normal()
                .text_color(hsla(color))
                .child(text)
                .into_any_element()
        };
        let heading = |text: String| {
            div()
                .flex_none()
                .min_w_0()
                .whitespace_normal()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.muted))
                .child(text)
                .into_any_element()
        };
        let section = div()
            .flex_none()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .pt(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small));
        let found = match self.memory.affects_view(&selected.path) {
            AffectsView::Nothing => return None,
            AffectsView::Ready(found) => found,
            AffectsView::Reading => {
                return Some(
                    section
                        .child(heading(words::affects_title().to_owned()))
                        .child(line(words::affects_reading().to_owned(), c.faint))
                        .into_any_element(),
                );
            }
            AffectsView::Failed(error) => {
                return Some(
                    section
                        .child(heading(words::affects_title().to_owned()))
                        .child(line(words::affects_failed(&error), c.bad))
                        .into_any_element(),
                );
            }
        };

        let mut rows = vec![heading(words::affects_title_of(&found.file))];
        let look = match &found.look {
            Look::Fresh => None,
            Look::Untied => Some((words::affects_untied().to_owned(), c.faint)),
            Look::Little { lines } => Some((words::affects_little(*lines), c.muted)),
            Look::Changed { path, lines } => Some((
                words::affects_needs_look(&words::affects_changed(path, *lines)),
                c.warn,
            )),
            Look::Gone { path } => {
                Some((words::affects_needs_look(&words::affects_gone(path)), c.bad))
            }
            Look::Unknown { path } => Some((
                words::affects_needs_look(&words::affects_unknown(path)),
                c.warn,
            )),
        };
        if let Some((text, color)) = look {
            rows.push(line(text, color));
        }

        rows.push(heading(words::affects_used_by().to_owned()));
        for user in &found.users {
            rows.push(affects_row(
                "affects-user",
                user.file.clone(),
                user.note.clone(),
                &theme,
                cx,
            ));
        }
        if found.users.is_empty() {
            rows.push(line(words::affects_none_found().to_owned(), c.faint));
        }
        if found.further > 0 {
            rows.push(line(words::affects_further(found.further), c.muted));
        }

        rows.push(heading(words::affects_tests().to_owned()));
        if found.tested_inside {
            rows.push(line(words::affects_inside().to_owned(), c.text));
        }
        for test in &found.tests {
            rows.push(affects_row(
                "affects-test",
                test.file.clone(),
                test.note.clone(),
                &theme,
                cx,
            ));
        }
        if !found.tested_inside && found.tests.is_empty() {
            rows.push(line(words::affects_none_found().to_owned(), c.faint));
        }
        if found.commands.is_empty() {
            rows.push(line(words::affects_no_command().to_owned(), c.faint));
        } else {
            for command in &found.commands {
                rows.push(line(words::affects_command(command), c.muted));
            }
            if !found.trusted {
                rows.push(line(words::affects_untrusted().to_owned(), c.warn));
            }
        }

        rows.push(heading(words::affects_decisions().to_owned()));
        for (id, title, notes) in [
            ("affects-tied", words::affects_tied(), &found.tied),
            (
                "affects-rule",
                words::affects_room_rules(),
                &found.room_rules,
            ),
        ] {
            if notes.is_empty() {
                rows.push(line(words::affects_none(title), c.faint));
                continue;
            }
            rows.push(line(title.to_owned(), c.muted));
            for path in notes {
                let label = self
                    .memory
                    .notes()
                    .iter()
                    .find(|note| note.path == *path)
                    .map_or_else(|| path.clone(), note_title);
                rows.push(affects_row(id, label, Some(path.clone()), &theme, cx));
            }
        }
        Some(section.children(rows).into_any_element())
    }

    /// Reads what a file note's file affects off the UI thread.
    fn load_affects(request: AffectsRequest, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (room, path) = (request.room.clone(), request.path.clone());
            let found = cx
                .background_executor()
                .spawn(async move { memory_read::affects(&room, &path) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.finish_affects(&request, found);
                cx.notify();
            });
        })
        .detach();
    }

    fn memory_editor_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some(editor) = self.memory.editor.as_ref() else {
            return div().flex_1().into_any_element();
        };
        let editor_path = editor.path.clone();
        let text = editor.text.clone();
        let save_label = if self.memory.saving {
            words::saving()
        } else {
            words::save()
        };
        let head = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_1()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(editor_path.clone()),
            )
            .child(
                button(&theme, "memory-save", save_label, true)
                    .on_click(cx.listener(move |this, _, _, cx| this.save_memory_note(cx))),
            )
            .child(
                button(&theme, "memory-cancel-edit", words::close(), false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory_input = super::MemoryInput::None;
                        if let Some(relative) = this.memory.close_editor() {
                            this.discard_new_note(relative, cx);
                        }
                        cx.notify();
                    },
                )),
            );
        let text_area = div()
            .id("memory-editor")
            .track_focus(&self.memory_editor_focus)
            .flex_1()
            .min_h_0()
            .m(px(s.pad))
            .p(px(s.pad))
            .rounded(px(theme.radii.pane))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.sidebar))
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .child(text)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.memory_input = super::MemoryInput::Editor;
                    this.memory_cursor = this
                        .memory
                        .editor
                        .as_ref()
                        .map_or(0, |editor| editor.text.chars().count());
                    this.memory_editor_focus.focus(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
            }));
        let mut column = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(head)
            .child(text_area);
        if let Some(error) = &self.memory.error {
            column = column.child(
                div()
                    .flex_none()
                    .px(px(s.pad))
                    .pb(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            );
        }
        column.into_any_element()
    }

    /// The sidebar card's "Last note" mode: the title and summary of the newest note.
    pub(super) fn vault_preview_last_note(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let Some(note) = memory::newest_note(self.memory.notes()) else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(words::no_notes_yet())
                .into_any_element();
        };
        // Without a summary the card shows the body's line after the title: the body is read
        // for it like for the note view (one note, kept in the same cache).
        let summary = match note.note.summary() {
            Some(summary) => summary.to_owned(),
            None => match self.memory.body(&note.path) {
                BodyView::Loaded(loaded) => loaded
                    .note
                    .body
                    .lines()
                    .map(|line| line.trim().trim_start_matches('#').trim())
                    .find(|line| !line.is_empty() && *line != note_title(note))
                    .unwrap_or_default()
                    .to_owned(),
                BodyView::Reading => {
                    if let Some(request) = self.memory.request_body(&note.path) {
                        Self::load_note_body(request, cx);
                    }
                    String::new()
                }
                BodyView::Failed(_) => String::new(),
            },
        };
        div()
            .size_full()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .child(
                div()
                    .flex_none()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(note_stem(note).to_owned()),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(summary),
            )
            .into_any_element()
    }

    fn memory_input_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let typed = typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match self.memory_input {
            super::MemoryInput::Search => {
                if self.memory.about_focused && self.memory.view == MemoryView::Bulletin {
                    let mut chars: Vec<char> = self.memory.bulletin_filter.about.chars().collect();
                    edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                    self.memory.bulletin_filter.about = chars.into_iter().collect();
                } else {
                    let mut chars: Vec<char> = self.memory.search.chars().collect();
                    edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                    self.memory.search = chars.into_iter().collect();
                    self.memory_scroll = gpui::UniformListScrollHandle::new();
                }
                cx.notify();
            }
            super::MemoryInput::Finder | super::MemoryInput::Title => {}
            super::MemoryInput::Editor => {
                let Some(editor) = &mut self.memory.editor else {
                    return;
                };
                let mut chars: Vec<char> = editor.text.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, &keystroke.key, typed);
                editor.text = chars.into_iter().collect();
                cx.notify();
            }
            super::MemoryInput::None => {}
        }
    }

    /// Reads and parses one note's body off the UI thread for the note view.
    fn load_note_body(request: BodyRequest, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let (root, path) = (request.root.clone(), request.path.clone());
            let loaded = cx
                .background_executor()
                .spawn(async move { note_body::load(&root, &path) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.finish_body(&request, loaded);
                cx.notify();
            });
        })
        .detach();
    }

    /// Streams a body search (plan H13): reads the candidates a chunk at a time on a background
    /// thread and shows each chunk's hits at once. A newer search text or snapshot makes the
    /// tab refuse the next chunk's hits, and the job stops there.
    fn search_note_bodies(mut job: SearchJob, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Some(chunk) = job.next_chunk(note_body::SEARCH_CHUNK) {
                let root = job.root.clone();
                let query = job.key.query.clone();
                let hits = cx
                    .background_executor()
                    .spawn(async move { note_body::scan_bodies(&root, &chunk, &query) })
                    .await;
                let alive = this.update(cx, |app, cx| {
                    let (alive, changed) = app.memory.add_body_hits(&job.key, hits);
                    if changed {
                        cx.notify();
                    }
                    alive
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
            }
            let _ = this.update(cx, |app, cx| {
                if app.memory.finish_body_search(&job.key) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The "New note" title field: Enter creates the note, Escape drops it.
    fn memory_title_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let (before, after) = self.memory_title.split();
        let empty = before.is_empty() && after.is_empty();
        let focus = self.memory_title_focus.clone();
        let input = div()
            .id("memory-note-title")
            .track_focus(&self.memory_title_focus)
            .w_full()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.accent))
            .overflow_hidden()
            .whitespace_nowrap()
            .cursor_text()
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .child(before)
            .child(div().w(px(1.)).h(px(s.text)).bg(hsla(c.accent_2)))
            .child(after)
            .when(empty, |el| {
                el.child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(words::note_title_placeholder()),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |_, _, window, cx| {
                    focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_title_key(event, cx);
            }));
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(480.))
                    .max_w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(input)
                    .child(
                        div()
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .child(words::note_title_hint()),
                    ),
            )
            .into_any_element()
    }

    fn memory_title_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        // Shortcuts pass through to the app.
        if keystroke.modifiers.control || keystroke.modifiers.platform {
            return;
        }
        let typed = typed(
            keystroke.key_char.as_deref(),
            keystroke.modifiers.control,
            keystroke.modifiers.platform,
        );
        match self.memory_title.key(&keystroke.key, typed) {
            Outcome::Edited => {}
            Outcome::Submit => {
                let title = self.memory_title.text();
                self.memory_title = LineInput::default();
                self.memory_input = super::MemoryInput::None;
                self.create_memory_note(title, cx);
            }
            Outcome::Cancel => {
                self.memory_title = LineInput::default();
                self.memory_input = super::MemoryInput::None;
                self.focus_pending = true;
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Removes the empty file "New note" made for a note closed without saving, then reads the
    /// vault again so it leaves the tree.
    fn discard_new_note(&mut self, relative: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(
                    async move { crate::state::memory_read::discard_empty_note(&room, &relative) },
                )
                .await;
            let _ = this.update(cx, |app, cx| match result {
                Ok(true) => app.read_memory(cx),
                Ok(false) => {}
                Err(error) => {
                    app.memory.error = Some(error);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn create_memory_note(&mut self, title: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            self.memory.error = Some(words::select_room_before_creating().into());
            cx.notify();
            return;
        };
        self.memory.saving = true;
        let title = title.trim().to_owned();
        let title = (!title.is_empty()).then_some(title);
        let read_room = room.clone();
        let read_title = title.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::state::memory_read::create_user_note(&read_room, read_title.as_deref())
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.saving = false;
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                match result {
                    Ok(path) => {
                        // A titled note opens on its heading; an empty title keeps a blank note.
                        let text = title
                            .as_ref()
                            .map_or_else(String::new, |title| format!("# {title}\n\n"));
                        app.memory.open_new_note(path, text);
                        app.memory_input = super::MemoryInput::Editor;
                        app.memory_cursor = app
                            .memory
                            .editor
                            .as_ref()
                            .map_or(0, |editor| editor.text.chars().count());
                        app.memory_editor_focus_pending = true;
                        app.read_memory(cx);
                    }
                    Err(error) => {
                        app.memory_input = super::MemoryInput::None;
                        app.memory.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_memory_note(&mut self, cx: &mut Context<Self>) {
        let (Some(room), Some(editor)) = (
            self.shell.selected().map(Path::to_owned),
            self.memory.editor.clone(),
        ) else {
            return;
        };
        if self.memory.saving {
            return;
        }
        self.memory.saving = true;
        let read_room = room.clone();
        cx.spawn(async move |this, cx| {
            let path = editor.path.clone();
            let content = editor.text.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    crate::state::memory_read::save_user_note(&read_room, &path, &content)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                app.memory.finish_save(result);
                if app.memory.error.is_none() {
                    app.memory.editor = None;
                    app.memory_input = super::MemoryInput::None;
                    app.read_memory(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn mark_wrong_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-mark-wrong",
            words::mark_wrong(),
            self.fonts.ui.clone(),
        )
    }

    fn mark_outdated_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-mark-outdated",
            words::mark_outdated(),
            self.fonts.ui.clone(),
        )
    }

    fn comment_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-comment",
            words::comment(),
            self.fonts.ui.clone(),
        )
    }

    fn copy_to_user_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-copy-to-user",
            words::copy_to_user_note(),
            self.fonts.ui.clone(),
        )
    }
}

/// One row of "What this affects". Opens `note` on a click; plain text for a file with none.
fn affects_row(
    kind: &str,
    label: String,
    note: Option<String>,
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let s = &theme.sizes;
    let c = &theme.colors;
    let row = div().flex_none().min_w_0().pl(px(s.pad_small));
    let Some(path) = note else {
        return row.text_color(hsla(c.text)).child(label).into_any_element();
    };
    let hover = c.text;
    row.id(SharedString::from(format!("{kind}-{path}")))
        .cursor_pointer()
        .text_color(hsla(c.accent_2))
        .hover(move |style| style.text_color(hsla(hover)))
        .child(label)
        .on_click(cx.listener(move |this, _, _, cx| {
            this.memory.open_link(&path);
            this.memory_input = super::MemoryInput::None;
            cx.notify();
        }))
        .into_any_element()
}

fn note_metadata(note: &MemoryNote) -> String {
    let mut fields = Vec::new();
    for field in ["type", "writer", "created", "checked"] {
        if let Some(value) = note.note.field(field) {
            let value = if field == "checked"
                && value.len() > 8
                && value.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                &value[..8]
            } else {
                value
            };
            fields.push(format!("{field}: {value}"));
        }
    }
    let paths = note.note.frontmatter.as_ref().and_then(|front| {
        match front.get("paths").or_else(|| front.get("path"))? {
            Value::Text(path) => Some(path.clone()),
            Value::List(paths) if !paths.is_empty() => Some(paths.join(", ")),
            Value::List(_) => None,
        }
    });
    fields.push(paths.map_or_else(|| note.path.clone(), |paths| format!("paths: {paths}")));
    fields.join("  ·  ")
}

fn linked_inline(
    text: &str,
    row_id: usize,
    links: Option<&Backlinks>,
    notes: &[MemoryNote],
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let c = &theme.colors;
    let mut parts = Vec::new();
    let mut remaining = text;
    let mut link_index = 0usize;
    while let Some(start) = remaining.find("[[") {
        if start > 0 {
            parts.push(
                div()
                    .child(remaining[..start].to_owned())
                    .into_any_element(),
            );
        }
        let after = &remaining[start + 2..];
        let Some(end) = after.find("]]") else {
            parts.push(
                div()
                    .child(remaining[start..].to_owned())
                    .into_any_element(),
            );
            remaining = "";
            break;
        };
        let target = &after[..end];
        let display = target
            .split_once('|')
            .map(|(_, label)| label)
            .unwrap_or_else(|| target.split('#').next().unwrap_or(target));
        let resolved = links
            .and_then(|links| links.resolve(target))
            .and_then(|index| notes.get(index));
        if let Some(resolved) = resolved {
            let path = resolved.path.clone();
            let id = link_index;
            link_index += 1;
            parts.push(
                div()
                    .id(SharedString::from(format!(
                        "memory-bulletin-link-{row_id}-{id}-{path}"
                    )))
                    .cursor_pointer()
                    .text_color(hsla(c.accent_2))
                    .hover(|style| style.text_color(hsla(c.text)))
                    .child(display.to_owned())
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.memory.open_link(&path);
                        this.memory_input = super::MemoryInput::None;
                        cx.notify();
                    }))
                    .into_any_element(),
            );
        } else {
            parts.push(
                div()
                    .text_color(hsla(c.faint))
                    .child(display.to_owned())
                    .into_any_element(),
            );
        }
        remaining = &after[end + 2..];
    }
    if !remaining.is_empty() {
        parts.push(div().child(remaining.to_owned()).into_any_element());
    }
    div().flex().flex_wrap().children(parts).into_any_element()
}

/// What a note's text is drawn with.
struct Reader<'a> {
    links: &'a Backlinks,
    notes: &'a [MemoryNote],
    theme: &'a crate::theme::Theme,
    mono: &'a Font,
    /// Whether a code span naming a file and line opens it in the Project tab.
    code_links: bool,
}

/// Where a link in a note's text goes.
enum LinkTo {
    Note(String),
    Code { path: String, line: u32 },
}

fn linked_body(blocks: &[Block], reader: &Reader, cx: &mut Context<RoomiaApp>) -> AnyElement {
    let Reader { theme, mono, .. } = *reader;
    let s = &theme.sizes;
    let c = &theme.colors;
    let body_size = s.text + 2.0;
    let heading_color = hsla(c.accent_3);
    let blocks = blocks.iter().enumerate().map(|(index, block)| {
        let text = |spans: &[Span], item, cx: &mut Context<RoomiaApp>| {
            note_spans(spans, (index, item), reader, cx)
        };
        let element = match block {
            Block::Heading { level, spans } => {
                let size = body_size + f32::from(5 - level);
                div()
                    .text_size(px(size))
                    .line_height(px(size * 1.35))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(heading_color)
                    .child(text(spans, 0, cx))
            }
            Block::Lead(spans) => div()
                .text_size(px(body_size + 1.5))
                .line_height(px((body_size + 1.5) * 1.5))
                .child(text(spans, 0, cx)),
            Block::Paragraph(spans) => div().child(text(spans, 0, cx)),
            Block::Bullets(items) | Block::Numbered { items, .. } => {
                let start = match block {
                    Block::Numbered { start, .. } => Some(*start),
                    _ => None,
                };
                let marker_width = start.map_or(body_size * 0.75, |start| {
                    let last = start.saturating_add(items.len().saturating_sub(1) as u64);
                    body_size * (1.0 + last.checked_ilog10().unwrap_or(0) as f32 * 0.65)
                });
                div()
                    .flex()
                    .flex_col()
                    .children(items.iter().enumerate().map(|(item, spans)| {
                        let marker = start.map_or_else(
                            || "•".into(),
                            |start| format!("{}.", start.saturating_add(item as u64)),
                        );
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .gap(px(s.small))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(marker_width))
                                    .whitespace_nowrap()
                                    .text_right()
                                    .text_color(hsla(c.muted))
                                    .child(marker),
                            )
                            .child(div().flex_1().min_w_0().child(text(spans, item, cx)))
                    }))
            }
            Block::Code(code) => div()
                .p(px(s.pad_small))
                .rounded(px(theme.radii.row))
                .bg(hsla(c.raised))
                .font(mono.clone())
                .text_size(px(body_size - 1.0))
                .child(code.clone()),
        };
        let space = if index == 0 {
            0.0
        } else if matches!(block, Block::Heading { .. }) {
            body_size * 0.9
        } else if matches!(blocks[index - 1], Block::Heading { .. }) {
            s.tiny
        } else {
            body_size * 0.7
        };
        div()
            .w_full()
            .min_w_0()
            .flex_none()
            .pt(px(space))
            .child(element.w_full().min_w_0())
    });
    // A definite width gives GPUI a wrap constraint, including for long uninterrupted tokens.
    div()
        .w_full()
        .min_w_0()
        .max_w(px(body_size * 64.0))
        .flex_none()
        .flex()
        .flex_col()
        .whitespace_normal()
        .text_left()
        .text_size(px(body_size))
        .line_height(px(body_size * 1.5))
        .text_color(hsla(c.text))
        .children(blocks)
        .into_any_element()
}

fn note_spans(
    spans: &[Span],
    (block, item): (usize, usize),
    reader: &Reader,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let Reader {
        links, notes, mono, ..
    } = *reader;
    let c = &reader.theme.colors;
    let mut text = String::new();
    let mut highlights = Vec::new();
    let mut fonts = Vec::new();
    let mut ranges = Vec::new();
    let mut targets = Vec::new();
    for span in spans {
        let start = text.len();
        match span {
            Span::Text(plain) => text.push_str(plain),
            Span::Code(code) => {
                text.push_str(code);
                let range = start..text.len();
                fonts.push((range.clone(), mono.family.clone()));
                let place = code_place(code).filter(|_| reader.code_links);
                if let Some((path, line)) = place {
                    ranges.push(range.clone());
                    targets.push(LinkTo::Code {
                        path: path.to_owned(),
                        line,
                    });
                }
                highlights.push((
                    range,
                    HighlightStyle {
                        color: place.map(|_| hsla(c.accent_2)),
                        background_color: Some(hsla(c.hover)),
                        ..Default::default()
                    },
                ));
            }
            Span::Wikilink { target, label } => {
                text.push_str(label);
                let range = start..text.len();
                let resolved = links.resolve(target).and_then(|index| notes.get(index));
                if let Some(note) = resolved {
                    ranges.push(range.clone());
                    targets.push(LinkTo::Note(note.path.clone()));
                }
                highlights.push((
                    range,
                    HighlightStyle {
                        color: Some(hsla(if resolved.is_some() {
                            c.accent_2
                        } else {
                            c.faint
                        })),
                        ..Default::default()
                    },
                ));
            }
        }
    }
    let text = StyledText::new(text)
        .with_highlights(highlights)
        .with_font_family_overrides(fonts);
    if ranges.is_empty() {
        text.into_any_element()
    } else {
        let id = SharedString::from(format!("memory-wikilink-{block}-{item}"));
        let open = cx.listener(move |this, link: &usize, _, cx| {
            this.memory_input = super::MemoryInput::None;
            match &targets[*link] {
                LinkTo::Note(path) => {
                    this.memory.open_link(path);
                }
                LinkTo::Code { path, line } => this.open_code(path.clone(), *line, cx),
            }
            cx.notify();
        });
        InteractiveText::new(id, text)
            .on_click(ranges, move |link, window, cx| open(&link, window, cx))
            .into_any_element()
    }
}

fn disabled_action(
    theme: &crate::theme::Theme,
    id: &'static str,
    label: &'static str,
    font: gpui::Font,
) -> gpui::Stateful<gpui::Div> {
    button(theme, id, label, false)
        .text_color(hsla(theme.colors.faint))
        .tooltip(tip(
            words::action_unavailable().into(),
            std::sync::Arc::new(theme.clone()),
            font,
        ))
}

fn staleness_color(state: Staleness, theme: &crate::theme::Theme) -> Color {
    match state {
        Staleness::Fresh => theme.colors.good,
        Staleness::Drift => theme.colors.muted,
        Staleness::Unknown => theme.colors.faint,
        Staleness::MaybeOutdated | Staleness::AnchorLost => theme.colors.warn,
    }
}

/// What the note view says about whether the note still holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StalenessMark {
    MaybeOutdated,
    AnchorLost,
    Unknown,
    /// No `paths`: core counts such a note as fresh, but nothing ever checks it.
    NotTiedToCode,
}

impl StalenessMark {
    fn text(self) -> &'static str {
        match self {
            Self::MaybeOutdated => Staleness::MaybeOutdated.label(),
            Self::AnchorLost => words::anchor_lost(),
            Self::Unknown => words::staleness_unknown(),
            Self::NotTiedToCode => words::not_tied_to_code(),
        }
    }

    fn color(self, theme: &crate::theme::Theme) -> Color {
        match self {
            Self::MaybeOutdated => staleness_color(Staleness::MaybeOutdated, theme),
            Self::AnchorLost => staleness_color(Staleness::AnchorLost, theme),
            // `faint`, the list's color for unknown, is too weak for a mark with a reason.
            Self::Unknown | Self::NotTiedToCode => theme.colors.muted,
        }
    }
}

/// The mark for a note in `state`; `has_paths` is whether its `paths` names any code.
fn staleness_mark(state: Staleness, has_paths: bool) -> Option<StalenessMark> {
    if !has_paths {
        return Some(StalenessMark::NotTiedToCode);
    }
    match state {
        Staleness::Fresh | Staleness::Drift => None,
        Staleness::Unknown => Some(StalenessMark::Unknown),
        Staleness::MaybeOutdated => Some(StalenessMark::MaybeOutdated),
        Staleness::AnchorLost => Some(StalenessMark::AnchorLost),
    }
}

fn outcome_color(tone: OutcomeTone, theme: &crate::theme::Theme) -> Color {
    match tone {
        OutcomeTone::Good => theme.colors.good,
        OutcomeTone::Warn => theme.colors.warn,
        OutcomeTone::Bad => theme.colors.bad,
        OutcomeTone::Neutral => theme.colors.faint,
    }
}

#[cfg(test)]
mod staleness_mark_tests {
    use super::{Staleness, StalenessMark, staleness_mark};

    #[test]
    fn anchor_lost_and_unknown_are_marked_with_their_reason() {
        let lost = staleness_mark(Staleness::AnchorLost, true);
        assert_eq!(lost, Some(StalenessMark::AnchorLost));
        assert!(lost.is_some_and(|mark| mark.text().contains(':')));
        let unknown = staleness_mark(Staleness::Unknown, true);
        assert_eq!(unknown, Some(StalenessMark::Unknown));
        assert!(unknown.is_some_and(|mark| mark.text().contains(':')));
        assert_eq!(
            staleness_mark(Staleness::MaybeOutdated, true),
            Some(StalenessMark::MaybeOutdated)
        );
    }

    #[test]
    fn a_note_without_paths_is_marked_whatever_its_state() {
        for state in [Staleness::Fresh, Staleness::Unknown] {
            assert_eq!(
                staleness_mark(state, false),
                Some(StalenessMark::NotTiedToCode)
            );
        }
    }

    #[test]
    fn a_checked_note_that_holds_has_no_mark() {
        assert_eq!(staleness_mark(Staleness::Fresh, true), None);
        assert_eq!(staleness_mark(Staleness::Drift, true), None);
    }
}
