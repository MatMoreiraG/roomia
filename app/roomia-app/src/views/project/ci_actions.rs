//! Re-run actions (Re-run failed / Re-run all) with explicit inline confirmation, off-thread
//! execution via [`RemoteRequest`], stale-result dropping, and right-run refresh on completion.

use roomia_core::github::Rerun;

use super::{ci::ProjectCi, *};
use crate::{
    state::{
        project_ci::{CiResult, CiRun, RerunStatus},
        project_remote::RemoteRequest,
        project_repo::ProjectRepoState,
    },
    theme::Theme,
};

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
    pub fn running() -> &'static str {
        t("ci.rerun_running", "Re-running…")
    }
    pub fn succeeded() -> &'static str {
        t("ci.rerun_succeeded", "Re-run requested. Refreshing…")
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
}

impl ProjectCi {
    pub(super) fn request_rerun(&mut self, scope: Rerun, cx: &mut Context<ProjectView>) {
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
                view.ci.rerun_task = None;
                let Some(current_repo) = view.ci.repository.as_deref() else {
                    return;
                };
                let Some(result) = remote_result.into_current(&view.repo, current_repo) else {
                    return;
                };
                let succeeded = result.is_ok();
                if view.ci.state.apply_rerun(generation, run_id, scope, result) {
                    if succeeded {
                        view.ci.log_task = None;
                        view.ci.refresh_runs(&view.repo, cx);
                        if let Some((selected_id, jobs_gen)) = view.ci.state.reload_selected_jobs()
                        {
                            view.ci.load_jobs(&view.repo, selected_id, jobs_gen, cx);
                        }
                    }
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// Renders the footer action bar for the selected run (Re-run failed / Re-run all with
    /// inline confirmation and status feedback).
    pub(super) fn render_actions_bar(
        &self,
        theme: &Arc<Theme>,
        run: &CiRun,
        cx: &mut Context<ProjectView>,
    ) -> Div {
        let s = &theme.sizes;
        let c = &theme.colors;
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
                                cx.listener(|view, _, window, cx| {
                                    view.focus(window, cx);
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
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .when(has_failure, |el| {
                el.child(
                    button(theme, "ci-rerun-failed", labels::rerun_failed(), false).on_click(
                        cx.listener(|view, _, window, cx| {
                            view.focus(window, cx);
                            view.ci.request_rerun(Rerun::Failed, cx);
                        }),
                    ),
                )
            })
            .child(
                button(theme, "ci-rerun-all", labels::rerun_all(), false).on_click(cx.listener(
                    |view, _, window, cx| {
                        view.focus(window, cx);
                        view.ci.request_rerun(Rerun::All, cx);
                    },
                )),
            )
    }
}
