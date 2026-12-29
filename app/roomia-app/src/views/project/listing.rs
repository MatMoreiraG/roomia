use super::*;
use crate::{
    state::{icon_style, wiki_parts},
    views::widgets::{agent_icon, wrapped_tip},
};

impl ProjectView {
    pub(super) fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Ok(read)) = &self.read else {
            return Vec::new();
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now();
        let open = self.listing.file().map(OpenFile::path);
        range
            .filter_map(|ix| self.listing.rows().get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let child = &row.child;
                let last = self
                    .history
                    .get(parent_dir(&child.path), &child.name)
                    .filter(|_| read.index.has_history(child));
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
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .min_w_0()
                            .when(last.is_some(), |el| el.flex_none().w(relative(0.4)))
                            .pl(px(row.depth as f32 * s.icon))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(s.icon))
                                    .text_color(hsla(c.faint))
                                    .children(child.is_dir.then_some(if row.open {
                                        "▾"
                                    } else {
                                        "▸"
                                    })),
                            )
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
                            ),
                    )
                    .when(changed, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                    })
                    .when_some(last, |el, last| {
                        let who = last.agent.as_deref().unwrap_or(&last.author);
                        let mark = if let Some(agent) = &last.agent {
                            let program = blame::program(agent);
                            agent_icon(
                                icon_style::icon(theme, agent, &program),
                                s.icon,
                                theme.tint(&program),
                            )
                            .into_any_element()
                        } else {
                            div()
                                .text_color(hsla(c.muted))
                                .child(
                                    last.author
                                        .trim()
                                        .chars()
                                        .next()
                                        .unwrap_or('?')
                                        .to_uppercase()
                                        .to_string(),
                                )
                                .into_any_element()
                        };
                        el.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(last.subject.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(wiki_parts::age(last.time, now)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(s.icon))
                                .flex()
                                .justify_center()
                                .child(mark),
                        )
                        .tooltip(wrapped_tip(
                            format!(
                                "{} · {} · {}",
                                last.subject,
                                who,
                                relative_age((now - last.time).num_seconds())
                            )
                            .into(),
                            theme.clone(),
                            self.code.font.clone(),
                            s.project_list_width,
                        ))
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .on_click({
                        let path = child.path.clone();
                        let is_dir = child.is_dir;
                        cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                            if is_dir {
                                view.toggle_dir(ix, window, cx);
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

    /// The room's name with the "Find a file" box beside it.
    pub(super) fn tree_head(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.find_focus.is_focused(window);
        let (before, after) = self.listing.find().split();
        let empty = before.is_empty() && after.is_empty();
        let shown = match (focused, empty) {
            (true, _) => format!("{before}▏{after}"),
            (false, true) => words::find_a_file().to_owned(),
            (false, false) => format!("{before}{after}"),
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::BOLD)
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .id("project-find")
                    .track_focus(&self.find_focus)
                    .flex_1()
                    .min_w(relative(0.4))
                    .h(px(s.button + s.small))
                    .px(px(s.pad_small))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .rounded(px(theme.radii.button))
                    .border_1()
                    .border_color(hsla(if focused { c.accent } else { c.line }))
                    .cursor_text()
                    .text_size(px(s.text_label))
                    .text_color(hsla(if empty && !focused { c.faint } else { c.text }))
                    .child(shown)
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|view, _, window, cx| {
                            view.find_focus.focus(window, cx);
                            window.prevent_default();
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(Self::on_find_key)),
            )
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
