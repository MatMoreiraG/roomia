use super::*;
use crate::views::widgets::pressable;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PaneMode {
    Single,
    Split,
    Strip,
}

impl RoomiaApp {
    /// The account of the leader running for `room`: this app's live pane, else one running
    /// elsewhere.
    pub(in crate::views) fn active_leader_account<'a>(
        &'a self,
        room: &Path,
        details: Option<&'a Details>,
    ) -> Option<&'a String> {
        self.leaders
            .get(room)
            .filter(|pane| pane.live())
            .map(|pane| &pane.launch.account)
            .or_else(|| match details {
                Some(Details::Ready(details)) => {
                    details.existing.first().map(|other| &other.record.account)
                }
                _ => None,
            })
    }

    pub(super) fn pane_tint(&self, room: Option<&Path>, details: Option<&Details>) -> Color {
        if let Some(pane) = room.and_then(|room| self.leaders.get(room)) {
            return self.theme.tint(&pane.program);
        }
        match details {
            Some(Details::Ready(details)) => match &details.leader {
                Leader::Configured { program, .. } => self.theme.tint(program),
                _ => self.theme.colors.neutral,
            },
            _ => self.theme.colors.neutral,
        }
    }

    fn session_options(&self) -> gpui::Stateful<Div> {
        let theme = &self.theme;
        let button = div()
            .id("session-options")
            .flex()
            .flex_none()
            .size(px(24.0))
            .items_center()
            .justify_center()
            .gap(px(2.0))
            .rounded(px(theme.radii.button))
            .tooltip(wrapped_tip(
                roomia_i18n::t("leader_chat.options", "Leader options").into(),
                theme.clone(),
                self.fonts.ui.clone(),
                theme.sizes.chair_tooltip_width,
            ))
            .children((0..3).map(|_| {
                div()
                    .size(px(3.))
                    .rounded_full()
                    .bg(hsla(theme.colors.muted))
            }));
        pressable(button, theme, theme.radii.button)
    }

    pub(super) fn pane(
        &self,
        room: Option<&Path>,
        mode: PaneMode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let split = mode == PaneMode::Split;
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let Some(selected) = room else {
            let no_rooms = self.shell.index_loaded() && self.shell.entries().is_empty();
            return div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(s.icon_gap))
                .text_color(hsla(c.faint))
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(c.muted))
                        .child(words::no_room_selected()),
                )
                .child(if no_rooms {
                    words::no_rooms_hint()
                } else {
                    words::no_room_hint()
                })
                .child(self.room_start_buttons(cx))
                .into_any_element();
        };
        let focused = self.shell.selected() == room;
        let details = self.pane_details(selected);
        let tint = self.pane_tint(room, details);
        let lead = self.leader_state(selected);
        let row = self
            .shell
            .list
            .position(selected)
            .map(|ix| &self.shell.list.rows[ix]);
        let ready = match details {
            Some(Details::Ready(details)) => Some(&**details),
            _ => None,
        };
        let busy = ready.map_or_else(
            || row.map_or(0, |row| row.working),
            |details| details.chairs_busy,
        );
        let name = ready
            .map(|details| details.name.clone())
            .or_else(|| row.map(|row| row.name.clone()))
            .unwrap_or_else(|| selected.display().to_string());
        let terminal = self.leaders.get(selected);
        let other = ready.and_then(|details| details.existing.first());
        let elsewhere = other.is_some() || row.is_some_and(|row| row.leaders > 0);
        let running = row.is_some_and(|row| row.running) || elsewhere || lead == Some(true);
        let active_account = self.active_leader_account(selected, details);
        let leader: SharedString = active_account
            .or_else(|| terminal.map(|pane| &pane.launch.account))
            .map(|account| account.clone().into())
            .unwrap_or_else(|| match ready.map(|details| &details.leader) {
                Some(Leader::Configured { account, .. }) => account.clone().into(),
                Some(Leader::None) if !elsewhere => words::no_leader_set().into(),
                Some(Leader::Problem(_)) if !elsewhere => words::leader_unreadable().into(),
                _ => "".into(),
            });
        let folder = ready
            .map(|details| self.short(&details.workspace))
            .unwrap_or_else(|| self.short(selected));

        let focus_pane = || {
            let room = selected.to_owned();
            cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                if matches!(event.button, MouseButton::Left | MouseButton::Middle)
                    && this.center.close_prompt.is_none()
                    && this.shell.selected() != Some(room.as_path())
                    && let Some(mut layout) = this.center.layout.clone()
                    && layout.focus_room(&room)
                {
                    this.activate_pane_layout(layout, window, cx);
                }
            })
        };
        let (focus_header, focus_body) = (focus_pane(), focus_pane());
        let program = terminal.map(|pane| pane.program.as_str()).or_else(|| {
            match ready.map(|details| &details.leader) {
                Some(Leader::Configured { program, .. }) => Some(program.as_str()),
                _ => None,
            }
        });
        let head_content = div()
            .id("leader-identity")
            .flex()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .items_center()
            .gap(px(9.))
            .when(mode == PaneMode::Strip, |el| {
                el.cursor_pointer()
                    .tooltip(wrapped_tip(
                        words::expand_leader().into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.close_chat(cx)))
            })
            .when_some(program, |el, program| {
                el.child(draw_agent_icon(
                    icon_style::icon(&theme, leader.as_ref(), program),
                    20.,
                    tint,
                ))
            })
            .child(
                div()
                    .min_w_0()
                    .max_w(relative(0.55))
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(15.))
                    .child(name),
            )
            .when(running, |el| {
                el.child(tint_dot(&theme, c.good, true).shadow(vec![
                    BoxShadow::new(px(0.), px(0.), hsla(c.good.alpha(0.10))).spread_radius(px(3.)),
                ]))
                .child(
                    div()
                        .flex_none()
                        .text_size(px(11.))
                        .text_color(hsla(c.good))
                        .child(roomia_i18n::t("center.live", "Live")),
                )
            })
            .when(split && busy > 0, |el| {
                el.child(pill(
                    &theme,
                    words::busy_pill(busy),
                    c.warn,
                    c.warn.alpha(theme.opacity.pill_soft),
                ))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(hsla(c.faint))
                    .child(folder),
            );

        let session = |cx: &mut Context<Self>| {
            let leader_control = self
                .switching
                .get(selected)
                .zip(terminal)
                .map(|(switch, pane)| {
                    self.switching_control(selected, &pane.launch.account, switch.phase, cx)
                })
                .or_else(|| {
                    terminal
                        .filter(|pane| pane.live() && self.theme.layout.shows_card("switch_leader"))
                        .and_then(|_| {
                            ready
                                .filter(|details| {
                                    details.existing.is_empty() && details.lead_choices.len() > 1
                                })
                                .and_then(|details| {
                                    active_account.map(|current| {
                                        self.leader_switch_control(details, current, focused, cx)
                                    })
                                })
                        })
                })
                .unwrap_or_else(|| {
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(hsla(c.muted))
                        .child(leader.clone())
                });
            div()
                .flex()
                .flex_col()
                .gap(px(s.icon_gap))
                .p(px(s.pad_small))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(leader_control)
                        .children(self.leader_more_button(selected, cx)),
                )
                .map(|el| {
                    if let Some(pane) = terminal.filter(|pane| pane.live()) {
                        let wake_tip = words::wake_tip(
                            &pane.program,
                            pane.wake_unavailable.is_some(),
                            pane.wake_delivery,
                        );
                        let wake_id = format!("wake-state-{}", selected.display());
                        el.child(
                            leader_status(&theme, pane.status.as_ref())
                                .id(SharedString::from(wake_id))
                                .tooltip(wrapped_tip(
                                    wake_tip.into(),
                                    theme.clone(),
                                    self.fonts.ui.clone(),
                                    s.chair_tooltip_width,
                                )),
                        )
                        .when(pane.idle_mail_shown, |el| {
                            let id = format!("idle-mail-{}", selected.display());
                            el.child(
                                pill(
                                    &theme,
                                    words::idle_mail(),
                                    c.warn,
                                    c.warn.alpha(theme.opacity.pill_soft),
                                )
                                .id(SharedString::from(id))
                                .tooltip(wrapped_tip(
                                    words::idle_mail_tip().into(),
                                    theme.clone(),
                                    self.fonts.ui.clone(),
                                    s.chair_tooltip_width,
                                )),
                            )
                        })
                        .when(pane.wake_pending, |el| {
                            el.child(pill(
                                &theme,
                                words::wake_pending(),
                                c.muted,
                                c.muted.alpha(theme.opacity.pill_soft),
                            ))
                        })
                        .when_some(
                            match (&pane.wake_unavailable, &pane.wake_failure) {
                                (Some(reason), _) => {
                                    Some((words::wake_unavailable(), reason.clone()))
                                }
                                (None, Some(reason)) => {
                                    Some((words::wake_failed(), words::wake_failed_tip(reason)))
                                }
                                (None, None) => None,
                            },
                            |el, (label, tip)| {
                                let id = format!("wake-failed-{}", selected.display());
                                el.child(
                                    pill(
                                        &theme,
                                        label,
                                        c.bad,
                                        c.bad.alpha(theme.opacity.pill_soft),
                                    )
                                    .id(SharedString::from(id))
                                    .tooltip(wrapped_tip(
                                        tip.into(),
                                        theme.clone(),
                                        self.fonts.ui.clone(),
                                        s.chair_tooltip_width,
                                    )),
                                )
                            },
                        )
                    } else if elsewhere {
                        el.child(pill(
                            &theme,
                            words::leader_running_elsewhere(),
                            c.warn,
                            c.warn.alpha(theme.opacity.pill_soft),
                        ))
                    } else if let Some(exit) = terminal.and_then(|pane| pane.exit.as_ref()) {
                        el.child(pill(
                            &theme,
                            words::leader_exit(&super::terminal::exit_text(exit)),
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
                                .child(words::no_live_jobs()),
                        )
                    } else {
                        el
                    }
                })
        };
        let menu_room = selected.to_owned();
        let options = self
            .session_options()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.center.session_menu = Some(menu_room.clone());
                cx.notify();
            }));
        let head = div()
            .relative()
            .h(px(s.pane_head_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .when(split, |el| el.capture_any_mouse_down(focus_header))
            .text_size(px(s.text_small))
            .child(head_content)
            .child(self.leader_view_button(
                selected,
                terminal.map(|pane| pane.program.as_str()),
                cx,
            ))
            .child(options)
            .when(
                self.center.session_menu.as_deref() == Some(selected)
                    && (mode == PaneMode::Strip || self.raised_chair().is_none()),
                |el| {
                    let close_room = selected.to_owned();
                    let minimize_room = selected.to_owned();
                    let menu = crate::views::widgets::menu_surface(&theme)
                        .id("leader-session-menu")
                        .absolute()
                        .top(relative(1.))
                        .right_0()
                        .occlude()
                        .child(session(cx))
                        .when(split, |menu| {
                            menu.child(
                                div()
                                    .flex()
                                    .gap(px(s.icon_gap))
                                    .child(
                                        button(
                                            &theme,
                                            "minimize-pane",
                                            words::minimize_pane(),
                                            false,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _, window, cx| {
                                                this.center.session_menu = None;
                                                this.minimize_pane(&minimize_room, window, cx);
                                            }),
                                        ),
                                    )
                                    .child(
                                        button(&theme, "close-pane", words::close_pane(), false)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.center.session_menu = None;
                                                this.request_close_pane(&close_room, window, cx);
                                            })),
                                    ),
                            )
                        })
                        .when(mode == PaneMode::Single, |menu| {
                            menu.child(
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.faint))
                                    .child(words::last_pane_stays_open()),
                            )
                        });
                    el.child(deferred(menu).with_priority(1))
                },
            );
        if mode == PaneMode::Strip {
            return head.into_any_element();
        }

        let body: AnyElement = if self.shows_planning(selected) {
            self.planning_view(selected, cx)
        } else {
            let mut last_session = None;
            let mut show_terminal = true;
            if let Some(Details::Ready(details)) = details {
                last_session = details.last_session.as_ref();
                show_terminal = self.switching.contains_key(selected)
                    || self.leader_state(selected) == Some(true)
                    || details.existing.is_empty();
            }
            let terminal_body = show_terminal
                .then(|| self.terminal_body(selected, last_session, cx))
                .flatten();
            match (terminal_body, details) {
                (Some(terminal), _) => terminal,
                (None, None | Some(Details::Loading)) => note(&theme, words::reading_room())
                    .px(px(s.pad))
                    .into_any_element(),
                (None, Some(Details::Failed(error))) => {
                    self.load_error_note(error).p(px(s.pad)).into_any_element()
                }
                (None, Some(Details::Ready(details))) => {
                    self.room_body(details, split, cx).into_any_element()
                }
            }
        };
        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .when(split, |el| el.capture_any_mouse_down(focus_body))
            .child(body);
        // The room fade runs only while motion is allowed (not Light, not reduce motion)
        // and just after a room selection.
        let body: AnyElement = if !split && self.selection_plays() {
            body.with_animation(
                ElementId::NamedInteger("pane".into(), self.shell.selection),
                Animation::new(Duration::from_millis(theme.motion.select_ms))
                    .with_easing(ease_in_out),
                |el, t| el.opacity(t),
            )
            .into_any_element()
        } else {
            body.into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .when(split, |el| {
                el.border_1()
                    .border_color(hsla(c.accent_2.alpha(if focused { 0.45 } else { 0.0 })))
            })
            .child(head)
            .children(
                self.center
                    .close_prompt
                    .as_ref()
                    .filter(|prompt| prompt.room == selected)
                    .map(|prompt| self.pane_close_bar(prompt, busy, cx)),
            )
            .child(body)
            .into_any_element()
    }

    fn pane_close_bar(&self, prompt: &PaneClosePrompt, busy: usize, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let [remove, end] = prompt.choices;
        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .text_size(px(s.text_small))
            .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                this.dismiss_pane_close(window, cx);
                cx.stop_propagation();
            }))
            .when_some(pane_close_warning(busy), |el, warning| {
                el.child(div().text_color(hsla(c.warn)).child(warning))
            })
            .when_some(prompt.error.clone(), |el, error| {
                el.child(div().text_color(hsla(c.bad)).child(error))
            })
            .map(|el| {
                if prompt.ending {
                    el.child(words::ending_session())
                } else {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(s.small))
                            .child(button(theme, "remove-pane", remove, false).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.confirm_pane_close(false, window, cx);
                                }),
                            ))
                            .child(
                                button(theme, "end-pane-session", end, false)
                                    .text_color(hsla(c.bad))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.confirm_pane_close(true, window, cx);
                                    })),
                            ),
                    )
                }
            })
    }
}

pub(super) struct PaneClosePrompt {
    pub(super) room: PathBuf,
    pub(super) choices: [&'static str; 2],
    pub(super) ending: bool,
    pub(super) error: Option<String>,
}

pub(super) fn pane_close_choices(has_session: bool) -> Option<[&'static str; 2]> {
    has_session.then_some([words::remove_from_layout(), words::end_session()])
}

fn pane_close_warning(busy: usize) -> Option<String> {
    let chairs = match busy {
        0 => return None,
        1 => words::one_chair_working().to_owned(),
        _ => words::chairs_working(busy),
    };
    Some(words::end_session_warning(&chairs))
}

fn leader_status(theme: &Theme, status: Option<&LeaderStatus>) -> Div {
    let c = &theme.colors;
    let s = &theme.sizes;
    let Some(status) = status else {
        return div()
            .text_color(hsla(c.muted))
            .child(words::waiting_for_data());
    };
    let identity = match (&status.model, &status.effort) {
        (Some(model), Some(effort)) => Some(format!("{} · {effort}", display_name(model))),
        (model, effort) => model
            .as_deref()
            .map(display_name)
            .or_else(|| effort.clone()),
    };
    let context = status.context.usage.map(|usage| {
        let colour = hsla(usage_colour(theme, usage));
        let fill = usage.percent.clamp(0, 100) as f32 / 100.0;
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(s.leader_status_gap * 0.6))
            .child("ctx")
            .child(
                div()
                    .w(px(s.leader_context_bar_width))
                    .h(px(s.leader_context_bar_height))
                    .bg(hsla(c.line_soft))
                    .child(div().w(gpui::relative(fill)).h_full().bg(colour)),
            )
            .children(
                status
                    .context_text()
                    .map(|text| div().text_color(colour).child(text)),
            )
    });
    let five_hour = status.five_hour.map(|usage| {
        div()
            .flex_none()
            .text_color(hsla(usage_colour(theme, usage)))
            .child(format!("5h {}%", usage.percent))
    });
    let parts = [
        identity.map(|text| div().min_w_0().truncate().child(text)),
        context,
        five_hour,
    ];
    let mut line = div()
        .flex()
        .items_center()
        .min_w_0()
        .gap(px(s.leader_status_gap))
        .whitespace_nowrap()
        .text_color(hsla(c.text));
    for (index, part) in parts.into_iter().flatten().enumerate() {
        if index > 0 {
            line = line.child(div().flex_none().text_color(hsla(c.muted)).child("│"));
        }
        line = line.child(part);
    }
    line
}

fn usage_colour(theme: &Theme, usage: Usage) -> Color {
    let c = &theme.colors;
    match usage.level() {
        Level::Green => c.good,
        Level::Amber => c.warn,
        Level::Red => c.leader_status_red,
    }
}

#[cfg(test)]
mod pane_tests {
    use super::*;

    #[test]
    fn pane_close_choices_require_a_live_session() {
        assert_eq!(pane_close_choices(false), None);
        assert_eq!(
            pane_close_choices(true),
            Some(["Remove from layout", "End session"])
        );
    }

    #[test]
    fn pane_close_warning_counts_busy_chairs_and_explains_job_survival() {
        assert_eq!(pane_close_warning(0), None);
        assert_eq!(
            pane_close_warning(1).as_deref(),
            Some(
                "1 chair is working. Ending the session can interrupt inline jobs. Detached jobs keep running."
            )
        );
        assert_eq!(
            pane_close_warning(2).as_deref(),
            Some(
                "2 chairs are working. Ending the session can interrupt inline jobs. Detached jobs keep running."
            )
        );
    }
}
