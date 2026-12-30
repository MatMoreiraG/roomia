use roomia_core::vault::garden::ReviewSelection;

use super::refresh::leader_words;
use super::*;
use crate::state::memory_read::{self, LeaderPickKind};

impl RoomiaApp {
    /// The progress card while the run goes on, otherwise the "Verify notes" dialog.
    pub(super) fn note_review_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = &self.memory.note_review;
        let line = |text: String| div().text_size(px(s.text_small)).child(text);
        let faint = |text: String| line(text).text_color(hsla(c.faint));
        if let NoteReview::Running {
            count,
            done,
            tokens,
        } = state
        {
            return self
                .note_card("memory-review-card")
                .child(line(words::reviewing_progress(
                    &thousands(*done as u64),
                    &thousands(*count as u64),
                )))
                .child(faint(words::tokens_spent(&thousands(*tokens))))
                .into_any_element();
        }
        let mut card = self.vault_dialog_card(
            "memory-review-dialog",
            words::verify_notes(),
            words::about_verify_notes(),
        );
        match state {
            NoteReview::Planning => {
                card = card
                    .child(faint(words::computing_plan().into()))
                    .child(self.vault_buttons(None, cx));
            }
            NoteReview::Planned {
                plan, selection, ..
            } => {
                let selection = *selection;
                let empty_selection = !selection.never && !selection.changed;
                card = card
                    .child(
                        self.vault_category(
                            "memory-review-never",
                            words::never_checked(),
                            plan.never,
                            selection.never,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(room) = this.shell.selected() {
                                memory_read::clear_leader_pick(room, LeaderPickKind::Review);
                            }
                            this.memory.note_review.set_selection(ReviewSelection {
                                never: !selection.never,
                                ..selection
                            });
                            cx.notify();
                        })),
                    )
                    .child(
                        self.vault_category(
                            "memory-review-changed",
                            words::changed_since_check(),
                            plan.changed,
                            selection.changed,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(room) = this.shell.selected() {
                                memory_read::clear_leader_pick(room, LeaderPickKind::Review);
                            }
                            this.memory.note_review.set_selection(ReviewSelection {
                                changed: !selection.changed,
                                ..selection
                            });
                            cx.notify();
                        })),
                    );
                if empty_selection {
                    let start = button(&theme, "memory-review-run", words::start_checking(), false)
                        .text_color(hsla(c.faint));
                    return card
                        .child(faint(words::select_category().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                if state.nothing_to_review() {
                    return card
                        .child(line(words::nothing_to_review().into()))
                        .child(self.vault_buttons(None, cx))
                        .into_any_element();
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
                let leader_pick = self
                    .shell
                    .selected()
                    .map(|room| memory_read::leader_pick_state(room, LeaderPickKind::Review))
                    .unwrap_or_default();
                let automatic = button(
                    &theme,
                    "memory-review-agent-routed",
                    words::writer_routed(),
                    state.is_automatic() && !leader_pick.is_active(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(room) = this.shell.selected() {
                        memory_read::clear_leader_pick(room, LeaderPickKind::Review);
                    }
                    this.memory.note_review.set_automatic();
                    cx.notify();
                }));
                let leader_choose = button(
                    &theme,
                    "memory-review-agent-leader",
                    leader_words::choose(),
                    leader_pick.is_active(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.request_leader_worker(LeaderPickKind::Review, cx);
                }));
                let agents = div()
                    .flex()
                    .flex_wrap()
                    .gap(px(s.tiny))
                    .child(automatic)
                    .child(leader_choose)
                    .children(plan.agents.iter().enumerate().map(|(index, agent)| {
                        let mut label = if agent.quota_left {
                            agent.agent.clone()
                        } else {
                            words::agent_no_quota(&agent.agent)
                        };
                        if agent.leader {
                            label.push_str(words::agent_leader_suffix());
                        }
                        button(
                            &theme,
                            ElementId::NamedInteger("memory-review-agent".into(), index as u64),
                            label,
                            picked_agent.as_deref() == Some(agent.agent.as_str())
                                && !leader_pick.blocks_start(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(room) = this.shell.selected() {
                                memory_read::clear_leader_pick(room, LeaderPickKind::Review);
                            }
                            this.memory.note_review.set_reviewer(index);
                            cx.notify();
                        }))
                    }));
                let leader_panel = self.leader_pick_panel(LeaderPickKind::Review, &leader_pick, cx);
                let models = (!leader_pick.blocks_start())
                    .then(|| {
                        chosen.map(|(agent, model)| {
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
                                        ElementId::NamedInteger(
                                            "memory-review-model".into(),
                                            index as u64,
                                        ),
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
                        })
                    })
                    .flatten();
                let tokens = thousands(summary.tokens);
                let calls = thousands(summary.batches as u64);
                let checked = thousands(summary.notes as u64);
                let cost = if summary.over_budget {
                    words::review_estimate_over_budget(&checked, &calls, &tokens)
                } else {
                    words::review_estimate(&checked, &calls, &tokens)
                };
                let can_start = state.can_run() && !leader_pick.blocks_start();
                let start = button(
                    &theme,
                    "memory-review-run",
                    words::start_checking(),
                    can_start,
                );
                let start = if can_start {
                    start.on_click(cx.listener(|this, _, _, cx| this.run_note_review(cx)))
                } else {
                    start.text_color(hsla(c.faint))
                };
                card = card
                    .child(faint(words::how_many_refresh().into()))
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
                    .when_some(leader_panel, |el, panel| el.child(panel))
                    .when_some(models, |el, models| {
                        el.child(faint(words::model().into())).child(models)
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
            NoteReview::Running { .. }
            | NoteReview::Idle
            | NoteReview::Done { .. }
            | NoteReview::Failed(_) => {}
        }
        card.into_any_element()
    }

    /// A click on "Verify notes": opens the dialog and computes the review plan on a
    /// background thread. No agent is called.
    pub(super) fn open_note_review(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        // One card at a time: the refresh card's run or plan keeps this one shut.
        if self.memory.note_refresh.card_open() || !self.memory.note_review.open() {
            return;
        }
        memory_read::clear_leader_pick(&room, LeaderPickKind::Review);
        self.vault_dialog_focus.focus(window, cx);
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
        if memory_read::leader_pick_state(&room, LeaderPickKind::Review).blocks_start() {
            return;
        }
        let Some(run) = self.memory.note_review.run() else {
            return;
        };
        memory_read::clear_leader_pick(&room, LeaderPickKind::Review);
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
