use super::{watch::LastCommit, *};
use crate::{
    state::{icon_style, wiki_parts},
    views::widgets::{agent_icon, wrapped_tip},
};

pub(in crate::views) fn search_icon(color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let scale = 15. / 24.;
            let at = |x: f32, y: f32| bounds.origin + point(px(x * scale), px(y * scale));
            let radius = point(px(7. * scale), px(7. * scale));
            let mut path = gpui::PathBuilder::stroke(px(2. * scale));
            path.move_to(at(17., 10.));
            path.arc_to(radius, px(0.), false, true, at(3., 10.));
            path.arc_to(radius, px(0.), false, true, at(17., 10.));
            path.move_to(at(15., 15.));
            path.line_to(at(21., 21.));
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(15.))
    .flex_none()
}

fn disclosure(open: bool, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let at = |x: f32, y: f32| {
                bounds.origin
                    + if open {
                        point(px(y), px(x))
                    } else {
                        point(px(x), px(y))
                    }
            };
            let mut path = gpui::PathBuilder::stroke(px(1.2));
            path.move_to(at(4.875, 3.25));
            path.line_to(at(8.125, 6.5));
            path.line_to(at(4.875, 9.75));
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(13.))
    .flex_none()
}

impl ProjectView {
    pub(super) fn rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Ok(read)) = &self.read else {
            return Vec::new();
        };
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now();
        let file = self.listing.file().map(OpenFile::path);
        let keys_in_file = file.is_some() && self.listing.keys_in_file();
        let cursor_on_dir = self
            .listing
            .selected_child()
            .is_some_and(|child| child.is_dir);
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
                let mark = row_mark(
                    child.is_dir,
                    ix == self.listing.selected(),
                    file == Some(child.path.as_str()),
                    keys_in_file,
                    cursor_on_dir,
                );
                let depth = row.depth;
                let name_width = if depth > 0 {
                    99.
                } else if child.is_dir {
                    105.
                } else {
                    124.
                };
                let radius = if child.is_dir {
                    theme.radii.card
                } else {
                    theme.radii.button
                };
                let entry =
                    crate::views::widgets::pressable(div().id(("project-row", ix)), theme, radius)
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .h(px(s.project_row_height))
                        .px(px(10.))
                        .gap(px(9.))
                        .rounded(px(radius))
                        .text_size(px(s.project_list_text))
                        .text_color(hsla(c.text))
                        .when(mark == RowMark::Selected, |el| {
                            el.bg(hsla(c.blue.alpha(0.18))).shadow(vec![
                                gpui::BoxShadow::new(px(s.marker), px(0.), hsla(c.blue)).inset(),
                            ])
                        })
                        .when(mark == RowMark::Focused, |el| {
                            el.bg(hsla(c.quiet))
                                .shadow(vec![crate::views::widgets::focus_ring(theme)])
                        })
                        .when(child.is_dir, |el| {
                            el.child(disclosure(row.open, hsla(c.blue)))
                        })
                        .child(if child.is_dir {
                            icon(Icon::Folder, 17., c.blue)
                        } else {
                            icon(Icon::File, 15., c.muted)
                        })
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .when(child.is_dir, |el| {
                                    el.font_weight(FontWeight::SEMIBOLD).text_color(hsla(c.ink))
                                })
                                .when(last.is_some(), |el| el.flex_none().w(px(name_width)))
                                .child(child.name.clone()),
                        )
                        .when(changed, |el| {
                            el.child(div().flex_none().text_color(hsla(c.warn)).child("•"))
                        })
                        .when_some(last, |el, last| {
                            let author_mark = if let Some(agent) = &last.agent {
                                let program = blame::program(agent);
                                agent_icon(
                                    icon_style::icon(theme, agent, &program),
                                    16.,
                                    theme.tint(&program),
                                )
                                .into_any_element()
                            } else {
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(c.ink))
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
                                    .text_size(px(13.))
                                    .text_color(hsla(c.muted))
                                    .child(last.subject.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(28.))
                                    .font(self.code.font.clone())
                                    .text_right()
                                    .text_size(px(s.time))
                                    .text_color(hsla(c.faint))
                                    .child(wiki_parts::age(last.time, now)),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(18.))
                                    .flex()
                                    .justify_center()
                                    .child(author_mark),
                            )
                            .tooltip(wrapped_tip(
                                row_tooltip(last, now).into(),
                                theme.clone(),
                                self.code.font.clone(),
                                s.project_list_width,
                            ))
                        })
                        .on_click({
                            let is_dir = child.is_dir;
                            cx.listener(move |view, event: &gpui::ClickEvent, window, cx| {
                                if is_dir {
                                    view.toggle_dir(ix, window, cx);
                                } else {
                                    view.focus(window, cx);
                                    view.click_file(ix, event.click_count() >= 2, cx);
                                }
                            })
                        });
                // Each ancestor contributes its margin, guide and padding outside the selection.
                // Every slot is a row and the gap between rows, as the list needs one height. A
                // file's row sits at the top and a folder's at the bottom, so a folder that
                // follows a file stands twice the gap apart from it.
                div()
                    .flex()
                    .w_full()
                    .h(px(self.list_row_height()))
                    .overflow_hidden()
                    .children((0..depth).map(|_| {
                        div()
                            .flex_none()
                            .h_full()
                            .ml(px(16.))
                            .border_l_1()
                            .border_color(hsla(c.line))
                            .pl(px(9.))
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .flex()
                            .map(|el| {
                                if child.is_dir {
                                    el.items_end()
                                } else {
                                    el.items_start()
                                }
                            })
                            .child(entry),
                    )
                    .into_any_element()
            })
            .collect()
    }

    /// The room's name with the "Find a file" box below it.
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
            .flex_col()
            .gap(px(s.tiny))
            .mb(px(10.))
            .child(
                div()
                    .px(px(s.pad_small))
                    .pb(px(s.pad))
                    .text_size(px(19.))
                    .text_color(hsla(c.ink))
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .id("project-find")
                    .track_focus(&self.find_focus)
                    .flex_none()
                    .w_full()
                    .h(px(36.))
                    .px(px(10.))
                    .gap(px(7.))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .bg(hsla(c.quiet))
                    .rounded(px(theme.radii.input))
                    .border_1()
                    .border_color(hsla(c.line))
                    .when(focused, |el| {
                        el.shadow(vec![crate::views::widgets::focus_ring(theme)])
                    })
                    .cursor_text()
                    .text_size(px(13.))
                    .text_color(hsla(if empty && !focused { c.muted } else { c.text }))
                    .child(search_icon(hsla(c.muted)))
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
        let copy_path = path.clone();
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
                    button(theme, "project-preview-copy", words::copy_file(), false).on_click(
                        cx.listener(move |view, _, _, cx| view.copy_file(copy_path.clone(), cx)),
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

/// How a tree row is marked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowMark {
    None,
    /// The file being read or previewed: blue fill and edge.
    Selected,
    /// The tree's keys are on a folder: a focus ring, which selects no file.
    Focused,
}

/// `at_cursor` is the tree's own selection. With the keys in an open file the tree's cursor
/// is not shown. While it is on a folder, the open file stays selected.
fn row_mark(
    is_dir: bool,
    at_cursor: bool,
    open_file: bool,
    keys_in_file: bool,
    cursor_on_dir: bool,
) -> RowMark {
    if is_dir {
        if at_cursor && !keys_in_file {
            RowMark::Focused
        } else {
            RowMark::None
        }
    } else if (keys_in_file && open_file)
        || (!keys_in_file && (at_cursor || (cursor_on_dir && open_file)))
    {
        RowMark::Selected
    } else {
        RowMark::None
    }
}

fn row_tooltip(last: &LastCommit, now: DateTime<Utc>) -> String {
    let who = last
        .agent
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or(last.author.trim());
    let age = relative_age((now - last.time).num_seconds());
    let meta = if who.is_empty() {
        age
    } else {
        format!("{who} · {age}")
    };
    if last.subject != last.original_subject {
        format!("{}\n{}\n{meta}", last.subject, last.original_subject)
    } else {
        format!("{} · {meta}", last.subject)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_commit(
        subject: &str,
        original_subject: &str,
        author: &str,
        agent: Option<&str>,
    ) -> LastCommit {
        LastCommit {
            subject: subject.to_owned(),
            original_subject: original_subject.to_owned(),
            author: author.to_owned(),
            agent: agent.map(str::to_owned),
            time: DateTime::from_timestamp(1_000, 0).unwrap(),
        }
    }

    #[test]
    fn row_mark_tells_a_focused_folder_from_a_selected_file() {
        // Tree keys: the cursor marks a file as selected and a folder as focused.
        assert_eq!(
            row_mark(false, true, false, false, false),
            RowMark::Selected
        );
        assert_eq!(row_mark(true, true, false, false, true), RowMark::Focused);
        // With the cursor on a folder the open file stays selected.
        assert_eq!(row_mark(false, false, true, false, true), RowMark::Selected);
        // Keys in the file: only the open file is marked.
        assert_eq!(row_mark(false, false, true, true, false), RowMark::Selected);
        assert_eq!(row_mark(false, true, false, true, false), RowMark::None);
        assert_eq!(row_mark(true, true, false, true, true), RowMark::None);
        // While another file loads, only the cursor's file is marked.
        assert_eq!(row_mark(false, false, true, false, false), RowMark::None);
    }

    #[test]
    fn row_tooltip_includes_original_subject_only_when_resolved() {
        let now = DateTime::from_timestamp(1_120, 0).unwrap();

        let resolved = sample_commit(
            "Fix the parser.",
            "Roomia chair job ab12c",
            "Roomia",
            Some("claude2"),
        );
        assert_eq!(
            row_tooltip(&resolved, now),
            "Fix the parser.\nRoomia chair job ab12c\nclaude2 · 2 minutes ago"
        );

        let genuine = sample_commit("Fix the lexer", "Fix the lexer", "Owner", Some("claude2"));
        assert_eq!(
            row_tooltip(&genuine, now),
            "Fix the lexer · claude2 · 2 minutes ago"
        );

        let unknown = sample_commit(
            "Roomia chair job xy98z",
            "Roomia chair job xy98z",
            "Roomia",
            None,
        );
        assert_eq!(
            row_tooltip(&unknown, now),
            "Roomia chair job xy98z · Roomia · 2 minutes ago"
        );
    }
}
