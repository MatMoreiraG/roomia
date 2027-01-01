//! Account quotas in the sidebar.

use std::{path::PathBuf, time::Instant};

use gpui::{
    Context, Div, FontWeight, IntoElement, canvas, div, fill, point, prelude::*, px, relative, size,
};

use super::{
    RoomiaApp,
    sidebar::{Glyph, glyph},
    widgets::{agent_icon, disabled, hsla, pressable, tip},
};
use crate::{
    state::{
        icon_style, plan_label, quota_refresh,
        room::{
            QuotaBlock, QuotaLevel, QuotaProgram, QuotaStatus, QuotaWindow, capitalize, clock,
            group_quotas,
        },
        settings::secs,
    },
    theme::{Color, Theme},
};

/// The space at each side of a provider flag.
const FLAG_PX: f32 = 6.0;

/// Vertical spacing and layout for the quota list, following the mockup's height breakpoints.
#[derive(Clone, Copy, Debug, PartialEq)]
struct QuotaDensity {
    row_py: f32,
    row_line_height: f32,
    usage_mt: f32,
    usage_font: f32,
    usage_line_height: f32,
    two_column: bool,
    opencode_py: f32,
    flags_gap: f32,
    flags_mt: f32,
    flag_py: f32,
}

impl QuotaDensity {
    fn for_height(viewport_height: f32) -> Self {
        if viewport_height <= 719.0 {
            Self {
                row_py: 1.0,
                row_line_height: 1.25,
                usage_mt: 1.0,
                usage_font: 11.0,
                usage_line_height: 1.18,
                two_column: true,
                opencode_py: 1.0,
                flags_gap: 3.0,
                flags_mt: 3.0,
                flag_py: 2.0,
            }
        } else if viewport_height <= 800.0 {
            Self {
                row_py: 1.0,
                row_line_height: 1.25,
                usage_mt: 1.0,
                usage_font: 11.5,
                usage_line_height: 1.18,
                two_column: false,
                opencode_py: 3.0,
                flags_gap: 3.0,
                flags_mt: 3.0,
                flag_py: 3.0,
            }
        } else if viewport_height <= 1039.0 {
            Self {
                row_py: 3.0,
                row_line_height: 1.25,
                usage_mt: 2.0,
                usage_font: 11.5,
                usage_line_height: 1.26,
                two_column: false,
                opencode_py: 5.0,
                flags_gap: 4.0,
                flags_mt: 5.0,
                flag_py: 3.0,
            }
        } else {
            Self {
                row_py: 7.0,
                row_line_height: 1.4,
                usage_mt: 4.0,
                usage_font: 11.5,
                usage_line_height: 1.4,
                two_column: false,
                opencode_py: 5.0,
                flags_gap: 4.0,
                flags_mt: 5.0,
                flag_py: 3.0,
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Detail {
    room: Option<PathBuf>,
    account_id: String,
    pool: Option<String>,
}

impl Detail {
    fn new(room: Option<PathBuf>, block: &QuotaBlock) -> Self {
        Self {
            room,
            account_id: block.account_id.clone(),
            pool: block.pool.clone(),
        }
    }
}

/// The Quota head's clock tooltip: how old the newest reading is.
fn freshness_tip(age: i64) -> String {
    format!("{} · {}", text::updated(&clock(age)), text::age_tooltip())
}

fn window_detail(window: &QuotaWindow) -> String {
    let mut lines = vec![if window.used_percent.is_some() {
        text::used(&window.label)
    } else {
        text::unavailable().to_owned()
    }];
    if let Some(credits) = &window.credits {
        lines.push(credits.clone());
    }
    if let Some(reset) = window.resets_at {
        let local = reset.with_timezone(&chrono::Local);
        lines.push(text::reset(
            &local.format("%Y-%m-%d %H:%M:%S %:z").to_string(),
        ));
    } else {
        lines.push(text::reset_unknown().to_owned());
    }
    if let Some(age) = &window.age {
        lines.push(text::read_age(age));
    }
    if window.stale {
        lines.push(text::stale().to_owned());
    }
    match (window.ask, window.cap) {
        (Some(ask), Some(cap)) => lines.push(text::asks_and_cap(ask, cap)),
        (None, Some(cap)) => lines.push(text::cap(cap)),
        _ => {}
    }
    lines.join(" · ")
}

impl RoomiaApp {
    /// The flat Quota section of the sidebar: its head and one row per account.
    pub(super) fn quota_section(&self, viewport_height: f32, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let density = QuotaDensity::for_height(viewport_height);
        let quotas = self.shell.quotas();
        let mut rows = Vec::new();
        for program in group_quotas(quotas) {
            if program.name == "opencode" {
                rows.push(self.opencode_row(&program, density, cx).into_any_element());
                continue;
            }
            for block in &program.blocks {
                rows.push(
                    self.quota_block(rows.len(), block, density, cx)
                        .into_any_element(),
                );
            }
        }
        let body = div()
            .id("quota-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            // The rows reach 5px into the section's padding.
            .px(px(9.))
            .text_size(px(13.))
            .line_height(relative(1.4))
            .when(quotas.is_empty(), |el| {
                el.child(
                    div()
                        .px(px(5.))
                        .text_color(hsla(c.faint))
                        .child(text::empty()),
                )
            })
            .children(rows.into_iter().enumerate().map(|(i, row)| {
                div()
                    .flex_none()
                    .when(i > 0, |el| el.border_t_1().border_color(hsla(c.line_soft)))
                    .child(row)
            }));
        div()
            .flex()
            .flex_col()
            .child(self.quota_head(cx))
            .child(body)
    }

    fn quota_head(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let running = self.quota_refresh.is_running();
        let enabled = !running && self.shell.selected().is_some();
        let tooltip = if running {
            text::refreshing().to_owned()
        } else {
            format!("{}. {}", text::refresh(), text::refresh_tooltip())
        };
        let refresh = div()
            .id("refresh-quota")
            .flex_none()
            .p(px(4.))
            .rounded(px(theme.radii.button))
            .tooltip(tip(tooltip.into(), theme.clone(), self.fonts.ui.clone()))
            .when(!enabled, |el| disabled(el, theme, false))
            .when(enabled, |el| {
                pressable(el, theme, theme.radii.button)
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_quota(cx)))
            })
            .child(glyph(Glyph::Refresh, 16., 1.7, c.muted));
        let test = div()
            .id("open-model-test")
            .flex_none()
            .p(px(4.))
            .rounded(px(theme.radii.button))
            .text_size(px(12.))
            .text_color(hsla(c.muted))
            .map(|el| pressable(el, theme, theme.radii.button))
            .tooltip(tip(
                text::test_model_tooltip().into(),
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(text::test_model())
            .on_click(cx.listener(|this, _, _, cx| this.open_scores(cx)));
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .min_h(px(39.))
            .px(px(14.))
            .text_size(px(13.))
            .child(glyph(Glyph::Gauge, 16., 1.7, c.muted))
            .child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(text::title()),
            )
            .child(
                div().flex_1().min_w_0().when_some(
                    self.quota_refresh
                        .error(self.shell.selected(), Instant::now()),
                    |el, error| {
                        el.child(
                            div()
                                .id("quota-refresh-error")
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.))
                                .text_color(hsla(c.warn.alpha(theme.opacity.stopped)))
                                .tooltip(tip(
                                    error.to_owned().into(),
                                    theme.clone(),
                                    self.fonts.ui.clone(),
                                ))
                                .child(error.lines().next().unwrap_or(error).to_owned()),
                        )
                    },
                ),
            )
            .when_some(self.shell.quota_age_seconds(), |el, age| {
                el.child(
                    div()
                        .id("quota-age")
                        .flex_none()
                        .p(px(4.))
                        .tooltip(tip(
                            freshness_tip(age).into(),
                            theme.clone(),
                            self.fonts.ui.clone(),
                        ))
                        .child(glyph(Glyph::Clock, 13., 1.7, c.faint)),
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

    /// A provider's mark, in the colour of its role.
    fn quota_mark(&self, account: &str, program: &str) -> impl IntoElement {
        let drawn = icon_style::icon(&self.theme, account, program);
        agent_icon(drawn, 16., role_color(&self.theme, program))
    }

    /// The UI font with figures of one width.
    fn tabular(&self) -> gpui::Font {
        let mut font = self.fonts.ui.clone();
        font.features =
            gpui::FontFeatures::new(vec![(gpui::FontFeatureTag::expect_valid(*b"tnum"), 1)]);
        font
    }

    fn toggle_quota_detail(&mut self, detail: Detail, cx: &mut Context<Self>) {
        self.quota_detail = (self.quota_detail.as_ref() != Some(&detail)).then_some(detail);
        cx.notify();
    }

    fn quota_details(&self, block: &QuotaBlock) -> Div {
        let c = &self.theme.colors;
        let mut details = div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .mt(px(5.))
            .pt(px(5.))
            .border_t_1()
            .border_color(hsla(c.line_soft))
            .whitespace_normal()
            .text_size(px(12.))
            .line_height(relative(1.4))
            .text_color(hsla(c.muted));
        match &block.status {
            QuotaStatus::Windows(windows) => {
                for window in windows {
                    details = details.child(
                        div()
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(window_name(window)),
                            )
                            .child(window_detail(window)),
                    );
                }
                if windows.is_empty() {
                    details = details.child(text::unavailable());
                }
            }
            QuotaStatus::Availability(status) => {
                details = details.child(status.text.clone());
            }
            QuotaStatus::Error(error) => {
                details = details
                    .child(text::unavailable())
                    .child(block.detail.as_ref().unwrap_or(error).clone());
            }
        }
        if let Some(detail) = &block.detail
            && !matches!(&block.status, QuotaStatus::Error(_))
        {
            details = details.child(detail.clone());
        }
        details
    }

    fn refresh_failure(&self, account_id: &str) -> Option<Div> {
        self.quota_refresh
            .detail(self.shell.selected(), account_id)
            .map(|reason| {
                div()
                    .text_size(px(12.))
                    .whitespace_normal()
                    .text_color(hsla(self.theme.colors.warn))
                    .child(text::refresh_failed(reason))
            })
    }

    fn quota_block(
        &self,
        index: usize,
        block: &QuotaBlock,
        density: QuotaDensity,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let provider = block.provider.as_str();
        let (body, credits, reset) =
            match &block.status {
                QuotaStatus::Error(error) => (
                    div()
                        .id("quota-error")
                        .text_color(hsla(c.warn))
                        .child(error.clone())
                        .into_any_element(),
                    None,
                    None,
                ),
                QuotaStatus::Availability(status) => (
                    div()
                        .id("quota-availability")
                        .text_color(hsla(if status.available { c.good } else { c.warn }))
                        .child(status.text.clone())
                        .into_any_element(),
                    None,
                    None,
                ),
                QuotaStatus::Windows(windows) => {
                    let body =
                        if density.two_column {
                            let mut pairs = Vec::new();
                            let mut items = windows
                                .iter()
                                .enumerate()
                                .map(|(i, window)| self.quota_window(i, provider, window, density));
                            while let Some(first) = items.next() {
                                let pair = div().flex().gap(px(9.)).child(first);
                                pairs.push(match items.next() {
                                    Some(second) => pair.child(second),
                                    None => pair.child(div().flex_1()),
                                });
                            }
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(1.))
                                .children(pairs)
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .flex_col()
                                .children(windows.iter().enumerate().map(|(i, window)| {
                                    self.quota_window(i, provider, window, density)
                                }))
                                .into_any_element()
                        };
                    (
                        body,
                        windows.iter().find_map(|window| window.credits.as_ref()),
                        windows.iter().find_map(|window| window.reset.as_deref()),
                    )
                }
            };
        let title = capitalize(&block.title);
        let identity = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(8.))
            .whitespace_normal()
            .child(
                div()
                    .id("quota-name")
                    .max_w_full()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .tooltip(tip(
                        title.clone().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(title),
            )
            .when_some(plan_label::plan_label(&block.account, None), |el, plan| {
                el.child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(hsla(c.faint))
                        .child(format!("· {plan}")),
                )
            })
            .when_some(credits, |el, credits| {
                el.child(
                    div()
                        .max_w_full()
                        .min_w_0()
                        .text_size(px(11.5))
                        .text_color(hsla(c.muted))
                        .child(credits.clone()),
                )
            });
        let header = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(self.quota_mark(&block.account, provider))
            .child(identity)
            .when_some(reset, |el, reset| {
                el.child(
                    div()
                        .flex_none()
                        .font(self.tabular())
                        .text_size(px(11.5))
                        .text_color(hsla(c.faint))
                        .child(reset.strip_prefix("resets ").unwrap_or(reset).to_owned()),
                )
            });
        let detail = Detail::new(self.shell.selected().map(PathBuf::from), block);
        let expanded = self.quota_detail.as_ref() == Some(&detail);
        pressable(div().id(("quota-account", index)), theme, theme.radii.row)
            .rounded(px(theme.radii.row))
            .on_click(
                cx.listener(move |this, _, _, cx| this.toggle_quota_detail(detail.clone(), cx)),
            )
            .flex()
            .flex_col()
            .when(density.two_column, |el| el.gap(px(1.)))
            .px(px(7.))
            .py(px(density.row_py))
            .line_height(relative(density.row_line_height))
            .child(header)
            .child(body)
            .when(expanded, |el| {
                el.child(self.quota_details(block))
                    .children(self.refresh_failure(&block.account_id))
            })
    }

    /// One `5h` or `Week` line: name, bar and reading in the mockup's three columns.
    fn quota_window(
        &self,
        index: usize,
        program: &str,
        reading: &QuotaWindow,
        density: QuotaDensity,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let over = reading.used_percent.is_some_and(|used| used > 65.0);
        let color = if reading.level == QuotaLevel::AtCap || over {
            c.warn
        } else {
            role_color(theme, program)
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
        let name = window_name(reading);
        div()
            .id(("quota-window", index))
            .flex()
            .items_center()
            .when(density.two_column, |el| el.flex_1().min_w_0().gap(px(4.)))
            .mt(px(density.usage_mt))
            .whitespace_nowrap()
            .font(self.tabular())
            .text_size(px(density.usage_font))
            .line_height(relative(density.usage_line_height))
            .text_color(hsla(c.muted))
            .tooltip(tip(tooltip.into(), theme.clone(), self.fonts.ui.clone()))
            .child(
                div()
                    .flex_none()
                    .when(!density.two_column, |el| el.w(px(38.)))
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(name),
            )
            .child(quota_bar(theme, reading, color))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .justify_end()
                    .when(!density.two_column, |el| el.min_w(px(34.)))
                    .when(reading.level == QuotaLevel::AtCap, |el| {
                        el.text_color(hsla(c.bad))
                    })
                    .child(reading.label.clone()),
            )
    }

    /// OpenCode's one row: how many providers answer, and a tinted flag for each, two a line.
    fn opencode_row(
        &self,
        program: &QuotaProgram,
        density: QuotaDensity,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let detail = Detail::new(self.shell.selected().map(PathBuf::from), &program.blocks[0]);
        let selected = self
            .quota_detail
            .as_ref()
            .filter(|key| key.room == detail.room && key.account_id == detail.account_id);
        let account = &program.blocks[0].account_id;
        let title = if account == "opencode" {
            "OpenCode".to_owned()
        } else {
            format!("OpenCode · {account}")
        };
        let theme = &self.theme;
        let c = &theme.colors;
        let available = program
            .blocks
            .iter()
            .filter(|block| is_available(&block.status))
            .count();
        let flags: Vec<_> = program
            .blocks
            .iter()
            .enumerate()
            .map(|(i, block)| self.provider_flag(i, block, density, cx))
            .collect();
        let mut lines = Vec::new();
        let mut flags = flags.into_iter();
        while let Some(first) = flags.next() {
            let line = div().flex().gap(px(density.flags_gap)).child(first);
            lines.push(match flags.next() {
                Some(second) => line.child(second),
                // The empty half keeps a flag's padding, so a lone flag stays half as wide.
                None => line.child(div().flex_1().px(px(FLAG_PX))),
            });
        }
        pressable(
            div().id(format!("quota-opencode-{}", detail.account_id)),
            theme,
            theme.radii.row,
        )
        .on_click(cx.listener(move |this, _, _, cx| this.toggle_quota_detail(detail.clone(), cx)))
        .flex()
        .flex_col()
        .px(px(7.))
        .py(px(density.opencode_py))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(5.))
                .whitespace_normal()
                .child(self.quota_mark(&program.name, &program.name))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.ink))
                        .child(title),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(hsla(c.muted))
                        .child(text::available_of(available, program.blocks.len())),
                )
                .child(glyph(Glyph::Right, 12., 1.7, c.muted)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(density.flags_gap))
                .mt(px(density.flags_mt))
                .children(lines),
        )
        .when_some(selected, |el, key| {
            el.children(
                program
                    .blocks
                    .iter()
                    .filter(|block| key.pool.as_ref().is_none_or(|pool| pool == &block.title))
                    .map(|block| {
                        div()
                            .child(
                                div()
                                    .mt(px(5.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(block.title.clone()),
                            )
                            .child(self.quota_details(block))
                    }),
            )
            .children(self.refresh_failure(account))
        })
    }

    fn provider_flag(
        &self,
        index: usize,
        block: &QuotaBlock,
        density: QuotaDensity,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let (mark, detail) = match &block.status {
            QuotaStatus::Availability(status) if status.available => {
                (Glyph::Check, status.text.clone())
            }
            // An unavailable provider with a time to come back has more to say than this.
            QuotaStatus::Availability(status) if status.text != text::not_available() => {
                (Glyph::Clock, status.text.clone())
            }
            QuotaStatus::Availability(status) => (Glyph::Cross, status.text.clone()),
            QuotaStatus::Error(error) => (Glyph::Cross, error.clone()),
            QuotaStatus::Windows(_) => (Glyph::Check, String::new()),
        };
        let status = if is_available(&block.status) {
            c.good
        } else {
            c.warn
        };
        let name = capitalize(&block.title);
        let mut key = Detail::new(self.shell.selected().map(PathBuf::from), block);
        key.pool = Some(block.title.clone());
        pressable(div().id(("provider-flag", index)), theme, 5.)
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_quota_detail(key.clone(), cx);
            }))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(FLAG_PX))
            .py(px(density.flag_py))
            .rounded(px(5.))
            .bg(hsla(status.alpha(0.09)))
            .text_size(px(11.5))
            .line_height(relative(1.42))
            .text_color(hsla(c.text))
            .tooltip(tip(
                format!("{name} · {detail}").into(),
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(glyph(mark, 13., 2.5, status))
            .child(div().flex_1().min_w_0().whitespace_normal().child(name))
    }
}

pub(super) fn window_name(reading: &QuotaWindow) -> String {
    match reading.name.as_str() {
        "5 h" => text::five_hours().to_owned(),
        "Weekly" => text::week().to_owned(),
        name => capitalize(name),
    }
}

fn is_available(status: &QuotaStatus) -> bool {
    match status {
        QuotaStatus::Availability(status) => status.available,
        QuotaStatus::Windows(_) => true,
        QuotaStatus::Error(_) => false,
    }
}

/// The mockup's colour for a provider's role; a program it does not show keeps the theme's tint.
fn role_color(theme: &Theme, program: &str) -> Color {
    let c = &theme.colors;
    match program {
        "claude" => c.coral,
        "codex" => c.teal,
        "agy" | "gemini" => c.blue,
        "opencode" => c.purple,
        _ => theme.tint(program),
    }
}

fn quota_bar(theme: &Theme, reading: &QuotaWindow, used_color: Color) -> impl IntoElement {
    let c = &theme.colors;
    let s = &theme.sizes;
    let bar_height = px(4.);
    let mark_width = px(s.quota_mark_width);
    let used = reading
        .used_percent
        .map(|percent| (percent / 100.0).clamp(0.0, 1.0));
    let track_color = hsla(c.line);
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
            let mut bar = |length, color| {
                window.paint_quad(
                    fill(
                        gpui::Bounds {
                            origin,
                            size: size(length, bar_height),
                        },
                        color,
                    )
                    .corner_radii(px(2.)),
                );
            };
            bar(width, track_color);
            if let Some(used) = used {
                bar(width * used, used_color);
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
    .h(px(s.quota_bar_height))
    .min_w(px(s.quota_bar_min_width))
    .flex_1()
}

mod text {
    use roomia_i18n::t;

    pub fn used(usage: &str) -> String {
        t("quota.used", "{usage} used").replace("{usage}", usage)
    }

    pub fn unavailable() -> &'static str {
        t("quota.unavailable", "Usage unavailable")
    }

    pub fn reset(time: &str) -> String {
        t("quota.reset_at", "Resets {time}").replace("{time}", time)
    }

    pub fn reset_unknown() -> &'static str {
        t("quota.reset_unknown", "Reset time unavailable")
    }

    pub fn stale() -> &'static str {
        t("quota.stale", "Stale reading")
    }

    pub fn refresh_failed(reason: &str) -> String {
        t("quota.refresh_failed", "Refresh failed: {reason}").replace("{reason}", reason)
    }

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

    pub fn five_hours() -> &'static str {
        t("quota.five_hours", "5h")
    }

    pub fn week() -> &'static str {
        t("quota.week", "Week")
    }

    pub fn available_of(available: usize, total: usize) -> String {
        t("quota.available_of", "{available} of {total} available")
            .replace("{available}", &available.to_string())
            .replace("{total}", &total.to_string())
    }

    pub fn not_available() -> &'static str {
        t("room_state.not_available", "Not available")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_distinguish_missing_usage_from_zero_and_show_the_actual_reset() {
        let mut reading = QuotaWindow {
            name: "Weekly".into(),
            used_percent: None,
            label: "—".into(),
            reset: None,
            resets_at: None,
            stale: false,
            credits: None,
            age: None,
            ask: None,
            cap: None,
            level: QuotaLevel::Good,
        };
        assert_eq!(
            window_detail(&reading),
            "Usage unavailable · Reset time unavailable"
        );
        reading.used_percent = Some(0.);
        reading.label = "0%".into();
        reading.resets_at = Some("2026-12-30T11:12:13Z".parse().unwrap());
        reading.stale = true;
        reading.age = Some("2m ago".into());
        let detail = window_detail(&reading);
        assert!(detail.contains("0% used"));
        assert!(detail.contains("Resets "));
        assert!(detail.contains(":12:13"));
        assert!(detail.contains("Read 2m ago · Stale reading"));
    }

    #[test]
    fn the_freshness_tooltip_keeps_the_age_and_says_what_it_measures() {
        let tip = freshness_tip(120);
        assert!(tip.starts_with(&text::updated(&clock(120))));
        assert!(tip.ends_with(text::age_tooltip()));
    }

    #[test]
    fn selection_follows_account_and_pool_even_when_labels_match() {
        let block = QuotaBlock {
            account_id: "agy".into(),
            detail: None,
            provider: "agy".into(),
            account: "work".into(),
            pool: Some("Claude".into()),
            title: "work · Claude".into(),
            status: QuotaStatus::Windows(Vec::new()),
        };
        let key = Detail::new(None, &block);
        let mut other = block.clone();
        other.account_id = "agy2".into();
        assert!(key != Detail::new(None, &other));
        other = block.clone();
        other.pool = Some("Gemini".into());
        assert!(key != Detail::new(None, &other));
        assert!(key != Detail::new(Some("/other".into()), &block));
    }

    #[test]
    fn quota_density_matches_the_mockups_height_breakpoints() {
        let tall = QuotaDensity::for_height(1040.0);
        assert_eq!(tall.row_py, 7.0);
        assert_eq!(tall.row_line_height, 1.4);
        assert_eq!(tall.usage_mt, 4.0);
        assert_eq!(tall.usage_line_height, 1.4);
        assert!(!tall.two_column);
        assert_eq!(tall.opencode_py, 5.0);
        assert_eq!(tall.flag_py, 3.0);

        let compact = QuotaDensity::for_height(900.0);
        assert_eq!(compact, QuotaDensity::for_height(1039.0));
        assert_eq!(compact.row_py, 3.0);
        assert_eq!(compact.row_line_height, 1.25);
        assert_eq!(compact.usage_mt, 2.0);
        assert_eq!(compact.usage_line_height, 1.26);
        assert!(!compact.two_column);
        assert_eq!(compact.opencode_py, 5.0);
        assert_eq!(compact.flags_gap, 4.0);
        assert_eq!(compact.flags_mt, 5.0);
        assert_eq!(compact.flag_py, 3.0);

        let tight = QuotaDensity::for_height(800.0);
        assert_eq!(tight.row_py, 1.0);
        assert_eq!(tight.usage_mt, 1.0);
        assert_eq!(tight.usage_font, 11.5);
        assert_eq!(tight.usage_line_height, 1.18);
        assert!(!tight.two_column);
        assert_eq!(tight.opencode_py, 3.0);
        assert_eq!(tight.flags_gap, 3.0);
        assert_eq!(tight.flags_mt, 3.0);
        assert_eq!(tight.flag_py, 3.0);

        let two_col = QuotaDensity::for_height(719.0);
        assert_eq!(two_col.row_py, 1.0);
        assert_eq!(two_col.usage_mt, 1.0);
        assert_eq!(two_col.usage_font, 11.0);
        assert_eq!(two_col.usage_line_height, 1.18);
        assert!(two_col.two_column);
        assert_eq!(two_col.opencode_py, 1.0);
        assert_eq!(two_col.flag_py, 2.0);
    }
}
