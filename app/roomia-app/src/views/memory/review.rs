use roomia_core::vault::garden::ReviewSelection;

use super::refresh::{VaultSelect, leader_words};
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
        let mut card = self.notes_dialog_card(
            "memory-review-dialog",
            words::verify_notes(),
            words::about_verify_notes(),
            cx,
        );
        match state {
            NoteReview::Planning => {
                card = card
                    .child(faint(words::computing_plan().into()))
                    .child(self.vault_buttons(None, cx));
            }
            NoteReview::Planned {
                full,
                plan,
                selection,
                ..
            } => {
                let selection = *selection;
                let empty_selection = !selection.never && !selection.changed;
                card = card
                    .child(
                        self.note_category(
                            "memory-review-never",
                            words::never_checked(),
                            full.never,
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
                        self.note_category(
                            "memory-review-changed",
                            words::changed_since_check(),
                            full.changed,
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
                        .cursor_default()
                        .text_color(hsla(c.faint));
                    return card
                        .child(faint(words::select_category().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                if state.nothing_to_review() {
                    let start = button(&theme, "memory-review-run", words::start_checking(), false)
                        .cursor_default()
                        .text_color(hsla(c.faint));
                    return card
                        .child(line(words::nothing_to_review().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let notes = plan.notes();
                let amount = self.count_select(
                    "memory-review-count",
                    count,
                    notes,
                    &[None, Some(10), NoteReview::CHOICES[2]],
                    |this, choice| this.memory.note_review.set_count(choice),
                    |this, by| this.memory.note_review.step_count(by),
                    cx,
                );
                let chosen = state.reviewer();
                let picked_agent = chosen.map(|(agent, _)| agent.agent.clone());
                let leader_pick = self
                    .shell
                    .selected()
                    .map(|room| memory_read::leader_pick_state(room, LeaderPickKind::Review))
                    .unwrap_or_default();
                // "Let the leader choose", "Automatic", then the reviewers.
                let mut labels = vec![
                    leader_words::choose().to_owned(),
                    words::writer_routed().to_owned(),
                ];
                for agent in &plan.agents {
                    let mut label = if agent.quota_left {
                        agent.agent.clone()
                    } else {
                        words::agent_no_quota(&agent.agent)
                    };
                    if agent.leader {
                        label.push_str(words::agent_leader_suffix());
                    }
                    labels.push(label);
                }
                let at = picked_agent
                    .and_then(|picked| plan.agents.iter().position(|a| a.agent == picked));
                let selected = match at {
                    _ if leader_pick.blocks_start() => Some(0),
                    Some(index) => Some(index + 2),
                    None if leader_pick.is_active() => Some(0),
                    None => state.is_automatic().then_some(1),
                };
                let app = cx.entity();
                let agents = VaultSelect::new(
                    "memory-review-agent",
                    theme.clone(),
                    labels,
                    selected,
                    words::choose_checker(),
                    move |index, _, cx| {
                        app.update(cx, |this, cx| {
                            if index == 0 {
                                this.request_leader_worker(LeaderPickKind::Review, cx);
                                return;
                            }
                            if let Some(room) = this.shell.selected() {
                                memory_read::clear_leader_pick(room, LeaderPickKind::Review);
                            }
                            match index {
                                1 => this.memory.note_review.set_automatic(),
                                _ => this.memory.note_review.set_reviewer(index - 2),
                            }
                            cx.notify();
                        })
                    },
                );
                let leader_panel = self.leader_pick_panel(LeaderPickKind::Review, &leader_pick, cx);
                let models =
                    chosen
                        .filter(|_| !leader_pick.blocks_start())
                        .map(|(agent, model)| {
                            self.model_picks(
                                "memory-review-model",
                                agent,
                                model,
                                |this, model, cx| {
                                    this.memory.note_review.set_model(model);
                                    cx.notify();
                                },
                                cx,
                            )
                        });
                let cost = self.token_cost(
                    summary.tokens,
                    summary.over_budget,
                    count == 0,
                    plan.left_today(),
                );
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
                    start.cursor_default().text_color(hsla(c.faint))
                };
                card = card
                    .child(self.option_row(words::how_many(), amount))
                    .map(|el| {
                        if plan.agents.is_empty() {
                            el.child(
                                line(words::no_reviewer_agent().into()).text_color(hsla(c.warn)),
                            )
                        } else {
                            el.child(self.option_row(words::checked_by(), agents))
                        }
                    })
                    .when_some(leader_panel, |el, panel| el.child(panel))
                    .when_some(models, |el, models| el.child(models))
                    .child(cost)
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
            let Ok(presence) = this.read_with(cx, |app, _| app.presence.clone()) else {
                return;
            };
            loop {
                presence
                    .beat(NOTE_REFRESH_POLL, cx.background_executor())
                    .await;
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
