//! Account quotas in the sidebar.

use std::time::Instant;

use gpui::{Context, Div, FontWeight, IntoElement, canvas, div, fill, point, prelude::*, px, size};

use super::{
    RoomiaApp,
    widgets::{card, hsla, pill, tip},
};
use crate::{
    state::{
        plan_label, quota_refresh,
        room::{
            QuotaBlock, QuotaLevel, QuotaProgram, QuotaStatus, QuotaWindow, capitalize, clock,
            group_quotas,
        },
        settings::secs,
    },
    theme::{Color, Theme},
};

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
                                .child(text::empty()),
                        )
                    })
                    .children(
                        group_quotas(quotas)
                            .iter()
                            .enumerate()
                            .map(|(i, program)| self.quota_program(i, program)),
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
            if running {
                text::refreshing()
            } else {
                text::refresh()
            },
            if enabled { c.text } else { c.muted },
            c.line_soft,
        )
        .id("refresh-quota")
        .tooltip(tip(
            text::refresh_tooltip().into(),
            theme.clone(),
            self.fonts.ui.clone(),
        ))
        .when(enabled, |el| {
            el.cursor_pointer()
                .hover(|style| style.bg(hsla(c.hover)))
                .on_click(cx.listener(|this, _, _, cx| this.refresh_quota(cx)))
        });
        let test = pill(theme, text::test_model(), c.text, c.line_soft)
            .id("open-model-test")
            .tooltip(tip(
                text::test_model_tooltip().into(),
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .on_click(cx.listener(|this, _, _, cx| this.open_scores(cx)));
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
                    .child(text::title()),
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
                            text::age_tooltip().into(),
                            theme.clone(),
                            self.fonts.ui.clone(),
                        ))
                        .child(text::updated(&clock(age))),
                )
            })
            .child(test)
            .child(refresh)
    }

    fn refresh_quota(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.quota_refresh.start(self.shell.selected()) else {
            return;
        };
        let binary = self.roomia.clone();
        let timeout = secs(self.settings.quota.refresh_timeout_s);
        let visible_for = secs(self.settings.quota.error_visible_s);
        self.quota_refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { quota_refresh::run(binary, &room, timeout) })
                .await;
            let failed = result.is_err();
            let alive = this.update(cx, |app, cx| {
                app.quota_refresh
                    .finish(result, Instant::now(), visible_for);
                app.read_selected_room(cx);
                cx.notify();
            });
            if failed && alive.is_ok() {
                cx.background_executor().timer(visible_for).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        }));
        cx.notify();
    }

    fn quota_program(&self, index: usize, program: &QuotaProgram) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let blocks = program
            .blocks
            .iter()
            .enumerate()
            .map(|(i, block)| self.quota_block(i, block));
        if !program.boxed {
            return div()
                .id(("quota-program", index))
                .flex()
                .flex_col()
                .flex_none()
                .children(blocks);
        }
        div()
            .id(("quota-program", index))
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(s.quota_name_gap))
            .child(
                div()
                    .id("quota-program-name")
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .font_weight(FontWeight::SEMIBOLD)
                    .tooltip(tip(
                        capitalize(&program.name).into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(capitalize(&program.name)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s.quota_account_gap))
                    .pl(px(s.quota_window_indent))
                    .children(blocks),
            )
    }

    fn quota_block(&self, index: usize, block: &QuotaBlock) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (body, credits) = match &block.status {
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
            QuotaStatus::Availability(status) => (
                div()
                    .id("quota-availability")
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(if status.available { c.good } else { c.warn }))
                    .tooltip(tip(
                        status.text.clone().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(status.text.clone())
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
                            .flex()
                            .min_w(px(s.quota_account_width))
                            .overflow_hidden()
                            .text_ellipsis()
                            .tooltip(tip(
                                capitalize(&block.title).into(),
                                theme.clone(),
                                self.fonts.ui.clone(),
                            ))
                            .child(capitalize(&block.title))
                            .when_some(plan_label::plan_label(&block.title, None), |el, plan| {
                                el.child(
                                    div()
                                        .ml(px(s.tiny))
                                        .flex_none()
                                        .text_color(hsla(c.faint))
                                        .child(format!("· {plan}")),
                                )
                            }),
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
            QuotaLevel::Yellow => c.quota_yellow,
            QuotaLevel::Orange => c.quota_orange,
            QuotaLevel::AtCap => c.quota_red,
        };
        let age = reading.age.as_ref().map(|age| text::read_age(age));
        let levels = match (reading.ask, reading.cap) {
            (Some(ask), Some(cap)) => Some(text::asks_and_cap(ask, cap)),
            (None, Some(cap)) => Some(text::cap(cap)),
            _ => None,
        };
        let tooltip = [
            Some(reading.name.as_str()),
            Some(reading.label.as_str()),
            levels.as_deref(),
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
                    .child(capitalize(&reading.name)),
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
    let cap = reading.cap;
    let cap_color = hsla(c.bad);
    // The ask level: from there a leader's call waits for approval in this app.
    let ask = reading.ask;
    let ask_color = hsla(c.quota_orange);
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
            for (level, color) in [(ask, ask_color), (cap, cap_color)] {
                let Some(level) = level else {
                    continue;
                };
                let x = (width * (f32::from(level) / 100.0) - mark_width / 2.0)
                    .clamp(px(0.0), width - mark_width);
                window.paint_quad(fill(
                    gpui::Bounds {
                        origin: bounds.origin + point(x, px(0.0)),
                        size: size(mark_width, height),
                    },
                    color,
                ));
            }
        },
    )
    .h(px(s.quota_mark_height))
    .min_w(px(s.quota_bar_min_width))
    .flex_1()
}

mod text {
    use roomia_i18n::t;

    pub fn refresh_tooltip() -> &'static str {
        t(
            "quota.refresh_tooltip",
            "Reads quota again now. Each Claude account costs one tiny paid call; Codex is free.",
        )
    }

    pub fn empty() -> &'static str {
        t("quota.empty", "No quota yet.")
    }

    pub fn refreshing() -> &'static str {
        t("quota.refreshing", "Refreshing…")
    }

    pub fn refresh() -> &'static str {
        t("quota.refresh", "Refresh")
    }

    pub fn test_model() -> &'static str {
        t("quota.test_model", "Test")
    }

    pub fn test_model_tooltip() -> &'static str {
        t(
            "quota.test_model_tooltip",
            "Test a model on this computer and see the results. Shows the cost before anything runs.",
        )
    }

    pub fn title() -> &'static str {
        t("quota.title", "Quota")
    }

    pub fn age_tooltip() -> &'static str {
        t("quota.age_tooltip", "Time since the newest quota reading.")
    }

    pub fn updated(age: &str) -> String {
        t("quota.updated", "updated {age}").replace("{age}", age)
    }

    pub fn read_age(age: &str) -> String {
        t("quota.read_age", "Read {age}").replace("{age}", age)
    }

    pub fn asks_and_cap(ask: u8, cap: u8) -> String {
        t("quota.asks_and_cap", "asks at {ask}%, cap {cap}%")
            .replace("{ask}", &ask.to_string())
            .replace("{cap}", &cap.to_string())
    }

    pub fn cap(cap: u8) -> String {
        t("quota.cap", "cap {cap}%").replace("{cap}", &cap.to_string())
    }
}
