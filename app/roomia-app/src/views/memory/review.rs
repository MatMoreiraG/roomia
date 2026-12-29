use super::*;

impl RoomiaApp {
    /// The review card's click-outside and Escape layer, as the refresh card's.
    pub(in crate::views) fn note_review_backdrop(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let state = &self.memory.note_review;
        if !state.card_open() || state.is_running() {
            return None;
        }
        Some(
            div()
                .id("memory-review-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.note_review_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_note_review(cx);
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| this.close_note_review(cx)),
                )
                .occlude()
                .into_any_element(),
        )
    }

    fn close_note_review(&mut self, cx: &mut Context<Self>) {
        self.memory.rebuild_choice = false;
        self.memory.note_review.close();
        cx.notify();
    }

    pub(super) fn note_review_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = &self.memory.note_review;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        let cancel = |cx: &mut Context<Self>| {
            button(&theme, "memory-review-cancel", words::cancel(), false)
                .on_click(cx.listener(|this, _, _, cx| this.close_note_review(cx)))
        };
        let mut card = self.note_card("memory-review-card");
        if self.memory.rebuild_choice
            && let Some((section, count)) = self
                .memory
                .snapshot()
                .and_then(|snapshot| snapshot.as_ref().ok())
                .and_then(|snapshot| memory::stale_section(&snapshot.notes))
        {
            card = card
                .child(line(words::stale_section(
                    &section,
                    &thousands(count as u64),
                )))
                .child(
                    button(
                        &theme,
                        "memory-rebuild-local",
                        words::rebuild_local(),
                        false,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_note_review(cx);
                        this.rebuild_memory_pages(cx);
                    })),
                )
                .child(faint(words::redo_with_agent().into()));
        }
        match state {
            NoteReview::Planning => {
                card = card.child(faint(words::computing_plan().into()));
            }
            NoteReview::Running {
                count,
                done,
                tokens,
            } => {
                card = card
                    .child(line(words::reviewing_progress(
                        &thousands(*done as u64),
                        &thousands(*count as u64),
                    )))
                    .child(faint(words::tokens_spent(&thousands(*tokens))));
            }
            NoteReview::Planned { plan, .. } => {
                let counts = faint(words::review_counts(
                    &thousands(plan.current as u64),
                    &thousands(plan.never as u64),
                    &thousands(plan.changed as u64),
                ));
                if state.nothing_to_review() {
                    card = card
                        .child(line(words::nothing_to_review().into()))
                        .child(counts)
                        .child(div().flex().justify_end().child(cancel(cx)));
                    return card.into_any_element();
                }
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let notes = plan.notes();
                let (stepper, choices) = self.count_controls(
                    "memory-review",
                    count,
                    notes,
                    &NoteReview::CHOICES,
                    |this, by| this.memory.note_review.step_count(by),
                    |this, choice| this.memory.note_review.set_count(choice),
                    cx,
                );
                let chosen = state.reviewer();
                let picked_agent = chosen.map(|(agent, _)| agent.agent.clone());
                let agents = div().flex().flex_wrap().gap(px(s.tiny)).children(
                    plan.agents.iter().enumerate().map(|(index, agent)| {
                        let mut label = if agent.quota_left {
                            agent.agent.clone()
                        } else {
                            words::agent_no_quota(&agent.agent)
                        };
                        if agent.leader {
                            label.push_str(words::agent_leader_suffix());
                        }
                        // The estimate counts packet tokens, the same for every agent.
                        label.push_str(&words::agent_tokens_suffix(&thousands(summary.tokens)));
                        button(
                            &theme,
                            ElementId::NamedInteger("memory-review-agent".into(), index as u64),
                            label,
                            picked_agent.as_deref() == Some(agent.agent.as_str()),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.memory.note_review.set_reviewer(index);
                            cx.notify();
                        }))
                    }),
                );
                let models = chosen.map(|(agent, model)| {
                    let mut listed: Vec<Option<String>> = vec![None];
                    for model in agent.model.iter().chain(&agent.models) {
                        if !listed.iter().flatten().any(|seen| seen == model) {
                            listed.push(Some(model.clone()));
                        }
                    }
                    let current = model.map(str::to_owned);
                    div().flex().flex_wrap().gap(px(s.tiny)).children(
                        listed.into_iter().enumerate().map(|(index, choice)| {
                            let label = choice
                                .clone()
                                .unwrap_or_else(|| words::model_default().to_owned());
                            let picked = choice == current;
                            button(
                                &theme,
                                ElementId::NamedInteger("memory-review-model".into(), index as u64),
                                label,
                                picked,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.memory.note_review.set_model(choice.clone());
                                    cx.notify();
                                },
                            ))
                        }),
                    )
                });
                let estimate = if summary.over_budget {
                    words::review_estimate_over_budget(
                        &thousands(summary.notes as u64),
                        &thousands(summary.batches as u64),
                        &thousands(summary.tokens),
                    )
                } else {
                    words::review_estimate(
                        &thousands(summary.notes as u64),
                        &thousands(summary.batches as u64),
                        &thousands(summary.tokens),
                    )
                };
                let run = button(&theme, "memory-review-run", words::run(), state.can_run());
                let run = if state.can_run() {
                    run.on_click(cx.listener(|this, _, _, cx| this.run_note_review(cx)))
                } else {
                    run.text_color(hsla(c.faint))
                };
                card = card
                    .child(line(words::notes_pending(&thousands(notes as u64))))
                    .child(counts)
                    .child(faint(words::how_many_review().into()))
                    .child(stepper)
                    .child(choices)
                    .child(faint(words::reviewer().into()))
                    .map(|el| {
                        if plan.agents.is_empty() {
                            el.child(
                                line(words::no_reviewer_agent().into()).text_color(hsla(c.warn)),
                            )
                        } else {
                            el.child(agents)
                        }
                    })
                    .when_some(models, |el, models| {
                        el.child(faint(words::model().into())).child(models)
                    })
                    .child(
                        line(estimate).when(summary.over_budget, |el| el.text_color(hsla(c.warn))),
                    )
                    .child(faint(words::today_budget(
                        &thousands(plan.spent),
                        &thousands(plan.limit),
                        &thousands(summary.budget_left),
                    )))
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(s.small))
                            .child(cancel(cx))
                            .child(run),
                    );
            }
            NoteReview::Idle | NoteReview::Done { .. } | NoteReview::Failed(_) => {}
        }
        card.into_any_element()
    }

    /// A click on "Review pending notes": opens the card and computes the review plan on a
    /// background thread. No agent is called.
    pub(super) fn open_note_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // One card at a time: the refresh card's run or plan keeps this one shut.
        if self.memory.note_refresh.card_open() || !self.memory.note_review.open() {
            return;
        }
        self.note_review_focus.focus(window, cx);
        let plan_room = room.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::review_plan(&plan_room) })
                .await;
            let _ = this.update(cx, |app, cx| {
                if app.shell.selected() == Some(room.as_path())
                    && matches!(app.memory.note_review, NoteReview::Planning)
                {
                    app.memory.note_review.planned(result);
                    app.memory.record_vault_result(VaultResultKind::Review);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    /// Run: `roomia vault review --apply --count N --agent A [--model M]` on a background
    /// thread, `vault-reviews.jsonl` read each second for the notes reviewed and tokens spent,
    /// the notes read again at the end.
    fn run_note_review(&mut self, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(run) = self.memory.note_review.run() else {
            return;
        };
        self.memory.rebuild_choice = false;
        let binary = self.roomia.clone();
        cx.spawn(async move |this, cx| {
            let log_room = room.clone();
            let log_start = cx
                .background_executor()
                .spawn(async move { crate::state::memory_read::review_log_len(&log_room) })
                .await;
            let outcome: RunOutcome = Arc::default();
            let run_room = room.clone();
            let run_outcome = outcome.clone();
            cx.background_executor()
                .spawn(async move {
                    let result =
                        crate::state::memory_read::run_review(binary, &run_room, &run, log_start);
                    if let Ok(mut slot) = run_outcome.lock() {
                        *slot = Some(result);
                    }
                })
                .detach();
            loop {
                cx.background_executor().timer(NOTE_REFRESH_POLL).await;
                let ended = outcome.lock().ok().and_then(|mut slot| slot.take());
                let read_room = room.clone();
                let reviews = cx
                    .background_executor()
                    .spawn(async move {
                        crate::state::memory_read::reviews_since(&read_room, log_start)
                    })
                    .await;
                let (done, tokens) = memory::review_progress(&reviews);
                let alive = this.update(cx, |app, cx| {
                    app.memory.note_review.progress(done, tokens);
                    if let Some(result) = ended {
                        app.memory.note_review.finish(result);
                        if app.shell.selected() == Some(room.as_path()) {
                            app.memory.record_vault_result(VaultResultKind::Review);
                            app.read_memory(cx);
                        } else {
                            app.memory.note_review.clear();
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
}
