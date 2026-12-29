use super::*;

impl RoomiaApp {
    /// Shows or hides the note list, and saves the choice in the theme file (`layout.
    /// memory_list_open`) the way the Settings window saves any layout key.
    pub(super) fn toggle_memory_list(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn memory_tree_view(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
}
