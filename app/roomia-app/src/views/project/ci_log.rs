//! On-demand failing job log viewer for the Project tab's CI sub-tab: bounded off-thread fetch,
//! safe plain-text rendering (ANSI/control/bidi stripped in `ProjectCiState`), case-insensitive
//! search with match navigation, and stale-result dropping.

use std::ops::Range;

use gpui::{Font, KeyDownEvent, Window};

use super::{ci::ProjectCi, *};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        project_ci::{CiLog, LogStatus, MAX_LOG_BYTES},
        project_remote::RemoteRequest,
        project_repo::ProjectRepoState,
    },
    theme::Theme,
    views::widgets::pill,
};

/// Text size of the failing log.
const LOG_TEXT_SIZE: f32 = 12.0;
/// Row height of the failing log: 12px text at a 1.7 line height.
const LOG_ROW_HEIGHT: f32 = 21.0;

/// The tallest the log card needs to be: its lines, plus its heading and search rows of
/// `bar_height` each, and the padding around them. A longer log is cut by the pane and scrolls.
fn log_card_max_height(lines: usize, bar_height: f32) -> f32 {
    (lines as f32 * LOG_ROW_HEIGHT + bar_height * 2.0 + 32.0).max(180.0)
}

mod labels {
    use roomia_i18n::t;

    pub fn close() -> &'static str {
        t("ci.close", "Close")
    }
    pub fn retry() -> &'static str {
        t("ci.retry", "Retry")
    }
    pub fn heading(job: &str) -> String {
        t("ci.log_heading", "{job} log").replace("{job}", job)
    }
    pub fn load() -> &'static str {
        t("ci.log_load", "Load failing log")
    }
    pub fn loading() -> &'static str {
        t("ci.log_loading", "Loading failing log…")
    }
    pub fn empty() -> &'static str {
        t("ci.log_empty", "The failing log is empty.")
    }
    pub fn truncated() -> &'static str {
        t("ci.log_truncated", "Log clipped")
    }
    pub fn search_placeholder() -> &'static str {
        t("ci.log_search_placeholder", "Search log…")
    }
    pub fn search_clear() -> &'static str {
        t("ci.log_search_clear", "Clear")
    }
    pub fn match_count(current: usize, total: usize) -> String {
        t("ci.log_match_count", "{current}/{total}")
            .replace("{current}", &current.to_string())
            .replace("{total}", &total.to_string())
    }
    pub fn no_matches() -> &'static str {
        t("ci.log_no_matches", "No matches")
    }
    pub fn prev_match() -> &'static str {
        t("ci.log_prev_match", "Prev")
    }
    pub fn next_match() -> &'static str {
        t("ci.log_next_match", "Next")
    }
}

impl ProjectCi {
    /// Fetches the failing log for `job_id` off-thread, bounded to `MAX_LOG_BYTES`.
    /// Stale replies from superseded workspaces, repositories, runs or jobs are dropped.
    pub(super) fn load_failed_log(
        &mut self,
        repo: &ProjectRepoState,
        job_id: u64,
        cx: &mut Context<ProjectView>,
    ) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let Some((run_id, generation)) = self.state.begin_log_load(job_id) else {
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state
                    .apply_log(generation, run_id, job_id, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.log_scroll = UniformListScrollHandle::new();
        self.log_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move {
                    request.run(|gh| gh.failed_job_log(job_id, MAX_LOG_BYTES))
                })
                .await;
            this.update(cx, |view, cx| {
                let Some(current_repo) = view.ci.repository.as_deref() else {
                    return;
                };
                if let Some(result) = remote_result.into_current(&view.repo, current_repo)
                    && view.ci.state.apply_log(generation, run_id, job_id, result)
                {
                    view.ci.log_task = None;
                    if let Some(line) = view.ci.state.current_log_match_line() {
                        view.ci
                            .log_scroll
                            .scroll_to_item(line, ScrollStrategy::Center);
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    pub(super) fn close_log(&mut self, cx: &mut Context<ProjectView>) {
        self.log_task = None;
        self.state.clear_log();
        self.log_search_input = LineInput::default();
        self.state.set_log_query(String::new());
        cx.notify();
    }

    pub(super) fn clear_log_search(&mut self, cx: &mut Context<ProjectView>) {
        self.log_search_input = LineInput::default();
        self.state.set_log_query(String::new());
        cx.notify();
    }

    pub(super) fn next_log_match(&mut self, cx: &mut Context<ProjectView>) {
        if let Some(line) = self.state.next_log_match() {
            self.log_scroll.scroll_to_item(line, ScrollStrategy::Center);
            cx.notify();
        }
    }

    pub(super) fn prev_log_match(&mut self, cx: &mut Context<ProjectView>) {
        if let Some(line) = self.state.prev_log_match() {
            self.log_scroll.scroll_to_item(line, ScrollStrategy::Center);
            cx.notify();
        }
    }

    pub(super) fn on_log_search_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<ProjectView>,
    ) {
        let stroke = &event.keystroke;
        let mods = stroke.modifiers;
        if mods.control || mods.platform || mods.alt {
            return;
        }
        let typed = line_input::typed(stroke.key_char.as_deref(), mods.control, mods.platform);
        match self.log_search_input.key(&stroke.key, typed) {
            Outcome::Submit => {
                let target = if mods.shift {
                    self.state.prev_log_match()
                } else {
                    self.state.next_log_match()
                };
                if let Some(line) = target {
                    self.log_scroll.scroll_to_item(line, ScrollStrategy::Center);
                }
            }
            Outcome::Cancel => {
                if !self.state.log_query().is_empty() {
                    self.log_search_input = LineInput::default();
                    self.state.set_log_query(String::new());
                } else {
                    cx.stop_propagation();
                    // Return focus to the Project pane on a second Escape.
                    return;
                }
            }
            Outcome::Edited => {
                self.state.set_log_query(self.log_search_input.text());
                if let Some(line) = self.state.current_log_match_line() {
                    self.log_scroll.scroll_to_item(line, ScrollStrategy::Center);
                }
            }
        }
        let _ = window;
        cx.notify();
        cx.stop_propagation();
    }

    /// Renders the failing log box when a failed job exists or a log is loading/open.
    pub(super) fn render_log_section(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        window: &Window,
        cx: &mut Context<ProjectView>,
    ) -> Option<Div> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let first_failed = self.state.first_failed_job();

        match self.state.log_status() {
            LogStatus::Idle => {
                let failed = first_failed?;
                let job_id = failed.id;
                let job_name = failed.name.clone();
                Some(
                    div()
                        .flex_none()
                        .mx(px(s.page_pad))
                        .px(px(s.gap))
                        .py(px(s.pad))
                        .rounded(px(theme.radii.card))
                        .border_1()
                        .border_color(hsla(c.line))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(s.pad_small))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(s.text_small))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hsla(c.text))
                                .child(labels::heading(&job_name)),
                        )
                        .child(
                            button(theme, "ci-load-failing-log", labels::load(), false).on_click(
                                cx.listener(move |view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.ci.load_failed_log(&view.repo, job_id, cx);
                                }),
                            ),
                        ),
                )
            }
            LogStatus::Loading => {
                let job_name = self
                    .state
                    .log_job_id()
                    .and_then(|id| self.state.jobs().iter().find(|job| job.id == id))
                    .map(|job| job.name.as_str())
                    .unwrap_or("CI");
                Some(
                    div()
                        .flex_none()
                        .mx(px(s.page_pad))
                        .px(px(s.gap))
                        .py(px(s.pad))
                        .rounded(px(theme.radii.card))
                        .border_1()
                        .border_color(hsla(c.line))
                        .flex()
                        .flex_col()
                        .gap(px(s.tiny))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(s.pad_small))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(s.text))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(hsla(c.text))
                                        .child(labels::heading(job_name)),
                                )
                                .child(
                                    button(theme, "ci-close-log-loading", labels::close(), false)
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.focus(window, cx);
                                            view.ci.close_log(cx);
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(labels::loading()),
                        ),
                )
            }
            LogStatus::Failed(error) => {
                let retry_job_id = self.state.log_job_id();
                Some(
                    div()
                        .flex_none()
                        .mx(px(s.page_pad))
                        .px(px(s.gap))
                        .py(px(s.pad))
                        .rounded(px(theme.radii.card))
                        .border_1()
                        .border_color(hsla(c.line))
                        .flex()
                        .flex_col()
                        .gap(px(s.tiny))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(s.pad_small))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.warn))
                                        .child(error.clone()),
                                )
                                .child(
                                    div()
                                        .flex_none()
                                        .flex()
                                        .items_center()
                                        .gap(px(s.icon_gap))
                                        .when_some(retry_job_id, |el, job_id| {
                                            el.child(
                                                button(
                                                    theme,
                                                    "ci-retry-log",
                                                    labels::retry(),
                                                    false,
                                                )
                                                .on_click(cx.listener(
                                                    move |view, _, window, cx| {
                                                        view.focus(window, cx);
                                                        view.ci.load_failed_log(
                                                            &view.repo, job_id, cx,
                                                        );
                                                    },
                                                )),
                                            )
                                        })
                                        .child(
                                            button(
                                                theme,
                                                "ci-close-log-err",
                                                labels::close(),
                                                false,
                                            )
                                            .on_click(
                                                cx.listener(|view, _, window, cx| {
                                                    view.focus(window, cx);
                                                    view.ci.close_log(cx);
                                                }),
                                            ),
                                        ),
                                ),
                        ),
                )
            }
            LogStatus::Ready(log) => Some(self.render_ready_log(theme, font, log, window, cx)),
        }
    }

    fn render_ready_log(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        log: &CiLog,
        window: &Window,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let focused = self.log_search_focus.is_focused(window);
        let (before, after) = self.log_search_input.split();
        let query_empty = self.state.log_query().trim().is_empty();
        let total_matches = self.state.log_matches().len();
        let match_badge = if query_empty {
            None
        } else if total_matches == 0 {
            Some((labels::no_matches().to_owned(), c.warn))
        } else {
            Some((
                labels::match_count(self.state.log_match_cursor() + 1, total_matches),
                c.muted,
            ))
        };

        let header = div()
            .flex_none()
            .px(px(s.gap))
            .pt(px(s.pad))
            .pb(px(s.tiny))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_size(px(s.text))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(labels::heading(&log.job_name)),
                    )
                    .when(log.truncated, |el| {
                        el.child(pill(theme, labels::truncated(), c.warn, c.raised))
                    }),
            )
            .child(
                button(theme, "ci-close-log", labels::close(), false).on_click(cx.listener(
                    |view, _, window, cx| {
                        view.focus(window, cx);
                        view.ci.close_log(cx);
                    },
                )),
            );

        let search_box = div()
            .id("ci-log-search")
            .track_focus(&self.log_search_focus)
            .on_key_down(cx.listener(|view, event, window, cx| {
                view.ci.on_log_search_key(event, window, cx);
            }))
            .on_click(cx.listener(|view, _, window, cx| {
                view.ci.log_search_focus.focus(window, cx);
                cx.notify();
            }))
            .flex_1()
            .min_w_0()
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .bg(hsla(c.base))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(s.text_small))
            .cursor_text()
            .map(|el| {
                if before.is_empty() && after.is_empty() && !focused {
                    el.text_color(hsla(c.faint))
                        .child(labels::search_placeholder())
                } else {
                    el.text_color(hsla(c.text))
                        .child(before)
                        .when(focused, |el| {
                            el.child(
                                div()
                                    .flex_none()
                                    .w(px(1.5))
                                    .h(px(s.text_small + 2.0))
                                    .bg(hsla(c.accent)),
                            )
                        })
                        .child(after)
                }
            });

        let search_bar = div()
            .flex_none()
            .px(px(s.gap))
            .py(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .child(search_box)
            .when_some(match_badge, |el, (label, color)| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(label),
                )
            })
            .when(total_matches > 0, |el| {
                el.child(
                    button(theme, "ci-log-prev", labels::prev_match(), false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.ci.prev_log_match(cx);
                        }),
                    ),
                )
                .child(
                    button(theme, "ci-log-next", labels::next_match(), false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.ci.next_log_match(cx);
                        }),
                    ),
                )
            })
            .when(!query_empty, |el| {
                el.child(
                    button(theme, "ci-log-clear", labels::search_clear(), false).on_click(
                        cx.listener(|view, _, _, cx| {
                            view.ci.clear_log_search(cx);
                        }),
                    ),
                )
            });

        let body = if log.lines.is_empty() {
            div()
                .flex_1()
                .min_h(px(80.0))
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_small))
                .text_color(hsla(c.faint))
                .child(labels::empty())
                .into_any_element()
        } else {
            let theme_for_rows = theme.clone();
            let font_for_rows = font.clone();
            uniform_list(
                "project-ci-log-lines",
                log.lines.len(),
                cx.processor(move |view, range, _, _| {
                    view.ci.log_rows(&theme_for_rows, &font_for_rows, range)
                }),
            )
            .track_scroll(&self.log_scroll)
            .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .py(px(s.tiny))
            .into_any_element()
        };

        div()
            .flex_1()
            .min_h(px(180.0))
            .max_h(px(log_card_max_height(
                log.lines.len(),
                s.button + s.small + s.tiny * 2.0,
            )))
            .mx(px(s.page_pad))
            .rounded(px(theme.radii.card))
            .border_1()
            .border_color(hsla(c.line))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(header)
            .child(search_bar)
            .child(body)
    }

    fn log_rows(&self, theme: &Arc<Theme>, font: &Font, range: Range<usize>) -> Vec<AnyElement> {
        let LogStatus::Ready(log) = self.state.log_status() else {
            return Vec::new();
        };
        let s = &theme.sizes;
        let c = &theme.colors;
        let matches = self.state.log_matches();
        let current_match = self.state.current_log_match_line();

        range
            .filter_map(|ix| log.lines.get(ix).map(|line| (ix, line)))
            .map(|(ix, line)| {
                let is_current = current_match == Some(ix);
                let is_match = matches.binary_search(&ix).is_ok();
                div()
                    .id(("project-ci-log-line", ix))
                    .flex()
                    .items_center()
                    .h(px(LOG_ROW_HEIGHT))
                    .px(px(s.gap))
                    .gap(px(s.pad_small))
                    .font(font.clone())
                    .text_size(px(LOG_TEXT_SIZE))
                    .whitespace_nowrap()
                    .when(is_current, |el| el.bg(hsla(c.accent.alpha(0.22))))
                    .when(!is_current && is_match, |el| el.bg(hsla(c.raised)))
                    .child(
                        div()
                            .flex_none()
                            .w(px(44.0))
                            .text_color(hsla(c.faint))
                            .child(format!("{:>5}", ix + 1)),
                    )
                    .child(div().text_color(hsla(c.text)).child(line.clone()))
                    .into_any_element()
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_log_keeps_a_compact_card() {
        assert_eq!(log_card_max_height(0, 40.0), 180.0);
        assert_eq!(log_card_max_height(10, 40.0), 322.0);
    }
}
