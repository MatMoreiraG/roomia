//! The Jobs tab: the selected room's job history, newest first, and a side panel for one job.
//! Rows and details come from `state::job_read` on background threads; this file only draws.

use std::{ops::Range, path::Path, time::Instant};

use chrono::Utc;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, ElementId, FontWeight, IntoElement, ParentElement,
    SharedString, Styled, Window, div, prelude::*, px, uniform_list,
};

use super::{
    RoomiaApp,
    widgets::{Icon, button, hsla, note},
};
use crate::state::{
    job_read,
    jobs::{
        Dot, Entry, JobDetail, Loaded, against_estimate, cancellable, duration, local_time,
        quota_line, result_label,
    },
    plans::plan_line,
    settings::secs,
};
use crate::theme::Side;

impl RoomiaApp {
    pub(super) fn jobs_view(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let message = |text: SharedString, color| {
            div()
                .flex_1()
                .px(px(s.pad))
                .py(px(s.pad_small))
                .text_size(px(s.text_label))
                .text_color(hsla(color))
                .child(text)
                .into_any_element()
        };
        let rows = self.jobs.rows();
        let count = self.jobs.row_list().len();
        let lines = self.jobs.entries().len();
        let body = match (self.shell.selected(), rows) {
            (None, _) => message("Select a room to see its jobs.".into(), c.faint),
            (Some(_), None) => message("Reading jobs...".into(), c.faint),
            (Some(_), Some(Err(error))) => message(error.clone().into(), c.bad),
            (Some(_), Some(Ok(_))) if count == 0 => {
                message("No jobs in this room yet.".into(), c.faint)
            }
            _ => uniform_list(
                "jobs",
                lines,
                cx.processor(|this, range: Range<usize>, _window: &mut Window, cx| {
                    this.job_rows(range, cx)
                }),
            )
            .track_scroll(&self.jobs_scroll)
            .flex_1()
            .min_h_0()
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .into_any_element(),
        };
        let head = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .px(px(s.pad + s.small))
            .pt(px(s.pad_small + s.tiny))
            .pb(px(s.small))
            .text_size(px(s.text_small))
            .text_color(hsla(c.faint))
            .child(
                if self
                    .jobs
                    .entries()
                    .first()
                    .is_some_and(|line| matches!(line, Entry::Group(_)))
                {
                    "History by plan, newest first"
                } else {
                    "History, newest first"
                },
            )
            .child(div().flex_1())
            .when(count > 0, |el| {
                el.child(if count == 1 {
                    "1 job".to_owned()
                } else {
                    format!("{count} jobs")
                })
            });
        let list = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .child(head)
            .child(body);
        let panel = self.job_panel(cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .bg(hsla(theme.backdrop(c.base)))
            .map(|el| match theme.layout.jobs_panel {
                Side::Right => el.child(list).children(panel),
                Side::Left => el.children(panel).child(list),
            })
    }

    fn job_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let now = Utc::now();
        let open = self.jobs.open().map(ToOwned::to_owned);
        let rows = self.jobs.row_list();
        let entries = self.jobs.entries();
        range
            .filter_map(|line| entries.get(line).map(|entry| (line, *entry)))
            .filter_map(|(line, entry)| match entry {
                Entry::Group(plan) => Some(Err((line, plan))),
                Entry::Job(ix) => rows.get(ix).map(|row| Ok((ix, row))),
            })
            .map(|item| {
                let (ix, row) = match item {
                    Ok(job) => job,
                    Err((line, plan)) => return self.plan_header(line, plan),
                };
                let selected = open.as_deref() == Some(row.id.as_str());
                let id = row.id.clone();
                let small = |text: String, width: f32| {
                    div()
                        .flex_none()
                        .w(px(width))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(text)
                };
                div()
                    .id(ElementId::NamedInteger("job".into(), ix as u64))
                    .h(px(s.row_height))
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .px(px(s.pad_small))
                    .rounded(px(theme.radii.row))
                    .cursor_pointer()
                    .text_size(px(s.text_label))
                    .when(selected, |el| el.bg(hsla(c.raised)))
                    .when(!selected, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child(
                        div()
                            .flex_none()
                            .size(px(s.status_dot))
                            .rounded_full()
                            .bg(hsla(Dot::of(row.status).color(&theme))),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(s.jobs_agent_width))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(row.agent.clone()),
                    )
                    .child(
                        small(row.model.clone(), s.jobs_model_width).font(self.fonts.mono.clone()),
                    )
                    .child(
                        small(duration(row.seconds(now)), s.jobs_duration_width)
                            .font(self.fonts.mono.clone())
                            .flex()
                            .justify_end(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(row.title.clone()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_job(&id, cx)))
                    .into_any_element()
            })
            .collect()
    }

    /// A group's header row: the plan's title and progress (failed tasks in the bad colour), or
    /// "No plan". As tall as a job row, so the list stays uniform.
    fn plan_header(&self, line: usize, plan: Option<usize>) -> AnyElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let plan = plan.and_then(|index| self.jobs.plans().get(index));
        let failed = plan.map_or(0, |plan| plan.failed());
        div()
            .id(ElementId::NamedInteger("job-group".into(), line as u64))
            .h(px(s.row_height))
            .flex()
            .items_end()
            .gap(px(s.pad_small))
            .px(px(s.pad_small))
            .pb(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .whitespace_nowrap()
            .text_size(px(s.text_small))
            .text_color(hsla(c.muted))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(plan.map_or_else(|| plan_line(None), |plan| plan.title.clone())),
            )
            .when_some(plan, |el, plan| {
                el.child(
                    div()
                        .flex_none()
                        .font(self.fonts.mono.clone())
                        .text_color(hsla(c.faint))
                        .child(plan.progress()),
                )
            })
            .when(failed > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_color(hsla(c.bad))
                        .child(format!("{failed} failed")),
                )
            })
            .into_any_element()
    }

    fn job_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.jobs.open()?.to_owned();
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let detail = match self.jobs.detail(&id) {
            Some(Loaded::Ready(detail)) => Some(detail.as_ref()),
            _ => None,
        };
        // The row is the fresher of the two; the detail covers a job that left the list.
        let status = self
            .jobs
            .row_list()
            .iter()
            .find(|row| row.id == id)
            .map(|row| row.status)
            .or(detail.map(|detail| detail.job.status));
        let head = div()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.pad_small))
            .pl(px(s.pad))
            .pr(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .when_some(status, |el, status| {
                el.child(
                    div()
                        .flex_none()
                        .size(px(s.status_dot))
                        .rounded_full()
                        .bg(hsla(Dot::of(status).color(&theme))),
                )
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(result_label(status)),
                )
            })
            .child(
                div()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.faint))
                    .child(id.clone()),
            )
            .child(div().flex_1())
            .child(
                self.icon_button("close-job", Icon::Close, cx)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.jobs.close();
                        cx.notify();
                    })),
            );
        let body = div()
            .id("job-panel-body")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p(px(s.pad))
            .flex()
            .flex_col()
            .gap(px(s.pad_small + s.small));
        let body = match self.jobs.detail(&id) {
            None | Some(Loaded::Loading) => body.child(note(&theme, "Reading job...")),
            Some(Loaded::Failed(error)) => body.child(
                div()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.bad))
                    .child(error.clone()),
            ),
            Some(Loaded::Ready(detail)) => {
                self.job_detail(body, detail, status.unwrap_or(detail.job.status), cx)
            }
        };
        Some(
            div()
                .w(px(s.jobs_panel_width))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .bg(hsla(theme.backdrop(c.sidebar)))
                .map(|el| match theme.layout.jobs_panel {
                    Side::Right => el.border_l_1(),
                    Side::Left => el.border_r_1(),
                })
                .border_color(hsla(c.line))
                .child(head)
                .child(body)
                .into_any_element(),
        )
    }

    fn job_detail(
        &self,
        body: gpui::Stateful<Div>,
        detail: &JobDetail,
        status: roomia_core::jobs::Status,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let job = &detail.job;
        let field = |label: &'static str, value: String| {
            div()
                .flex()
                .gap(px(s.pad_small))
                .text_size(px(s.text_small))
                .child(
                    div()
                        .flex_none()
                        .w(px(s.jobs_duration_width))
                        .text_color(hsla(c.faint))
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
        };
        let section = |title: &'static str| {
            div()
                .pt(px(s.small))
                .text_size(px(s.text_small))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(hsla(c.muted))
                .child(title)
        };
        let text = |value: String| {
            div()
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .child(value)
        };
        let dash = || "–".to_owned();
        let agent = match &job.account {
            Some(account) if account != &job.agent => format!("{} ({account})", job.agent),
            _ => job.agent.clone(),
        };
        let seconds = job.elapsed(Utc::now());
        let now = Instant::now();
        let id = job.id.clone();
        let cancelling = self.jobs.cancelling.as_deref() == Some(id.as_str());

        let mut actions = div().flex().flex_wrap().gap(px(s.small)).child({
            let id = id.clone();
            button(&theme, "job-copy-id", "Copy id", false).on_click(cx.listener(
                move |_, _, _, cx| cx.write_to_clipboard(ClipboardItem::new_string(id.clone())),
            ))
        });
        if let Some(log) = detail.log.clone() {
            actions = actions.child(
                button(&theme, "job-open-log", "Open log", false)
                    .on_click(cx.listener(move |_, _, _, cx| cx.open_with_system(&log))),
            );
        }
        if cancellable(status) {
            let id = id.clone();
            actions = actions.child(
                button(
                    &theme,
                    "job-cancel",
                    if cancelling {
                        "Cancelling…"
                    } else {
                        "Cancel"
                    },
                    false,
                )
                .text_color(hsla(c.bad))
                .on_click(cx.listener(move |this, _, _, cx| this.cancel_job(&id, cx))),
            );
        }

        body.child(field("Agent", agent))
            .child(field("Model", job.model.clone().unwrap_or_else(dash)))
            .child(field(
                "Effort",
                job.effort
                    .map(|effort| effort.name().to_owned())
                    .unwrap_or_else(dash),
            ))
            .when_some(job.role.clone(), |el, role| el.child(field("Role", role)))
            .child(field("Started", local_time(job.started)))
            .child(field(
                "Finished",
                job.finished.map(local_time).unwrap_or_else(dash),
            ))
            .child(field(
                "Duration",
                against_estimate(seconds, job.estimate_minutes),
            ))
            .child(actions)
            .when_some(self.jobs.cancel_error(&id, now), |el, error| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error.to_owned()),
                )
            })
            .when_some(job.error.clone(), |el, error| {
                el.child(section("Error"))
                    .child(text(error).text_color(hsla(c.bad)))
            })
            .when(!job.quota_attempts.is_empty(), |el| {
                el.child(section("Quota")).children(
                    job.quota_attempts
                        .iter()
                        .map(|attempt| text(quota_line(attempt)).font(self.fonts.mono.clone())),
                )
            })
            .child(section("Task"))
            .child(text(job.full_task.clone()))
            .when_some(detail.reply.clone(), |el, reply| {
                el.child(section("Reply"))
                    .child(text(reply))
                    .when(detail.reply_cut, |el| {
                        el.child(note(
                            &theme,
                            format!("The reply is longer; the rest is in {}.md.", job.id),
                        ))
                    })
            })
            .when(detail.reply.is_none() && !status.pending(), |el| {
                el.child(section("Reply"))
                    .child(note(&theme, "No final reply was saved."))
            })
    }

    pub(super) fn toggle_job(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(id) = self.jobs.toggle(id) {
            self.read_job_detail(id, cx);
        }
        cx.notify();
    }

    /// Reads the open job again when its row moved on (a running job finished).
    pub(super) fn refresh_open_job(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.jobs.load_if_needed() {
            self.read_job_detail(id, cx);
        }
    }

    fn read_job_detail(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let reply_bytes = self.settings.jobs.reply_preview_kib.saturating_mul(1024);
        cx.spawn(async move |this, cx| {
            let (read_room, read_id) = (room.clone(), id.clone());
            let detail = cx
                .background_executor()
                .spawn(async move { job_read::detail(&read_room, &read_id, reply_bytes) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.jobs.set_detail(&room, &id, detail) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn cancel_job(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(id) = self.jobs.start_cancel(id) else {
            return;
        };
        let binary = self.roomia.clone();
        let timeout = secs(self.settings.jobs.cancel_timeout_s);
        let visible_for = secs(self.settings.jobs.cancel_error_visible_s);
        cx.spawn(async move |this, cx| {
            let read_id = id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { job_read::cancel(binary, &room, &read_id, timeout) })
                .await;
            let failed = result.is_err();
            let alive = this.update(cx, |app, cx| {
                app.jobs
                    .finish_cancel(&id, result, Instant::now(), visible_for);
                app.read_jobs(cx);
                cx.notify();
            });
            if failed && alive.is_ok() {
                cx.background_executor().timer(visible_for).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        cx.notify();
    }
}
