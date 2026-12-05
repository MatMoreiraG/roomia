//! Account quotas in the sidebar.

use std::time::Instant;

use gpui::{Context, Div, FontWeight, IntoElement, canvas, div, fill, point, prelude::*, px, size};

use super::{
    RoomiaApp,
    widgets::{card, hsla, pill, tip},
};
use crate::{
    state::{
        quota_refresh,
        room::{QuotaLevel, QuotaRow, QuotaStatus, QuotaWindow, clock},
    },
    theme::{Color, Theme},
};

const REFRESH_TOOLTIP: &str = "Reads Claude quota again. Makes a tiny paid call on each Claude account whose reading is 30 minutes old or more.";

impl RoomiaApp {
    pub(super) fn quota_card(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let quotas = self.shell.quotas();
        let body = div()
            .id("quota-body")
            .size_full()
            .overflow_y_scroll()
            .text_size(px(s.quota_text))
            .line_height(px(s.quota_line_height))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s.quota_account_gap))
                    .when(quotas.is_empty(), |el| {
                        el.child(
                            div()
                                .py(px(s.tiny))
                                .text_color(hsla(theme.colors.faint))
                                .child("No quota yet."),
                        )
                    })
                    .children(
                        quotas
                            .iter()
                            .enumerate()
                            .map(|(i, row)| self.quota_row(i, row)),
                    ),
            );
        card(theme, theme.colors.neutral, self.quota_head(cx), body)
    }

    fn quota_head(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let running = self.quota_refresh.is_running();
        let enabled = !running && self.shell.selected().is_some();
        let refresh = pill(
            theme,
            if running { "Refreshing…" } else { "Refresh" },
            if enabled { c.text } else { c.muted },
            c.line_soft,
        )
        .id("refresh-quota")
        .tooltip(tip(
            REFRESH_TOOLTIP.into(),
            theme.clone(),
            self.fonts.ui.clone(),
        ))
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(cx.listener(|this, _, _, cx| this.refresh_quota(cx)))
        });
        div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(s.small))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Quota"),
            )
            .child(div().flex_1().min_w_0().when_some(
                self.quota_refresh.error(Instant::now()),
                |el, error| {
                    el.child(
                        div()
                            .id("quota-refresh-error")
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(s.quota_text))
                            .text_color(hsla(c.warn.alpha(theme.opacity.stopped)))
                            .tooltip(tip(
                                error.to_owned().into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                            ))
                            .child(error.lines().next().unwrap_or(error).to_owned()),
                    )
                },
            ))
            .when_some(self.shell.quota_age_seconds(), |el, age| {
                el.child(
                    div()
                        .id("quota-age")
                        .flex_none()
                        .whitespace_nowrap()
                        .text_size(px(s.quota_text))
                        .text_color(hsla(c.faint))
                        .tooltip(tip(
                            "Time since the newest quota reading.".into(),
                            theme.clone(),
                            self.fonts.ui.clone(),
                        ))
                        .child(format!("updated {}", clock(age))),
                )
            })
            .child(refresh)
    }

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.quota_refresh.start(self.shell.selected()) else {
            return;
        };
        let binary = self.roomia.clone();
        self.quota_refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { quota_refresh::run(binary, &room) })
                .await;
            let failed = result.is_err();
            let alive = this.update(cx, |app, cx| {
                app.quota_refresh.finish(result, Instant::now());
                app.read_selected_room(cx);
                cx.notify();
            });
            if failed && alive.is_ok() {
                cx.background_executor()
                    .timer(quota_refresh::ERROR_VISIBLE_FOR)
                    .await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        }));
        cx.notify();
    }

    fn quota_row(&self, index: usize, row: &QuotaRow) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (body, credits) = match &row.status {
            QuotaStatus::Error(error) => (
                div()
                    .id("quota-error")
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(c.warn))
                    .tooltip(tip(
                        error.clone().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(error.clone())
                    .into_any_element(),
                None,
            ),
            QuotaStatus::Windows(windows) => (
                div()
                    .flex()
                    .flex_col()
                    .children(
                        windows
                            .iter()
                            .enumerate()
                            .map(|(i, window)| self.quota_window(i, window)),
                    )
                    .into_any_element(),
                windows.iter().find_map(|window| window.credits.as_ref()),
            ),
        };
        div()
            .id(("quota-account", index))
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(s.quota_name_gap))
            .child(
                div()
                    .flex()
                    .gap(px(s.tiny))
                    .whitespace_nowrap()
                    .child(
                        div()
                            .id("quota-name")
                            .flex_1()
                            .min_w(px(s.quota_account_width))
                            .overflow_hidden()
                            .text_ellipsis()
                            .tooltip(tip(
                                row.account.clone().into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                            ))
                            .child(row.account.clone()),
                    )
                    .when_some(credits, |el, credits| {
                        el.child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(hsla(c.muted))
                                .child(credits.clone()),
                        )
                    }),
            )
            .child(div().pl(px(s.quota_window_indent)).child(body))
    }

    fn quota_window(&self, index: usize, reading: &QuotaWindow) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let color = match reading.level {
            QuotaLevel::Good => c.good,
            QuotaLevel::NearAsk => c.warn,
            QuotaLevel::AtCap => c.bad,
        };
        let age = reading.age.as_ref().map(|age| format!("Read {age}"));
        let tooltip = [
            Some(reading.name.as_str()),
            Some(reading.label.as_str()),
            reading.reset.as_deref(),
            reading.credits.as_deref(),
            age.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        div()
            .id(("quota-window", index))
            .flex()
            .items_center()
            .min_h(px(s.quota_line_height + s.tiny))
            .gap(px(s.small))
            .whitespace_nowrap()
            .tooltip(tip(tooltip.into(), theme.clone(), self.fonts.ui.clone()))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(reading.name.clone()),
            )
            .child(quota_bar(theme, reading, color))
            .child(
                div()
                    .flex_none()
                    .text_color(hsla(if reading.level == QuotaLevel::AtCap {
                        c.bad
                    } else {
                        c.text
                    }))
                    .child(reading.label.clone()),
            )
            .when_some(reading.reset.as_deref(), |el, reset| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(hsla(c.muted))
                        .child(reset.strip_prefix("resets ").unwrap_or(reset).to_owned()),
                )
            })
            .when(reading.stale, |el| {
                el.child(div().flex_none().text_color(hsla(c.warn)).child("stale"))
            })
    }
}

fn quota_bar(theme: &Theme, reading: &QuotaWindow, used_color: Color) -> impl IntoElement {
    let c = &theme.colors;
    let s = &theme.sizes;
    let bar_height = px(s.quota_bar_height);
    let mark_width = px(s.quota_mark_width);
    let used = reading
        .used_percent
        .map(|percent| (percent / 100.0).clamp(0.0, 1.0));
    let track_color = hsla(c.line_soft);
    let used_color = hsla(used_color);
    let marks = [(reading.ask, hsla(c.warn)), (reading.cap, hsla(c.bad))];
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let width = bounds.size.width;
            let height = bounds.size.height;
            let origin = bounds.origin + point(px(0.0), (height - bar_height) / 2.0);
            window.paint_quad(fill(
                gpui::Bounds {
                    origin,
                    size: size(width, bar_height),
                },
                track_color,
            ));
            if let Some(used) = used {
                window.paint_quad(fill(
                    gpui::Bounds {
                        origin,
                        size: size(width * used, bar_height),
                    },
                    used_color,
                ));
            }
            let mark_width = mark_width.min(width);
            for (percent, color) in marks {
                if let Some(percent) = percent {
                    let x = (width * (f32::from(percent) / 100.0) - mark_width / 2.0)
                        .clamp(px(0.0), width - mark_width);
                    window.paint_quad(fill(
                        gpui::Bounds {
                            origin: bounds.origin + point(x, px(0.0)),
                            size: size(mark_width, height),
                        },
                        color,
                    ));
                }
            }
        },
    )
    .h(px(s.quota_mark_height))
    .min_w(px(s.quota_bar_min_width))
    .flex_1()
}
