use roomia_core::vault::garden::GardenSelection;

use super::*;
use crate::views::widgets::card_shadow;

impl RoomiaApp {
    /// The progress card while the run goes on, otherwise the "Update notes" dialog.
    pub(super) fn note_refresh_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = &self.memory.note_refresh;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        if let NoteRefresh::Running {
            count,
            done,
            tokens,
        } = state
        {
            return self
                .note_card("memory-refresh-card")
                .child(line(words::refreshing_progress(
                    &thousands(*done as u64),
                    &thousands(*count as u64),
                )))
                .child(faint(words::tokens_spent(&thousands(*tokens))))
                .into_any_element();
        }
        let mut card = self.vault_dialog_card(
            "memory-refresh-dialog",
            words::update_notes(),
            words::about_update_notes(),
        );
        match state {
            NoteRefresh::Planning => {
                card = card
                    .child(faint(words::computing_plan().into()))
                    .child(self.vault_buttons(None, cx));
            }
            NoteRefresh::NeedsSetup => {
                let setup = button(&theme, "memory-refresh-setup", words::build_notes(), true)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.memory.note_refresh.set_up() {
                            this.plan_note_refresh(true, GardenSelection::default(), cx);
                        }
                    }));
                card = card
                    .child(line(words::refresh_needs_setup().into()))
                    .child(self.vault_buttons(Some(setup), cx));
            }
            NoteRefresh::Planned {
                plan, selection, ..
            } => {
                let selection = *selection;
                let notes = plan.notes();
                let empty_selection = !selection.empty && !selection.stale;
                card = card
                    .child(
                        self.vault_category(
                            "memory-refresh-empty",
                            words::empty_notes(),
                            notes - plan.refresh.min(notes),
                            selection.empty,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_note_refresh(
                                GardenSelection {
                                    empty: !selection.empty,
                                    ..selection
                                },
                                cx,
                            );
                        })),
                    )
                    .child(
                        self.vault_category(
                            "memory-refresh-stale",
                            words::outdated_notes(),
                            plan.refresh,
                            selection.stale,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_note_refresh(
                                GardenSelection {
                                    stale: !selection.stale,
                                    ..selection
                                },
                                cx,
                            );
                        })),
                    );
                if empty_selection {
                    let start = button(&theme, "memory-refresh-run", words::start_writing(), false)
                        .text_color(hsla(c.faint));
                    return card
                        .child(faint(words::select_category().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                if state.nothing_to_refresh() {
                    return card
                        .child(line(words::nothing_to_refresh().into()))
                        .child(self.vault_buttons(None, cx))
                        .into_any_element();
                }
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let (stepper, choices) = self.count_controls(
                    "memory-refresh",
                    count,
                    notes,
                    &NoteRefresh::CHOICES,
                    |this, by| this.memory.note_refresh.step_count(by),
                    |this, choice| this.memory.note_refresh.set_count(choice),
                    cx,
                );
                let pick = &self.memory.garden_pick;
                let picked = pick.agent().map(|agent| agent.agent.as_str());
                let routed = button(
                    &theme,
                    "memory-refresh-writer-routed",
                    words::writer_routed(),
                    picked.is_none(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.pick_garden_agent(None, cx)));
                let writers = div()
                    .flex()
                    .flex_wrap()
                    .gap(px(s.tiny))
                    .child(routed)
                    .children(pick.agents.iter().enumerate().map(|(index, agent)| {
                        let mut label = if agent.quota_left {
                            agent.agent.clone()
                        } else {
                            words::agent_no_quota(&agent.agent)
                        };
                        if agent.leader {
                            label.push_str(words::agent_leader_suffix());
                        }
                        let name = agent.agent.clone();
                        button(
                            &theme,
                            ElementId::NamedInteger("memory-refresh-writer".into(), index as u64),
                            label,
                            picked == Some(agent.agent.as_str()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_garden_agent(Some(&name), cx)
                        }))
                    }));
                let models = pick.agent().map(|agent| {
                    self.model_picks(
                        "memory-refresh-model",
                        agent,
                        pick.model(),
                        Self::pick_garden_model,
                        cx,
                    )
                });
                let tokens = thousands(summary.tokens);
                let calls = thousands(summary.batches as u64);
                let cost = if summary.over_budget {
                    words::refresh_estimate_over_budget(&tokens, &calls)
                } else {
                    words::refresh_estimate(&tokens, &calls)
                };
                let start = button(
                    &theme,
                    "memory-refresh-run",
                    words::start_writing(),
                    state.can_run(),
                );
                let start = if state.can_run() {
                    start.on_click(cx.listener(|this, _, _, cx| this.run_note_refresh(cx)))
                } else {
                    start.text_color(hsla(c.faint))
                };
                card = card
                    .child(faint(words::how_many_refresh().into()))
                    .child(stepper)
                    .child(choices)
                    .child(faint(words::writer().into()))
                    .child(writers)
                    .map(|el| match models {
                        Some(models) => el.child(models),
                        None => el.child(faint(words::model_needs_writer().into())),
                    })
                    .when(plan.agents.is_empty(), |el| {
                        el.child(
                            line(words::no_vault_route_agent().into()).text_color(hsla(c.warn)),
                        )
                    })
                    .child(
                        self.vault_cost(cost)
                            .when(summary.over_budget, |el| el.text_color(hsla(c.warn))),
                    )
                    .child(faint(words::today_budget(
                        &thousands(plan.spent),
                        &thousands(plan.limit),
                        &thousands(summary.budget_left),
                    )))
                    .child(self.vault_buttons(Some(start), cx));
            }
            NoteRefresh::Running { .. }
            | NoteRefresh::Idle
            | NoteRefresh::Done { .. }
            | NoteRefresh::Failed(_) => {}
        }
        card.into_any_element()
    }

    /// The model row of a writer: the CLI's own default, then the models listed for `agent`.
    pub(in crate::views) fn model_picks(
        &self,
        id: &'static str,
        agent: &ReviewAgent,
        current: Option<&str>,
        pick: fn(&mut Self, Option<String>, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(s.tiny))
            .child(
                div()
                    .pr(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::model()),
            )
            .children(
                memory::model_choices(agent, current)
                    .into_iter()
                    .enumerate()
                    .map(|(index, choice)| {
                        let label = choice
                            .clone()
                            .unwrap_or_else(|| words::model_cli_default().to_owned());
                        let picked = choice.as_deref() == current;
                        button(
                            &theme,
                            ElementId::NamedInteger(id.into(), index as u64),
                            label,
                            picked,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| pick(this, choice.clone(), cx)))
                    }),
            )
    }

    fn pick_garden_agent(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        self.memory.garden_pick.pick_agent(name);
        self.save_garden_writer(cx);
    }

    fn pick_garden_model(&mut self, model: Option<String>, cx: &mut Context<Self>) {
        self.memory.garden_pick.pick_model(model);
        self.save_garden_writer(cx);
    }

    /// Saves the dialog's writer and model for the room.
    fn save_garden_writer(&mut self, cx: &mut Context<Self>) {
        if let Some(room) = self.shell.selected().map(Path::to_owned) {
            let pick = &self.memory.garden_pick;
            let agent = pick.agent().map(|agent| agent.agent.clone());
            let model = pick.model().map(str::to_owned);
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = crate::state::memory_read::set_garden_writer(
                        &room,
                        agent.as_deref(),
                        model.as_deref(),
                    ) {
                        eprintln!("Warning: could not save the note writer: {error}");
                    }
                })
                .detach();
        }
        cx.notify();
    }

    /// Recomputes the garden plan for the categories chosen in the dialog.
    fn select_note_refresh(&mut self, selection: GardenSelection, cx: &mut Context<Self>) {
        if self.memory.note_refresh.set_selection(selection) {
            self.plan_note_refresh(false, selection, cx);
        }
    }

    /// A click on "Update notes": opens the dialog and computes the plan on a background
    /// thread. No agent is called.
    pub(super) fn open_note_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // One card at a time: the review card's run or plan keeps this one shut.
        if self.shell.selected().is_none()
            || self.memory.note_review.card_open()
            || !self.memory.note_refresh.open()
        {
            return;
        }
        self.vault_dialog_focus.focus(window, cx);
        self.plan_note_refresh(false, GardenSelection::default(), cx);
    }

    /// Builds the missing inventory and computes the plan for the notes `selection` takes in the
    /// background. `confirmed` lets the build touch written notes.
    fn plan_note_refresh(
        &mut self,
        confirmed: bool,
        selection: GardenSelection,
        cx: &mut Context<Self>,
    ) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let binary = self.roomia.clone();
        let plan_room = room.clone();
        cx.spawn(async move |this, cx| {
            let (result, pick) = cx
                .background_executor()
                .spawn(async move {
                    // `None`: the card has to ask before anything is built.
                    let plan = match crate::state::memory_read::prepare_garden(
                        binary, &plan_room, confirmed,
                    ) {
                        Ok(true) => Some(crate::state::memory_read::garden_plan(
                            &plan_room, selection,
                        )),
                        Ok(false) => None,
                        Err(error) => Some(Err(error)),
                    };
                    let pick = crate::state::memory_read::garden_pick(&plan_room)
                        .inspect_err(|error| {
                            eprintln!("Warning: could not list the note writers: {error}");
                        })
                        .unwrap_or_default();
                    (plan, pick)
                })
                .await;
            let _ = this.update(cx, |app, cx| {
                // A plan for a room no longer shown is dropped.
                if app.shell.selected() == Some(room.as_path())
                    && matches!(app.memory.note_refresh, NoteRefresh::Planning)
                {
                    app.memory.garden_pick = pick;
                    match result {
                        Some(result) => app.memory.note_refresh.planned(selection, result),
                        None => app.memory.note_refresh.needs_setup(),
                    }
                    app.memory.record_vault_result(VaultResultKind::Refresh);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Run: `roomia vault garden --apply --count N` on a background thread, the garden log
    /// read each second for the notes done and tokens spent, the notes read again at the end.
    fn run_note_refresh(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let selection = self.memory.note_refresh.selection().unwrap_or_default();
        let Some(count) = self.memory.note_refresh.run() else {
            return;
        };
        let binary = self.roomia.clone();
        let writer = self
            .memory
            .garden_pick
            .writer()
            .map(|(agent, model)| (agent.to_owned(), model.map(str::to_owned)));
        cx.spawn(async move |this, cx| {
            let log_room = room.clone();
            let log_start = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::garden_log_len(&log_room) })
                .await;
            let outcome: RunOutcome = Arc::default();
            let run_room = room.clone();
            let run_outcome = outcome.clone();
            cx.background_executor()
                .spawn(async move {
                    let writer = writer
                        .as_ref()
                        .map(|(agent, model)| (agent.as_str(), model.as_deref()));
                    let result = crate::state::memory_read::run_garden(
                        binary, &run_room, count, selection, writer, log_start,
                    );
                    if let Ok(mut slot) = run_outcome.lock() {
                        *slot = Some(result);
                    }
                })
                .detach();
            loop {
                cx.background_executor().timer(NOTE_REFRESH_POLL).await;
                let ended = outcome.lock().ok().and_then(|mut slot| slot.take());
                let read_room = room.clone();
                let runs = cx
                    .background_executor()
                    .spawn(async move {
                        crate::state::memory_read::garden_runs_since(&read_room, log_start)
                    })
                    .await;
                let (done, tokens) = memory::refresh_progress(&runs);
                let alive = this.update(cx, |app, cx| {
                    app.memory.note_refresh.progress(done, tokens);
                    if let Some(result) = ended {
                        app.memory.note_refresh.finish(result);
                        if app.shell.selected() == Some(room.as_path()) {
                            app.memory.record_vault_result(VaultResultKind::Refresh);
                            app.read_memory(cx);
                        } else {
                            // The result belongs to a room no longer shown.
                            app.memory.note_refresh.clear();
                        }
                        cx.notify();
                        return false;
                    }
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The floating card under a header button, as the refresh and review cards draw it.
    pub(super) fn note_card(&self, id: &'static str) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        div()
            .id(id)
            .absolute()
            .top(gpui::relative(1.))
            .right_0()
            .mt(px(s.tiny))
            .w(px(NOTE_REFRESH_CARD_WIDTH))
            .flex()
            .flex_col()
            .gap(px(s.small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .rounded(px(theme.radii.card))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .map(|el| card_shadow(el, theme))
            .occlude()
    }

    /// The count stepper (−10, −1, +1, +10) and the quick counts (`None` is "All") both cards
    /// share; ids start with `prefix`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn count_controls(
        &self,
        prefix: &'static str,
        count: usize,
        notes: usize,
        choices: &[Option<usize>],
        step: fn(&mut Self, isize),
        set: fn(&mut Self, Option<usize>),
        cx: &mut Context<Self>,
    ) -> (gpui::Div, gpui::Div) {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let step_button = |name: &str, label: &'static str, by: isize| {
            button(
                &theme,
                ElementId::Name(format!("{prefix}-{name}").into()),
                label,
                false,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                step(this, by);
                cx.notify();
            }))
        };
        let stepper = div()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .child(step_button("minus-10", "−10", -10))
            .child(step_button("minus-1", "−1", -1))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(thousands(count as u64)),
            )
            .child(step_button("plus-1", "+1", 1))
            .child(step_button("plus-10", "+10", 10));
        let quick = div()
            .flex()
            .gap(px(s.tiny))
            .children(choices.iter().enumerate().map(|(index, choice)| {
                let label = choice
                    .map(|n| thousands(n as u64))
                    .unwrap_or_else(|| words::all().to_owned());
                let picked = choice.unwrap_or(notes).min(notes) == count;
                let choice = *choice;
                button(
                    &theme,
                    ElementId::NamedInteger(format!("{prefix}-choice").into(), index as u64),
                    label,
                    picked,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    set(this, choice);
                    cx.notify();
                }))
            }));
        (stepper, quick)
    }
}
