use roomia_core::jobs::Status;

use super::*;

/// Bars of a working chair's waveform.
const WAVE_BARS: usize = 12;

impl RoomiaApp {
    /// `toggle` raises the chairs; it ends the card's head.
    pub(super) fn chairs_strip(
        &self,
        room: Option<&Path>,
        toggle: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let details = room.and_then(|room| self.pane_details(room));
        let (meta, body, body_height) = match details {
            Some(Details::Ready(details)) => {
                let testing = details
                    .chairs
                    .iter()
                    .filter(|chair| chair.job.as_ref().is_some_and(JobLine::testing))
                    .count();
                let review = details
                    .chairs
                    .iter()
                    .filter(|chair| {
                        chair
                            .job
                            .as_ref()
                            .is_some_and(|job| job.state == JobState::Review)
                    })
                    .count();
                let mut meta = chairs_meta(
                    &details.name,
                    details.chairs_total,
                    details.chairs_busy,
                    testing,
                    review,
                );
                if details.unread > 0 {
                    meta.push_str(&words::unread_suffix(details.unread));
                }
                let row_height = if details.chairs.iter().any(|chair| chair.job.is_some()) {
                    s.busy_chair_height()
                } else {
                    s.free_chair_height()
                };
                let foreign = self
                    .center
                    .busy_elsewhere
                    .iter()
                    .filter(|chair| chair.room != details.room);
                let tile_count = details.chairs.len() + foreign.clone().count();
                let body = if tile_count == 0 {
                    self.chairs_note(words::no_chairs_configured())
                } else {
                    let tile = || {
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .h(px(row_height))
                            .min_w(px(s.chair_min_width))
                    };
                    div()
                        .id(SharedString::from(format!(
                            "chairs-{}",
                            details.room.display()
                        )))
                        .w_full()
                        .min_w_0()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .flex_none()
                                .min_w_0()
                                .gap(px(s.icon_gap))
                                .children(details.chairs.iter().map(|chair| {
                                    tile().child(self.chair(
                                        &details.room,
                                        &details.workspace,
                                        chair,
                                        cx,
                                    ))
                                }))
                                .children(
                                    foreign
                                        .map(|chair| tile().child(self.foreign_chair(chair, cx))),
                                ),
                        )
                        .into_any_element()
                };
                let mut body_height = s.chair_tiles_height(tile_count, row_height);
                let body = match details.load_error.as_deref() {
                    Some(error) => {
                        let error_height = s.free_chair_height() * 2.0;
                        body_height += error_height;
                        div()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                self.load_error_note(error)
                                    .id("chairs-load-error")
                                    .flex_none()
                                    .max_h(px(error_height))
                                    .overflow_y_scroll(),
                            )
                            .child(body)
                            .into_any_element()
                    }
                    None => body,
                };
                (meta, body, body_height)
            }
            Some(Details::Failed(error)) => {
                let body_height = s.busy_chair_height() + s.free_chair_height();
                let body = self
                    .load_error_note(error)
                    .id("chairs-load-error")
                    .max_h(px(body_height))
                    .overflow_y_scroll()
                    .into_any_element();
                (String::new(), body, body_height)
            }
            _ => {
                let text = if room.is_some() {
                    words::reading_room()
                } else {
                    words::select_room_chairs()
                };
                (String::new(), self.chairs_note(text), s.free_chair_height())
            }
        };
        card(
            theme,
            self.pane_tint(room, details),
            card_head(theme, words::fact_chairs(), meta).children(toggle),
            body,
        )
        // The height follows the content: one row of chairs, more only when they wrap.
        // `body_height` is the most it grows before the body scrolls.
        .flex_none()
        .max_h(px(s.card_height_with_body(body_height)))
    }

    fn foreign_chair(&self, chair: &BusyChair, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let mut name = self.room_name(&chair.room);
        if let Some(hint) = self
            .shell
            .list
            .position(&chair.room)
            .and_then(|index| self.shell.list.rows[index].hint.as_deref())
        {
            name.push_str(&format!(" ({hint})"));
        }
        let label = format!("{name} #{} · {}", chair.number, chair.agent);
        let identity = format!(
            "{} #{} · {}",
            self.short(&chair.room),
            chair.number,
            chair.agent
        );
        let messages = self.chat_recent(&chair.room, &chair.job_id, chat_preview::HOVER_MESSAGES);
        let (room, job_id) = (chair.room.clone(), chair.job_id.clone());
        let origin = self.shown_tab();
        div()
            .id(SharedString::from(format!(
                "foreign-chair-{}-{}",
                chair.room.display(),
                chair.number
            )))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_chat(room.clone(), job_id.clone(), origin, cx);
            }))
            .h(px(s.free_chair_height()))
            .px(px(s.pad_small))
            .rounded(px(theme.radii.chair))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .bg(hsla(theme.colors.raised))
            .line_height(px(s.chair_line_height()))
            .text_size(px(s.text_label))
            .text_color(hsla(theme.colors.muted))
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .tooltip(chat_preview::balloon(
                identity,
                messages,
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .child(label)
    }

    /// Why the room cannot be read. The error names the file it came from.
    pub(super) fn load_error_note(&self, error: &str) -> Div {
        let theme = &self.theme;
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .text_size(px(theme.sizes.text_label))
            .text_color(hsla(theme.colors.bad))
            .child(words::room_unreadable())
            .child(error.to_owned())
            .child(
                div()
                    .text_color(hsla(theme.colors.muted))
                    .child(words::restart_if_updated()),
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

    fn chair(
        &self,
        room: &Path,
        workspace: &Path,
        chair: &Chair,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (glyph, icon_color) = agent_icon::chair_icon(
            chair.job.as_ref().map(|job| job.program.as_str()),
            chair.job.as_ref().map(|job| job.state),
            theme,
        );
        // The colour comes from the chair's state; the glyph follows the theme's icon style.
        let glyph = chair.job.as_ref().map_or(glyph, |job| {
            ChairGlyph::Agent(icon_style::icon(theme, &job.agent, &job.program))
        });
        let base = div()
            .flex_none()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.chair))
            .overflow_hidden()
            .bg(hsla(c.raised))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .text_size(px(s.text_label))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap();
        let content = div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .px(px(s.pad_small))
            .py(px(s.tiny));
        let Some(job) = &chair.job else {
            return base
                .h(px(s.free_chair_height()))
                .opacity(theme.opacity.free_chair)
                .child(
                    content
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
                        .child(words::chair_number(chair.number))
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.faint))
                                .child(words::chair_free()),
                        ),
                )
                .into_any_element();
        };
        let (fg, _) = state_colors(theme, job.state);
        let chair_group = SharedString::from(format!("chair-{}", chair.number));
        // A finished job stays until another job takes the chair: its result and final
        // duration replace the clock, and nothing on the tile moves.
        let finished = matches!(job.state, JobState::Finished(_));
        // The estimate is for the agent's work; a merge past it keeps the merging colour.
        let merging = matches!(job.state, JobState::Review | JobState::Merging);
        let over = !finished
            && !merging
            && job
                .estimate_minutes
                .is_some_and(|minutes| job.elapsed_seconds as f64 > minutes * 60.0);
        let progress = job
            .estimate_minutes
            .filter(|minutes| !finished && !merging && *minutes > 0.0)
            .map(|minutes| (job.elapsed_seconds as f64 / (minutes * 60.0)).clamp(0.0, 1.0) as f32);
        // Model and effort say what is working now, so a finished job no longer shows them.
        let model = job.model.as_deref().filter(|_| !finished).map(display_name);
        let effort = job.effort.filter(|_| !finished).map(|effort| {
            if model.is_some() {
                format!(" · {}", effort.name())
            } else {
                effort.name().to_owned()
            }
        });
        // The phase of a job waiting for review says more than the state's word.
        let status = job
            .phase
            .as_deref()
            .filter(|phase| job.state == JobState::Review && !phase.is_empty())
            .unwrap_or_else(|| job.state_text())
            .to_owned();
        let status_color = if over {
            c.warn
        } else if job.testing() || job.state == JobState::Review {
            c.muted
        } else {
            fg
        };
        // The characters that fit on a line of the narrowest tile.
        let indent = 2.0 * (s.pad_small + s.card_border_width);
        let chars = chat_preview::activity_chars(s.chair_min_width, s.text_small, indent);
        // The hover also says the plan and what the agent is doing right now.
        let mut hover_identity =
            chat_preview::identity(job, job.model.as_deref().map(display_name));
        if let Some(plan) = plan_label::plan_label(&job.agent, Some(&job.program)) {
            hover_identity.push_str(&format!(" · {plan}"));
        }
        if !finished && !merging {
            let activity = self.chat_activity(room, &job.id, usize::MAX);
            let activity = if activity.is_empty() {
                job.progress.clone().unwrap_or_default()
            } else {
                activity
            };
            if !activity.is_empty() {
                let activity =
                    without_checkout(&activity, &job.folder, workspace, self.home.as_deref());
                hover_identity.push_str(&format!(" · {}", plain(&activity)));
            }
        }
        let focused = self.shell.selected() == Some(room);
        let running = focused && self.jobs.running.as_deref() == Some(job.id.as_str());
        let command_error = focused
            .then(|| self.jobs.command_error(&job.id, Instant::now()))
            .flatten();
        let action = chair_x::action(job.state);
        let asking =
            focused && action == Some(JobCommand::Cancel) && self.chair_prompt.asks(&job.id);
        // A command on its way, or its error, takes the status line.
        let notice = if running {
            Some(match action {
                Some(JobCommand::Dismiss) => words::freeing_chair().to_owned(),
                _ => words::cancelling().to_owned(),
            })
        } else {
            command_error.map(|error| {
                let line = error.lines().next().unwrap_or(error);
                let line = without_checkout(line, &job.folder, workspace, self.home.as_deref());
                clip_words(&plain(&line), chars)
            })
        };
        // Bars that move while the job is worked on or merged; a tick once it is done.
        let mark = match job.state {
            JobState::Working | JobState::Merging => {
                Some(self.waveform(chair.number, if over { c.warn } else { fg }))
            }
            JobState::Finished(Status::Done) => Some(
                div()
                    .flex_none()
                    .text_color(hsla(fg))
                    .child("✓")
                    .into_any_element(),
            ),
            _ => None,
        };
        // Hidden until the pointer is over the tile; it overlays the right edge, so nothing moves.
        let x = action.filter(|_| !asking && !running).map(|action| {
            let (id, state) = (job.id.clone(), job.state);
            let room = room.to_owned();
            let tip = match action {
                JobCommand::Cancel => words::cancel_job_tip(),
                JobCommand::Dismiss => words::clear_chair_tip(),
            };
            div()
                .id(SharedString::from(format!("chair-x-{}", job.id)))
                .absolute()
                .top(px(s.tiny))
                .right(px(s.tiny))
                .size(px(s.chair_line_height()))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(theme.radii.button))
                .bg(hsla(c.raised))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .invisible()
                .group_hover(chair_group.clone(), |style| style.visible())
                .hover(|style| style.bg(hsla(c.hover)))
                .tooltip(wrapped_tip(
                    tip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .child(icon(Icon::Close, s.icon_small * 0.8, c.muted))
                .on_click(cx.listener(move |this, _, _, cx| {
                    // The tile under it opens the chat; this click is only the cancel.
                    cx.stop_propagation();
                    if this.shell.selected() == Some(room.as_path())
                        && let Some(command) = this.chair_prompt.press(&id, state)
                    {
                        this.run_job_command(command, &id, cx);
                    }
                    cx.notify();
                }))
        });
        let (job_text, tooltip) = chair_job_text(
            &job.title,
            &job.folder,
            workspace,
            self.home.as_deref(),
            s.chair_folder_chars,
        );
        let line = || {
            div()
                .flex_none()
                .h(px(s.chair_line_height()))
                .flex()
                .items_center()
                .gap(px(s.small))
                .min_w_0()
                .overflow_hidden()
        };
        let name = line()
            .gap(px(s.icon_gap))
            .child(chair_glyph(theme, glyph, s.icon_small, icon_color))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(job.agent.clone()),
            )
            .when_some(job.role.clone(), |el, role| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.faint))
                        .child(role),
                )
            })
            .when_some(mark, |el, mark| {
                el.child(div().flex_none().ml_auto().child(mark))
            });
        let task = div().flex_none().min_w_0().child(
            div()
                .id(SharedString::from(format!(
                    "chair-job-{}-{}",
                    self.shell.selection, job.id
                )))
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(s.text_small))
                .text_color(hsla(c.text))
                .tooltip(wrapped_tip(
                    tooltip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .when(
                    finished || !theme.motion.chair_marquee || !super::motion::moving(),
                    |el| el.text_ellipsis().child(job_text.clone()),
                )
                .when(
                    !finished && theme.motion.chair_marquee && super::motion::moving(),
                    |el| {
                        el.child(marquee::line(
                            job_text.into(),
                            theme,
                            self.motion_frame.clone(),
                        ))
                    },
                ),
        );
        let state = line().text_size(px(s.text_small));
        let state = match notice {
            Some(notice) => state
                .text_color(hsla(if command_error.is_some() {
                    c.bad
                } else {
                    c.faint
                }))
                .child(notice),
            None => state
                .child(
                    div()
                        .size(px(s.tint_dot))
                        .flex_none()
                        .rounded_full()
                        .bg(hsla(fg)),
                )
                .child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_color(hsla(status_color))
                        .child(status),
                )
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .text_color(hsla(c.faint))
                        .when_some(model, |el, model| {
                            el.child(
                                div()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .child(model),
                            )
                        })
                        .when_some(effort, |el, effort| {
                            el.child(div().flex_none().child(effort))
                        }),
                )
                .child(
                    div()
                        .flex_none()
                        .font(self.fonts.mono.clone())
                        .text_color(hsla(status_color))
                        .child(if finished {
                            duration(job.elapsed_seconds)
                        } else {
                            clock(job.elapsed_seconds)
                        }),
                ),
        };
        base.h(px(s.busy_chair_height()))
            .relative()
            .group(chair_group)
            .hover(|style| style.border_color(hsla(c.accent_2)))
            .child(
                content
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(name)
                    .when(asking, |el| el.child(self.chair_question(room, job, cx)))
                    .when(!asking, |el| el.child(task).child(state)),
            )
            .when_some(x, |el, x| el.child(x))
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
            .id(SharedString::from(format!("chair-tile-{}", job.id)))
            .cursor_pointer()
            // While the cancel question shows, a click on the tile must not open the chat.
            .when_some(
                chat_preview::opens_chat(Some(job)).filter(|_| !asking),
                |el, job_id| {
                    let (room, job_id) = (room.to_owned(), job_id.to_owned());
                    let origin = self.shown_tab();
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.open_chat(room.clone(), job_id.clone(), origin, cx);
                    }))
                },
            )
            .tooltip(chat_preview::balloon(
                hover_identity,
                self.chat_recent(room, &job.id, chat_preview::HOVER_MESSAGES),
                theme.clone(),
                self.fonts.ui.clone(),
            ))
            .into_any_element()
    }

    /// The bars beside a working chair's name. They move only where repeating animations may run
    /// (`motion::pulsing`), and stand still elsewhere.
    fn waveform(&self, seed: usize, color: Color) -> AnyElement {
        let theme = &self.theme;
        let height = theme.sizes.chair_line_height() * 0.8;
        let period = Duration::from_millis(theme.motion.merge_pulse_ms.max(1)).as_secs_f64();
        let frame = self.motion_frame.clone();
        let moving = super::motion::pulsing();
        let color = hsla(color);
        // Each bar is 1.65 wide, 3 apart.
        div()
            .id(ElementId::NamedInteger("chair-wave".into(), seed as u64))
            .flex_none()
            .w(px(WAVE_BARS as f32 * 3.0))
            .h(px(height))
            .child(
                canvas(
                    |_, window, cx| {
                        let start = window.use_keyed_state("start", cx, |_, _| Instant::now());
                        *start.read(cx)
                    },
                    move |bounds, start, window, _| {
                        if bounds.is_empty() || !bounds.intersects(&window.content_mask().bounds) {
                            return;
                        }
                        let now = Instant::now();
                        let elapsed = now.duration_since(start).as_secs_f64();
                        let ease = pulsating_between(0.35, 1.0);
                        for bar in 0..WAVE_BARS {
                            let i = bar as f32;
                            let seed = seed as f32;
                            let shape = (i * 1.74 + seed).sin() * (i * 0.28 + seed).cos();
                            let mut tall = height * (3.0 + 14.0 * shape.abs()) / 17.0;
                            if moving {
                                let phase = (elapsed / period + f64::from(i) * 0.11) % 1.0;
                                tall *= ease(phase as f32);
                            }
                            let origin =
                                bounds.origin + point(px(i * 3.0), px((height - tall) * 0.5));
                            window.paint_quad(
                                fill(
                                    gpui::Bounds {
                                        origin,
                                        size: size(px(1.65), px(tall)),
                                    },
                                    color,
                                )
                                .corner_radii(px(0.8)),
                            );
                        }
                        if moving && window.is_visible() {
                            frame.painted(now + MOTION_FRAME);
                        }
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// "Cancel this job?" with Cancel job / Keep, in the two lines under the agent's name.
    fn chair_question(&self, room: &Path, job: &JobLine, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let small_button = |id: String, label: &'static str, colour: Color| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .h(px(s.chair_line_height()))
                .px(px(s.small))
                .flex()
                .items_center()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .text_size(px(s.text_small))
                .text_color(hsla(colour))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label)
        };
        let (room, id, state) = (room.to_owned(), job.id.clone(), job.state);
        div()
            .flex_none()
            .flex()
            .flex_col()
            .text_size(px(s.text_small))
            .child(
                div()
                    .h(px(s.chair_line_height()))
                    .text_color(hsla(c.text))
                    .child(words::cancel_job_question()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(
                        small_button(
                            format!("chair-cancel-{id}"),
                            words::cancel_job_button(),
                            c.bad,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.shell.selected() == Some(room.as_path())
                                && let Some(command) = this.chair_prompt.confirm(&id, state)
                            {
                                this.run_job_command(command, &id, cx);
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        small_button(
                            format!("chair-keep-{}", job.id),
                            words::keep_job_button(),
                            c.text,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.chair_prompt.keep();
                            cx.notify();
                        })),
                    ),
            )
    }
}

/// The Chairs card title. Every held chair counts as working, and those waiting for review or
/// testing are named: `sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)`.
fn chairs_meta(
    name: &str,
    chairs_total: usize,
    chairs_busy: usize,
    testing: usize,
    review: usize,
) -> String {
    let meta = words::chairs_meta(name, chairs_total, chairs_busy);
    let mut phases = Vec::new();
    if review > 0 {
        phases.push(words::chairs_waiting_review(review));
    }
    if testing > 0 {
        phases.push(words::chairs_testing(testing));
    }
    if phases.is_empty() {
        return meta;
    }
    format!("{meta} ({})", phases.join(", "))
}

#[cfg(test)]
mod pane_tests {
    use super::*;

    #[test]
    fn chairs_title_names_how_many_chairs_are_testing() {
        // Without a testing or review chair the title has no suffix.
        assert_eq!(
            chairs_meta("sala", 4, 0, 0, 0),
            "sala · 4 chairs · 0 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 0, 0),
            "sala · 4 chairs · 2 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 0),
            "sala · 4 chairs · 2 working (1 testing)"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 1),
            "sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)"
        );
    }
}
