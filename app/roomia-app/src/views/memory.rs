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
    MemoryInput, RoomiaApp, Tab,
    graph_scene::note_stem,
    motion,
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
pub(super) mod words;

mod affects;
mod body;
mod bulletin;
mod editor;
mod finder;
mod header;
mod note;
mod refresh;
mod review;
mod sidebar_card;
mod tree;
use body::{Reader, linked_body, linked_inline};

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
}
