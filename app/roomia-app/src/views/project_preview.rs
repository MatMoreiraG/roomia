//! The bounded, highlighted text preview for the Project list selection.

use std::{ops::Range, path::Path};

use gpui::{
    AnyElement, Context, Div, HighlightStyle, IntoElement, ListHorizontalSizingBehavior,
    ParentElement, SharedString, Styled, StyledText, Task, UniformListScrollHandle, div,
    prelude::*, px, uniform_list,
};
use roomia_term::element::CellMetrics;

use super::{
    project::{ProjectView, render_claims_panel},
    widgets::hsla,
};
use crate::{
    state::{
        highlight::{TokenClass, class_color},
        line_claims::LineClaimsState,
        project_file::{Preview, load_preview, row_spans},
    },
    theme::Theme,
};

mod words {
    use roomia_i18n::t;

    pub fn select_file() -> &'static str {
        t("project_preview.select_file", "Select a file to preview.")
    }
    pub fn reading() -> &'static str {
        t("project_preview.reading", "Reading file…")
    }
    pub fn binary_file() -> &'static str {
        t("project_preview.binary_file", "binary file")
    }
    pub fn empty_file() -> &'static str {
        t("project.file_empty", "This file is empty.")
    }
    pub fn too_large() -> &'static str {
        t(
            "project_preview.too_large",
            "file too large, showing the first 200 KB",
        )
    }
}

/// What `ProjectPreview::rows` takes from the theme.
#[derive(Clone, Copy)]
struct RowStyle {
    pad: f32,
    raised: gpui::Hsla,
    hover: gpui::Hsla,
    /// Indexed by `TokenClass`.
    colors: [gpui::Hsla; 8],
}

#[derive(Default)]
pub(super) struct ProjectPreview {
    path: Option<String>,
    result: Option<Result<Preview, String>>,
    loading: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    pub(super) claims: LineClaimsState,
    pub(super) claims_task: Option<Task<()>>,
}

impl ProjectPreview {
    pub(super) fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub(super) fn clear_claims(&mut self) {
        self.claims.clear();
        self.claims_task = None;
    }

    pub(super) fn select(
        &mut self,
        root: &Path,
        path: Option<&str>,
        cx: &mut Context<ProjectView>,
    ) {
        if self.path.as_deref() == path {
            return;
        }
        // Dropping the previous task prevents its read from publishing after selection moves.
        *self = Self::default();
        let Some(path) = path else { return };
        self.path = Some(path.to_owned());
        let root = root.to_owned();
        let path = path.to_owned();
        self.loading = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { load_preview(&root, &path) })
                .await;
            this.update(cx, |view, cx| {
                view.preview.result = Some(result);
                view.preview.loading = None;
                cx.notify();
            })
            .ok();
        }));
    }

    fn rows(
        &self,
        range: Range<usize>,
        cell: CellMetrics,
        style: RowStyle,
        cx: &mut Context<ProjectView>,
    ) -> Vec<AnyElement> {
        let RowStyle {
            pad,
            raised,
            hover,
            colors,
        } = style;
        let Some(Ok(Preview::Text {
            rows,
            tokens,
            line_numbers,
            max_cols,
            ..
        })) = &self.result
        else {
            return Vec::new();
        };
        let selected_line = self.claims.target().map(|(_, line)| line);
        let width = *max_cols as f32 * cell.width + 2. * pad;
        range
            .filter_map(|ix| rows.get(ix).map(|line| (ix, line)))
            .map(|(ix, line)| {
                let line_number = line_numbers.get(ix).copied().unwrap_or(ix + 1);
                let active = selected_line == Some(line_number);
                let row = row_spans(line, tokens.get(ix).map_or(&[], Vec::as_slice));
                let highlights = row
                    .spans
                    .iter()
                    .filter(|span| span.class != TokenClass::Plain)
                    .map(|span| {
                        (
                            span.range.clone(),
                            HighlightStyle {
                                color: Some(colors[span.class as usize]),
                                ..Default::default()
                            },
                        )
                    })
                    .collect::<Vec<_>>();
                div()
                    .id(("project-preview-line", ix))
                    .flex()
                    .items_center()
                    .h(px(cell.height))
                    .w(px(width))
                    .px(px(pad))
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .when(active, |el| el.bg(raised))
                    .hover(move |style| style.bg(hover))
                    .child(StyledText::new(row.text).with_highlights(highlights))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.select_preview_line(line_number, window, cx);
                    }))
                    .into_any_element()
            })
            .collect()
    }

    pub(super) fn render(
        &self,
        theme: &Theme,
        font: &gpui::Font,
        cell: CellMetrics,
        actions: Option<Div>,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let pad = s.pad;
        let style = RowStyle {
            pad,
            raised: hsla(c.raised),
            hover: hsla(c.hover),
            // In the order of `TokenClass`.
            colors: [
                TokenClass::Plain,
                TokenClass::Keyword,
                TokenClass::Type,
                TokenClass::String,
                TokenClass::Number,
                TokenClass::Attribute,
                TokenClass::Comment,
                TokenClass::Punctuation,
            ]
            .map(|class| hsla(class_color(class, theme))),
        };
        let message = |text: SharedString| {
            div()
                .flex_none()
                .px(px(pad))
                .py(px(s.pad_small))
                .text_color(hsla(c.muted))
                .child(text)
        };
        let pane = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .border_l_1()
            .border_color(hsla(c.line));
        let Some(path) = &self.path else {
            return pane.child(message(words::select_file().into()));
        };
        let pane = pane.child(
            div()
                .flex_none()
                .h(px(s.bar_height))
                .px(px(pad))
                .flex()
                .items_center()
                .justify_between()
                .gap(px(s.pad_small))
                .border_b_1()
                .border_color(hsla(c.line_soft))
                .text_size(px(s.text_small))
                .child(div().min_w_0().truncate().child(path.clone()))
                .children(actions),
        );
        match &self.result {
            None => pane.child(message(words::reading().into())),
            Some(Err(error)) => pane.child(message(error.clone().into())),
            Some(Ok(Preview::Binary)) => pane.child(message(words::binary_file().into())),
            Some(Ok(Preview::Text { rows, .. })) if rows.is_empty() => {
                pane.child(message(words::empty_file().into()))
            }
            Some(Ok(Preview::Text {
                rows, truncated, ..
            })) => pane
                .when(*truncated, |el| {
                    el.child(message(words::too_large().into()))
                })
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .font(font.clone())
                        .text_size(px(cell.font_size))
                        .line_height(px(cell.height))
                        .text_color(hsla(c.text))
                        .child(
                            uniform_list(
                                "project-preview-lines",
                                rows.len(),
                                cx.processor(move |view, range, _, cx| {
                                    view.preview.rows(range, cell, style, cx)
                                }),
                            )
                            .with_horizontal_sizing_behavior(
                                ListHorizontalSizingBehavior::Unconstrained,
                            )
                            .track_scroll(&self.scroll)
                            .flex_1()
                            .min_h_0(),
                        ),
                )
                .children(render_claims_panel(
                    &self.claims,
                    theme,
                    font,
                    "project-preview-claims",
                    |view, window, cx| {
                        view.focus(window, cx);
                        view.clear_preview_claims(cx);
                    },
                    cx,
                )),
        }
    }
}
