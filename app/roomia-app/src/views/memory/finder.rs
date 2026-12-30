use super::*;

impl RoomiaApp {
    /// The Finder box that sits on top of the sidebar.
    pub(super) fn memory_finder_box(&self, cx: &mut Context<Self>) -> AnyElement {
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
    pub(super) fn memory_finder_list(&self, cx: &mut Context<Self>) -> AnyElement {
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

    /// The "Find a note" box of the graph's toolbar.
    pub(in crate::views) fn graph_find_box(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.memory_input == super::MemoryInput::GraphFinder;
        let query = &self.memory.graph_find_query;
        div()
            .id("memory-graph-find")
            .track_focus(&self.graph_find_focus)
            .flex_none()
            .w(px(220.))
            .px(px(s.pad_small))
            .h(px(s.button + s.small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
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
                    this.memory_input = super::MemoryInput::GraphFinder;
                    this.memory_cursor = this.memory.graph_find_query.chars().count();
                    this.graph_find_focus.focus(window, cx);
                    cx.notify();
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.graph_find_key(event, cx);
            }))
            .into_any_element()
    }

    /// The notes listed over the graph while its box has text.
    pub(in crate::views) fn graph_find_list(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.memory_input != super::MemoryInput::GraphFinder
            || self.memory.graph_find_query.trim().is_empty()
        {
            return None;
        }
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let hits = &self.memory.graph_find_hits;
        let row = self.memory.graph_find_row.min(hits.len().saturating_sub(1));
        let list = div()
            .absolute()
            .top(px(s.pad_small))
            .right(px(s.pad))
            .w(px(300.))
            .flex()
            .flex_col()
            .p(px(s.tiny))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .text_size(px(s.text_small))
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .when(hits.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(s.pad_small))
                        .text_color(hsla(c.faint))
                        .child(words::no_note_matches()),
                )
            })
            .children(hits.iter().enumerate().map(|(position, hit)| {
                let path = hit.path.clone();
                let selected = position == row;
                div()
                    .id(("memory-graph-find-hit", position))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .px(px(s.pad_small))
                    .py(px(s.pad_small / 2.0))
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .when(selected, |el| el.bg(hsla(c.hover)))
                    .when(!selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child(
                        div()
                            .truncate()
                            .text_color(hsla(c.text))
                            .child(hit.title.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_color(hsla(c.faint))
                            .child(hit.path.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.choose_graph_note(&path, cx);
                    }))
            }));
        Some(list.into_any_element())
    }

    /// Aims the graph at the chosen note's point and leaves the box; the Graph view stays.
    fn choose_graph_note(&mut self, path: &str, cx: &mut Context<Self>) {
        if self.memory.focus_graph_note(path) {
            self.memory.set_graph_find_query(String::new());
            self.memory_input = super::MemoryInput::None;
        }
        cx.notify();
    }

    /// Keys in the graph's box, as in the Finder box.
    fn graph_find_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        match keystroke.key.as_str() {
            "up" | "down" => {
                let len = self.memory.graph_find_hits.len();
                let by = if keystroke.key == "up" { -1 } else { 1 };
                self.memory.graph_find_row =
                    crate::state::finder::step(self.memory.graph_find_row, by, len);
            }
            "enter" => {
                let hits = &self.memory.graph_find_hits;
                let row = self.memory.graph_find_row.min(hits.len().saturating_sub(1));
                if let Some(path) = hits.get(row).map(|hit| hit.path.clone()) {
                    self.choose_graph_note(&path, cx);
                }
                return;
            }
            "escape" => {
                self.memory.set_graph_find_query(String::new());
                self.memory_input = super::MemoryInput::None;
            }
            key => {
                let typed = typed(
                    keystroke.key_char.as_deref(),
                    keystroke.modifiers.control,
                    keystroke.modifiers.platform,
                );
                let mut chars: Vec<char> = self.memory.graph_find_query.chars().collect();
                edit_chars(&mut chars, &mut self.memory_cursor, key, typed);
                let query: String = chars.into_iter().collect();
                if query != self.memory.graph_find_query {
                    self.memory.set_graph_find_query(query);
                }
            }
        }
        cx.notify();
    }

    pub(super) fn memory_search(&self, search: &str, cx: &mut Context<Self>) -> AnyElement {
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

    /// Streams a body search (plan H13): reads the candidates a chunk at a time on a background
    /// thread and shows each chunk's hits at once. A newer search text or snapshot makes the
    /// tab refuse the next chunk's hits, and the job stops there.
    pub(super) fn search_note_bodies(mut job: SearchJob, cx: &mut Context<Self>) {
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
}
