use std::{collections::HashSet, path::PathBuf};

use roomia_core::{leader_input::State as LeaderInputState, vault::garden::GardenSelection};

use super::{
    model_picker::{ModelOption, ModelPicker},
    *,
};
use crate::state::{
    leader_chat::CHAT_PROGRAM,
    memory_read::{
        self, LeaderPickContext, LeaderPickKind, LeaderPickState, LeaderReplyWatch,
        LeaderSuggestion,
    },
};
use crate::views::widgets::card_shadow;

pub(super) mod leader_words {
    use roomia_i18n::t;

    pub fn choose() -> &'static str {
        t("memory.leader_choose", "Let the leader choose")
    }
    pub fn sending() -> &'static str {
        t("memory.leader_sending", "Sending request to the leader…")
    }
    pub fn waiting() -> &'static str {
        t(
            "memory.leader_waiting",
            "Sent to the leader. Waiting for a recommendation…",
        )
    }
    pub fn unavailable(reason: &str) -> String {
        t("memory.leader_unavailable", "Leader unavailable: {reason}").replace("{reason}", reason)
    }
    pub fn ambiguous(reason: &str) -> String {
        t("memory.leader_ambiguous", "Delivery unconfirmed: {reason}").replace("{reason}", reason)
    }
    pub fn ambiguous_hint() -> &'static str {
        t(
            "memory.leader_ambiguous_hint",
            "Check the leader terminal before asking again.",
        )
    }
    pub fn recommends(worker: &str) -> String {
        t("memory.leader_recommends", "Leader recommends: {worker}").replace("{worker}", worker)
    }
    pub fn confirmed(worker: &str) -> String {
        t(
            "memory.leader_confirmed",
            "Confirmed leader choice: {worker}",
        )
        .replace("{worker}", worker)
    }
    pub fn confirm_hint() -> &'static str {
        t(
            "memory.leader_confirm_hint",
            "Confirm this worker before starting.",
        )
    }
    pub fn confirm() -> &'static str {
        t("memory.leader_confirm", "Confirm choice")
    }
    pub fn try_again() -> &'static str {
        t("memory.leader_try_again", "Try again")
    }
    pub fn ask_again() -> &'static str {
        t("memory.leader_ask_again", "Ask again")
    }
    pub fn dismiss() -> &'static str {
        t("memory.leader_dismiss", "Dismiss")
    }
    pub fn no_running() -> &'static str {
        t(
            "memory.leader_no_running",
            "No running leader in this room.",
        )
    }
    pub fn not_ready() -> &'static str {
        t(
            "memory.leader_not_ready",
            "The leader session is not ready yet.",
        )
    }
    pub fn unsupported(program: &str) -> String {
        t(
            "memory.leader_unsupported",
            "Leader-assisted selection is not available for {program} yet.",
        )
        .replace("{program}", program)
    }
    pub fn no_agents() -> &'static str {
        t(
            "memory.leader_no_agents",
            "No available worker to choose from.",
        )
    }
}

fn format_suggestion_worker(suggestion: &LeaderSuggestion) -> String {
    match suggestion.model.as_deref() {
        Some(model) => format!("{} · {model}", suggestion.agent),
        None => suggestion.agent.clone(),
    }
}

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
                let leader_pick = self
                    .shell
                    .selected()
                    .map(|room| memory_read::leader_pick_state(room, LeaderPickKind::Refresh))
                    .unwrap_or_default();
                let routed = button(
                    &theme,
                    "memory-refresh-writer-routed",
                    words::writer_routed(),
                    picked.is_none() && !leader_pick.is_active(),
                )
                .on_click(cx.listener(|this, _, _, cx| this.pick_garden_agent(None, cx)));
                let leader_choose = button(
                    &theme,
                    "memory-refresh-writer-leader",
                    leader_words::choose(),
                    leader_pick.is_active(),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.request_leader_worker(LeaderPickKind::Refresh, cx);
                }));
                let writers = div()
                    .flex()
                    .flex_wrap()
                    .gap(px(s.tiny))
                    .child(routed)
                    .child(leader_choose)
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
                            picked == Some(agent.agent.as_str()) && !leader_pick.blocks_start(),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pick_garden_agent(Some(&name), cx)
                        }))
                    }));
                let leader_panel =
                    self.leader_pick_panel(LeaderPickKind::Refresh, &leader_pick, cx);
                let models = (!leader_pick.blocks_start())
                    .then(|| {
                        pick.agent().map(|agent| {
                            self.model_picks(
                                "memory-refresh-model",
                                agent,
                                pick.model(),
                                Self::pick_garden_model,
                                cx,
                            )
                        })
                    })
                    .flatten();
                let tokens = thousands(summary.tokens);
                let calls = thousands(summary.batches as u64);
                let cost = if summary.over_budget {
                    words::refresh_estimate_over_budget(&tokens, &calls)
                } else {
                    words::refresh_estimate(&tokens, &calls)
                };
                let can_start = state.can_run() && !leader_pick.blocks_start();
                let start = button(
                    &theme,
                    "memory-refresh-run",
                    words::start_writing(),
                    can_start,
                );
                let start = if can_start {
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
                    .when_some(leader_panel, |el, panel| el.child(panel))
                    .when(!leader_pick.blocks_start(), |el| match models {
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

    /// The model selector of a writer: the CLI's own default, then the models listed for
    /// `agent`, by provider. A saved model that is no longer listed shows as unavailable.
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
        let listed: HashSet<&str> = agent
            .model
            .iter()
            .chain(&agent.models)
            .map(String::as_str)
            .collect();
        let options = memory::model_choices(agent, current)
            .into_iter()
            .flatten()
            .map(|model| ModelOption {
                // Nothing listed means the catalog is unknown, not that the model is gone.
                available: listed.is_empty() || listed.contains(model.as_str()),
                id: model,
            })
            .collect();
        let app = cx.entity();
        div()
            .w_full()
            .flex()
            .items_start()
            .gap(px(s.tiny))
            .child(
                div()
                    .flex_none()
                    .h(px(s.button + s.small))
                    .flex()
                    .items_center()
                    .pr(px(s.tiny))
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::model()),
            )
            .child(div().flex_1().min_w_0().child(ModelPicker::new(
                id,
                theme.clone(),
                agent.agent.clone(),
                options,
                current,
                words::model_cli_default(),
                move |model, _, cx| app.update(cx, |this, cx| pick(this, model, cx)),
            )))
    }

    fn pick_garden_agent(&mut self, name: Option<&str>, cx: &mut Context<Self>) {
        if let Some(room) = self.shell.selected() {
            memory_read::clear_leader_pick(room, LeaderPickKind::Refresh);
        }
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
        if let Some(room) = self.shell.selected() {
            memory_read::clear_leader_pick(room, LeaderPickKind::Refresh);
        }
        if self.memory.note_refresh.set_selection(selection) {
            self.plan_note_refresh(false, selection, cx);
        }
    }

    /// A click on "Update notes": opens the dialog and computes the plan on a background
    /// thread. No agent is called.
    pub(super) fn open_note_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // One card at a time: the review card's run or plan keeps this one shut.
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        if self.memory.note_review.card_open() || !self.memory.note_refresh.open() {
            return;
        }
        memory_read::clear_leader_pick(&room, LeaderPickKind::Refresh);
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
        if memory_read::leader_pick_state(&room, LeaderPickKind::Refresh).blocks_start() {
            return;
        }
        let selection = self.memory.note_refresh.selection().unwrap_or_default();
        let Some(count) = self.memory.note_refresh.run() else {
            return;
        };
        memory_read::clear_leader_pick(&room, LeaderPickKind::Refresh);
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

    /// Status, error, and confirmation box for leader-assisted worker selection in both
    /// "Update notes" and "Verify notes".
    pub(super) fn leader_pick_panel(
        &self,
        kind: LeaderPickKind,
        state: &LeaderPickState,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Div> {
        if !state.is_active() {
            return None;
        }
        let theme = self.theme.clone();
        let c = &theme.colors;
        let s = &theme.sizes;
        let prefix = match kind {
            LeaderPickKind::Refresh => "memory-refresh-leader",
            LeaderPickKind::Review => "memory-review-leader",
        };
        let mut box_el = div()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .px(px(s.pad_small))
            .py(px(s.tiny))
            .rounded(px(theme.radii.row))
            .border_1()
            .border_color(hsla(c.line))
            .text_size(px(s.text_small));
        match state {
            LeaderPickState::Idle => return None,
            LeaderPickState::Sending { .. } => {
                box_el = box_el.child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(leader_words::sending()),
                );
            }
            LeaderPickState::Waiting { .. } => {
                box_el = box_el.child(
                    div()
                        .text_color(hsla(c.faint))
                        .child(leader_words::waiting()),
                );
            }
            LeaderPickState::Unavailable { reason, .. } => {
                let retry = button(
                    &theme,
                    ElementId::Name(format!("{prefix}-retry").into()),
                    leader_words::try_again(),
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.request_leader_worker(kind, cx);
                }));
                box_el = box_el
                    .child(
                        div()
                            .text_color(hsla(c.warn))
                            .child(leader_words::unavailable(reason)),
                    )
                    .child(div().flex().gap(px(s.tiny)).child(retry));
            }
            LeaderPickState::Ambiguous { reason, .. } => {
                let dismiss = button(
                    &theme,
                    ElementId::Name(format!("{prefix}-dismiss").into()),
                    leader_words::dismiss(),
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.dismiss_leader_worker(kind, cx);
                }));
                box_el = box_el
                    .child(
                        div()
                            .text_color(hsla(c.warn))
                            .child(leader_words::ambiguous(reason)),
                    )
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(leader_words::ambiguous_hint()),
                    )
                    .child(div().flex().gap(px(s.tiny)).child(dismiss));
            }
            LeaderPickState::Proposed { suggestion, .. } => {
                let worker = format_suggestion_worker(suggestion);
                let confirm = button(
                    &theme,
                    ElementId::Name(format!("{prefix}-confirm").into()),
                    leader_words::confirm(),
                    true,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.confirm_leader_worker(kind, cx);
                }));
                let ask_again = button(
                    &theme,
                    ElementId::Name(format!("{prefix}-again").into()),
                    leader_words::ask_again(),
                    false,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.request_leader_worker(kind, cx);
                }));
                box_el = box_el
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(leader_words::recommends(&worker)),
                    )
                    .when_some(suggestion.reason.as_ref(), |el, reason| {
                        el.child(div().text_color(hsla(c.muted)).child(reason.clone()))
                    })
                    .child(
                        div()
                            .text_color(hsla(c.faint))
                            .child(leader_words::confirm_hint()),
                    )
                    .child(div().flex().gap(px(s.tiny)).child(confirm).child(ask_again));
            }
            LeaderPickState::Confirmed(suggestion) => {
                let worker = format_suggestion_worker(suggestion);
                box_el = box_el
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(hsla(c.text))
                            .child(leader_words::confirmed(&worker)),
                    )
                    .when_some(suggestion.reason.as_ref(), |el, reason| {
                        el.child(div().text_color(hsla(c.muted)).child(reason.clone()))
                    });
            }
        }
        Some(box_el)
    }

    fn leader_pick_context(&self, kind: LeaderPickKind) -> Option<LeaderPickContext> {
        match kind {
            LeaderPickKind::Refresh => {
                let selection = self.memory.note_refresh.selection()?;
                let summary = self.memory.note_refresh.summary()?;
                let mut cats = Vec::new();
                if selection.empty {
                    cats.push("empty");
                }
                if selection.stale {
                    cats.push("outdated");
                }
                Some(LeaderPickContext {
                    kind,
                    notes: summary.notes,
                    categories: cats.join(", "),
                    estimated_tokens: summary.tokens,
                    estimated_calls: summary.batches,
                    budget_left: summary.budget_left,
                    agents: self.memory.garden_pick.agents.clone(),
                })
            }
            LeaderPickKind::Review => {
                let selection = self.memory.note_review.selection()?;
                let summary = self.memory.note_review.summary()?;
                let plan = self.memory.note_review.plan()?;
                let mut cats = Vec::new();
                if selection.never {
                    cats.push("never checked");
                }
                if selection.changed {
                    cats.push("changed");
                }
                Some(LeaderPickContext {
                    kind,
                    notes: summary.notes,
                    categories: cats.join(", "),
                    estimated_tokens: summary.tokens,
                    estimated_calls: summary.batches,
                    budget_left: summary.budget_left,
                    agents: plan.agents.clone(),
                })
            }
        }
    }

    fn leader_pick_dialog_open(&self, room: &Path, kind: LeaderPickKind) -> bool {
        if self.shell.selected() != Some(room) {
            return false;
        }
        match kind {
            LeaderPickKind::Refresh => {
                matches!(self.memory.note_refresh, NoteRefresh::Planned { .. })
            }
            LeaderPickKind::Review => matches!(self.memory.note_review, NoteReview::Planned { .. }),
        }
    }

    /// Sends a session-bound `leader_input` request asking the running leader to recommend a
    /// worker for `kind`. Nothing starts until the person confirms the answer.
    pub(super) fn request_leader_worker(&mut self, kind: LeaderPickKind, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(context) = self.leader_pick_context(kind) else {
            return;
        };
        let revision = memory_read::start_leader_pick(&room, kind);
        if context.agents.is_empty() {
            memory_read::update_leader_pick(
                &room,
                kind,
                revision,
                LeaderPickState::Unavailable {
                    request_id: None,
                    reason: leader_words::no_agents().to_owned(),
                },
            );
            cx.notify();
            return;
        }
        let Some(pane) = self.leaders.get(&room).filter(|pane| pane.live()) else {
            memory_read::update_leader_pick(
                &room,
                kind,
                revision,
                LeaderPickState::Unavailable {
                    request_id: None,
                    reason: leader_words::no_running().to_owned(),
                },
            );
            cx.notify();
            return;
        };
        let program = pane.program.clone();
        let prompt = memory_read::build_worker_pick_prompt(&context);
        let request_id = memory_read::next_leader_pick_id(kind);
        let agents = context.agents;

        if program == CHAT_PROGRAM {
            let target = self.claude_target(&room);
            let transcript = pane.status.as_ref().and_then(|s| s.transcript.clone());
            let (Some(target), Some(transcript)) = (target, transcript) else {
                memory_read::update_leader_pick(
                    &room,
                    kind,
                    revision,
                    LeaderPickState::Unavailable {
                        request_id: None,
                        reason: leader_words::not_ready().to_owned(),
                    },
                );
                cx.notify();
                return;
            };
            cx.notify();
            cx.spawn(async move |this, cx| {
                let submit_room = room.clone();
                let submit_id = request_id.clone();
                let submitted = cx
                    .background_executor()
                    .spawn(async move {
                        let watch = LeaderReplyWatch::claude(transcript);
                        let req = memory_read::submit_leader_pick(
                            &submit_room,
                            &submit_id,
                            target,
                            &prompt,
                        )?;
                        Ok::<_, String>((req, watch))
                    })
                    .await;
                let (req, watch) = match submitted {
                    Ok(pair) => pair,
                    Err(reason) => {
                        let _ = this.update(cx, |_, cx| {
                            memory_read::update_leader_pick(
                                &room,
                                kind,
                                revision,
                                LeaderPickState::Unavailable {
                                    request_id: None,
                                    reason,
                                },
                            );
                            cx.notify();
                        });
                        return;
                    }
                };
                let submitted_id = req.id.clone();
                let delivered = this.update(cx, |app, cx| {
                    if !memory_read::leader_pick_is_current(&room, kind, revision)
                        || !app.leader_pick_dialog_open(&room, kind)
                    {
                        return Ok(false);
                    }
                    memory_read::update_leader_pick(
                        &room,
                        kind,
                        revision,
                        LeaderPickState::Sending {
                            request_id: Some(submitted_id.clone()),
                        },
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
                        let _ = this.update(cx, |_, cx| {
                            memory_read::update_leader_pick(
                                &room,
                                kind,
                                revision,
                                LeaderPickState::Unavailable {
                                    request_id: None,
                                    reason: reason.to_owned(),
                                },
                            );
                            cx.notify();
                        });
                        return;
                    }
                }
                Self::poll_leader_pick(this, cx, room, kind, revision, submitted_id, watch, agents)
                    .await;
            })
            .detach();
            return;
        }

        if program == "codex" {
            let Some(generation) = pane.wake_generation else {
                memory_read::update_leader_pick(
                    &room,
                    kind,
                    revision,
                    LeaderPickState::Unavailable {
                        request_id: None,
                        reason: leader_words::not_ready().to_owned(),
                    },
                );
                cx.notify();
                return;
            };
            cx.notify();
            cx.spawn(async move |this, cx| {
                let deliver_room = room.clone();
                let deliver_id = request_id.clone();
                let outcome = cx
                    .background_executor()
                    .spawn(async move {
                        let (target, codex_home) =
                            memory_read::codex_leader_target(&deliver_room, generation)?;
                        let watch = LeaderReplyWatch::codex(codex_home, target.session_id.clone());
                        let req = memory_read::submit_leader_pick(
                            &deliver_room,
                            &deliver_id,
                            target.clone(),
                            &prompt,
                        )?;
                        let delivered =
                            memory_read::deliver_codex_pick(&deliver_room, &req.id, &target)
                                .map_err(|error| error.to_string())?;
                        Ok::<_, String>((delivered, watch))
                    })
                    .await;
                let (req, watch) = match outcome {
                    Ok(pair) => pair,
                    Err(reason) => {
                        let _ = this.update(cx, |_, cx| {
                            memory_read::update_leader_pick(
                                &room,
                                kind,
                                revision,
                                LeaderPickState::Unavailable {
                                    request_id: None,
                                    reason,
                                },
                            );
                            cx.notify();
                        });
                        return;
                    }
                };
                let submitted_id = req.id.clone();
                let initial = match req.state {
                    LeaderInputState::Queued | LeaderInputState::Sending => {
                        LeaderPickState::Sending {
                            request_id: Some(submitted_id.clone()),
                        }
                    }
                    LeaderInputState::Acknowledged => LeaderPickState::Waiting {
                        request_id: submitted_id.clone(),
                    },
                    LeaderInputState::Unavailable { reason } => LeaderPickState::Unavailable {
                        request_id: Some(submitted_id.clone()),
                        reason,
                    },
                    LeaderInputState::Ambiguous { reason } => LeaderPickState::Ambiguous {
                        request_id: submitted_id.clone(),
                        reason,
                    },
                };
                let stop = matches!(initial, LeaderPickState::Unavailable { .. });
                let keep_going = this.update(cx, |app, cx| {
                    if !memory_read::leader_pick_is_current(&room, kind, revision)
                        || !app.leader_pick_dialog_open(&room, kind)
                    {
                        return false;
                    }
                    memory_read::update_leader_pick(&room, kind, revision, initial);
                    cx.notify();
                    !stop
                });
                if !matches!(keep_going, Ok(true)) {
                    return;
                }
                Self::poll_leader_pick(this, cx, room, kind, revision, submitted_id, watch, agents)
                    .await;
            })
            .detach();
            return;
        }

        memory_read::update_leader_pick(
            &room,
            kind,
            revision,
            LeaderPickState::Unavailable {
                request_id: None,
                reason: leader_words::unsupported(&program),
            },
        );
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_leader_pick(
        this: gpui::WeakEntity<Self>,
        cx: &mut gpui::AsyncApp,
        room: PathBuf,
        kind: LeaderPickKind,
        revision: u64,
        request_id: String,
        mut watch: LeaderReplyWatch,
        agents: Vec<ReviewAgent>,
    ) {
        loop {
            cx.background_executor().timer(NOTE_REFRESH_POLL).await;
            let still_open = this.update(cx, |app, _| {
                memory_read::leader_pick_is_current(&room, kind, revision)
                    && app.leader_pick_dialog_open(&room, kind)
            });
            if !matches!(still_open, Ok(true)) {
                return;
            }
            let poll_room = room.clone();
            let poll_id = request_id.clone();
            let poll_agents = agents.clone();
            let (returned_watch, input_state, reply) = cx
                .background_executor()
                .spawn(async move {
                    let input_state = memory_read::leader_input_state(&poll_room, &poll_id);
                    let can_watch = matches!(
                        input_state,
                        Ok(LeaderInputState::Acknowledged | LeaderInputState::Ambiguous { .. })
                    );
                    let reply = if can_watch {
                        watch.poll(&poll_agents)
                    } else {
                        None
                    };
                    (watch, input_state, reply)
                })
                .await;
            watch = returned_watch;
            let (next_state, finished) = match reply {
                Some(Ok(suggestion)) => (
                    LeaderPickState::Proposed {
                        request_id: request_id.clone(),
                        suggestion,
                    },
                    true,
                ),
                Some(Err(reason)) => (
                    LeaderPickState::Unavailable {
                        request_id: Some(request_id.clone()),
                        reason,
                    },
                    true,
                ),
                None => match input_state {
                    Ok(LeaderInputState::Queued | LeaderInputState::Sending) => (
                        LeaderPickState::Sending {
                            request_id: Some(request_id.clone()),
                        },
                        false,
                    ),
                    Ok(LeaderInputState::Acknowledged) => (
                        LeaderPickState::Waiting {
                            request_id: request_id.clone(),
                        },
                        false,
                    ),
                    Ok(LeaderInputState::Unavailable { reason }) => (
                        LeaderPickState::Unavailable {
                            request_id: Some(request_id.clone()),
                            reason,
                        },
                        true,
                    ),
                    Ok(LeaderInputState::Ambiguous { reason }) => (
                        LeaderPickState::Ambiguous {
                            request_id: request_id.clone(),
                            reason,
                        },
                        false,
                    ),
                    Err(reason) => (
                        LeaderPickState::Unavailable {
                            request_id: Some(request_id.clone()),
                            reason,
                        },
                        true,
                    ),
                },
            };
            let updated = this.update(cx, |_, cx| {
                let changed = memory_read::update_leader_pick(&room, kind, revision, next_state);
                if changed {
                    cx.notify();
                }
                changed
            });
            if finished || !matches!(updated, Ok(true)) {
                return;
            }
        }
    }

    /// Confirms the leader's recommended worker and applies it to the dialog without starting the
    /// refresh/review yet.
    pub(super) fn confirm_leader_worker(&mut self, kind: LeaderPickKind, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let Some(suggestion) = memory_read::confirm_leader_pick(&room, kind) else {
            return;
        };
        match kind {
            LeaderPickKind::Refresh => {
                self.memory.garden_pick.pick_agent(Some(&suggestion.agent));
                self.memory.garden_pick.pick_model(suggestion.model.clone());
                self.save_garden_writer(cx);
            }
            LeaderPickKind::Review => {
                if let Some(index) = self.memory.note_review.plan().and_then(|plan| {
                    plan.agents
                        .iter()
                        .position(|agent| agent.agent == suggestion.agent)
                }) {
                    self.memory.note_review.set_reviewer(index);
                    self.memory.note_review.set_model(suggestion.model.clone());
                }
                cx.notify();
            }
        }
    }

    /// Dismisses an ambiguous or pending leader request in `leader_input::Store` and clears the
    /// dialog's leader-pick state so a fresh request can be made.
    pub(super) fn dismiss_leader_worker(&mut self, kind: LeaderPickKind, cx: &mut Context<Self>) {
        let Some(room) = self.shell.selected().map(Path::to_owned) else {
            return;
        };
        let request_id = memory_read::leader_pick_state(&room, kind)
            .request_id()
            .map(str::to_owned);
        memory_read::clear_leader_pick(&room, kind);
        if let Some(id) = request_id {
            cx.background_executor()
                .spawn(async move {
                    let _ = memory_read::dismiss_leader_pick(&room, &id);
                })
                .detach();
        }
        cx.notify();
    }
}
