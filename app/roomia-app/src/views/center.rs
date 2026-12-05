//! The Leader tab: the dotted canvas with the operations cards around the leader region. The
//! region holds the selected room's pane: its leader terminal when the user started one here,
//! else the room's real state next to the Start control (`terminal.rs`).

use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, Div, ElementId, FontWeight,
    IntoElement, ParentElement, SharedString, Styled, Window, canvas, div, ease_in_out, fill,
    point, prelude::*, px, size,
};

use super::{
    RoomiaApp,
    widgets::{Icon, card, card_head, hsla, icon, later_card, note, pill, tint_dot, tip},
};
use crate::{
    state::{
        Details,
        room::{
            Chair, JobLine, JobState, Leader, QuotaLevel, QuotaRow, QuotaStatus, QuotaWindow,
            RoomDetails, clock,
        },
    },
    theme::{Color, Theme},
};

impl RoomiaApp {
    pub(super) fn leader_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let dot = hsla(theme.colors.canvas_dot);
        let (step, dot_size) = (s.canvas_step, s.canvas_dot);
        let grid = canvas(
            |_, _, _| (),
            move |bounds, _, window: &mut Window, _| {
                let (w, h) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let mut y = step * 0.5;
                while y < h {
                    let mut x = step * 0.5;
                    while x < w {
                        window.paint_quad(
                            fill(
                                gpui::Bounds {
                                    origin: bounds.origin + point(px(x), px(y)),
                                    size: size(px(dot_size), px(dot_size)),
                                },
                                dot,
                            )
                            .corner_radii(px(dot_size * 0.5)),
                        );
                        x += step;
                    }
                    y += step;
                }
            },
        )
        .absolute()
        .size_full();

        let zone = |height, left, right| {
            div()
                .h(px(height))
                .flex_none()
                .flex()
                .gap(px(s.gap))
                .child(left)
                .child(right)
        };
        let top = zone(
            s.card_strip_height(),
            later_card(&theme, "Merge queue"),
            later_card(&theme, "Board"),
        );
        let (chairs, row_height) = self.chairs_card();
        let bottom = zone(
            s.card_strip_height() + 2.0 * s.card_body_pad_y() + row_height,
            chairs.flex_grow(1.7),
            self.quota_card(),
        );

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .gap(px(s.gap))
            .pt(px(s.gap))
            .px(px(s.gap + s.tiny))
            .pb(px(s.gap + s.tiny))
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .child(grid)
            .child(top)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .p(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.region))
                    .border_1()
                    .border_color(hsla(theme.colors.line_soft))
                    .bg(hsla(theme.colors.region))
                    .child(self.pane(cx)),
            )
            .child(bottom)
    }

    fn pane_tint(&self) -> Color {
        if let Some(pane) = self
            .shell
            .selected()
            .and_then(|room| self.leaders.get(room))
        {
            return self.theme.tint(&pane.program);
        }
        match self.shell.details() {
            Some(Details::Ready(details)) => match &details.leader {
                Leader::Configured { program, .. } => self.theme.tint(program),
                _ => self.theme.colors.neutral,
            },
            _ => self.theme.colors.neutral,
        }
    }

    fn pane(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let Some(selected) = self.shell.selected() else {
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(s.icon_gap))
                .rounded(px(theme.radii.pane))
                .border_1()
                .border_color(hsla(c.line))
                .text_color(hsla(c.faint))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(c.muted))
                        .child("No room selected"),
                )
                .child("Click a room in the sidebar to see it here.")
                .into_any_element();
        };
        let tint = self.pane_tint();
        let lead = self.leader_state(selected);
        let row = self
            .shell
            .list
            .position(selected)
            .map(|ix| &self.shell.list.rows[ix]);
        let details = self.shell.details();
        let ready = match details {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let name = ready
            .map(|details| details.name.clone())
            .or_else(|| row.map(|row| row.name.clone()))
            .unwrap_or_else(|| selected.display().to_string());
        let terminal = self.leaders.get(selected);
        let other = ready.and_then(|details| details.existing.first());
        let elsewhere = other.is_some() || row.is_some_and(|row| row.leaders > 0);
        let running = row.is_some_and(|row| row.running) || elsewhere || lead == Some(true);
        let active_account = terminal
            .filter(|pane| pane.live())
            .map(|pane| &pane.launch.account)
            .or_else(|| other.map(|other| &other.record.account));
        let leader: SharedString = active_account
            .or_else(|| terminal.map(|pane| &pane.launch.account))
            .map(|account| account.clone().into())
            .unwrap_or_else(|| match ready.map(|details| &details.leader) {
                Some(Leader::Configured { account, .. }) => account.clone().into(),
                Some(Leader::None) if !elsewhere => "no leader set".into(),
                Some(Leader::Problem(_)) if !elsewhere => "leader setting unreadable".into(),
                _ => "".into(),
            });
        let folder = ready
            .map(|details| self.short(&details.workspace))
            .unwrap_or_else(|| self.short(selected));

        let style = &theme.card;
        let head = div()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .pl(px(s.pad))
            .pr(px(s.pad_small))
            .bg(hsla(tint.alpha(style.pane_head)))
            .border_b_1()
            .border_color(hsla(tint.alpha(style.pane_border * 0.75)))
            .text_size(px(s.text_small))
            .child(tint_dot(&theme, tint, running))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(s.text_label))
                    .child(name),
            )
            .child(
                div()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(hsla(c.muted))
                    .child(leader),
            )
            .map(|el| {
                if lead == Some(true) {
                    el.child(pill(
                        &theme,
                        "leader running here",
                        c.good,
                        c.good.alpha(theme.opacity.pill_soft),
                    ))
                } else if elsewhere {
                    el.child(pill(
                        &theme,
                        "leader running elsewhere",
                        c.warn,
                        c.warn.alpha(theme.opacity.pill_soft),
                    ))
                } else if let Some(exit) = terminal.and_then(|pane| pane.exit.as_ref()) {
                    el.child(pill(
                        &theme,
                        format!("leader {}", super::terminal::exit_text(exit)),
                        c.bad,
                        c.bad.alpha(theme.opacity.pill_soft),
                    ))
                } else if !running {
                    el.child(
                        div()
                            .px(px(s.icon_gap))
                            .rounded(px(theme.radii.button))
                            .border_1()
                            .border_color(hsla(c.line))
                            .text_color(hsla(c.faint))
                            .child("no live jobs"),
                    )
                } else {
                    el
                }
            })
            .child(div().flex_1())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_color(hsla(c.faint))
                    .child(icon(Icon::Folder, s.icon_small, c.faint))
                    .child(folder),
            );

        let mut last_session = None;
        let mut show_terminal = true;
        if let Some(Details::Ready(details)) = details {
            last_session = details.last_session.as_ref();
            show_terminal =
                self.leader_state(selected) == Some(true) || details.existing.is_empty();
        }
        let terminal_body = show_terminal
            .then(|| self.terminal_body(selected, last_session, cx))
            .flatten();
        let body: AnyElement = match (terminal_body, details) {
            (Some(terminal), _) => terminal,
            (None, None | Some(Details::Loading)) => note(&theme, "Reading the room...")
                .px(px(s.pad))
                .into_any_element(),
            (None, Some(Details::Failed(error))) => div()
                .p(px(s.pad))
                .text_size(px(s.text_label))
                .text_color(hsla(c.bad))
                .child(error.clone())
                .into_any_element(),
            (None, Some(Details::Ready(details))) => self.room_body(details, cx).into_any_element(),
        };
        let body = div().flex_1().min_h_0().flex().child(body).with_animation(
            ElementId::NamedInteger("pane".into(), self.shell.selection),
            Animation::new(Duration::from_millis(theme.motion.select_ms)).with_easing(ease_in_out),
            |el, t| el.opacity(t),
        );

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.pane))
            .overflow_hidden()
            .border_1()
            .border_color(hsla(tint.alpha(style.pane_border)))
            .bg(hsla(c.card_base))
            .shadow(vec![
                BoxShadow::new(px(0.), px(0.), hsla(tint.alpha(style.pane_glow)))
                    .blur_radius(px(style.pane_glow_blur)),
                BoxShadow::new(px(0.), px(style.pane_shadow_offset), hsla(c.shadow))
                    .blur_radius(px(style.pane_shadow_blur)),
            ])
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex_none()
                            .h(gpui::relative(style.pane_wash_middle))
                            .bg(gpui::linear_gradient(
                                180.,
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[0])), 0.),
                                gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 1.),
                            )),
                    )
                    .child(div().flex_1().bg(gpui::linear_gradient(
                        180.,
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[1])), 0.),
                        gpui::linear_color_stop(hsla(tint.alpha(style.pane_wash[2])), 1.),
                    ))),
            )
            .child(head.relative())
            .child(body)
            .into_any_element()
    }

    /// Left: the Start control in the leader terminal's place. Right: the room's facts and its
    /// unfinished jobs.
    fn room_body(&self, details: &RoomDetails, cx: &mut Context<Self>) -> Div {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let start = if details.existing.is_empty() {
            self.start_control(details, cx)
        } else {
            self.existing_control(details, cx)
        };

        let leader = match &details.leader {
            Leader::Configured { account, program } => {
                format!("{account} ({program}), from the room settings")
            }
            Leader::None => "none set in the room settings".to_owned(),
            Leader::Problem(problem) => format!("unreadable: {problem}"),
        };
        let skipped = (!details.account_issues.is_empty()).then(|| {
            (
                "Not read",
                details
                    .account_issues
                    .iter()
                    .map(|(account, _)| account.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        let facts = [
            ("Workspace", self.short(&details.workspace)),
            ("Room folder", self.short(&details.room)),
            ("Leader", leader),
            (
                "Profile",
                details.profile.clone().unwrap_or_else(|| "none".to_owned()),
            ),
            (
                "Trusted",
                if details.trusted { "yes" } else { "no" }.to_owned(),
            ),
            (
                "Chairs",
                format!("{} of {} busy", details.chairs_busy, details.chairs_total),
            ),
        ];
        let label_width = s.sidebar_width * 0.36;
        let issues = details
            .account_issues
            .iter()
            .map(|(account, error)| format!("{account}: {error}"))
            .collect::<Vec<_>>()
            .join("\n");
        let facts =
            div()
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .children(facts.into_iter().chain(skipped).map(|(label, value)| {
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .text_size(px(s.text_label))
                        .child(
                            div()
                                .w(px(label_width))
                                .flex_none()
                                .text_color(hsla(c.faint))
                                .child(label),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(value),
                        )
                }));

        let jobs_title = if details.jobs.is_empty() {
            "No unfinished jobs.".to_owned()
        } else {
            format!("Unfinished jobs ({})", details.jobs.len())
        };
        let jobs = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .pt(px(s.pad))
                    .pb(px(s.small))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(jobs_title),
            )
            .children(
                details
                    .jobs
                    .iter()
                    .enumerate()
                    .map(|(i, job)| self.job_row(i, job)),
            );

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .child(start)
            .child(
                div()
                    .id("room-facts")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .py(px(s.pad))
                    .pr(px(s.pad + s.tiny))
                    .child(facts)
                    .when(!issues.is_empty(), |el| {
                        el.child(
                            note(&theme, issues)
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.bad)),
                        )
                    })
                    .child(jobs),
            )
    }

    fn job_row(&self, index: usize, job: &JobLine) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (fg, bg) = state_colors(theme, job.state);
        div()
            .h(px(s.row_height - s.tiny))
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .text_size(px(s.text_label))
            .when(index > 0, |el| {
                el.border_t_1().border_color(hsla(c.line_soft))
            })
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.id.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(job.task.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(job.agent.clone()),
            )
            .child(pill(theme, job.state.label(), fg, bg))
            .child(
                div()
                    .flex_none()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(clock(job.elapsed_seconds)),
            )
    }

    fn chairs_card(&self) -> (Div, f32) {
        let theme = &self.theme;
        let s = &theme.sizes;
        let (meta, body, row_height) = match self.shell.details() {
            Some(Details::Ready(details)) => {
                let meta = format!(
                    "{} · {} chairs · {} working",
                    details.name, details.chairs_total, details.chairs_busy
                );
                let row_height = if details.chairs_busy > 0 {
                    s.busy_chair_height()
                } else {
                    s.free_chair_height()
                };
                let body = if details.chairs.is_empty() {
                    self.chairs_note("This room has no chairs configured.")
                } else {
                    div()
                        .id("chairs")
                        .size_full()
                        .overflow_y_scroll()
                        .child(div().flex().flex_wrap().gap(px(s.icon_gap)).children(
                            details.chairs.iter().map(|chair| {
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .min_w(px(s.chair_min_width))
                                    .h(px(row_height))
                                    .child(self.chair(chair))
                            }),
                        ))
                        .into_any_element()
                };
                (meta, body, row_height)
            }
            _ => {
                let text = if self.shell.selected().is_some() {
                    "Reading the room..."
                } else {
                    "Select a room to see its chairs."
                };
                (String::new(), self.chairs_note(text), s.free_chair_height())
            }
        };
        (
            card(
                theme,
                self.pane_tint(),
                card_head(theme, "Chairs", meta),
                body,
            ),
            row_height,
        )
    }

    fn chairs_note(&self, text: &'static str) -> AnyElement {
        let s = &self.theme.sizes;
        note(&self.theme, text)
            .py(px(s.tiny))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap()
            .text_ellipsis()
            .into_any_element()
    }

    fn quota_card(&self) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let body = match self.shell.details() {
            Some(Details::Ready(details)) if !details.quotas.is_empty() => div()
                .id("quota-body")
                .size_full()
                .overflow_y_scroll()
                .child(
                    div().flex().flex_col().gap(px(s.tiny)).children(
                        details
                            .quotas
                            .iter()
                            .enumerate()
                            .map(|(i, row)| self.quota_row(i, row)),
                    ),
                )
                .into_any_element(),
            Some(Details::Ready(_)) => self.chairs_note("No account quotas."),
            Some(Details::Failed(_)) => self.chairs_note("Room details unavailable."),
            _ if self.shell.selected().is_some() => self.chairs_note("Reading the room..."),
            _ => self.chairs_note("Select a room to see its quotas."),
        };
        card(theme, self.pane_tint(), card_head(theme, "Quota", ""), body)
    }

    fn quota_row(&self, index: usize, row: &QuotaRow) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let body = match &row.status {
            QuotaStatus::Error(error) => div()
                .id("quota-error")
                .flex_1()
                .min_w_0()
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
            QuotaStatus::Windows(windows) if windows.is_empty() => div()
                .text_color(hsla(c.muted))
                .child("—")
                .into_any_element(),
            QuotaStatus::Windows(windows) => div()
                .flex()
                .flex_1()
                .min_w_0()
                .gap(px(s.pad_small))
                .children(
                    windows
                        .iter()
                        .enumerate()
                        .map(|(i, window)| self.quota_window(i, window)),
                )
                .into_any_element(),
        };
        div()
            .id(("quota-account", index))
            .min_h(px(s.quota_line_height * 2.0 + s.quota_mark_height))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(s.pad_small))
            .text_size(px(s.text))
            .line_height(px(s.chair_line_height()))
            .child(
                div()
                    .id("quota-name")
                    .flex_none()
                    .w(px(s.quota_account_width))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .tooltip(tip(
                        row.account.clone().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(row.account.clone()),
            )
            .child(body)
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
        div()
            .id(("quota-window", index))
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .text_size(px(s.quota_text))
            .line_height(px(s.quota_line_height))
            .whitespace_nowrap()
            .when_some(age, |el, age| {
                el.tooltip(tip(age.into(), theme.clone(), self.fonts.ui.clone()))
            })
            .child(
                div()
                    .h(px(s.quota_line_height))
                    .flex()
                    .gap(px(s.tiny))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_ellipsis()
                            .child(reading.name.clone()),
                    )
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
                    .when(reading.stale, |el| {
                        el.child(div().flex_none().text_color(hsla(c.warn)).child("stale"))
                    }),
            )
            .child(quota_bar(theme, reading, color))
            .child(
                div()
                    .h(px(s.quota_line_height))
                    .flex()
                    .justify_between()
                    .gap(px(s.tiny))
                    .text_color(hsla(c.muted))
                    .children(
                        reading
                            .reset
                            .iter()
                            .chain(&reading.credits)
                            .map(|text| div().min_w_0().text_ellipsis().child(text.clone())),
                    ),
            )
    }

    fn chair(&self, chair: &Chair) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let tint = chair
            .job
            .as_ref()
            .map(|job| theme.tint(&job.program))
            .unwrap_or(c.neutral);
        let base = div()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.chair))
            .overflow_hidden()
            .bg(hsla(tint.alpha(theme.card.head)))
            .border(px(s.card_border_width))
            .border_color(hsla(tint.alpha(theme.card.border * 0.9)))
            .text_size(px(s.text_label))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap();
        let content = div().flex_1().min_h_0().px(px(s.pad_small)).py(px(s.tiny));
        let Some(job) = &chair.job else {
            return base
                .h(px(s.free_chair_height()))
                .opacity(theme.opacity.free_chair)
                .child(
                    content
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .child(tint_dot(theme, tint, false))
                        .child(format!("chair {}", chair.number))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child("free"),
                        ),
                );
        };
        let (fg, _) = state_colors(theme, job.state);
        let over = job
            .estimate_minutes
            .is_some_and(|minutes| job.elapsed_seconds as f64 > minutes * 60.0);
        let progress = job
            .estimate_minutes
            .filter(|minutes| *minutes > 0.0)
            .map(|minutes| (job.elapsed_seconds as f64 / (minutes * 60.0)).clamp(0.0, 1.0) as f32);
        let detail = job
            .model
            .as_ref()
            .or(job.progress.as_ref())
            .unwrap_or(&job.task);
        base.h(px(s.busy_chair_height()))
            .child(
                content
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.icon_gap))
                            .child(tint_dot(theme, tint, true))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(job.agent.clone()),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .gap(px(s.small))
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(if over { c.warn } else { fg }))
                                    .child(job.state.label())
                                    .child(
                                        div()
                                            .font(self.fonts.mono.clone())
                                            .child(clock(job.elapsed_seconds)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex_none()
                            .pl(px(s.tint_dot + s.icon_gap))
                            .font(self.fonts.mono.clone())
                            .text_size(px(s.text_small))
                            .text_color(hsla(c.faint))
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(detail.clone()),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .h(px(s.progress))
                    .bg(hsla(c.line_soft))
                    .when_some(progress, |el, fraction| {
                        el.child(div().h_full().w(gpui::relative(fraction)).bg(hsla(if over {
                            c.warn
                        } else {
                            c.accent_2
                        })))
                    }),
            )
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
    .w_full()
    .flex_none()
}

/// Text and pill colours of a job state.
fn state_colors(theme: &Theme, state: JobState) -> (Color, Color) {
    let c = &theme.colors;
    match state {
        JobState::Working => (c.accent_2, c.accent.alpha(theme.opacity.pill)),
        JobState::Waiting | JobState::Handoff => (c.warn, c.warn.alpha(theme.opacity.pill_soft)),
        JobState::Queued => (c.muted, c.hover),
        JobState::Merging => (c.accent_3, c.accent.alpha(theme.opacity.pill)),
    }
}
