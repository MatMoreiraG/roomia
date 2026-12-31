use std::{cell::RefCell, collections::HashSet, path::PathBuf, rc::Rc, sync::Arc};

use gpui::{App, ClickEvent, FocusHandle, RenderOnce, StatefulInteractiveElement};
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
use crate::theme::Theme;
use crate::views::room_menu::check_box;
use crate::views::widgets::{card_shadow, modal_card, modal_title};

/// The width of the "Update notes" and "Verify notes" dialogs.
const NOTES_DIALOG_WIDTH: f32 = 900.;

thread_local! {
    /// The empty and changed notes of a room with every category taken. A plan of one category
    /// holds no count of the other, and its row still shows one.
    static NOTE_COUNTS: RefCell<Option<(PathBuf, usize, usize)>> = const { RefCell::new(None) };
}

/// Called with the index of the picked option.
type OnSelect = Rc<dyn Fn(usize, &mut Window, &mut App)>;
/// Called with -1 or 1 by Left and Right.
type OnStep = Rc<dyn Fn(isize, &mut App)>;

struct SelectState {
    focus: FocusHandle,
    open: bool,
    cursor: usize,
}

/// The select of a dialog row. Click, Enter, Space, Up or Down opens it; Up and Down move; Enter
/// picks; Escape, Tab or a click outside closes.
#[derive(IntoElement)]
pub(super) struct VaultSelect {
    id: ElementId,
    theme: Arc<Theme>,
    options: Vec<String>,
    selected: Option<usize>,
    /// Shown while no option is selected.
    placeholder: String,
    on_pick: OnSelect,
    on_step: Option<OnStep>,
}

impl VaultSelect {
    pub(super) fn new(
        id: &'static str,
        theme: Arc<Theme>,
        options: Vec<String>,
        selected: Option<usize>,
        placeholder: impl Into<String>,
        on_pick: impl Fn(usize, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            theme,
            options,
            selected,
            placeholder: placeholder.into(),
            on_pick: Rc::new(on_pick),
            on_step: None,
        }
    }

    /// Makes Left and Right move the value by one, for amounts the list does not offer.
    fn on_step(mut self, step: impl Fn(isize, &mut App) + 'static) -> Self {
        self.on_step = Some(Rc::new(step));
        self
    }
}

impl RenderOnce for VaultSelect {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            theme,
            options,
            selected,
            placeholder,
            on_pick,
            on_step,
        } = self;
        let c = &theme.colors;
        let s = &theme.sizes;
        let state = window.use_keyed_state(id.clone(), cx, |_, cx| SelectState {
            focus: cx.focus_handle().tab_stop(true),
            open: false,
            cursor: 0,
        });
        let (focus, open, cursor) = {
            let state = state.read(cx);
            (state.focus.clone(), state.open, state.cursor)
        };
        let focused = focus.is_focused(window);
        let count = options.len();
        let start = selected.unwrap_or_default();
        let shown = selected
            .and_then(|at| options.get(at).cloned())
            .unwrap_or(placeholder);
        let toggle = {
            let state = state.clone();
            move |window: &mut Window, cx: &mut App| {
                state.update(cx, |state, cx| {
                    state.open = !state.open;
                    if state.open {
                        state.cursor = start;
                        state.focus.focus(window, cx);
                    }
                    cx.notify();
                });
            }
        };
        let trigger = div()
            .id("vault-select-trigger")
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .gap(px(s.icon_gap))
            .rounded(px(theme.radii.button))
            .border_1()
            .border_color(hsla(if open || focused { c.accent } else { c.line }))
            .bg(hsla(c.raised))
            .cursor_pointer()
            .text_color(hsla(c.text))
            .hover(|style| style.bg(hsla(c.hover)))
            .child(div().flex_1().min_w_0().truncate().child(shown))
            .child(div().flex_none().text_color(hsla(c.muted)).child("▾"))
            .on_click({
                let toggle = toggle.clone();
                move |event: &ClickEvent, window, cx| {
                    // Keys are handled below; a keyboard click would toggle twice.
                    if matches!(event, ClickEvent::Mouse(_)) {
                        toggle(window, cx);
                    }
                }
            });
        let keys = {
            let state = state.clone();
            let on_pick = on_pick.clone();
            move |event: &KeyDownEvent, window: &mut Window, cx: &mut App| {
                let key = event.keystroke.key.as_str();
                if let Some(step) = &on_step
                    && matches!(key, "left" | "right")
                {
                    cx.stop_propagation();
                    step(if key == "left" { -1 } else { 1 }, cx);
                    return;
                }
                if !open {
                    if matches!(key, "enter" | "space" | "up" | "down") {
                        cx.stop_propagation();
                        if !event.is_held {
                            toggle(window, cx);
                        }
                    }
                    return;
                }
                // Escape closes the list, not the dialog around it.
                if key != "tab" {
                    cx.stop_propagation();
                }
                let picked = key == "enter" && !event.is_held && cursor < count;
                state.update(cx, |state, cx| {
                    match key {
                        "escape" | "tab" => state.open = false,
                        "enter" if picked => state.open = false,
                        "up" => state.cursor = cursor.saturating_sub(1),
                        "down" => state.cursor = (cursor + 1).min(count.saturating_sub(1)),
                        _ => {}
                    }
                    cx.notify();
                });
                if picked {
                    on_pick(cursor, window, cx);
                }
            }
        };
        let panel = open.then(|| {
            div()
                .id("vault-select-panel")
                .flex()
                .flex_col()
                .p(px(s.tiny))
                .rounded(px(theme.radii.row))
                .border_1()
                .border_color(hsla(c.line))
                .bg(hsla(c.card_base))
                .occlude()
                .children(options.into_iter().enumerate().map(|(at, label)| {
                    let state = state.clone();
                    let on_pick = on_pick.clone();
                    div()
                        .id(ElementId::NamedInteger(
                            "vault-select-option".into(),
                            at as u64,
                        ))
                        .px(px(s.pad_small))
                        .py(px(s.tiny))
                        .flex()
                        .items_center()
                        .gap(px(s.icon_gap))
                        .rounded(px(theme.radii.button))
                        .cursor_pointer()
                        .text_color(hsla(c.text))
                        .when(cursor == at, |el| el.bg(hsla(c.hover)))
                        .hover(|style| style.bg(hsla(c.quiet)))
                        .child(div().flex_1().min_w_0().truncate().child(label))
                        .when(selected == Some(at), |el| {
                            el.child(div().flex_none().child("✓"))
                        })
                        .on_click(move |_, window, cx| {
                            state.update(cx, |state, cx| {
                                state.open = false;
                                cx.notify();
                            });
                            on_pick(at, window, cx);
                        })
                }))
        });
        div()
            .id(id)
            .track_focus(&focus)
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(s.tiny))
            .on_key_down(keys)
            .when(open, |el| {
                el.on_mouse_down_out(move |_, _, cx| {
                    state.update(cx, |state, cx| {
                        state.open = false;
                        cx.notify();
                    });
                })
            })
            .child(trigger)
            .children(panel)
    }
}

/// `180000` as `180k`; under a thousand as it is.
fn short_tokens(tokens: u64) -> String {
    match tokens {
        0..1_000 => tokens.to_string(),
        _ => format!("{}k", thousands(tokens.saturating_add(500) / 1_000)),
    }
}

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
        let mut card = self.notes_dialog_card(
            "memory-refresh-dialog",
            words::update_notes(),
            words::about_update_notes(),
            cx,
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
                let (empty, changed) = NOTE_COUNTS
                    .with_borrow(|counts| {
                        counts
                            .as_ref()
                            .filter(|(room, ..)| self.shell.selected() == Some(room.as_path()))
                            .map(|&(_, empty, changed)| (empty, changed))
                    })
                    .unwrap_or((notes - plan.refresh.min(notes), plan.refresh));
                let empty_selection = !selection.empty && !selection.stale;
                card = card
                    .child(
                        self.note_category(
                            "memory-refresh-empty",
                            words::empty_notes(),
                            empty,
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
                        self.note_category(
                            "memory-refresh-stale",
                            words::code_changed_notes(),
                            changed,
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
                        .cursor_default()
                        .text_color(hsla(c.faint));
                    return card
                        .child(faint(words::select_category().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                if state.nothing_to_refresh() {
                    let start = button(&theme, "memory-refresh-run", words::start_writing(), false)
                        .cursor_default()
                        .text_color(hsla(c.faint));
                    return card
                        .child(line(words::nothing_to_refresh().into()))
                        .child(self.vault_buttons(Some(start), cx))
                        .into_any_element();
                }
                let count = state.count().unwrap_or_default();
                let summary = state.summary().unwrap_or_default();
                let amount = self.count_select(
                    "memory-refresh-count",
                    count,
                    notes,
                    &NoteRefresh::CHOICES,
                    |this, choice| this.memory.note_refresh.set_count(choice),
                    |this, by| this.memory.note_refresh.step_count(by),
                    cx,
                );
                let pick = &self.memory.garden_pick;
                let picked = pick.agent().map(|agent| agent.agent.as_str());
                let leader_pick = self
                    .shell
                    .selected()
                    .map(|room| memory_read::leader_pick_state(room, LeaderPickKind::Refresh))
                    .unwrap_or_default();
                // "Let the leader choose", "Automatic", then the writers.
                let mut names = Vec::new();
                let mut labels = vec![
                    leader_words::choose().to_owned(),
                    words::writer_routed().to_owned(),
                ];
                for agent in &pick.agents {
                    let mut label = if agent.quota_left {
                        agent.agent.clone()
                    } else {
                        words::agent_no_quota(&agent.agent)
                    };
                    if agent.leader {
                        label.push_str(words::agent_leader_suffix());
                    }
                    names.push(agent.agent.clone());
                    labels.push(label);
                }
                let at = picked.and_then(|picked| names.iter().position(|name| name == picked));
                let selected = match at {
                    _ if leader_pick.blocks_start() => 0,
                    Some(index) => index + 2,
                    None if leader_pick.is_active() => 0,
                    None => 1,
                };
                let app = cx.entity();
                let writers = VaultSelect::new(
                    "memory-refresh-writer",
                    theme.clone(),
                    labels,
                    Some(selected),
                    words::writer_routed(),
                    move |index, _, cx| {
                        app.update(cx, |this, cx| match index {
                            0 => this.request_leader_worker(LeaderPickKind::Refresh, cx),
                            1 => this.pick_garden_agent(None, cx),
                            _ => {
                                this.pick_garden_agent(names.get(index - 2).map(String::as_str), cx)
                            }
                        })
                    },
                );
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
                let cost = self.token_cost(
                    summary.tokens,
                    summary.over_budget,
                    count == 0,
                    plan.left_today(),
                );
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
                    start.cursor_default().text_color(hsla(c.faint))
                };
                card = card
                    .child(self.option_row(words::how_many(), amount))
                    .child(self.option_row(words::written_by(), writers))
                    .when_some(leader_panel, |el, panel| el.child(panel))
                    .when_some(models, |el, models| el.child(models))
                    .when(plan.agents.is_empty(), |el| {
                        el.child(
                            line(words::no_vault_route_agent().into()).text_color(hsla(c.warn)),
                        )
                    })
                    .child(cost)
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
                    if let Some(Ok(plan)) = &result
                        && selection == GardenSelection::default()
                    {
                        let changed = plan.refresh.min(plan.notes());
                        NOTE_COUNTS.set(Some((room.clone(), plan.notes() - changed, changed)));
                    }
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
            let Ok(presence) = this.read_with(cx, |app, _| app.presence.clone()) else {
                return;
            };
            loop {
                presence
                    .beat(NOTE_REFRESH_POLL, cx.background_executor())
                    .await;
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

    /// The card of "Update notes" and "Verify notes": the title with its close button, then
    /// what the action does.
    pub(super) fn notes_dialog_card(
        &self,
        id: &'static str,
        title: &'static str,
        about: &'static str,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = &self.theme;
        let c = &theme.colors;
        let close = pressable(
            div()
                .id("memory-vault-close")
                .flex_none()
                .p(px(theme.sizes.tiny))
                .rounded(px(theme.radii.button))
                .child(icon(Icon::Close, theme.sizes.icon, c.muted)),
            theme,
            theme.radii.button,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.memory.note_refresh.close();
            this.memory.note_review.close();
            cx.notify();
        }));
        modal_card(theme, NOTES_DIALOG_WIDTH)
            .max_w(gpui::relative(0.92))
            .id(id)
            .max_h(gpui::relative(0.9))
            .overflow_y_scroll()
            .occlude()
            // A click inside the card must not reach the backdrop.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(modal_title(
                theme,
                div()
                    .flex()
                    .items_center()
                    .child(div().flex_1().child(title))
                    .child(close),
            ))
            .child(
                div()
                    .mt(px(10.))
                    .mb(px(14.))
                    .text_size(px(14.))
                    .line_height(px(22.4))
                    .text_color(hsla(c.muted))
                    .child(about),
            )
    }

    /// One selectable category row: a checkbox, its label, and how many notes it holds.
    pub(super) fn note_category(
        &self,
        id: &'static str,
        name: &'static str,
        count: usize,
        checked: bool,
    ) -> gpui::Stateful<gpui::Div> {
        let c = &self.theme.colors;
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.))
            .py(px(11.))
            .text_size(px(13.))
            .border_b_1()
            .border_color(hsla(c.line))
            .cursor_pointer()
            .hover(|style| style.bg(hsla(c.hover)))
            .child(check_box(&self.theme, Some(checked)))
            .child(div().flex_1().child(name))
            .child(
                div()
                    .text_size(px(self.theme.sizes.text_small))
                    .text_color(hsla(c.muted))
                    .child(words::note_count(count)),
            )
    }

    /// A dialog row with a label on the left and its select on the right.
    pub(super) fn option_row(&self, name: &'static str, control: impl IntoElement) -> gpui::Div {
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(8.))
            .py(px(11.))
            .text_size(px(13.))
            .border_b_1()
            .border_color(hsla(self.theme.colors.line))
            .child(
                div()
                    .h(px(self.theme.sizes.button + self.theme.sizes.small))
                    .flex()
                    .items_center()
                    .child(name),
            )
            .child(div().w(px(260.)).max_w(gpui::relative(0.65)).child(control))
    }

    /// The "How many" select: all the notes, the quick counts below that, and the current count
    /// when it is none of them (the one that fits today's budget). Left and Right step by one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn count_select(
        &self,
        id: &'static str,
        count: usize,
        notes: usize,
        quick: &[Option<usize>],
        set: fn(&mut Self, Option<usize>),
        step: fn(&mut Self, isize),
        cx: &mut Context<Self>,
    ) -> VaultSelect {
        let mut choices: Vec<Option<usize>> = quick
            .iter()
            .copied()
            .filter(|choice| choice.is_none_or(|n| n < notes))
            .collect();
        if count > 0
            && !choices
                .iter()
                .any(|choice| choice.unwrap_or(notes) == count)
        {
            choices.insert(1.min(choices.len()), Some(count));
        }
        let labels = choices
            .iter()
            .map(|choice| match choice {
                Some(n) => words::count_oldest(*n),
                None => words::count_all(notes),
            })
            .collect();
        let selected = choices
            .iter()
            .position(|choice| choice.unwrap_or(notes) == count);
        let app = cx.entity();
        let stepped = app.clone();
        VaultSelect::new(
            id,
            self.theme.clone(),
            labels,
            selected,
            words::count_none(),
            move |index, _, cx| {
                if let Some(&choice) = choices.get(index) {
                    app.update(cx, |this, cx| {
                        set(this, choice);
                        cx.notify();
                    });
                }
            },
        )
        .on_step(move |by, cx| {
            stepped.update(cx, |this, cx| {
                step(this, by);
                cx.notify();
            })
        })
    }

    /// The cost line: the estimate, or why today's budget does not allow the run.
    pub(super) fn token_cost(
        &self,
        tokens: u64,
        over_budget: bool,
        none_fits: bool,
        left: u64,
    ) -> gpui::Div {
        let (text, warn) = if over_budget {
            let tokens = short_tokens(tokens);
            (
                words::about_tokens_over_budget(&tokens, &short_tokens(left)),
                true,
            )
        } else if none_fits {
            (words::no_budget_for_a_note(&short_tokens(left)), true)
        } else {
            (words::about_tokens(&short_tokens(tokens)), false)
        };
        self.vault_cost(text)
            .when(warn, |el| el.text_color(hsla(self.theme.colors.warn)))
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
