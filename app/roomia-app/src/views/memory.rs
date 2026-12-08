//! The room vault's notes, backlinks, search, graph and plain user-note editor.

use std::{
    ops::Range,
    path::Path,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, Bounds, BoxShadow, ContentMask, Context, Corners, ElementId, FillOptions, FillRule,
    FontWeight, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, PathStyle, Pixels, Point,
    ScrollEvent, SharedString, Styled, TextAlign, Window, canvas, div, fill, point, prelude::*, px,
    size, uniform_list,
};
use roomia_core::vault::{note::Value, stale::Staleness};

use super::{
    RoomiaApp,
    widgets::{button, hsla, note as note_message, pill, tip},
};
use crate::state::line_input::{edit_chars, typed};
use crate::{
    state::{
        graph_sim::Vec2,
        memory::{
            self, BulletinEntry, Drag, Folder, GraphState, MemoryNote, MemoryView, OutcomeTone,
            RecentSessions, Viewport, is_proposed, is_unverified, note_title, outcome_tone,
            resolve_link, writer_color,
        },
    },
    theme::Color,
};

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
        let visible = self.memory.visible_indices();
        let tree = self.memory.tree();
        let graph_show_logs = self.memory.graph_show_logs;
        let editor = self.memory.editor.as_ref();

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
                    .child("Memory"),
            )
            .child(
                button(&theme, "memory-view-notes", "Notes", view == MemoryView::Notes).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.memory.set_view(MemoryView::Notes);
                        cx.notify();
                    }),
                ),
            )
            .child(
                button(
                    &theme,
                    "memory-view-bulletin",
                    "Bulletin",
                    view == MemoryView::Bulletin,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.set_view(MemoryView::Bulletin);
                    cx.notify();
                })),
            )
            .child(
                button(&theme, "memory-view-graph", "Graph", graph).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.set_view(MemoryView::Graph);
                        cx.notify();
                    },
                )),
            )
            .when(graph, |el| {
                el.child(
                    button(
                        &theme,
                        "memory-logs",
                        if graph_show_logs {
                            "Hide log"
                        } else {
                            "Show log"
                        },
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.memory.toggle_graph_logs();
                        cx.notify();
                    })),
                )
            })
            .child(self.obsidian_button(cx))
            .child(if self.memory.saving || editor.is_some() {
                button(&theme, "memory-new", "New note", false)
                    .text_color(hsla(c.faint))
                    .tooltip(tip(
                        "Save or close the current editor first.".into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
            } else {
                button(&theme, "memory-new", "New note", true).on_click(cx.listener(
                    |this, _, window, cx| {
                        this.memory_input = super::MemoryInput::Editor;
                        this.memory_cursor = 0;
                        this.memory_editor_focus.focus(window, cx);
                        this.create_memory_note(cx);
                    },
                ))
            });

        let search_box = self.memory_search(search, cx);
        let recent = self.memory.recent_sessions();
        let recent_view = (!recent.is_empty()).then(|| self.memory_recent_sessions(&recent, cx));
        let tree_view = self.memory_tree_view(&tree, &visible, cx);
        let center = if let Some(graph_view) = graph_view {
            graph_view
        } else if editor.is_some() {
            self.memory_editor_view(cx)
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
            .child(
                div()
                    .w(px(s.sidebar_width))
                    .flex_none()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(hsla(c.line))
                    .child(search_box)
                    .when_some(recent_view, |el, panel| el.child(panel))
                    .child(tree_view),
            )
            .child(center);

        let message: Option<(String, Color)> = match self.memory.snapshot() {
            None => Some(("Reading vault…".to_owned(), c.faint)),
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

    fn obsidian_button(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = self.theme.clone();
        if self.memory.obsidian_installed() {
            let url = self
                .memory
                .vault_root()
                .map(|path| format!("obsidian://open?path={}", encode_uri_path(path)))
                .unwrap_or_default();
            button(
                &theme,
                "memory-obsidian",
                "Open this vault in Obsidian",
                false,
            )
            .on_click(cx.listener(move |_, _, _, cx| cx.open_url(&url)))
        } else {
            button(
                &theme,
                "memory-obsidian",
                "Open this vault in Obsidian",
                false,
            )
            .text_color(hsla(theme.colors.faint))
            .tooltip(tip(
                "Obsidian is not installed.".into(),
                theme,
                self.fonts.ui.clone(),
            ))
        }
    }

    fn memory_search(&self, search: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused =
            self.memory_input == super::MemoryInput::Search && !self.memory.about_focused;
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
                "Search notes".to_owned()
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

    fn memory_recent_sessions(
        &self,
        recent: &RecentSessions,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let selected_path = self.memory.selected_path();
        let mut items: Vec<AnyElement> = Vec::new();
        if let Some(leader) = &recent.leader {
            items.push(self.recent_session_row(
                "memory-recent-leader",
                0,
                leader,
                c.accent,
                selected_path == Some(leader.path.as_str()),
                cx,
            ));
        }
        for (i, job) in recent.jobs.iter().enumerate() {
            let dot = outcome_color(outcome_tone(&job.outcome), &theme);
            items.push(self.recent_session_row(
                "memory-recent-job",
                i as u64,
                job,
                dot,
                selected_path == Some(job.path.as_str()),
                cx,
            ));
        }
        div()
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(hsla(c.line))
            .pb(px(s.small))
            .child(
                div()
                    .flex_none()
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child("Recent sessions"),
            )
            .child(
                div()
                    .id("memory-recent-sessions")
                    .max_h(px(220.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .children(items),
            )
            .into_any_element()
    }

    fn recent_session_row(
        &self,
        id_prefix: &'static str,
        id_index: u64,
        entry: &BulletinEntry,
        dot_color: Color,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let path = entry.path.clone();
        let label = if entry.summary.is_empty() {
            Path::new(&entry.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&entry.path)
                .to_owned()
        } else {
            entry.summary.clone()
        };
        div()
            .id(ElementId::NamedInteger(id_prefix.into(), id_index))
            .h(px(s.row_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.row))
            .cursor_pointer()
            .text_size(px(s.text_small))
            .text_color(hsla(if selected { c.text } else { c.faint }))
            .when(selected, |el| el.bg(hsla(c.raised)))
            .when(!selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
            .child(
                div()
                    .flex_none()
                    .size(px(s.status_dot))
                    .rounded_full()
                    .bg(hsla(dot_color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.memory.open_link(&path);
                this.memory_input = super::MemoryInput::None;
                cx.notify();
            }))
            .into_any_element()
    }

    fn memory_tree_view(
        &self,
        tree: &[Folder],
        visible: &[usize],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut rows = Vec::new();
        let visible = visible_mask(visible, self.memory.notes().len());
        for index in self.memory.root_notes() {
            if is_visible(&visible, index) {
                rows.push(TreeRow::Note(index, 0));
            }
        }
        for folder in tree {
            flatten_folder(folder, 0, &visible, &mut rows);
        }
        let count = rows.len();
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
        list.into_any_element()
    }

    fn memory_tree_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let visible = visible_mask(&self.memory.visible_indices(), self.memory.notes().len());
        let mut rows = Vec::new();
        for index in self.memory.root_notes() {
            if is_visible(&visible, index) {
                rows.push(TreeRow::Note(index, 0));
            }
        }
        for folder in self.memory.tree() {
            flatten_folder(&folder, 0, &visible, &mut rows);
        }
        rows.into_iter()
            .skip(range.start)
            .take(range.len())
            .map(|row| match row {
                TreeRow::Folder(name, depth) => div()
                    .h(px(s.row_height))
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(s.pad_small + depth as f32 * s.pad_small))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child(name)
                    .into_any_element(),
                TreeRow::Note(index, depth) => {
                    let Some(note) = self.memory.notes().get(index) else {
                        return div().into_any_element();
                    };
                    let path = note.path.clone();
                    let selected = self.memory.selected_path() == Some(path.as_str());
                    let title = note_title(note);
                    div()
                        .id(ElementId::NamedInteger("memory-note".into(), index as u64))
                        .h(px(s.row_height))
                        .flex_none()
                        .flex()
                        .items_center()
                        .pl(px(s.pad_small + depth as f32 * s.pad_small))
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
                }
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
                "Filter about (file, concept, term)…".to_owned()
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
                    .child("Agent:"),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-agent-all",
                    "All",
                    filter.agent.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.agent = None;
                    cx.notify();
                })),
            )
            .children(agents.into_iter().enumerate().map(|(i, agent)| {
                let active = filter
                    .agent
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(&agent));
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
                    .child("Outcome:"),
            )
            .child(
                button(
                    &theme,
                    "memory-bulletin-outcome-all",
                    "All",
                    filter.outcome.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.bulletin_filter.outcome = None;
                    cx.notify();
                })),
            )
            .children(outcomes.into_iter().enumerate().map(|(i, outcome)| {
                let active = filter
                    .outcome
                    .as_deref()
                    .is_some_and(|wanted| wanted.eq_ignore_ascii_case(&outcome));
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
                            button(&theme, "memory-bulletin-clear", "Clear", false).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.memory.bulletin_filter.clear();
                                    this.memory_cursor = 0;
                                    cx.notify();
                                }),
                            ),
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
                .child(note_message(&theme, "No sessions recorded yet."))
                .into_any_element()
        } else if entries.is_empty() {
            div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, "No sessions match these filters."))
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
                .children(entries.into_iter().map(|entry| {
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
        let Some(selected) = self.memory.selected() else {
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, "Select a note or create a new one."))
                .into_any_element();
        };
        let note = selected.clone();
        let title = note_title(&note);
        let can_back = self.memory.can_go_back();
        let backlinks = self.memory.backlinks();
        let metadata = note_chips(&note, &theme);
        let state_label = note.state.label();
        let state_color = staleness_color(note.state, &theme);
        let show_unverified = is_unverified(&note);
        let show_proposed = is_proposed(&note);
        let mut actions = div()
            .flex()
            .flex_wrap()
            .gap(px(s.small))
            .child(self.mark_wrong_button(&theme))
            .child(self.mark_outdated_button(&theme))
            .child(self.comment_button(&theme))
            .child(self.copy_to_user_button(&theme));
        if note.path.starts_with("user/") {
            let editable = note.clone();
            actions = actions.child(button(&theme, "memory-edit", "Edit note", false).on_click(
                cx.listener(move |this, _, window, cx| {
                    this.memory_input = super::MemoryInput::Editor;
                    this.memory_cursor = editable.note.body.chars().count();
                    this.memory.begin_edit(
                        editable.path.clone(),
                        editable.note.body.clone(),
                        false,
                    );
                    this.memory_editor_focus.focus(window, cx);
                    cx.notify();
                }),
            ));
        }
        let body = linked_body(&note.note.body, self.memory.notes(), &theme, cx);
        let linked_from = if backlinks.is_empty() {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child("No backlinks.")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .children(backlinks.into_iter().filter_map(|index| {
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
                            button(&theme, "memory-back", "← Back", false).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.memory.go_back();
                                    this.memory_input = super::MemoryInput::None;
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(s.text_title))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(title),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(s.small))
                    .children(metadata)
                    .child(pill(
                        &theme,
                        state_label,
                        state_color,
                        state_color.alpha(theme.opacity.pill_soft),
                    ))
                    .when(show_unverified, |el| {
                        el.child(pill(
                            &theme,
                            "unverified",
                            c.warn,
                            c.warn.alpha(theme.opacity.pill_soft),
                        ))
                    })
                    .when(show_proposed, |el| {
                        el.child(pill(
                            &theme,
                            "proposed",
                            c.accent,
                            c.accent.alpha(theme.opacity.pill_soft),
                        ))
                    }),
            )
            .child(actions)
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(note.path.clone()),
            )
            .child(body)
            .child(
                div()
                    .flex_none()
                    .pt(px(s.pad_small))
                    .border_t_1()
                    .border_color(hsla(c.line))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.muted))
                    .child("Linked from"),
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
            "Saving…"
        } else {
            "Save"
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
                button(&theme, "memory-cancel-edit", "Close", false).on_click(cx.listener(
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

    fn memory_graph_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if self.memory.graph.len() == 0 {
            self.memory.graph.hide();
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, "No notes to graph."))
                .into_any_element();
        }
        self.memory.graph.show();
        let wants_frame = self.memory.graph.advance(Instant::now());
        let graph_state = &self.memory.graph;
        let selected = self
            .memory
            .selected_path()
            .and_then(|path| graph_state.index_of(path));
        let started = Instant::now();
        let scene = build_scene(graph_state, selected, &theme);
        let built = started.elapsed();
        let viewport = graph_state.viewport.clone();
        let graph = canvas(
            move |bounds, _, _| {
                let now = Viewport {
                    origin: [f32::from(bounds.origin.x), f32::from(bounds.origin.y)],
                    size: [f32::from(bounds.size.width), f32::from(bounds.size.height)],
                };
                // A new size is seen by the next frame, which wakes the physics and refits.
                viewport.replace(now) != now
            },
            move |bounds, resized, window, cx| {
                let started = Instant::now();
                paint_scene(&scene, bounds, window, cx);
                frame_timing(built, started.elapsed(), &scene);
                if (wants_frame || resized) && window.is_visible() {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .size_full();
        let hovering = graph_state.hover.is_some();
        let dragging = !matches!(graph_state.drag, Drag::None);
        let status = format!(
            "{} notes · {} links · {:.0}%",
            graph_state.len(),
            graph_state.edges.len(),
            graph_state.camera.zoom * 100.0
        );
        let tools = div()
            .absolute()
            .top(px(s.pad_small))
            .right(px(s.pad_small))
            .flex()
            .gap(px(s.small))
            // A press on the buttons is theirs, not a pan.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                button(&theme, "memory-graph-fit", "Fit all", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.graph.camera.fit();
                        cx.notify();
                    },
                )),
            )
            .child(
                button(&theme, "memory-graph-reset", "Reset", false).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.memory.graph.reset();
                        cx.notify();
                    },
                )),
            );
        let status = div()
            .absolute()
            .left(px(s.pad_small))
            .bottom(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child(status);
        let writers = graph_state.writers.clone();
        let legend = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .pb(px(s.pad_small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .children(writers.into_iter().map(|writer| {
                let color = writer_color(Some(&writer), &c.writers);
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.tiny))
                    .child(div().size(px(s.status_dot)).rounded_full().bg(hsla(color)))
                    .child(writer)
            }));
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("memory-graph")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .when(hovering && !dragging, |el| el.cursor_pointer())
                    .when(dragging, |el| el.cursor_grabbing())
                    .child(graph)
                    .child(status)
                    .child(tools)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.graph_mouse_down(event, cx);
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        this.graph_mouse_move(event, cx);
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.graph_mouse_up(event.position, cx);
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseUpEvent, _, cx| {
                            this.graph_mouse_up(event.position, cx);
                        }),
                    )
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        this.graph_scroll(event, cx);
                    })),
            )
            .child(legend)
            .into_any_element()
    }

    /// The sidebar card's small graph: the same notes, links and writer colours as the Memory
    /// tab's graph, fitted to its box and not interactive.
    pub(super) fn vault_preview_graph(&self, moving: bool) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let graph = &self.memory.graph;
        let positions = graph.positions();
        if graph.len() == 0 || positions.len() != graph.len() {
            let text = match self.memory.snapshot() {
                Some(Ok(_)) if graph.len() == 0 => "No notes yet",
                Some(Err(_)) => "Vault not readable",
                _ => "Reading vault…",
            };
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(theme.sizes.text_small))
                .text_color(hsla(c.faint))
                .child(text)
                .into_any_element();
        }
        let (lo, hi) = graph.space.bounds;
        let node = |index: usize, at: Vec2| {
            let info = &graph.info[index];
            let mut color = writer_color(info.writer.as_deref(), &c.writers);
            if info.faded {
                color = color.fade(theme.opacity.missing);
            }
            let degree = graph.degree.get(index).copied().unwrap_or(0);
            (at, 1.6 + 0.5 * (degree as f32).sqrt().min(4.0), color)
        };
        type Dot = (Vec2, f32, Color);
        let (nodes, edges): (Vec<Dot>, Vec<(usize, usize)>) = if graph.len() > POINT_LIMIT {
            // A big graph in a small box: the layout's clusters at about 160 to the side
            // (built once per layout), hubs on top, a link per pair of clusters.
            let span = (hi[0] - lo[0]).max(hi[1] - lo[1]).max(1.0);
            let clusters = graph.clusters((span / 160.0).log2().ceil() as i32);
            let points = &clusters.points;
            let mut order: Vec<usize> = (0..points.len()).collect();
            order.sort_by_key(|&k| (graph.degree.get(points[k].best).copied(), k));
            let mut slot = vec![0; points.len()];
            for (at, &k) in order.iter().enumerate() {
                slot[k] = at;
            }
            let nodes = order
                .iter()
                .map(|&k| node(points[k].best, points[k].at))
                .collect();
            let edges = (0..points.len())
                .flat_map(|k| {
                    let slot = &slot;
                    clusters
                        .links(k)
                        .iter()
                        .filter(move |&&(other, _)| k < other as usize)
                        .map(move |&(other, _)| (slot[k], slot[other as usize]))
                })
                .take(POINT_EDGES)
                .collect();
            (nodes, edges)
        } else {
            let nodes = positions
                .iter()
                .enumerate()
                .map(|(i, p)| node(i, *p))
                .collect();
            (nodes, graph.edges.clone())
        };
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let margin = 5.0;
                let span = [(hi[0] - lo[0]).max(1.0), (hi[1] - lo[1]).max(1.0)];
                let scale = ((w - 2.0 * margin) / span[0]).min((h - 2.0 * margin) / span[1]);
                let mid = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5];
                let at = |p: Vec2| [w * 0.5 + (p[0] - mid[0]) * scale, h * 0.5 + (p[1] - mid[1]) * scale];
                let mut batches: Vec<EdgeBatch> = Vec::new();
                for &(from, to) in &edges {
                    push_edge(
                        &mut batches,
                        nodes[from].2.alpha(0.4),
                        EdgeShape {
                            from: at(nodes[from].0),
                            to: at(nodes[to].0),
                            start_width: 0.8,
                            end_width: 0.8,
                            bow: 0.0,
                        },
                    );
                }
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for batch in &batches {
                        if let Some(path) = edge_path(batch, bounds.origin) {
                            window.paint_path(path, hsla(batch.color));
                        }
                    }
                    for (p, radius, color) in &nodes {
                        window.paint_quad(
                            fill(disc(bounds.origin, at(*p), *radius), hsla(*color))
                                .corner_radii(px(*radius)),
                        );
                    }
                });
                if moving && window.is_visible() {
                    window.request_animation_frame();
                }
            },
        )
        .size_full()
        .into_any_element()
    }

    /// The sidebar card's "Last note" mode: the title and summary of the newest note.
    pub(super) fn vault_preview_last_note(&self) -> AnyElement {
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
                .child("No notes yet")
                .into_any_element();
        };
        let body = note
            .note
            .body
            .lines()
            .map(|line| line.trim().trim_start_matches('#').trim())
            .find(|line| !line.is_empty() && *line != note_title(note))
            .unwrap_or_default()
            .to_owned();
        let summary = note.note.summary().map(str::to_owned).unwrap_or(body);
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

    /// A window point as a point of the graph, from its top left.
    fn graph_point(&self, position: Point<Pixels>) -> Vec2 {
        let viewport = self.memory.graph.viewport.get();
        [
            f32::from(position.x) - viewport.origin[0],
            f32::from(position.y) - viewport.origin[1],
        ]
    }

    fn graph_mouse_down(&mut self, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        let graph = &mut self.memory.graph;
        match graph.node_at(at) {
            Some(node) if event.click_count >= 2 => {
                // A double click centres the node; the pending single click is dropped.
                graph.click += 1;
                graph.drag = Drag::None;
                graph.release();
                if let Some(world) = graph.positions().get(node).copied() {
                    graph.camera.center_on(world);
                }
            }
            Some(node) => {
                let Some(world) = graph.positions().get(node).copied() else {
                    return;
                };
                let pointer = graph.camera.to_world(at);
                graph.drag = Drag::Node {
                    node,
                    grab: [world[0] - pointer[0], world[1] - pointer[1]],
                    last: at,
                    moved: 0.0,
                };
                graph.pin(node, world);
            }
            None => {
                graph.camera.fling([0.0, 0.0]);
                graph.drag = Drag::Pan {
                    last: at,
                    at: Instant::now(),
                    velocity: [0.0, 0.0],
                    moved: 0.0,
                };
            }
        }
        cx.notify();
    }

    fn graph_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        if event.pressed_button != Some(MouseButton::Left)
            && !matches!(self.memory.graph.drag, Drag::None)
        {
            // The button came up somewhere we did not hear about.
            self.graph_mouse_up(event.position, cx);
        }
        let graph = &mut self.memory.graph;
        match graph.drag {
            Drag::Node {
                node,
                grab,
                last,
                moved,
            } => {
                graph.drag = Drag::Node {
                    node,
                    grab,
                    last: at,
                    moved: moved + (at[0] - last[0]).abs() + (at[1] - last[1]).abs(),
                };
                let pointer = graph.camera.to_world(at);
                graph.pin(node, [pointer[0] + grab[0], pointer[1] + grab[1]]);
                cx.notify();
            }
            Drag::Pan {
                last,
                at: when,
                velocity,
                moved,
            } => {
                let delta = [at[0] - last[0], at[1] - last[1]];
                let now = Instant::now();
                let dt = now.duration_since(when).as_secs_f32().max(1e-3);
                graph.drag = Drag::Pan {
                    last: at,
                    at: now,
                    velocity: [
                        velocity[0] * 0.5 + delta[0] / dt * 0.5,
                        velocity[1] * 0.5 + delta[1] / dt * 0.5,
                    ],
                    moved: moved + delta[0].abs() + delta[1].abs(),
                };
                graph.camera.pan_by(delta);
                cx.notify();
            }
            Drag::None => {
                let hover = graph.node_at(at);
                if hover != graph.hover {
                    graph.hover = hover;
                    cx.notify();
                }
            }
        }
    }

    fn graph_mouse_up(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let at = self.graph_point(position);
        let graph = &mut self.memory.graph;
        match std::mem::take(&mut graph.drag) {
            Drag::Node { node, moved, .. } => {
                graph.release();
                if moved < CLICK_SLOP {
                    self.graph_click(node, cx);
                }
            }
            Drag::Pan {
                at: when, velocity, ..
            } => {
                // A pan let go while moving keeps gliding.
                let recent = when.elapsed() < Duration::from_millis(80);
                graph
                    .camera
                    .fling(if recent { velocity } else { [0.0, 0.0] });
                graph.hover = graph.node_at(at);
            }
            Drag::None => return,
        }
        cx.notify();
    }

    /// Opens the note after the double-click time, unless a second click came first.
    fn graph_click(&mut self, node: usize, cx: &mut Context<Self>) {
        let Some(path) = self.memory.graph_note(node).map(|note| note.path.clone()) else {
            return;
        };
        self.memory.graph.click += 1;
        let token = self.memory.graph.click;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DOUBLE_CLICK).await;
            let _ = this.update(cx, |app, cx| {
                if app.memory.graph.click != token || app.memory.view != MemoryView::Graph {
                    return;
                }
                app.memory.select(&path);
                app.memory_input = super::MemoryInput::None;
                cx.notify();
            });
        })
        .detach();
    }

    fn graph_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let at = self.graph_point(event.position);
        let delta = event.delta.pixel_delta(px(16.0));
        let amount = f32::from(delta.y);
        if amount == 0.0 {
            return;
        }
        // About 15% per wheel notch; trackpads give smaller steps.
        self.memory
            .graph
            .camera
            .zoom_at(at, (amount * 0.0087).exp());
        cx.notify();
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
                    let mut chars: Vec<char> =
                        self.memory.bulletin_filter.about.chars().collect();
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

    fn create_memory_note(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(ToOwned::to_owned) else {
            self.memory.error = Some("Select a room before creating a note.".into());
            cx.notify();
            return;
        };
        self.memory.saving = true;
        let read_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::create_user_note(&read_room) })
                .await;
            let _ = this.update(cx, |app, cx| {
                app.memory.saving = false;
                if app.shell.selected() != Some(room.as_path()) {
                    return;
                }
                match result {
                    Ok(path) => {
                        app.memory.open_new_note(path);
                        app.memory_input = super::MemoryInput::Editor;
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
            "Mark wrong",
            self.fonts.ui.clone(),
        )
    }

    fn mark_outdated_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-mark-outdated",
            "Mark outdated",
            self.fonts.ui.clone(),
        )
    }

    fn comment_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(theme, "memory-comment", "Comment", self.fonts.ui.clone())
    }

    fn copy_to_user_button(&self, theme: &crate::theme::Theme) -> gpui::Stateful<gpui::Div> {
        disabled_action(
            theme,
            "memory-copy-to-user",
            "Copy to user note",
            self.fonts.ui.clone(),
        )
    }
}

#[derive(Clone)]
enum TreeRow {
    Folder(String, usize),
    Note(usize, usize),
}

/// `visible[note]` for every note, so the tree checks membership without a scan.
fn visible_mask(visible: &[usize], notes: usize) -> Vec<bool> {
    let mut mask = vec![false; notes];
    for &index in visible {
        if let Some(slot) = mask.get_mut(index) {
            *slot = true;
        }
    }
    mask
}

fn is_visible(visible: &[bool], index: usize) -> bool {
    visible.get(index).copied().unwrap_or(false)
}

fn flatten_folder(folder: &Folder, depth: usize, visible: &[bool], rows: &mut Vec<TreeRow>) {
    let note_count = folder
        .notes
        .iter()
        .filter(|index| is_visible(visible, **index))
        .count();
    let child_has_visible = folder
        .folders
        .iter()
        .any(|child| folder_has_visible(child, visible));
    if note_count > 0 || child_has_visible {
        rows.push(TreeRow::Folder(folder.name.clone(), depth));
    }
    for &index in &folder.notes {
        if is_visible(visible, index) {
            rows.push(TreeRow::Note(index, depth + 1));
        }
    }
    for child in &folder.folders {
        flatten_folder(child, depth + 1, visible, rows);
    }
}

fn folder_has_visible(folder: &Folder, visible: &[bool]) -> bool {
    folder.notes.iter().any(|index| is_visible(visible, *index))
        || folder
            .folders
            .iter()
            .any(|child| folder_has_visible(child, visible))
}

fn note_chips(note: &MemoryNote, theme: &crate::theme::Theme) -> Vec<AnyElement> {
    const FIELDS: [&str; 16] = [
        "type",
        "summary",
        "status",
        "writer",
        "account",
        "outcome",
        "model",
        "verified_by",
        "created",
        "checked",
        "job",
        "kind",
        "scope",
        "supersedes",
        "paths",
        "keys",
    ];
    let Some(frontmatter) = &note.note.frontmatter else {
        return Vec::new();
    };
    FIELDS
        .iter()
        .filter_map(|field| {
            let value = match frontmatter.get(field)? {
                Value::Text(value) => value.clone(),
                Value::List(items) => items.join(", "),
            };
            if value.is_empty() {
                return None;
            }
            Some(
                pill(
                    theme,
                    format!("{field}: {value}"),
                    theme.colors.muted,
                    theme.colors.hover,
                )
                .into_any_element(),
            )
        })
        .collect()
}

fn linked_inline(
    text: &str,
    row_id: usize,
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
        let resolved = resolve_link(notes, target).and_then(|index| notes.get(index));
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
    div()
        .flex()
        .flex_wrap()
        .children(parts)
        .into_any_element()
}

fn linked_body(
    body: &str,
    notes: &[MemoryNote],
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let s = &theme.sizes;
    let c = &theme.colors;
    let mut fenced = false;
    let lines = body.lines().enumerate().map(|(line_idx, line)| {
        let mut parts = Vec::new();
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            fenced = !fenced;
            return div()
                .flex()
                .flex_wrap()
                .text_size(px(s.text))
                .text_color(hsla(c.text))
                .child(line.to_owned());
        }
        if fenced {
            return div()
                .flex()
                .flex_wrap()
                .text_size(px(s.text))
                .text_color(hsla(c.text))
                .child(line.to_owned());
        }
        let mut remaining = line;
        let mut link_idx = 0usize;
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
            let resolved = resolve_link(notes, target).and_then(|index| notes.get(index));
            if let Some(resolved) = resolved {
                let path = resolved.path.clone();
                let current_link = link_idx;
                link_idx += 1;
                parts.push(
                    div()
                        .id(SharedString::from(format!(
                            "memory-wikilink-{line_idx}-{current_link}-{path}"
                        )))
                        .cursor_pointer()
                        .text_color(hsla(c.accent_2))
                        .hover(|style| style.text_color(hsla(c.text)))
                        .child(display.to_owned())
                        .on_click(cx.listener(move |this, _, _, cx| {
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
        div()
            .flex()
            .flex_wrap()
            .text_size(px(s.text))
            .text_color(hsla(c.text))
            .child(if parts.is_empty() {
                " ".into_any_element()
            } else {
                div().flex().flex_wrap().children(parts).into_any_element()
            })
    });
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(s.small))
        .children(lines)
        .into_any_element()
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
            "This action is not available yet.".into(),
            std::sync::Arc::new(theme.clone()),
            font,
        ))
}

/// A press that moves less than this (pixels, summed) is a click.
const CLICK_SLOP: f32 = 4.0;
/// How long a single click on a node waits for a second one before opening the note.
const DOUBLE_CLICK: Duration = Duration::from_millis(260);
/// More nodes than this on screen: straight edges, no drop shadows on nodes.
const CURVED_EDGE_LIMIT: usize = 1500;
const SHADOW_LIMIT: usize = 800;
/// More nodes than this on screen: each screen cell of nodes draws one plain point (no ring,
/// shadow or label), and links are drawn once per pair of cells. The hovered node, its
/// neighbours and the selected one still draw in full on top.
const POINT_LIMIT: usize = 4_000;
/// About how many screen cells the points use at most.
const POINT_CELLS: f32 = 12_000.0;
/// At most this many links in point mode.
const POINT_EDGES: usize = 12_000;
/// From this zoom every label on screen shows in full, up to `LABEL_LIMIT` of them.
const LABEL_ZOOM: f32 = 1.15;
/// The hard cap on labels per frame. Past it the hovered node, its neighbours, the selected
/// note and then the best linked notes win, and the last ones fade out.
const LABEL_LIMIT: usize = 300;
/// Below `LABEL_ZOOM` labels fade in over this much zoom, the best linked first, instead of
/// all appearing at once.
const LABEL_FADE: f32 = 0.2;
/// Label sizes snap to this step (pixels), so a zoom reuses a handful of shaped sizes and
/// rasterized glyphs instead of making new ones every frame.
const LABEL_SIZE_STEP: f32 = 0.5;

/// One link as drawn: a curve from `from` to `to` that narrows from `start_width` to
/// `end_width`, bowed sideways by `bow` times its length.
#[derive(Clone, Copy, Debug, PartialEq)]
struct EdgeShape {
    from: Vec2,
    to: Vec2,
    start_width: f32,
    end_width: f32,
    bow: f32,
}

/// Links of one colour, painted as one path.
#[derive(Debug)]
struct EdgeBatch {
    color: Color,
    edges: Vec<EdgeShape>,
}

#[derive(Debug)]
struct NodeDraw {
    at: Vec2,
    radius: f32,
    fill: Color,
    ring: Color,
    ring_width: f32,
    glow: Option<Color>,
    shadow: Option<Color>,
}

#[derive(Debug)]
struct LabelDraw {
    text: SharedString,
    /// Top centre.
    at: Vec2,
    color: Color,
    size: f32,
    bold: bool,
    backing: Option<Color>,
}

/// A soft disc behind a folder's notes.
#[derive(Debug)]
struct Halo {
    at: Vec2,
    radius: f32,
    color: Color,
}

/// Everything one frame of the graph draws, in pixels from the graph's top left, back to front.
#[derive(Debug, Default)]
struct Scene {
    halos: Vec<Halo>,
    folders: Vec<LabelDraw>,
    edges: Vec<EdgeBatch>,
    nodes: Vec<NodeDraw>,
    labels: Vec<LabelDraw>,
}

fn push_edge(batches: &mut Vec<EdgeBatch>, color: Color, edge: EdgeShape) {
    match batches.iter_mut().find(|batch| batch.color == color) {
        Some(batch) => batch.edges.push(edge),
        None => batches.push(EdgeBatch {
            color,
            edges: vec![edge],
        }),
    }
}

fn note_stem(note: &MemoryNote) -> &str {
    Path::new(&note.path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(&note.path)
}

/// Lays out one frame: culls what is off screen, picks the level of detail, and colours
/// everything for the hover and selection. Pure, so its cost can be measured in tests.
///
/// Its cost follows what is on screen, not the whole graph: big graphs find the visible nodes
/// through the position grid and their links through each node's own list, and a crowded
/// view turns into binned points with a bounded number of links and labels.
fn build_scene(graph: &GraphState, selected: Option<usize>, theme: &crate::theme::Theme) -> Scene {
    let c = &theme.colors;
    let s = &theme.sizes;
    let positions = graph.positions();
    let n = graph.len();
    if positions.len() != n || n == 0 {
        return Scene::default();
    }
    let camera = graph.camera;
    let zoom = camera.zoom;
    let size = camera.viewport;
    // The held node sits under the pointer now, not one physics tick later.
    let held = match graph.drag {
        Drag::Node {
            node, grab, last, ..
        } if node < n => Some((node, [last[0] + grab[0] * zoom, last[1] + grab[1] * zoom])),
        _ => None,
    };
    let at = |index: usize| -> Vec2 {
        match held {
            Some((node, point)) if node == index => point,
            _ => camera.to_screen(positions[index]),
        }
    };
    let degree = |index: usize| graph.degree.get(index).copied().unwrap_or(0);
    let radius = |index: usize| graph.radius(degree(index));
    let inside = |p: Vec2, margin: f32| {
        p[0] >= -margin && p[1] >= -margin && p[0] <= size[0] + margin && p[1] <= size[1] + margin
    };

    // A crowded view of a big graph draws clusters (point mode): the grid says how crowded
    // without looking at the nodes.
    let reach = memory::node_radius(u32::MAX, zoom) + 2.0;
    let lo = camera.to_world([-reach, -reach]);
    let hi = camera.to_world([size[0] + reach, size[1] + reach]);
    let indexed = graph.space.indexed();
    let points = graph
        .space
        .count_near(lo, hi)
        .is_some_and(|count| count > POINT_LIMIT);
    let hover = graph.hover;

    // The nodes drawn one by one: every one on screen (in index order for small graphs, in
    // grid order for big ones, with a mask to ask about any node), or in point mode only the
    // hovered neighbourhood and the selected note.
    let mut visible: Vec<usize> = Vec::new();
    let mut mask = vec![false; if indexed && !points { n } else { 0 }];
    {
        let mut consider = |index: usize| {
            if index >= n || !inside(at(index), radius(index) + 2.0) {
                return;
            }
            if let Some(seen) = mask.get_mut(index) {
                if *seen {
                    return;
                }
                *seen = true;
            } else if points && visible.contains(&index) {
                return;
            }
            visible.push(index);
        };
        if points {
            if let Some(hover) = hover {
                consider(hover);
                for &next in graph
                    .neighbours
                    .get(hover)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    consider(next);
                }
            }
            selected.into_iter().for_each(&mut consider);
        } else if graph.space.near(lo, hi, &mut consider).is_none() {
            (0..n).for_each(consider);
        } else if let Some((node, _)) = held {
            consider(node);
        }
    }
    let shown = |index: usize| mask.get(index).copied().unwrap_or(false);
    let visible_count = visible.len();
    let curved = !points && visible_count <= CURVED_EDGE_LIMIT && zoom >= 0.2;
    let color = |index: usize| writer_color(graph.info[index].writer.as_deref(), &c.writers);
    let base = theme.backdrop(c.base);

    // Folder halos and names, from where each folder's notes are (kept per physics frame).
    // In steps, so the shaped folder names are reused while zooming.
    let folder_alpha = (((2.2 - zoom) / 1.4).clamp(0.0, 1.0) * 16.0).round() / 16.0 * 0.9;
    let mut halos = Vec::new();
    let mut folders = Vec::new();
    for (group, &(world, rms, count)) in graph.space.groups.iter().enumerate() {
        if count == 0 {
            continue;
        }
        let center = camera.to_screen(world);
        let rms = rms * zoom;
        let reach = rms * 1.25 + 24.0 * zoom.min(1.5);
        if !inside(center, reach) {
            continue;
        }
        halos.push(Halo {
            at: center,
            radius: reach,
            color: c.raised.alpha(0.55),
        });
        if folder_alpha > 0.01 {
            folders.push(LabelDraw {
                text: memory::FOLDERS
                    .get(group)
                    .copied()
                    .unwrap_or("other")
                    .into(),
                at: [center[0], center[1] - rms - s.text_title * 2.0],
                color: c.muted.fade(folder_alpha),
                size: s.text_title,
                bold: true,
                backing: None,
            });
        }
    }

    // The links worth a look: every one in a small graph, else those touching a visible
    // node, each once; in point mode only the hovered node's (the rest go cluster to cluster).
    let mut candidates: Vec<usize> = Vec::new();
    if points {
        if let Some(hover) = hover {
            let own = graph.incident.get(hover).map(Vec::as_slice).unwrap_or(&[]);
            candidates.extend(own.iter().map(|&edge| edge as usize));
        }
    } else if indexed {
        for &node in &visible {
            for &edge in graph.incident.get(node).map(Vec::as_slice).unwrap_or(&[]) {
                let (from, to) = graph.edges[edge as usize];
                let other = if from == node { to } else { from };
                if from == node || !shown(other) {
                    candidates.push(edge as usize);
                }
            }
        }
    } else {
        candidates.extend(0..graph.edges.len());
    }

    // Point mode: the cluster level whose cells are about `POINT_CELLS` to the screen, and the
    // clusters on screen (in cluster order, so a binary search finds them).
    let mut clusters = None;
    let mut shown_clusters: Vec<usize> = Vec::new();
    if points {
        let cell = (size[0] * size[1] / POINT_CELLS).sqrt().max(3.0);
        let level = (cell / zoom).log2().ceil() as i32;
        let level_clusters = graph.clusters(level);
        level_clusters.near(lo, hi, |cluster| shown_clusters.push(cluster));
        clusters = Some((level_clusters, 2f32.powi(level) * zoom));
    }

    // Links, dimmed under a hover except the hovered node's own, which are drawn last.
    let width = (1.1 * zoom).clamp(0.6, 3.2);
    let (mut dim, mut normal, mut lit) = (Vec::new(), Vec::new(), Vec::new());
    let mut add_link = |from: usize, a: Vec2, b: Vec2, touches: bool| {
        let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let margin = length * 0.15 + 4.0;
        if a[0].max(b[0]) < -margin
            || a[1].max(b[1]) < -margin
            || a[0].min(b[0]) > size[0] + margin
            || a[1].min(b[1]) > size[1] + margin
        {
            return;
        }
        if !curved && length < 1.5 {
            return;
        }
        let shape = EdgeShape {
            from: a,
            to: b,
            start_width: if curved { width * 1.7 } else { width },
            end_width: if curved { width * 0.45 } else { width },
            bow: if curved { 0.12 } else { 0.0 },
        };
        if touches {
            push_edge(&mut lit, color(from).alpha(0.9), shape);
        } else if hover.is_some() {
            push_edge(&mut dim, c.line_soft.alpha(0.08), shape);
        } else {
            push_edge(&mut normal, color(from).alpha(0.32), shape);
        }
    };
    for edge in candidates {
        let (from, to) = graph.edges[edge];
        let touches = hover.is_some_and(|hover| hover == from || hover == to);
        add_link(from, at(from), at(to), touches);
    }
    if let Some((clusters, _)) = &clusters {
        let mut drawn = 0;
        'links: for &cluster in &shown_clusters {
            for &(other, node) in clusters.links(cluster) {
                let other = other as usize;
                if cluster < other || shown_clusters.binary_search(&other).is_err() {
                    if drawn >= POINT_EDGES {
                        break 'links;
                    }
                    drawn += 1;
                    let a = camera.to_screen(clusters.points[cluster].at);
                    let b = camera.to_screen(clusters.points[other].at);
                    add_link(node as usize, a, b, false);
                }
            }
        }
    }
    let mut edges = dim;
    edges.append(&mut normal);
    edges.append(&mut lit);

    // One node drawn in full: ring, glow and shadow as the view allows.
    let shadows = !points && visible_count <= SHADOW_LIMIT;
    let full_node = |index: usize| -> NodeDraw {
        let info = &graph.info[index];
        let dimmed = hover.is_some() && !graph.lit(index);
        let hovered = hover == Some(index);
        let mut fill = color(index);
        if info.faded {
            fill = fill.fade(theme.opacity.missing);
        }
        if dimmed {
            fill = fill.fade(0.22);
        }
        let chosen = selected == Some(index);
        let r = radius(index) * if hovered { 1.25 } else { 1.0 };
        let recent = graph.recent.get(index).copied().unwrap_or(false);
        NodeDraw {
            at: at(index),
            radius: r,
            fill: if info.thick { fill.fade(0.45) } else { fill },
            ring: if chosen {
                c.accent
            } else if info.thick {
                fill
            } else {
                base
            },
            ring_width: if chosen || info.thick {
                (r * 0.28).clamp(1.2, 3.0)
            } else {
                (r * 0.16).clamp(0.6, 1.4)
            },
            glow: if hovered {
                Some(color(index).alpha(0.75))
            } else if recent && !dimmed && shadows {
                Some(color(index).alpha(0.45))
            } else {
                None
            },
            shadow: (shadows && !dimmed && r > 2.5).then_some(c.shadow),
        }
    };

    // Nodes back to front: dimmed first, then by links, so hubs and the lit ones sit on top.
    // The index breaks ties, so big graphs (visible in grid order) draw the same every frame.
    let key = |index: usize| (graph.lit(index), hover == Some(index), degree(index), index);
    let mut nodes = Vec::new();
    if let Some((clusters, cell)) = &clusters {
        let mut order = shown_clusters.clone();
        order.sort_by_key(|&cluster| (degree(clusters.points[cluster].best), cluster));
        nodes.reserve(order.len() + visible.len());
        for cluster in order {
            let point = clusters.points[cluster];
            let mut fill = color(point.best);
            if graph.info[point.best].faded {
                fill = fill.fade(theme.opacity.missing);
            }
            if hover.is_some() {
                fill = fill.fade(0.22);
            }
            nodes.push(NodeDraw {
                at: camera.to_screen(point.at),
                radius: radius(point.best).min(cell * 0.6).max(1.6),
                fill,
                ring: base,
                ring_width: 0.0,
                glow: None,
                shadow: None,
            });
        }
    }
    // In point mode `visible` is only the hovered neighbourhood and the selected note, which
    // keep their full look on top.
    let mut order = visible.clone();
    order.sort_by_key(|&index| key(index));
    nodes.reserve(order.len());
    nodes.extend(order.into_iter().map(full_node));

    // Labels: at most `LABEL_LIMIT`, by priority (hovered, its neighbours, the selected note,
    // then links), fading in with zoom (hubs first) and out at the end of the budget.
    let label_size = (s.text_small * zoom.powf(0.2).clamp(0.9, 1.25) / LABEL_SIZE_STEP).round()
        * LABEL_SIZE_STEP;
    let first_label_zoom = LABEL_ZOOM - 0.1 - LABEL_FADE;
    let all_labels = zoom > first_label_zoom;
    // In point mode the best linked note of each cluster on screen may get a label too.
    let mut pool = visible;
    if let Some((clusters, _)) = &clusters
        && all_labels
    {
        pool.extend(
            shown_clusters
                .iter()
                .map(|&cluster| clusters.points[cluster].best),
        );
        pool.sort_unstable();
        pool.dedup();
        pool.retain(|&index| inside(at(index), radius(index) + 2.0));
    }
    // (class, links, tie break, node); higher sorts first.
    let mut picks: Vec<(u8, u32, usize, usize)> = pool
        .iter()
        .copied()
        .filter_map(|index| {
            let lit = graph.lit(index);
            let chosen = selected == Some(index);
            if !(lit || all_labels) {
                return None;
            }
            let class = 4 * u8::from(hover == Some(index)) + 2 * u8::from(lit) + u8::from(chosen);
            Some((class, degree(index), usize::MAX - index, index))
        })
        .collect();
    let candidates = picks.len();
    if picks.len() > LABEL_LIMIT {
        picks.select_nth_unstable_by(LABEL_LIMIT - 1, |a, b| b.cmp(a));
        picks.truncate(LABEL_LIMIT);
    }
    picks.sort_unstable_by(|a, b| b.cmp(a));
    let lit_count = picks.iter().filter(|pick| pick.0 >= 2).count();
    let plain = (picks.len() - lit_count).max(1) as f32;
    let mut labels = Vec::with_capacity(picks.len());
    for (rank, &(class, _, _, index)) in picks.iter().enumerate().rev() {
        let lit_here = class >= 2;
        let mut alpha = 1.0;
        if !lit_here {
            let q = (rank - lit_count) as f32 / plain;
            let start = LABEL_ZOOM - 0.1 - LABEL_FADE * (1.0 - q);
            alpha *= ((zoom - start) / 0.1).clamp(0.0, 1.0);
            if candidates > LABEL_LIMIT {
                alpha *= ((LABEL_LIMIT - rank) as f32 / 40.0).clamp(0.0, 1.0);
            }
            // A few steps of fade, so shaped lines are reused while it changes.
            alpha = (alpha * 8.0).round() / 8.0;
            if alpha <= 0.0 {
                continue;
            }
        }
        let info = &graph.info[index];
        let hovered = hover == Some(index);
        let quiet = hover.is_some() && !lit_here;
        let p = at(index);
        labels.push(LabelDraw {
            text: if hovered {
                info.title.clone()
            } else {
                info.stem.clone()
            },
            at: [
                p[0],
                p[1] + radius(index) * if hovered { 1.25 } else { 1.0 } + 3.0,
            ],
            color: if quiet {
                c.faint.fade(0.4 * alpha)
            } else {
                c.text.fade(alpha)
            },
            size: label_size,
            bold: hovered,
            backing: (!quiet).then_some(base.alpha(0.72 * alpha)),
        });
    }

    Scene {
        halos,
        folders,
        edges,
        nodes,
        labels,
    }
}

/// Adds one tapered, bowed link to a fill path. `origin` is the graph's window position.
fn add_edge(path: &mut PathBuilder, edge: &EdgeShape, origin: Point<Pixels>) {
    let at = |p: Vec2| origin + point(px(p[0]), px(p[1]));
    let d = [edge.to[0] - edge.from[0], edge.to[1] - edge.from[1]];
    let length = (d[0] * d[0] + d[1] * d[1]).sqrt();
    if length < 0.01 {
        return;
    }
    let normal = [-d[1] / length, d[0] / length];
    let (w0, w1) = (edge.start_width * 0.5, edge.end_width * 0.5);
    if edge.bow == 0.0 {
        path.move_to(at([
            edge.from[0] + normal[0] * w0,
            edge.from[1] + normal[1] * w0,
        ]));
        path.line_to(at([
            edge.to[0] + normal[0] * w1,
            edge.to[1] + normal[1] * w1,
        ]));
        path.line_to(at([
            edge.to[0] - normal[0] * w1,
            edge.to[1] - normal[1] * w1,
        ]));
        path.line_to(at([
            edge.from[0] - normal[0] * w0,
            edge.from[1] - normal[1] * w0,
        ]));
        path.close();
        return;
    }
    let bend = edge.bow * length;
    let ctrl = [
        (edge.from[0] + edge.to[0]) * 0.5 + normal[0] * bend,
        (edge.from[1] + edge.to[1]) * 0.5 + normal[1] * bend,
    ];
    let unit_normal = |a: Vec2, b: Vec2| {
        let t = [b[0] - a[0], b[1] - a[1]];
        let l = (t[0] * t[0] + t[1] * t[1]).sqrt().max(1e-4);
        [-t[1] / l, t[0] / l]
    };
    let n0 = unit_normal(edge.from, ctrl);
    let n1 = unit_normal(ctrl, edge.to);
    let wc = (w0 + w1) * 0.5;
    path.move_to(at([edge.from[0] + n0[0] * w0, edge.from[1] + n0[1] * w0]));
    path.curve_to(
        at([edge.to[0] + n1[0] * w1, edge.to[1] + n1[1] * w1]),
        at([ctrl[0] + normal[0] * wc, ctrl[1] + normal[1] * wc]),
    );
    path.line_to(at([edge.to[0] - n1[0] * w1, edge.to[1] - n1[1] * w1]));
    path.curve_to(
        at([edge.from[0] - n0[0] * w0, edge.from[1] - n0[1] * w0]),
        at([ctrl[0] - normal[0] * wc, ctrl[1] - normal[1] * wc]),
    );
    path.close();
}

/// The links of one batch as a single filled path (non-zero, so crossings stay solid).
fn edge_path(batch: &EdgeBatch, origin: Point<Pixels>) -> Option<gpui::Path> {
    let mut path = PathBuilder::fill().with_style(PathStyle::Fill(FillOptions {
        fill_rule: FillRule::NonZero,
    }));
    for edge in &batch.edges {
        add_edge(&mut path, edge, origin);
    }
    path.build().ok()
}

fn disc(origin: Point<Pixels>, center: Vec2, radius: f32) -> Bounds<Pixels> {
    Bounds {
        origin: origin + point(px(center[0] - radius), px(center[1] - radius)),
        size: size(px(radius * 2.0), px(radius * 2.0)),
    }
}

/// Paints a scene with GPUI's GPU primitives: shadows for halos, glows and depth, analytic
/// anti-aliased fill paths for the links, rounded quads for the nodes, shaped text for labels.
fn paint_scene(scene: &Scene, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let origin = bounds.origin;
    window.with_content_mask(Some(ContentMask { bounds }), |window| {
        for halo in &scene.halos {
            let area = disc(origin, halo.at, halo.radius);
            window.paint_drop_shadows(
                area,
                Corners::all(px(halo.radius)),
                &[BoxShadow::new(px(0.0), px(0.0), hsla(halo.color))
                    .blur_radius(px(halo.radius * 0.6))],
            );
        }
        for label in &scene.folders {
            paint_label(label, origin, window, cx);
        }
        for batch in &scene.edges {
            if let Some(path) = edge_path(batch, origin) {
                window.paint_path(path, hsla(batch.color));
            }
        }
        for node in &scene.nodes {
            let area = disc(origin, node.at, node.radius);
            let round = Corners::all(px(node.radius));
            if let Some(shadow) = node.shadow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[
                        BoxShadow::new(px(0.0), px(node.radius * 0.3 + 0.5), hsla(shadow))
                            .blur_radius(px(node.radius * 0.7 + 1.0)),
                    ],
                );
            }
            if let Some(glow) = node.glow {
                window.paint_drop_shadows(
                    area,
                    round,
                    &[BoxShadow::new(px(0.0), px(0.0), hsla(glow))
                        .blur_radius(px(node.radius * 1.4 + 4.0))
                        .spread_radius(px(node.radius * 0.25))],
                );
            }
            window.paint_quad(
                fill(area, hsla(node.fill))
                    .corner_radii(px(node.radius))
                    .border_widths(px(node.ring_width))
                    .border_color(hsla(node.ring)),
            );
        }
        for label in &scene.labels {
            paint_label(label, origin, window, cx);
        }
    });
    LABEL_LINES.with_borrow_mut(LabelLines::end_frame);
}

/// With `ROOMIA_GRAPH_TIMING` set, prints the mean scene build and paint time (UI thread,
/// recording only; the GPU work is not in it) and the label cache's hits every 120 frames.
fn frame_timing(built: Duration, painted: Duration, scene: &Scene) {
    thread_local! {
        static ON: bool = std::env::var_os("ROOMIA_GRAPH_TIMING").is_some();
        static SUM: std::cell::Cell<(u32, Duration, Duration)> =
            const { std::cell::Cell::new((0, Duration::ZERO, Duration::ZERO)) };
    }
    if !ON.with(|on| *on) {
        return;
    }
    let (frames, build, paint) = SUM.get();
    let (frames, build, paint) = (frames + 1, build + built, paint + painted);
    if frames < 120 {
        SUM.set((frames, build, paint));
        return;
    }
    SUM.set((0, Duration::ZERO, Duration::ZERO));
    let (hits, misses, kept) = LABEL_LINES.with_borrow_mut(|lines| {
        let counts = (lines.hits, lines.misses, lines.lines.len());
        (lines.hits, lines.misses) = (0, 0);
        counts
    });
    eprintln!(
        "graph: build {:.2} ms, paint {:.2} ms per frame; {} nodes, {} labels; \
         label lines {hits} reused, {misses} shaped, {kept} kept",
        build.as_secs_f64() * 1000.0 / f64::from(frames),
        paint.as_secs_f64() * 1000.0 / f64::from(frames),
        scene.nodes.len(),
        scene.labels.len(),
    );
}

/// What a shaped label line depends on.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LabelKey {
    text: SharedString,
    font: gpui::Font,
    size: u32,
    /// `0xRRGGBB` and the alpha's bits: a shaped line carries its colour.
    color: (u32, u32),
}

/// Shaped label lines kept across frames. GPUI's own line cache only keeps the last frame's
/// lines; this one keeps a label shaped while it stays on screen or comes back soon, so
/// panning and zooming (with sizes snapped to `LABEL_SIZE_STEP`) shape almost nothing.
#[derive(Default)]
struct LabelLines {
    frame: u64,
    lines: std::collections::HashMap<LabelKey, (gpui::ShapedLine, u64)>,
    hits: u64,
    misses: u64,
}

/// Lines kept before old ones are dropped.
const LABEL_LINES_KEEP: usize = 4 * LABEL_LIMIT;

impl LabelLines {
    fn line(
        &mut self,
        key: LabelKey,
        shape: impl FnOnce(&LabelKey) -> gpui::ShapedLine,
    ) -> gpui::ShapedLine {
        let frame = self.frame;
        if let Some((line, used)) = self.lines.get_mut(&key) {
            *used = frame;
            self.hits += 1;
            return line.clone();
        }
        self.misses += 1;
        let line = shape(&key);
        self.lines.insert(key, (line.clone(), frame));
        line
    }

    fn end_frame(&mut self) {
        if self.lines.len() > LABEL_LINES_KEEP {
            let frame = self.frame;
            // Keep what was used in the last second or so, else only this frame's.
            self.lines.retain(|_, (_, used)| frame - *used < 60);
            if self.lines.len() > 2 * LABEL_LINES_KEEP {
                self.lines.retain(|_, (_, used)| *used == frame);
            }
        }
        self.frame += 1;
    }
}

thread_local! {
    /// The paint runs on the UI thread only; one cache serves every graph view.
    static LABEL_LINES: std::cell::RefCell<LabelLines> = std::cell::RefCell::default();
}

fn paint_label(label: &LabelDraw, origin: Point<Pixels>, window: &mut Window, cx: &mut gpui::App) {
    let style = window.text_style();
    let mut font = style.font();
    if label.bold {
        font.weight = FontWeight::SEMIBOLD;
    }
    let key = LabelKey {
        text: label.text.clone(),
        font,
        size: label.size.to_bits(),
        color: (label.color.rgb_u32(), label.color.a.to_bits()),
    };
    let line = LABEL_LINES.with_borrow_mut(|lines| {
        lines.line(key, |key| {
            let mut run = style.to_run(key.text.len());
            run.font = key.font.clone();
            run.color = hsla(label.color);
            window
                .text_system()
                .shape_line(key.text.clone(), px(label.size), &[run], None)
        })
    });
    let width = f32::from(line.width());
    let height = label.size * 1.3;
    let left = label.at[0] - width * 0.5;
    if let Some(backing) = label.backing {
        let pad = label.size * 0.35;
        window.paint_quad(
            fill(
                Bounds {
                    origin: origin + point(px(left - pad), px(label.at[1])),
                    size: size(px(width + pad * 2.0), px(height)),
                },
                hsla(backing),
            )
            .corner_radii(px(height * 0.5)),
        );
    }
    let _ = line.paint(
        origin + point(px(left), px(label.at[1])),
        px(height),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

fn staleness_color(state: Staleness, theme: &crate::theme::Theme) -> Color {
    match state {
        Staleness::Fresh => theme.colors.good,
        Staleness::Drift => theme.colors.muted,
        Staleness::Unknown => theme.colors.faint,
        Staleness::MaybeOutdated | Staleness::AnchorLost => theme.colors.warn,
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

fn encode_uri_path(path: &Path) -> String {
    let mut encoded = String::new();
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::memory::tests::{synthetic_notes, synthetic_notes_worded};

    /// Shows the graph for `notes` in an 1200 by 800 view and waits until the physics sleeps.
    fn settled(notes: &[MemoryNote]) -> GraphState {
        let mut graph = GraphState::default();
        graph.set_notes(notes);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(120);
        while graph.advance(Instant::now()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(15));
        }
        settle_camera(&mut graph);
        graph
    }

    /// Runs the camera on a made-up 60 Hz clock until it stops moving.
    fn settle_camera(graph: &mut GraphState) {
        let mut at = Instant::now();
        for _ in 0..600 {
            at += Duration::from_millis(16);
            if !graph.advance(at) {
                break;
            }
        }
    }

    #[test]
    fn a_scene_draws_every_note_in_view_and_labels_the_hovered_one() {
        let notes = synthetic_notes(60, 3);
        let theme = crate::theme::Theme::default();
        let mut graph = settled(&notes);
        assert_eq!(graph.positions().len(), 60);
        let scene = build_scene(&graph, None, &theme);
        // Fit all keeps every note on screen.
        assert_eq!(scene.nodes.len(), 60);
        let links: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        assert_eq!(links, graph.edges.len());
        for batch in &scene.edges {
            assert!(edge_path(batch, Point::default()).is_some());
        }

        let hovered = graph
            .degree
            .iter()
            .enumerate()
            .max_by_key(|(_, d)| **d)
            .unwrap()
            .0;
        graph.hover = Some(hovered);
        let lit = build_scene(&graph, None, &theme);
        let title = note_title(&notes[hovered]);
        assert!(lit.labels.iter().any(|label| label.text.as_ref() == title));
        // The hovered note is drawn last, on top.
        let top = lit.nodes.last().unwrap().at;
        let at = graph.camera.to_screen(graph.positions()[hovered]);
        assert!((top[0] - at[0]).abs() < 0.01 && (top[1] - at[1]).abs() < 0.01);
    }

    /// The graph for `notes` where the physics first placed it (not settled), fitted to an
    /// 1200 by 800 view, physics paused: fast enough for thousands of notes in a debug test.
    fn placed(notes: &[MemoryNote]) -> GraphState {
        let mut graph = GraphState::default();
        graph.set_notes(notes);
        graph.viewport.set(Viewport {
            origin: [0.0, 0.0],
            size: [1200.0, 800.0],
        });
        graph.show();
        let deadline = Instant::now() + Duration::from_secs(60);
        while graph.positions().len() != notes.len() && Instant::now() < deadline {
            graph.advance(Instant::now());
            std::thread::sleep(Duration::from_millis(5));
        }
        graph.hide();
        graph.poll();
        graph.camera.fit();
        settle_camera(&mut graph);
        graph
    }

    fn label_alpha(scene: &Scene, theme: &crate::theme::Theme) -> Vec<f32> {
        let full = theme.colors.text.a;
        scene
            .labels
            .iter()
            .map(|label| label.color.a / full)
            .collect()
    }

    #[test]
    fn labels_fade_in_by_links_and_show_in_full_once_zoomed_in() {
        let notes = synthetic_notes(60, 3);
        let theme = crate::theme::Theme::default();
        let mut graph = placed(&notes);
        let center = [600.0, 400.0];
        let zoom_to = |graph: &mut GraphState, zoom: f32| {
            graph.camera.zoom_at(center, zoom / graph.camera.zoom);
            settle_camera(graph);
        };
        // Far out: no names.
        zoom_to(&mut graph, 0.5);
        assert!(build_scene(&graph, None, &theme).labels.is_empty());
        // Halfway through the fade: some names, the best linked first.
        zoom_to(&mut graph, LABEL_ZOOM - 0.1 - LABEL_FADE * 0.5);
        let scene = build_scene(&graph, None, &theme);
        let visible = scene.nodes.len();
        assert!(!scene.labels.is_empty() && scene.labels.len() < visible);
        let degree_of = |text: &str| {
            let index = graph
                .info
                .iter()
                .position(|info| info.stem.as_ref() == text)
                .unwrap();
            graph.degree[index]
        };
        let shown_min = scene
            .labels
            .iter()
            .map(|l| degree_of(&l.text))
            .min()
            .unwrap();
        let hidden_max = graph
            .info
            .iter()
            .enumerate()
            .filter(|(index, info)| {
                let p = graph.camera.to_screen(graph.positions()[*index]);
                (0.0..1200.0).contains(&p[0])
                    && (0.0..800.0).contains(&p[1])
                    && !scene.labels.iter().any(|l| l.text == info.stem)
            })
            .map(|(index, _)| graph.degree[index])
            .max()
            .unwrap_or(0);
        assert!(shown_min >= hidden_max, "{shown_min} < {hidden_max}");
        // Zoomed in: every visible name, in full, as before.
        zoom_to(&mut graph, LABEL_ZOOM);
        let scene = build_scene(&graph, None, &theme);
        assert_eq!(scene.labels.len(), scene.nodes.len());
        assert!(
            label_alpha(&scene, &theme)
                .iter()
                .all(|a| (a - 1.0).abs() < 1e-4)
        );
        // Sizes snap, so a zoom reuses shaped lines.
        for label in &scene.labels {
            assert_eq!(label.size % LABEL_SIZE_STEP, 0.0);
        }
    }

    #[test]
    fn a_crowded_view_draws_points_within_budgets_and_keeps_the_hover_on_top() {
        let notes = synthetic_notes(POINT_LIMIT * 2, 5);
        let theme = crate::theme::Theme::default();
        let mut graph = placed(&notes);
        let scene = build_scene(&graph, None, &theme);
        let edges: usize = scene.edges.iter().map(|batch| batch.edges.len()).sum();
        assert!(
            scene.nodes.len() < notes.len(),
            "not binned: {}",
            scene.nodes.len()
        );
        assert!(scene.nodes.len() as f32 <= POINT_CELLS * 1.2);
        assert!(
            scene
                .nodes
                .iter()
                .all(|node| node.shadow.is_none() && node.ring_width == 0.0)
        );
        assert!(edges <= POINT_EDGES);
        assert!(scene.labels.len() <= LABEL_LIMIT);

        let hub = (0..notes.len())
            .max_by_key(|&index| graph.degree[index])
            .unwrap();
        graph.hover = Some(hub);
        let scene = build_scene(&graph, Some(hub), &theme);
        let top = scene.nodes.last().unwrap();
        let at = graph.camera.to_screen(graph.positions()[hub]);
        assert!((top.at[0] - at[0]).abs() < 0.01 && (top.at[1] - at[1]).abs() < 0.01);
        assert!(top.ring_width > 0.0, "the hovered node keeps its full look");
        assert!(
            scene
                .labels
                .iter()
                .any(|label| label.text == graph.info[hub].title)
        );

        // Zoomed in on a corner: only what is on screen, drawn in full, labels capped.
        graph.hover = None;
        graph.camera.zoom_at([600.0, 400.0], 6.0);
        settle_camera(&mut graph);
        let scene = build_scene(&graph, None, &theme);
        assert!(scene.nodes.len() < POINT_LIMIT);
        assert!(scene.labels.len() <= LABEL_LIMIT);
        let brute = (0..notes.len())
            .filter(|&index| {
                let p = graph.camera.to_screen(graph.positions()[index]);
                let r = graph.radius(graph.degree[index]) + 2.0;
                p[0] >= -r && p[1] >= -r && p[0] <= 1200.0 + r && p[1] <= 800.0 + r
            })
            .count();
        assert_eq!(
            scene.nodes.len(),
            brute,
            "the grid finds exactly the visible nodes"
        );
    }

    /// The platform's text shaper (cosmic-text on Linux) and a UI font, as the paint uses them,
    /// for timing label shaping without a window. `None` when no font can be resolved.
    fn bench_text() -> Option<(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)> {
        let text = gpui_platform::current_platform(true).text_system();
        let theme = crate::theme::Theme::default();
        let installed: Vec<String> = text.all_font_names();
        let family = theme
            .fonts
            .ui
            .iter()
            .find(|family| {
                installed
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(family))
            })
            .cloned()
            .or_else(|| installed.first().cloned())?;
        let id = text.font_id(&gpui::font(SharedString::from(family))).ok()?;
        Some((text, id))
    }

    /// Zooms in around the middle until no more than `LABEL_LIMIT` notes are on screen and the
    /// zoom is past `LABEL_ZOOM`: the view where every name shows.
    fn zoom_to_labels(graph: &mut GraphState, theme: &crate::theme::Theme) {
        for _ in 0..80 {
            let scene = build_scene(graph, None, theme);
            if graph.camera.zoom >= LABEL_ZOOM && scene.nodes.len() <= LABEL_LIMIT {
                return;
            }
            graph.camera.zoom_at([600.0, 400.0], 1.15);
            settle_camera(graph);
        }
    }

    /// One frame's cost on the UI thread, in ms: what the view does before the scene
    /// (`prep`), the scene, the link paths and the label shaping. `zooming` gives the labels a
    /// new size every frame, as a wheel zoom does; GPUI's own line cache only keeps the last
    /// frame's layouts, keyed by size, so every label is shaped again then.
    #[derive(Default)]
    struct FrameCost {
        prep: f64,
        scene: f64,
        paths: f64,
        shape: f64,
        raster: f64,
        first: f64,
        nodes: usize,
        labels: usize,
        shaped: usize,
        rastered: usize,
    }

    fn frame_cost(
        graph: &mut GraphState,
        notes: &[MemoryNote],
        theme: &crate::theme::Theme,
        text: Option<&(std::sync::Arc<dyn gpui::PlatformTextSystem>, gpui::FontId)>,
        zooming: bool,
    ) -> FrameCost {
        let rounds = 20;
        let mut cost = FrameCost::default();
        let mut seen = std::collections::HashSet::new();
        let mut atlas = std::collections::HashSet::new();
        let mut glyphs = Vec::new();
        let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0 / f64::from(rounds);
        for round in 0..=rounds {
            if zooming {
                // A slow wheel zoom in: a new zoom, so a new label size, every frame.
                graph.camera.zoom_at([600.0, 400.0], 1.01);
                settle_camera(graph);
            }
            let started = Instant::now();
            // What `memory_graph_view` does every frame before the scene.
            let writers = graph.writers.clone();
            assert!(!writers.is_empty());
            let selected = graph.index_of(&notes[0].path);
            cost.prep += ms(started);
            let started = Instant::now();
            let scene = build_scene(graph, selected, theme);
            cost.scene += ms(started);
            let started = Instant::now();
            for batch in &scene.edges {
                let _ = edge_path(batch, Point::default());
            }
            cost.paths += ms(started);
            cost.nodes = scene.nodes.len();
            cost.labels = scene.labels.len() + scene.folders.len();
            let started = Instant::now();
            if let Some((system, font)) = text {
                // `LabelLines`: a line shaped once is kept while it is used.
                for label in scene.labels.iter().chain(&scene.folders) {
                    let key = (
                        label.text.clone(),
                        label.size.to_bits(),
                        label.bold,
                        label.color.rgb_u32(),
                        label.color.a.to_bits(),
                    );
                    if !seen.insert(key) {
                        continue;
                    }
                    let runs = [gpui::FontRun {
                        len: label.text.len(),
                        font_id: *font,
                    }];
                    let layout = system.layout_line(&label.text, px(label.size), &runs);
                    assert!(layout.len == label.text.len());
                    cost.shaped += 1;
                    for run in &layout.runs {
                        for glyph in &run.glyphs {
                            let x = f32::from(glyph.position.x);
                            glyphs.push(gpui::RenderGlyphParams {
                                font_id: run.font_id,
                                glyph_id: glyph.id,
                                font_size: px(label.size),
                                subpixel_variant: point((x.fract() * 4.0) as u8, 0),
                                scale_factor: 1.0,
                                is_emoji: false,
                                subpixel_rendering: false,
                                dilation: 0,
                            });
                        }
                    }
                }
            }
            cost.shape += ms(started);
            // The glyph atlas keeps every glyph ever drawn, keyed by size: a new size rasterizes
            // each glyph again.
            let started = Instant::now();
            if let Some((system, _)) = text {
                for params in glyphs.drain(..) {
                    if atlas.contains(&params) {
                        continue;
                    }
                    if let Ok(bounds) = system.glyph_raster_bounds(&params)
                        && bounds.size.width.0 > 0
                    {
                        let _ = system.rasterize_glyph(&params, bounds);
                        cost.rastered += 1;
                    }
                    atlas.insert(params);
                }
            }
            cost.raster += ms(started);
            if round == 0 {
                // A warm-up frame, so the steady state is timed; it is reported as `first`
                // (it builds the cluster level and shapes every label).
                let first = (cost.prep + cost.scene + cost.paths + cost.shape + cost.raster)
                    * f64::from(rounds);
                cost = FrameCost {
                    first,
                    ..FrameCost::default()
                };
            }
        }
        cost.shaped /= rounds as usize;
        cost.rastered /= rounds as usize;
        cost
    }

    /// Frame cost on the UI thread for 300, 5,000 and 50,000 notes, on the overview, zoomed in
    /// until every name shows, and while zooming there. Run with
    /// `cargo test --release --manifest-path app/roomia-app/Cargo.toml graph_frame_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "timing; run by hand in release"]
    fn graph_frame_cost() {
        let theme = crate::theme::Theme::default();
        let text = bench_text();
        if text.is_none() {
            println!("no font found: label shaping not timed");
        }
        for n in [300, 5_000, 50_000] {
            let notes = synthetic_notes_worded(n, 7);
            let started = Instant::now();
            let mut graph = settled(&notes);
            let settle = started.elapsed();
            let report = |what: &str, cost: FrameCost| {
                println!(
                    "  {what:<9} prep {:>6.2}  scene {:>6.2}  paths {:>6.2}  shape {:>6.2}  \
                     raster {:>6.2}  = {:>6.2} ms, first {:>6.2} ms  ({} nodes, {} labels, \
                     {} shaped, {} glyphs rasterized)",
                    cost.prep,
                    cost.scene,
                    cost.paths,
                    cost.shape,
                    cost.raster,
                    cost.prep + cost.scene + cost.paths + cost.shape + cost.raster,
                    cost.first,
                    cost.nodes,
                    cost.labels,
                    cost.shaped,
                    cost.rastered,
                );
            };
            println!(
                "{n} notes, {} links: settled in {:.1} s",
                graph.edges.len(),
                settle.as_secs_f64()
            );
            report(
                "overview",
                frame_cost(&mut graph, &notes, &theme, text.as_ref(), false),
            );
            zoom_to_labels(&mut graph, &theme);
            println!("  (zoom {:.2})", graph.camera.zoom);
            report(
                "zoomed",
                frame_cost(&mut graph, &notes, &theme, text.as_ref(), false),
            );
            report(
                "zooming",
                frame_cost(&mut graph, &notes, &theme, text.as_ref(), true),
            );
        }
    }
}
