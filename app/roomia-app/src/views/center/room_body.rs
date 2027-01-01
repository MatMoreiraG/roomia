use super::*;
use crate::views::existing::WAITING_INSET;

impl RoomiaApp {
    /// The waiting state, centred: left, the Start control in the leader terminal's place; right,
    /// the room's facts and its unfinished jobs. A split pane stacks them.
    pub(super) fn room_body(
        &self,
        details: &RoomDetails,
        split: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let start = if details.existing.is_empty() {
            self.start_control(details, cx)
        } else {
            self.existing_control(details, cx)
        };

        let leader = match &details.leader {
            Leader::Configured { account, program } => words::leader_configured(account, program),
            Leader::None => words::leader_none_settings().to_owned(),
            Leader::Problem(problem) => words::leader_problem(problem),
        };
        let skipped = (!details.account_issues.is_empty()).then(|| {
            (
                words::not_read(),
                details
                    .account_issues
                    .iter()
                    .map(|(account, _)| account.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        });
        let facts = [
            (words::fact_workspace(), self.short(&details.workspace)),
            (words::fact_room_folder(), self.short(&details.room)),
            (words::fact_leader(), leader),
            (
                words::fact_profile(),
                details
                    .profile
                    .clone()
                    .unwrap_or_else(|| words::none().to_owned()),
            ),
            (
                words::fact_trusted(),
                if details.trusted {
                    words::yes()
                } else {
                    words::no()
                }
                .to_owned(),
            ),
            (
                words::fact_chairs(),
                words::chairs_busy_of_total(details.chairs_busy, details.chairs_total),
            ),
        ];
        let leader_tokens = details.leader_usage.map(|usage| {
            let value = |totals: TokenTotals| {
                words::leader_tokens(
                    &tokens(
                        totals
                            .input_tokens
                            .saturating_add(totals.cache_creation_input_tokens),
                    ),
                    &tokens(totals.cache_read_input_tokens),
                    &tokens(totals.output_tokens),
                )
            };
            [
                // Only the Claude Code status line records them; another CLI may be leading.
                Some((
                    words::fact_leader_tokens(),
                    words::claude_code_only().to_owned(),
                )),
                Some((words::fact_leader_session(), value(usage.session))),
                usage.session_share.summary().map(|share| {
                    (
                        roomia_i18n::t("center.fact_leader_quota", "Session quota use"),
                        share,
                    )
                }),
                Some((words::fact_leader_today(), value(usage.today))),
                Some((words::fact_leader_week(), value(usage.week))),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
        });
        // The column's width; a label wider than it stays on one line and pushes its value.
        let label_width = s.sidebar_width * 0.48;
        let issues = details
            .account_issues
            .iter()
            .map(|(account, error)| format!("{account}: {error}"))
            .collect::<Vec<_>>()
            .join("\n");
        let facts = div().flex().flex_col().children(
            facts
                .into_iter()
                .chain(leader_tokens.into_iter().flatten())
                .chain(skipped)
                .enumerate()
                .map(|(i, (label, value))| {
                    div()
                        .flex()
                        .gap(px(s.pad_small))
                        .py(px(s.small))
                        .text_size(px(s.text_label))
                        .when(i > 0, |el| {
                            el.border_t_1().border_color(hsla(c.line_soft))
                        })
                        .child(
                            div()
                                .min_w(px(label_width))
                                .flex_none()
                                .whitespace_nowrap()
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
                }),
        );

        let jobs_title = if details.jobs.is_empty() {
            words::no_unfinished_jobs().to_owned()
        } else {
            words::unfinished_jobs(details.jobs.len())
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

        // Equal columns side by side; their own height when stacked.
        let column = || {
            div()
                .min_w_0()
                .when(split, |el| el.w_full().flex_none())
                .when(!split, |el| el.flex_1())
        };
        let facts = column()
            .p(px(WAITING_INSET))
            .when_some(details.load_error.as_deref(), |el, error| {
                el.child(self.load_error_note(error).pb(px(s.pad_small)))
            })
            .child(facts)
            .when(!issues.is_empty(), |el| {
                el.child(
                    note(&theme, issues)
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad)),
                )
            })
            .child(jobs);

        div()
            .id("room-body")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .child(
                // Auto margins centre it, and leave its top reachable when it is too tall.
                div()
                    .m_auto()
                    .flex_none()
                    .w(gpui::relative(0.9))
                    .max_w(px(880.))
                    .py(px(s.pad))
                    .flex()
                    .items_center()
                    .gap(px(32.))
                    .when(split, |el| el.flex_col())
                    .child(column().child(start))
                    .child(facts),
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
                    .child(job.title.clone()),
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
}
