//! The room vault's notes, backlinks, search, graph and plain user-note editor.

use std::{collections::BTreeSet, ops::Range, path::Path};

use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    LineCap, LineJoin, ParentElement, PathBuilder, PathStyle, SharedString, StrokeOptions, Styled,
    Window, canvas, div, prelude::*, px, relative, uniform_list,
};
use roomia_core::vault::{note::Value, stale::Staleness};

use super::{
    RoomiaApp,
    widgets::{button, hsla, note as note_message, pill, tip},
};
use crate::{
    state::memory::{
        self, Folder, MemoryNote, is_faded, is_thick_border, resolve_link, writer_color,
    },
    theme::Color,
};

impl RoomiaApp {
    pub(super) fn memory_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let notes = self.memory.notes();
        let search = &self.memory.search;
        let visible = self.memory.visible_indices();
        let tree = self.memory.tree();
        let graph = self.memory.show_graph;
        let show_logs = self.memory.show_logs;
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
                button(
                    &theme,
                    "memory-graph",
                    if graph { "Notes" } else { "Graph" },
                    graph,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.show_graph = !this.memory.show_graph;
                    cx.notify();
                })),
            )
            .child(
                button(
                    &theme,
                    "memory-logs",
                    if show_logs { "Hide log" } else { "Show log" },
                    false,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.memory.show_logs = !this.memory.show_logs;
                    this.read_memory(cx);
                })),
            )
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
        let tree_view = self.memory_tree_view(&tree, &visible, cx);
        let center = if graph {
            self.memory_graph_view(notes, cx)
        } else if editor.is_some() {
            self.memory_editor_view(cx)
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
        div()
            .id("memory-search")
            .track_focus(&self.memory_search_focus)
            .flex_none()
            .m(px(s.pad_small))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .border_1()
            .border_color(hsla(if self.memory_input == super::MemoryInput::Search {
                c.accent
            } else {
                c.line
            }))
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
                    this.memory_input = super::MemoryInput::Search;
                    this.memory_cursor = this.memory.search.chars().count();
                    this.memory_search_focus.focus(window, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.memory_input_key(event, cx);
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
        for folder in tree {
            flatten_folder(folder, 0, visible, &mut rows);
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
        let visible = self.memory.visible_indices();
        let mut rows = Vec::new();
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
        let backlinks = self.memory.backlinks();
        let metadata = note_chips(&note, &theme);
        let state_label = note.state.label();
        let state_color = staleness_color(note.state, &theme);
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
                                this.memory.select(&path);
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
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title),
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
                    )),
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
                        this.memory.editor = None;
                        this.memory_input = super::MemoryInput::None;
                        this.memory.error = None;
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

    fn memory_graph_view(&self, notes: &[MemoryNote], cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        if notes.is_empty() {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(note_message(&theme, "No notes to graph."))
                .into_any_element();
        }
        let positions = self.memory.graph().to_vec();
        let edges = memory::graph_edges(notes);
        let edge_positions: Vec<_> = edges
            .iter()
            .filter_map(|(from, to)| Some((*positions.get(*from)?, *positions.get(*to)?)))
            .collect();
        let line_color = hsla(c.line_soft);
        let line_width = s.card_border_width;
        let graph = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(bounds.size.height);
                let mut path = PathBuilder::stroke(px(line_width)).with_style(PathStyle::Stroke(
                    StrokeOptions {
                        line_width,
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        miter_limit: 4.0,
                    },
                ));
                for (from, to) in &edge_positions {
                    path.move_to(
                        bounds.origin + gpui::point(px(from.x * width), px(from.y * height)),
                    );
                    path.line_to(bounds.origin + gpui::point(px(to.x * width), px(to.y * height)));
                }
                if let Ok(path) = path.build() {
                    window.paint_path(path, line_color);
                }
            },
        )
        .absolute()
        .size_full();
        let nodes = positions.iter().filter_map(|point| {
            let note = notes.get(point.note)?;
            let color = writer_color(note.note.writer()).fade(if is_faded(note) {
                theme.opacity.missing
            } else {
                1.0
            });
            let path = note.path.clone();
            let label = Path::new(&path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(path.as_str())
                .to_owned();
            Some(
                div()
                    .id(ElementId::NamedInteger(
                        "memory-graph-node".into(),
                        point.note as u64,
                    ))
                    .absolute()
                    .left(relative(point.x))
                    .top(relative(point.y))
                    .min_w(px(s.row_height))
                    .px(px(s.pad_small))
                    .h(px(s.row_height))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(theme.radii.pill))
                    .border(if is_thick_border(note) {
                        px(s.card_border_width + s.tiny)
                    } else {
                        px(s.card_border_width)
                    })
                    .border_color(hsla(color))
                    .bg(hsla(color.alpha(theme.opacity.pill_soft)))
                    .cursor_pointer()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.text))
                    .child(label)
                    .tooltip(tip(
                        path.clone().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.memory.select(&path);
                        this.memory_input = super::MemoryInput::None;
                        this.memory.show_graph = false;
                        cx.notify();
                    }))
                    .into_any_element(),
            )
        });
        let folders = memory::graph_folders()
            .into_iter()
            .filter(|folder| {
                notes
                    .iter()
                    .any(|note| note.path.starts_with(&format!("{}/", folder.name)))
            })
            .map(|folder| {
                div()
                    .id(SharedString::from(format!("graph-folder-{}", folder.name)))
                    .absolute()
                    .left(relative(folder.x))
                    .top(relative(folder.y))
                    .text_size(px(s.text_small))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.faint))
                    .child(folder.name)
                    .into_any_element()
            });
        let writers: BTreeSet<String> = notes
            .iter()
            .map(|note| note.note.writer().unwrap_or("user").to_owned())
            .collect();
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
                let color = writer_color(Some(&writer));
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
                    .children([graph.into_any_element()])
                    .children(folders)
                    .children(nodes),
            )
            .child(legend)
            .into_any_element()
    }

    fn memory_input_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        match self.memory_input {
            super::MemoryInput::Search => {
                let mut chars: Vec<char> = self.memory.search.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, &event.keystroke.key);
                self.memory.search = chars.into_iter().collect();
                self.memory_scroll = gpui::UniformListScrollHandle::new();
                cx.notify();
            }
            super::MemoryInput::Editor => {
                let Some(editor) = &mut self.memory.editor else {
                    return;
                };
                let mut chars: Vec<char> = editor.text.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, &event.keystroke.key);
                editor.text = chars.into_iter().collect();
                cx.notify();
            }
            super::MemoryInput::None => {}
        }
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

fn flatten_folder(folder: &Folder, depth: usize, visible: &[usize], rows: &mut Vec<TreeRow>) {
    let note_count = folder
        .notes
        .iter()
        .filter(|index| visible.contains(index))
        .count();
    let child_has_visible = folder
        .folders
        .iter()
        .any(|child| folder_has_visible(child, visible));
    if note_count > 0 || child_has_visible || depth == 0 {
        rows.push(TreeRow::Folder(folder.name.clone(), depth));
    }
    for &index in &folder.notes {
        if visible.contains(&index) {
            rows.push(TreeRow::Note(index, depth + 1));
        }
    }
    for child in &folder.folders {
        flatten_folder(child, depth + 1, visible, rows);
    }
}

fn folder_has_visible(folder: &Folder, visible: &[usize]) -> bool {
    folder.notes.iter().any(|index| visible.contains(index))
        || folder
            .folders
            .iter()
            .any(|child| folder_has_visible(child, visible))
}

fn note_title(note: &MemoryNote) -> String {
    note.note
        .summary()
        .map(str::to_owned)
        .or_else(|| {
            note.note
                .body
                .lines()
                .map(|line| line.trim().trim_start_matches('#').trim())
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            Path::new(&note.path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(&note.path)
                .to_owned()
        })
}

fn note_chips(note: &MemoryNote, theme: &crate::theme::Theme) -> Vec<AnyElement> {
    const FIELDS: [&str; 12] = [
        "type",
        "summary",
        "status",
        "writer",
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

fn linked_body(
    body: &str,
    notes: &[MemoryNote],
    theme: &crate::theme::Theme,
    cx: &mut Context<RoomiaApp>,
) -> AnyElement {
    let s = &theme.sizes;
    let c = &theme.colors;
    let mut fenced = false;
    let lines = body.lines().map(|line| {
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
                parts.push(
                    div()
                        .id(SharedString::from(format!(
                            "memory-wikilink-{start}-{path}"
                        )))
                        .cursor_pointer()
                        .text_color(hsla(c.accent_2))
                        .hover(|style| style.text_color(hsla(c.text)))
                        .child(display.to_owned())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.select(&path);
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

fn staleness_color(state: Staleness, theme: &crate::theme::Theme) -> Color {
    match state {
        Staleness::Fresh => theme.colors.good,
        Staleness::Drift => theme.colors.muted,
        Staleness::Unknown => theme.colors.faint,
        Staleness::MaybeOutdated | Staleness::AnchorLost => theme.colors.warn,
    }
}

fn edit_chars(chars: &mut Vec<char>, cursor: &mut usize, key: &str) {
    *cursor = (*cursor).min(chars.len());
    match key {
        "backspace" if *cursor > 0 => {
            chars.remove(*cursor - 1);
            *cursor -= 1;
        }
        "delete" if *cursor < chars.len() => {
            chars.remove(*cursor);
        }
        "left" => *cursor = cursor.saturating_sub(1),
        "right" => *cursor = (*cursor + 1).min(chars.len()),
        "home" => {
            *cursor = chars[..*cursor]
                .iter()
                .rposition(|character| *character == '\n')
                .map_or(0, |position| position + 1)
        }
        "end" => {
            *cursor += chars[*cursor..]
                .iter()
                .position(|character| *character == '\n')
                .unwrap_or(chars.len() - *cursor);
        }
        "enter" => insert_char(chars, cursor, '\n'),
        "tab" => insert_char(chars, cursor, '\t'),
        "space" => insert_char(chars, cursor, ' '),
        key if key.chars().count() == 1 => insert_char(chars, cursor, key.chars().next().unwrap()),
        _ => {}
    }
}

fn insert_char(chars: &mut Vec<char>, cursor: &mut usize, character: char) {
    chars.insert(*cursor, character);
    *cursor += 1;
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
