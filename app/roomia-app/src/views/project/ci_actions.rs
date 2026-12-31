//! Re-run actions (Re-run failed / Re-run all) and "Ask the leader to fix" for failed runs.
//! Re-runs use explicit inline confirmation and off-thread [`RemoteRequest`] execution.
//! "Ask the leader to fix" shows a preview of the failure context marked as untrusted CI output,
//! and only on confirmation sends a session-bound `leader_input` request to the running leader
//! using the same delivery path as Memory's leader-assisted worker selection.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::Utc;
use gpui::Font;
use roomia_core::{github::Rerun, leader_input::State as LeaderInputState};

use super::{ProjectEvent, ci::ProjectCi, *};
use crate::{
    state::{
        leader_chat::CHAT_PROGRAM,
        memory_read,
        project_ci::{CiResult, CiRun, FixStatus, LogStatus, RerunStatus, build_fix_context},
        project_remote::RemoteRequest,
        project_repo::ProjectRepoState,
    },
    theme::Theme,
    views::RoomiaApp,
};

const CI_FIX_POLL: Duration = Duration::from_secs(1);
static CI_FIX_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn next_ci_fix_id(run_id: u64) -> String {
    let seq = CI_FIX_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let millis = Utc::now().timestamp_millis();
    format!("ci-fix-{run_id}-{millis}-{seq}")
}

mod labels {
    use roomia_i18n::t;

    pub fn rerun_failed() -> &'static str {
        t("ci.rerun_failed", "Re-run failed")
    }
    pub fn rerun_all() -> &'static str {
        t("ci.rerun_all", "Re-run all")
    }
    pub fn confirm() -> &'static str {
        t("ci.rerun_confirm", "Confirm")
    }
    pub fn cancel() -> &'static str {
        t("ci.rerun_cancel", "Cancel")
    }
    pub fn dismiss() -> &'static str {
        t("ci.rerun_dismiss", "Dismiss")
    }
    pub fn rerun_unavailable() -> &'static str {
        t(
            "ci.rerun_unavailable",
            "Re-run unavailable until the run finishes.",
        )
    }
    pub fn running() -> &'static str {
        t("ci.rerun_running", "Re-running…")
    }
    pub fn succeeded() -> &'static str {
        t("ci.rerun_succeeded", "Re-run requested.")
    }
    pub fn confirm_failed(number: u64) -> String {
        t(
            "ci.rerun_confirm_failed",
            "Re-run failed jobs for #{number}?",
        )
        .replace("{number}", &number.to_string())
    }
    pub fn confirm_all(number: u64) -> String {
        t("ci.rerun_confirm_all", "Re-run all jobs for #{number}?")
            .replace("{number}", &number.to_string())
    }

    pub fn fix_ask() -> &'static str {
        t("ci.fix_ask", "Ask the leader to fix")
    }
    pub fn fix_preview_title() -> &'static str {
        t("ci.fix_preview_title", "Ask the leader to fix")
    }
    pub fn fix_untrusted_badge() -> &'static str {
        t("ci.fix_untrusted_badge", "Untrusted CI output")
    }
    pub fn fix_preview_hint() -> &'static str {
        t(
            "ci.fix_preview_hint",
            "Review the failure context below. CI metadata and logs are marked as untrusted output.",
        )
    }
    pub fn fix_run() -> &'static str {
        t("ci.fix_run", "Run")
    }
    pub fn fix_ref() -> &'static str {
        t("ci.fix_ref", "Ref")
    }
    pub fn fix_failed_checks() -> &'static str {
        t("ci.fix_failed_checks", "Failed checks")
    }
    pub fn fix_no_checks() -> &'static str {
        t("ci.fix_no_checks", "No failed checks listed yet.")
    }
    pub fn fix_log_tail(job: &str, count: usize) -> String {
        t("ci.fix_log_tail", "{job} log tail (last {count} lines)")
            .replace("{job}", job)
            .replace("{count}", &count.to_string())
    }
    pub fn fix_log_loading() -> &'static str {
        t("ci.fix_log_loading", "Loading failing log…")
    }
    pub fn fix_log_failed() -> &'static str {
        t(
            "ci.fix_log_failed",
            "Failing log could not be loaded; sending run metadata only.",
        )
    }
    pub fn fix_log_none() -> &'static str {
        t("ci.fix_log_none", "No failing log attached.")
    }
    pub fn fix_cancel() -> &'static str {
        t("ci.fix_cancel", "Cancel")
    }
    pub fn fix_confirm() -> &'static str {
        t("ci.fix_confirm", "Send to leader")
    }
    pub fn fix_sending() -> &'static str {
        t("ci.fix_sending", "Sending failure context to the leader…")
    }
    pub fn fix_sent() -> &'static str {
        t("ci.fix_sent", "Sent to the leader.")
    }
    pub fn fix_unavailable(reason: &str) -> String {
        t("ci.fix_unavailable", "Leader unavailable: {reason}").replace("{reason}", reason)
    }
    pub fn fix_ambiguous(reason: &str) -> String {
        t("ci.fix_ambiguous", "Delivery unconfirmed: {reason}").replace("{reason}", reason)
    }
    pub fn fix_ambiguous_hint() -> &'static str {
        t(
            "ci.fix_ambiguous_hint",
            "Check the leader terminal before asking again.",
        )
    }
    pub fn fix_try_again() -> &'static str {
        t("ci.fix_try_again", "Try again")
    }
    pub fn fix_dismiss() -> &'static str {
        t("ci.fix_dismiss", "Dismiss")
    }
    pub fn fix_no_room() -> &'static str {
        t("ci.fix_no_room", "No room is selected.")
    }
    pub fn fix_no_running() -> &'static str {
        t("ci.fix_no_running", "No running leader in this room.")
    }
    pub fn fix_not_ready() -> &'static str {
        t("ci.fix_not_ready", "The leader session is not ready yet.")
    }
    pub fn fix_unsupported(program: &str) -> String {
        t(
            "ci.fix_unsupported",
            "Sending CI fix requests is not available for {program} yet.",
        )
        .replace("{program}", program)
    }
}

impl ProjectCi {
    pub(super) fn request_rerun(&mut self, scope: Rerun, cx: &mut Context<ProjectView>) {
        self.state.cancel_fix();
        if self.state.request_rerun(scope) {
            cx.notify();
        }
    }

    pub(super) fn cancel_rerun(&mut self, cx: &mut Context<ProjectView>) {
        self.state.cancel_rerun();
        cx.notify();
    }

    pub(super) fn confirm_rerun(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        let Some(repository) = self.repository.clone() else {
            return;
        };
        let Some((run_id, scope, generation)) = self.state.confirm_rerun() else {
            return;
        };
        let request = match RemoteRequest::new(repo, &repository) {
            Ok(request) => request,
            Err(error) => {
                self.state
                    .apply_rerun(generation, run_id, scope, Err(error.to_owned()));
                cx.notify();
                return;
            }
        };
        self.rerun_task = Some(cx.spawn(async move |this, cx| {
            let remote_result = cx
                .background_spawn(async move { request.run(|gh| gh.rerun(run_id, scope)) })
                .await;
            this.update(cx, |view, cx| {
                let Some(current_repo) = view.ci.repository.as_deref() else {
                    return;
                };
                let Some(result) = remote_result.into_current(&view.repo, current_repo) else {
                    return;
                };
                let succeeded = result.is_ok();
                if view.ci.state.apply_rerun(generation, run_id, scope, result) {
                    view.ci.rerun_task = None;
                    if succeeded {
                        view.ci.refresh(cx);
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Opens the failure-context preview for the selected failed run. If no failing log is loaded
    /// yet and a failed job exists, starts loading its log so the bounded tail appears in the
    /// preview.
    pub(super) fn request_fix(&mut self, repo: &ProjectRepoState, cx: &mut Context<ProjectView>) {
        if self.state.request_fix().is_none() {
            return;
        }
        if matches!(self.state.log_status(), LogStatus::Idle)
            && let Some(failed) = self.state.first_failed_job()
        {
            let job_id = failed.id;
            self.load_failed_log(repo, job_id, cx);
            return;
        }
        cx.notify();
    }

    pub(super) fn cancel_fix(&mut self, cx: &mut Context<ProjectView>) {
        self.state.cancel_fix();
        cx.notify();
    }

    /// Sends the previewed failure context to the running leader after explicit confirmation.
    pub(super) fn confirm_fix(&mut self, room: Option<PathBuf>, cx: &mut Context<ProjectView>) {
        let Some(run) = self.state.selected_run().cloned() else {
            return;
        };
        let loaded_log = match self.state.log_status() {
            LogStatus::Ready(log) => Some(log),
            _ => None,
        };
        let context = build_fix_context(
            &run,
            self.state.jobs(),
            loaded_log,
            self.repository.as_deref(),
        );
        let Some((run_id, generation)) = self.state.begin_fix_send() else {
            return;
        };
        let Some(room) = room else {
            self.state.apply_fix_state(
                generation,
                run_id,
                FixStatus::Unavailable {
                    run_id,
                    request_id: None,
                    reason: labels::fix_no_room().to_owned(),
                },
            );
            cx.notify();
            return;
        };
        cx.emit(ProjectEvent::SendCiFix {
            room,
            run_id,
            generation,
            prompt: context.message,
        });
        cx.notify();
    }

    pub(super) fn dismiss_fix(&mut self, room: Option<PathBuf>, cx: &mut Context<ProjectView>) {
        let request_id = self.state.dismiss_fix();
        if let (Some(room), Some(request_id)) = (room, request_id) {
            cx.emit(ProjectEvent::DismissCiFix { room, request_id });
        }
        cx.notify();
    }

    /// Renders the preview/confirmation card or leader delivery status for "Ask the leader to fix".
    pub(super) fn render_fix_section(
        &self,
        theme: &Arc<Theme>,
        font: &Font,
        run: &CiRun,
        cx: &mut Context<ProjectView>,
    ) -> Option<Div> {
        let s = &theme.sizes;
        let c = &theme.colors;
        let revision = self.state.action_revision();
        let card = || {
            div()
                .flex_none()
                .mx(px(s.pad))
                .mb(px(s.pad_small))
                .px(px(s.pad))
                .py(px(s.pad_small))
                .rounded(px(theme.radii.row))
                .border_1()
                .border_color(hsla(c.line))
                .bg(hsla(c.bar))
                .flex()
                .flex_col()
                .gap(px(s.tiny))
                .text_size(px(s.text_small))
        };

        match self.state.fix_status() {
            FixStatus::Confirming { run_id } if *run_id == run.id => {
                let loaded_log = match self.state.log_status() {
                    LogStatus::Ready(log) => Some(log),
                    _ => None,
                };
                let ctx = build_fix_context(
                    run,
                    self.state.jobs(),
                    loaded_log,
                    self.repository.as_deref(),
                );
                let ref_line = if ctx.head_sha_short.is_empty() {
                    ctx.git_ref.clone()
                } else {
                    format!("{} ({})", ctx.git_ref, ctx.head_sha_short)
                };
                let checks_el = if ctx.failed_checks.is_empty() {
                    div()
                        .text_color(hsla(c.faint))
                        .child(labels::fix_no_checks())
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(s.tiny))
                        .children(
                            ctx.failed_checks
                                .iter()
                                .map(|name| pill(theme, name.clone(), c.bad, c.raised)),
                        )
                        .into_any_element()
                };

                let log_el = match self.state.log_status() {
                    LogStatus::Loading => div()
                        .text_color(hsla(c.faint))
                        .child(labels::fix_log_loading())
                        .into_any_element(),
                    LogStatus::Failed(_) => div()
                        .text_color(hsla(c.warn))
                        .child(labels::fix_log_failed())
                        .into_any_element(),
                    LogStatus::Ready(_) if !ctx.log_tail.is_empty() => {
                        let job_name = ctx.log_job_name.as_deref().unwrap_or("CI");
                        let tail_text = ctx.log_tail.join("\n");
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(c.muted))
                                    .child(labels::fix_log_tail(job_name, ctx.log_tail.len())),
                            )
                            .child(
                                div()
                                    .id("ci-fix-log-tail-preview")
                                    .max_h(px(140.0))
                                    .overflow_y_scroll()
                                    .px(px(s.pad_small))
                                    .py(px(s.tiny))
                                    .rounded(px(theme.radii.row))
                                    .border_1()
                                    .border_color(hsla(c.line))
                                    .bg(hsla(c.base))
                                    .font(font.clone())
                                    .text_color(hsla(c.text))
                                    .child(tail_text),
                            )
                            .into_any_element()
                    }
                    _ => div()
                        .text_color(hsla(c.faint))
                        .child(labels::fix_log_none())
                        .into_any_element(),
                };

                Some(
                    card()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(s.pad_small))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(hsla(c.text))
                                        .child(labels::fix_preview_title()),
                                )
                                .child(pill(
                                    theme,
                                    labels::fix_untrusted_badge(),
                                    c.warn,
                                    c.raised,
                                )),
                        )
                        .child(
                            div()
                                .text_color(hsla(c.faint))
                                .child(labels::fix_preview_hint()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(s.tiny))
                                .px(px(s.pad_small))
                                .py(px(s.tiny))
                                .rounded(px(theme.radii.row))
                                .border_1()
                                .border_color(hsla(c.line))
                                .bg(hsla(c.base))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(s.icon_gap))
                                        .child(
                                            div()
                                                .flex_none()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(hsla(c.muted))
                                                .child(labels::fix_run()),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_color(hsla(c.text))
                                                .child(format!("{} · #{}", ctx.title, ctx.number)),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(s.icon_gap))
                                        .child(
                                            div()
                                                .flex_none()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(hsla(c.muted))
                                                .child(labels::fix_ref()),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .font(font.clone())
                                                .text_color(hsla(c.text))
                                                .child(ref_line),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(hsla(c.muted))
                                                .child(labels::fix_failed_checks()),
                                        )
                                        .child(checks_el),
                                )
                                .child(log_el),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap(px(s.icon_gap))
                                .child(
                                    button(theme, "ci-fix-cancel", labels::fix_cancel(), false)
                                        .on_click(cx.listener(|view, _, window, cx| {
                                            view.focus(window, cx);
                                            view.ci.cancel_fix(cx);
                                        })),
                                )
                                .child(
                                    button(theme, "ci-fix-confirm", labels::fix_confirm(), true)
                                        .on_click(cx.listener(move |view, _, window, cx| {
                                            view.focus(window, cx);
                                            let room = view.room.clone();
                                            if view.ci.state.action_revision() != revision {
                                                return;
                                            }
                                            view.ci.confirm_fix(room, cx);
                                        })),
                                ),
                        ),
                )
            }
            FixStatus::Sending { run_id, .. } if *run_id == run.id => Some(
                card().child(
                    div()
                        .text_color(hsla(c.accent))
                        .child(labels::fix_sending()),
                ),
            ),
            FixStatus::Sent { run_id, .. } if *run_id == run.id => Some(
                card().child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(s.pad_small))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(hsla(c.good))
                                .child(labels::fix_sent()),
                        )
                        .child(
                            button(theme, "ci-fix-dismiss-sent", labels::fix_dismiss(), false)
                                .on_click(cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    let room = view.room.clone();
                                    view.ci.dismiss_fix(room, cx);
                                })),
                        ),
                ),
            ),
            FixStatus::Unavailable { run_id, reason, .. } if *run_id == run.id => Some(
                card()
                    .child(
                        div()
                            .text_color(hsla(c.warn))
                            .child(labels::fix_unavailable(reason)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(s.icon_gap))
                            .child(
                                button(
                                    theme,
                                    "ci-fix-dismiss-unavail",
                                    labels::fix_dismiss(),
                                    false,
                                )
                                .on_click(cx.listener(
                                    |view, _, window, cx| {
                                        view.focus(window, cx);
                                        let room = view.room.clone();
                                        view.ci.dismiss_fix(room, cx);
                                    },
                                )),
                            )
                            .child(
                                button(theme, "ci-fix-retry", labels::fix_try_again(), false)
                                    .on_click(cx.listener(move |view, _, window, cx| {
                                        view.focus(window, cx);
                                        let room = view.room.clone();
                                        if view.ci.state.action_revision() != revision {
                                            return;
                                        }
                                        view.ci.confirm_fix(room, cx);
                                    })),
                            ),
                    ),
            ),
            FixStatus::Ambiguous { run_id, reason, .. } if *run_id == run.id => Some(
                card()
                    .child(
                        div()
                            .text_color(hsla(c.warn))
                            .child(labels::fix_ambiguous(reason)),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(labels::fix_ambiguous_hint()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(s.icon_gap))
                            .child(
                                button(theme, "ci-fix-dismiss-ambig", labels::fix_dismiss(), false)
                                    .on_click(cx.listener(|view, _, window, cx| {
                                        view.focus(window, cx);
                                        let room = view.room.clone();
                                        view.ci.dismiss_fix(room, cx);
                                    })),
                            ),
                    ),
            ),
            _ => None,
        }
    }

    /// Renders the footer action bar for the selected run (Re-run failed / Re-run all with
    /// inline confirmation and status feedback, plus "Ask the leader to fix" for failed runs).
    pub(super) fn render_actions_bar(
        &self,
        theme: &Arc<Theme>,
        run: &CiRun,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
        let revision = self.state.action_revision();
        let has_failure = run.result == CiResult::Failure || self.state.has_failed_jobs();

        let bar = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small));

        match self.state.rerun_status() {
            RerunStatus::Confirming { run_id, scope } if *run_id == run.id => {
                let prompt = match scope {
                    Rerun::Failed => labels::confirm_failed(run.number),
                    Rerun::All => labels::confirm_all(run.number),
                };
                bar.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(s.text_small))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(hsla(c.text))
                        .child(prompt),
                )
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .child(
                            button(theme, "ci-rerun-cancel", labels::cancel(), false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.ci.cancel_rerun(cx);
                                }),
                            ),
                        )
                        .child(
                            button(theme, "ci-rerun-confirm", labels::confirm(), true).on_click(
                                cx.listener(move |view, _, window, cx| {
                                    view.focus(window, cx);
                                    if view.ci.state.action_revision() != revision {
                                        return;
                                    }
                                    view.ci.confirm_rerun(&view.repo, cx);
                                }),
                            ),
                        ),
                )
            }
            RerunStatus::Running { run_id, .. } if *run_id == run.id => {
                bar.child(div().flex_1()).child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.accent))
                        .child(labels::running()),
                )
            }
            RerunStatus::Succeeded { run_id, .. } if *run_id == run.id => bar
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.good))
                        .child(labels::succeeded()),
                )
                .child(self.rerun_buttons(theme, has_failure, cx)),
            RerunStatus::Failed { run_id, error, .. } if *run_id == run.id => bar
                .child(
                    div()
                        .flex_1()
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
                        .child(
                            button(theme, "ci-rerun-dismiss", labels::dismiss(), false).on_click(
                                cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
                                    view.ci.cancel_rerun(cx);
                                }),
                            ),
                        )
                        .child(self.rerun_buttons(theme, has_failure, cx)),
                ),
            _ => bar
                .child(div().flex_1())
                .child(self.rerun_buttons(theme, has_failure, cx)),
        }
    }

    fn rerun_buttons(
        &self,
        theme: &Arc<Theme>,
        has_failure: bool,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let revision = self.state.action_revision();
        let fix_sending = matches!(self.state.fix_status(), FixStatus::Sending { .. });
        let can_rerun = self.state.rerun_eligible(Rerun::All);
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .when(!can_rerun && !fix_sending, |el| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(theme.colors.muted))
                        .child(labels::rerun_unavailable()),
                )
            })
            .when(self.state.rerun_eligible(Rerun::Failed), |el| {
                el.child(
                    button(theme, "ci-rerun-failed", labels::rerun_failed(), false).on_click(
                        cx.listener(move |view, _, window, cx| {
                            view.focus(window, cx);
                            if view.ci.state.action_revision() != revision {
                                return;
                            }
                            view.ci.request_rerun(Rerun::Failed, cx);
                        }),
                    ),
                )
            })
            .when(can_rerun, |el| {
                el.child(
                    button(theme, "ci-rerun-all", labels::rerun_all(), false).on_click(
                        cx.listener(move |view, _, window, cx| {
                            view.focus(window, cx);
                            if view.ci.state.action_revision() != revision {
                                return;
                            }
                            view.ci.request_rerun(Rerun::All, cx);
                        }),
                    ),
                )
            })
            .when(has_failure, |el| {
                let ask = button(theme, "ci-fix-ask", labels::fix_ask(), !fix_sending);
                el.child(if fix_sending {
                    ask.text_color(hsla(theme.colors.faint))
                } else {
                    ask.on_click(cx.listener(move |view, _, window, cx| {
                        view.focus(window, cx);
                        if view.ci.state.action_revision() != revision {
                            return;
                        }
                        view.ci.request_fix(&view.repo, cx);
                    }))
                })
            })
    }
}

impl RoomiaApp {
    /// Handles Project pane events that interact with the room's running leader.
    pub(in crate::views) fn on_project_event(
        &mut self,
        event: &ProjectEvent,
        cx: &mut Context<Self>,
    ) {
        match event {
            ProjectEvent::SendCiFix {
                room,
                run_id,
                generation,
                prompt,
            } => {
                self.send_ci_fix(room.clone(), *run_id, *generation, prompt.clone(), cx);
            }
            ProjectEvent::DismissCiFix { room, request_id } => {
                let room = room.clone();
                let request_id = request_id.clone();
                cx.background_executor()
                    .spawn(async move {
                        let _ = memory_read::dismiss_leader_pick(&room, &request_id);
                    })
                    .detach();
            }
            ProjectEvent::SendCommitMessage {
                room,
                generation,
                prompt,
            } => {
                self.send_commit_message(room.clone(), *generation, prompt.clone(), cx);
            }
            ProjectEvent::DismissCommitMessage { room, request_id } => {
                self.dismiss_commit_message(room.clone(), request_id.clone(), cx);
            }
        }
    }

    fn update_ci_fix(
        &mut self,
        run_id: u64,
        generation: u64,
        next: FixStatus,
        cx: &mut Context<Self>,
    ) -> bool {
        self.project.update(cx, |project, cx| {
            project.apply_ci_fix_state(run_id, generation, next, cx)
        })
    }

    /// Sends a session-bound `leader_input` request asking the running leader to fix a failed CI
    /// run, reusing the same Claude / Codex delivery path as Memory's refresh flow.
    fn send_ci_fix(
        &mut self,
        room: PathBuf,
        run_id: u64,
        generation: u64,
        prompt: String,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self.leaders.get(&room).filter(|pane| pane.live()) else {
            self.update_ci_fix(
                run_id,
                generation,
                FixStatus::Unavailable {
                    run_id,
                    request_id: None,
                    reason: labels::fix_no_running().to_owned(),
                },
                cx,
            );
            return;
        };
        let program = pane.program.clone();
        let request_id = next_ci_fix_id(run_id);

        if program == CHAT_PROGRAM {
            let target = self.claude_target(&room);
            let has_transcript = pane
                .status
                .as_ref()
                .and_then(|status| status.transcript.as_ref())
                .is_some();
            let Some(target) = target.filter(|_| has_transcript) else {
                self.update_ci_fix(
                    run_id,
                    generation,
                    FixStatus::Unavailable {
                        run_id,
                        request_id: None,
                        reason: labels::fix_not_ready().to_owned(),
                    },
                    cx,
                );
                return;
            };
            cx.spawn(async move |this, cx| {
                let submit_room = room.clone();
                let submit_id = request_id.clone();
                let submitted = cx
                    .background_executor()
                    .spawn(async move {
                        memory_read::submit_leader_pick(&submit_room, &submit_id, target, &prompt)
                    })
                    .await;
                let req = match submitted {
                    Ok(req) => req,
                    Err(reason) => {
                        let _ = this.update(cx, |app, cx| {
                            app.update_ci_fix(
                                run_id,
                                generation,
                                FixStatus::Unavailable {
                                    run_id,
                                    request_id: None,
                                    reason,
                                },
                                cx,
                            );
                        });
                        return;
                    }
                };
                let submitted_id = req.id.clone();
                let delivered = this.update(cx, |app, cx| {
                    if !app.project.read(cx).ci_fix_is_current(run_id, generation) {
                        return Ok(false);
                    }
                    app.update_ci_fix(
                        run_id,
                        generation,
                        FixStatus::Sending {
                            run_id,
                            request_id: Some(submitted_id.clone()),
                        },
                        cx,
                    );
                    app.deliver_to_claude(&room, &submitted_id, cx)?;
                    Ok::<bool, &'static str>(true)
                });
                match delivered {
                    Ok(Ok(true)) => {}
                    Ok(Ok(false)) | Err(_) => return,
                    Ok(Err(reason)) => {
                        let dismiss_room = room.clone();
                        let dismiss_id = submitted_id.clone();
                        cx.background_executor()
                            .spawn(async move {
                                let _ =
                                    memory_read::dismiss_leader_pick(&dismiss_room, &dismiss_id);
                            })
                            .detach();
                        let _ = this.update(cx, |app, cx| {
                            app.update_ci_fix(
                                run_id,
                                generation,
                                FixStatus::Unavailable {
                                    run_id,
                                    request_id: None,
                                    reason: reason.to_owned(),
                                },
                                cx,
                            );
                        });
                        return;
                    }
                }
                Self::poll_ci_fix(this, cx, room, run_id, generation, submitted_id).await;
            })
            .detach();
            return;
        }

        if program == "codex" {
            let Some(wake_generation) = pane.wake_generation else {
                self.update_ci_fix(
                    run_id,
                    generation,
                    FixStatus::Unavailable {
                        run_id,
                        request_id: None,
                        reason: labels::fix_not_ready().to_owned(),
                    },
                    cx,
                );
                return;
            };
            cx.spawn(async move |this, cx| {
                let deliver_room = room.clone();
                let deliver_id = request_id.clone();
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        let (target, _) =
                            memory_read::codex_leader_target(&deliver_room, wake_generation)?;
                        let req = memory_read::submit_leader_pick(
                            &deliver_room,
                            &deliver_id,
                            target.clone(),
                            &prompt,
                        )?;
                        memory_read::deliver_codex_pick(&deliver_room, &req.id, &target)
                            .map_err(|error| error.to_string())
                    })
                    .await;
                let req = match outcome {
                    Ok(req) => req,
                    Err(reason) => {
                        let _ = this.update(cx, |app, cx| {
                            app.update_ci_fix(
                                run_id,
                                generation,
                                FixStatus::Unavailable {
                                    run_id,
                                    request_id: None,
                                    reason,
                                },
                                cx,
                            );
                        });
                        return;
                    }
                };
                let submitted_id = req.id.clone();
                let (next_state, should_poll) = match req.state {
                    LeaderInputState::Queued | LeaderInputState::Sending => (
                        FixStatus::Sending {
                            run_id,
                            request_id: Some(submitted_id.clone()),
                        },
                        true,
                    ),
                    LeaderInputState::Acknowledged => (
                        FixStatus::Sent {
                            run_id,
                            request_id: submitted_id.clone(),
                        },
                        false,
                    ),
                    LeaderInputState::Unavailable { reason } => (
                        FixStatus::Unavailable {
                            run_id,
                            request_id: Some(submitted_id.clone()),
                            reason,
                        },
                        false,
                    ),
                    LeaderInputState::Ambiguous { reason } => (
                        FixStatus::Ambiguous {
                            run_id,
                            request_id: submitted_id.clone(),
                            reason,
                        },
                        false,
                    ),
                };
                let keep_going = this.update(cx, |app, cx| {
                    app.update_ci_fix(run_id, generation, next_state, cx) && should_poll
                });
                if matches!(keep_going, Ok(true)) {
                    Self::poll_ci_fix(this, cx, room, run_id, generation, submitted_id).await;
                }
            })
            .detach();
            return;
        }

        self.update_ci_fix(
            run_id,
            generation,
            FixStatus::Unavailable {
                run_id,
                request_id: None,
                reason: labels::fix_unsupported(&program),
            },
            cx,
        );
    }

    async fn poll_ci_fix(
        this: gpui::WeakEntity<Self>,
        cx: &mut gpui::AsyncApp,
        room: PathBuf,
        run_id: u64,
        generation: u64,
        request_id: String,
    ) {
        loop {
            cx.background_executor().timer(CI_FIX_POLL).await;
            let still_current = this.update(cx, |app, cx| {
                app.project.read(cx).ci_fix_is_current(run_id, generation)
            });
            if !matches!(still_current, Ok(true)) {
                return;
            }
            let poll_room = room.clone();
            let poll_id = request_id.clone();
            let input_state = cx
                .background_executor()
                .spawn(async move { memory_read::leader_input_state(&poll_room, &poll_id) })
                .await;
            let (next_state, finished) = match input_state {
                Ok(LeaderInputState::Queued | LeaderInputState::Sending) => (
                    FixStatus::Sending {
                        run_id,
                        request_id: Some(request_id.clone()),
                    },
                    false,
                ),
                Ok(LeaderInputState::Acknowledged) => (
                    FixStatus::Sent {
                        run_id,
                        request_id: request_id.clone(),
                    },
                    true,
                ),
                Ok(LeaderInputState::Unavailable { reason }) => (
                    FixStatus::Unavailable {
                        run_id,
                        request_id: Some(request_id.clone()),
                        reason,
                    },
                    true,
                ),
                Ok(LeaderInputState::Ambiguous { reason }) => (
                    FixStatus::Ambiguous {
                        run_id,
                        request_id: request_id.clone(),
                        reason,
                    },
                    false,
                ),
                Err(reason) => (
                    FixStatus::Unavailable {
                        run_id,
                        request_id: Some(request_id.clone()),
                        reason,
                    },
                    true,
                ),
            };
            let updated = this.update(cx, |app, cx| {
                app.update_ci_fix(run_id, generation, next_state, cx)
            });
            if finished || !matches!(updated, Ok(true)) {
                return;
            }
        }
    }
}
