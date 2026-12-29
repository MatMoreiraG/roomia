use super::*;

impl ProjectView {
    pub(super) fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Ok(read)) = &self.read else {
            return Vec::new();
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let open = self.listing.file().map(OpenFile::path);
        range
            .filter_map(|ix| self.listing.rows().get(ix).map(|child| (ix, child)))
            .map(|(ix, child)| {
                let changed = if child.is_dir {
                    read.index.dir_changed(&child.path)
                } else {
                    read.index.change(&child.path).is_some()
                };
                let glyph = if child.is_dir {
                    Icon::Folder
                } else {
                    Icon::File
                };
                // Beside an open file its row is the highlighted one; otherwise the keyboard's.
                let highlighted = match open {
                    Some(open) => child.path == open,
                    None => ix == self.listing.selected(),
                };
                let name = if child.is_dir || highlighted {
                    c.text
                } else {
                    c.muted
                };
                div()
                    .id(("project-row", ix))
                    .w_full()
                    .flex()
                    .items_center()
                    .h(px(self.list_row_height()))
                    .px(px(s.pad_small))
                    .gap(px(s.icon_gap))
                    .rounded(px(theme.radii.row))
                    .text_size(px(s.project_list_text))
                    .when(highlighted, |el| el.bg(hsla(c.raised)))
                    .child(icon(
                        glyph,
                        s.icon,
                        if child.is_dir { c.accent } else { c.faint },
                    ))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(hsla(name))
                            .child(child.name.clone()),
                    )
                    .when(changed, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click({
                        let path = child.path.clone();
                        let is_dir = child.is_dir;
                        cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                            if is_dir {
                                view.browse_dir(&path, window, cx);
                            } else {
                                view.focus(window, cx);
                                if event.click_count() >= 2 {
                                    view.open_file(path.clone(), cx);
                                } else {
                                    view.loading = None;
                                    view.notice = None;
                                    view.preview = ProjectPreview::default();
                                    if view.listing.file().is_some() {
                                        view.listing.close_file();
                                        view.drop_file();
                                    }
                                    view.listing.select(ix);
                                    view.select_preview(cx);
                                    cx.notify();
                                }
                            }
                        })
                    })
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn message(&self, text: impl Into<SharedString>) -> Div {
        div()
            .px(px(self.theme.sizes.pad))
            .py(px(self.theme.sizes.pad_small))
            .text_color(hsla(self.theme.colors.faint))
            .child(text.into())
    }

    pub(super) fn preview_actions(&self, cx: &mut Context<Self>) -> Option<Div> {
        let path = self
            .listing
            .selected_child()
            .filter(|child| !child.is_dir)?
            .path
            .clone();
        let editor_path = path.clone();
        let theme = &self.theme;
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(theme.sizes.pad_small))
                .child(
                    button(theme, "project-preview-open", words::open_file(), false).on_click(
                        cx.listener(move |view, _, _, cx| view.open_file(path.clone(), cx)),
                    ),
                )
                .child(
                    button(
                        theme,
                        "project-preview-editor",
                        words::open_in_editor(),
                        false,
                    )
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.open_in_editor(&editor_path, 1, cx);
                        cx.notify();
                    })),
                ),
        )
    }
}
