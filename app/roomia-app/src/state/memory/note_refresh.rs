use roomia_core::vault::garden::GardenSelection;

use super::*;

/// The "Update notes" action and its dialog: the garden plan computed off the
/// UI thread (no agent), the count the person picks, then `roomia vault garden --apply --count
/// N` run off the UI thread with its progress, and the one line it leaves behind. Pure, so a
/// test drives it without a window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum NoteRefresh {
    #[default]
    Idle,
    /// The card is open and the plan is being computed.
    Planning,
    /// The inventory is missing and building it would touch written notes: the card asks first.
    NeedsSetup,
    /// The card shows `plan` for the notes `selection` takes, and the chosen `count`.
    Planned {
        plan: GardenPlan,
        count: usize,
        selection: GardenSelection,
    },
    /// The agents run for `count` notes; `done` notes and `tokens` so far.
    Running {
        count: usize,
        done: usize,
        tokens: u64,
    },
    Done {
        filed: usize,
        failed: usize,
    },
    Failed(String),
}

impl NoteRefresh {
    /// The card's quick counts; `None` is "All".
    pub const CHOICES: [Option<usize>; 3] = [None, Some(20), Some(5)];

    /// Marks a click on the button: opens the card and asks for a plan. `false` while a plan is
    /// computed or a run goes on (the click is ignored) and when the card is already open.
    pub fn open(&mut self) -> bool {
        if self.card_open() {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The plan computed for the open card, for the notes `selection` takes. Ignored when the
    /// card was closed meanwhile.
    pub fn planned(&mut self, selection: GardenSelection, result: Result<GardenPlan, String>) {
        if !matches!(self, Self::Planning) {
            return;
        }
        *self = match result {
            Ok(plan) => {
                let count = plan.fitting_count();
                Self::Planned {
                    plan,
                    count,
                    selection,
                }
            }
            Err(error) => Self::Failed(error),
        };
    }

    /// Picks which notes Run refreshes, as `--category` does in the CLI. The batches are cut from
    /// the chosen notes, so the plan is made again: the card goes back to planning and `true` tells
    /// the caller to plan for `selection`. `false` (ignored) while planning or running, and when
    /// the card already takes `selection`.
    pub fn set_selection(&mut self, selection: GardenSelection) -> bool {
        let Self::Planned {
            selection: chosen, ..
        } = self
        else {
            return false;
        };
        if *chosen == selection {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The notes Run refreshes, as [`Self::set_selection`] picked them.
    pub fn selection(&self) -> Option<GardenSelection> {
        match self {
            Self::Planned { selection, .. } => Some(*selection),
            _ => None,
        }
    }

    /// Nothing was built: the open card offers to. Ignored when the card was closed meanwhile.
    pub fn needs_setup(&mut self) {
        if matches!(self, Self::Planning) {
            *self = Self::NeedsSetup;
        }
    }

    /// A click on the card's build button. `false` when the card does not offer it.
    pub fn set_up(&mut self) -> bool {
        if !matches!(self, Self::NeedsSetup) {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// Picks how many notes to refresh, capped at the notes that need writing; `None` is all.
    pub fn set_count(&mut self, wanted: Option<usize>) {
        if let Self::Planned { plan, count, .. } = self {
            let notes = plan.notes();
            *count = wanted.unwrap_or(notes).min(notes);
        }
    }

    /// Moves the count by `step` notes, within 0 and the notes that need writing.
    pub fn step_count(&mut self, step: isize) {
        if let Self::Planned { count, .. } = self {
            let wanted = count.saturating_add_signed(step);
            self.set_count(Some(wanted));
        }
    }

    pub fn count(&self) -> Option<usize> {
        match self {
            Self::Planned { count, .. } => Some(*count),
            _ => None,
        }
    }

    /// The plan for the chosen count, recomputed from the stored plan (no file is read).
    pub fn summary(&self) -> Option<GardenSummary> {
        match self {
            Self::Planned { plan, count, .. } => Some(garden_summary(plan, *count)),
            _ => None,
        }
    }

    pub fn plan(&self) -> Option<&GardenPlan> {
        match self {
            Self::Planned { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The plan holds no note to write: the card says so and has no Run.
    pub fn nothing_to_refresh(&self) -> bool {
        self.plan().is_some_and(|plan| plan.notes() == 0)
    }

    /// Run is offered and enabled: some notes chosen, within today's budget, an agent to call.
    pub fn can_run(&self) -> bool {
        match (self.plan(), self.summary()) {
            (Some(plan), Some(summary)) => {
                summary.notes > 0 && !summary.over_budget && !plan.agents.is_empty()
            }
            _ => false,
        }
    }

    /// Marks a click on Run. Returns the count to send, or `None` when Run is disabled.
    pub fn run(&mut self) -> Option<usize> {
        if !self.can_run() {
            return None;
        }
        let count = self.summary()?.notes;
        *self = Self::Running {
            count,
            done: 0,
            tokens: 0,
        };
        Some(count)
    }

    /// The notes done and tokens spent so far, read from the garden log as each batch ends.
    pub fn progress(&mut self, notes_done: usize, tokens_spent: u64) {
        if let Self::Running { done, tokens, .. } = self {
            *done = notes_done;
            *tokens = tokens_spent;
        }
    }

    /// The run ended: notes filed and failed, or the error.
    pub fn finish(&mut self, result: Result<(usize, usize), String>) {
        if !self.is_running() {
            return;
        }
        *self = match result {
            Ok((filed, failed)) => Self::Done { filed, failed },
            Err(error) => Self::Failed(error),
        };
    }

    /// Cancel, Escape or a click outside: closes the card without running. A run goes on.
    pub fn close(&mut self) {
        if matches!(
            self,
            Self::Planning | Self::NeedsSetup | Self::Planned { .. }
        ) {
            *self = Self::Idle;
        }
    }

    /// Forgets the card and the last result (on a change of room); a running refresh stays.
    pub fn clear(&mut self) {
        if !self.is_running() {
            *self = Self::Idle;
        }
    }

    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }

    pub fn card_open(&self) -> bool {
        matches!(
            self,
            Self::Planning | Self::NeedsSetup | Self::Planned { .. } | Self::Running { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::refreshing()
        } else {
            words::refresh_notes()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Done { filed, failed } => Some((
                words::refreshed_notes(&thousands(*filed as u64), &thousands(*failed as u64)),
                false,
            )),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
            _ => None,
        }
    }
}

/// The models a writer's picker offers: none first (the CLI's own default), then those listed
/// for `agent`, and `current` when it is not among them.
pub fn model_choices(agent: &ReviewAgent, current: Option<&str>) -> Vec<Option<String>> {
    let mut choices: Vec<Option<String>> = vec![None];
    let mut seen: HashSet<&str> = HashSet::new();
    let listed = agent.model.iter().chain(&agent.models).map(String::as_str);
    for model in listed.chain(current) {
        if seen.insert(model) {
            choices.push(Some(model.to_owned()));
        }
    }
    choices
}

/// The writer of the "Update notes" dialog. Without an agent routing picks one, and no
/// model is named.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GardenPick {
    /// The agents routing `vault` that the room can call.
    pub agents: Vec<ReviewAgent>,
    agent: Option<String>,
    model: Option<String>,
}

impl GardenPick {
    /// The pick saved for the room, dropped with its model when the agent is no longer offered.
    pub fn new(
        agents: Vec<ReviewAgent>,
        saved_agent: Option<String>,
        saved_model: Option<String>,
    ) -> Self {
        let agent = saved_agent.filter(|name| agents.iter().any(|a| a.agent == *name));
        let model = saved_model.filter(|_| agent.is_some());
        Self {
            agents,
            agent,
            model,
        }
    }

    pub fn agent(&self) -> Option<&ReviewAgent> {
        self.agents
            .iter()
            .find(|agent| Some(&agent.agent) == self.agent.as_ref())
    }

    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// A change of agent clears the model.
    pub fn pick_agent(&mut self, name: Option<&str>) {
        if self.agent.as_deref() != name {
            self.agent = name.map(str::to_owned);
            self.model = None;
        }
    }

    /// Ignored without an agent.
    pub fn pick_model(&mut self, model: Option<String>) {
        if self.agent.is_some() {
            self.model = model;
        }
    }

    /// What Run sends: the agent and its model.
    pub fn writer(&self) -> Option<(&str, Option<&str>)> {
        Some((self.agent.as_deref()?, self.model()))
    }
}

/// `3000` as `3,000`.
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Progress of a refresh from the garden log runs it appended: notes whose first call ended,
/// and tokens of every call.
pub fn refresh_progress(runs: &[GardenRun]) -> (usize, u64) {
    let done = runs
        .iter()
        .filter(|run| run.attempt <= 1)
        .map(|run| run.notes.len())
        .sum();
    (done, runs.iter().map(|run| run.tokens).sum())
}

/// Notes filed and failed by a refresh, from the garden log runs it appended: a note failed
/// when its batch ran and no attempt filed it.
pub fn refresh_outcome(runs: &[GardenRun]) -> (usize, usize) {
    let filed: usize = runs.iter().map(|run| run.filed.len()).sum();
    let (done, _) = refresh_progress(runs);
    (filed, done.saturating_sub(filed))
}

#[cfg(test)]
mod note_refresh_tests {
    use super::{
        GardenPick, NoteRefresh, model_choices, refresh_outcome, refresh_progress, thousands,
    };
    use roomia_core::vault::garden::{
        BatchCost, GardenPlan, GardenRun, GardenSelection, ReviewAgent, garden_summary,
    };

    /// Batches of 8 notes, `batches` of them, with `left` tokens left today.
    fn plan(batches: usize, left: u64) -> GardenPlan {
        GardenPlan {
            costs: vec![
                BatchCost {
                    head: 4_000,
                    items: vec![400; 8],
                    calls: vec![1; 8],
                };
                batches
            ],
            spent: 1_000,
            limit: 1_000 + left,
            agents: vec!["opencode".into()],
            order: Vec::new(),
            refresh: 0,
        }
    }

    fn planned(batches: usize, left: u64) -> NoteRefresh {
        let mut state = NoteRefresh::default();
        assert!(state.open());
        state.planned(GardenSelection::default(), Ok(plan(batches, left)));
        state
    }

    #[test]
    fn the_garden_model_applies_only_with_its_agent() {
        let agent = |name: &str| ReviewAgent {
            agent: name.into(),
            models: vec!["small".into(), "big".into()],
            ..ReviewAgent::default()
        };
        let agents = vec![agent("one"), agent("two")];
        let gone = GardenPick::new(agents.clone(), Some("old".into()), Some("small".into()));
        assert_eq!(gone.writer(), None);

        let mut pick = GardenPick::new(agents, Some("one".into()), Some("small".into()));
        assert_eq!(pick.writer(), Some(("one", Some("small"))));
        pick.pick_agent(Some("one"));
        assert_eq!(pick.model(), Some("small"));
        pick.pick_agent(Some("two"));
        assert_eq!(pick.writer(), Some(("two", None)));
        pick.pick_agent(None);
        pick.pick_model(Some("big".into()));
        assert_eq!(pick.writer(), None);
    }

    #[test]
    fn model_choices_start_with_the_cli_default() {
        let listed = ReviewAgent {
            models: vec!["small".into(), "big".into()],
            model: Some("big".into()),
            ..ReviewAgent::default()
        };
        // Cached OpenCode models without a routing list, with a repeat.
        let cached = ReviewAgent {
            agent: "opencode".into(),
            models: vec![
                "cheapllm/deepseek-v4".into(),
                "opencode/big-pickle".into(),
                "cheapllm/deepseek-v4".into(),
            ],
            ..ReviewAgent::default()
        };
        let named = |name: &str| Some(name.to_owned());
        for (agent, current, expected) in [
            (
                listed,
                "other",
                vec![None, named("big"), named("small"), named("other")],
            ),
            (
                cached,
                "opencode/big-pickle",
                vec![
                    None,
                    named("cheapllm/deepseek-v4"),
                    named("opencode/big-pickle"),
                ],
            ),
        ] {
            assert_eq!(model_choices(&agent, Some(current)), expected, "{current}");
        }
    }

    #[test]
    fn idle_shows_the_label_and_no_card() {
        let state = NoteRefresh::default();
        assert_eq!(state.label(), "Update notes");
        assert!(!state.card_open());
        assert!(!state.is_running());
        assert_eq!(state.message(), None);
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn a_click_opens_the_card_while_planning() {
        let mut state = NoteRefresh::default();
        assert!(state.open());
        assert_eq!(state, NoteRefresh::Planning);
        assert!(state.card_open());
        assert!(!state.can_run());
        assert!(!state.open(), "a second click while planning is ignored");
    }

    #[test]
    fn setup_is_asked_before_the_plan() {
        let mut state = NoteRefresh::Planning;
        state.needs_setup();
        assert!(state.card_open());
        assert!(!state.can_run(), "no plan yet, nothing spends");
        assert!(state.set_up());
        assert_eq!(state, NoteRefresh::Planning);
        assert!(!state.set_up());
        state.needs_setup();
        state.close();
        assert_eq!(state, NoteRefresh::Idle);
    }

    #[test]
    fn planned_starts_at_the_count_the_budget_fits() {
        let all = planned(375, 100_000_000);
        assert_eq!(all.count(), Some(3_000), "never above the notes");
        assert!(all.can_run());

        let fit = garden_summary(&plan(1, 0), 8).tokens * 2;
        let capped = planned(375, fit);
        assert_eq!(capped.count(), Some(16));
        let summary = capped.summary().unwrap();
        assert_eq!(summary.notes, 16);
        assert_eq!(summary.batches, 2);
        assert!(!summary.over_budget);
        assert_eq!(summary.budget_left, 0);
    }

    #[test]
    fn changing_the_count_updates_tokens_and_budget_left() {
        let mut state = planned(375, 100_000_000);
        state.set_count(Some(100));
        let hundred = state.summary().unwrap();
        assert_eq!(hundred.notes, 100);
        state.set_count(Some(500));
        let five_hundred = state.summary().unwrap();
        assert!(five_hundred.tokens > hundred.tokens);
        assert!(five_hundred.budget_left < hundred.budget_left);
        state.step_count(1);
        assert_eq!(state.count(), Some(501));
        state.step_count(-1_000);
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run(), "nothing chosen, nothing to run");
        state.set_count(None);
        assert_eq!(state.count(), Some(3_000));
        state.set_count(Some(9_999));
        assert_eq!(state.count(), Some(3_000), "capped at the notes");
    }

    #[test]
    fn over_budget_disables_run() {
        let mut state = planned(10, 20_000);
        let fitting = state.count().unwrap();
        state.set_count(Some(fitting + 1));
        let summary = state.summary().unwrap();
        assert!(summary.over_budget);
        assert_eq!(summary.budget_left, 0);
        assert!(!state.can_run());
        assert_eq!(state.run(), None);
        assert!(matches!(state, NoteRefresh::Planned { .. }));
    }

    #[test]
    fn no_agent_disables_run() {
        let mut state = NoteRefresh::Planning;
        state.planned(
            GardenSelection::default(),
            Ok(GardenPlan {
                agents: Vec::new(),
                ..plan(2, 1_000_000)
            }),
        );
        assert!(!state.can_run());
        assert_eq!(state.run(), None);
    }

    #[test]
    fn running_shows_progress_and_ignores_clicks() {
        let mut state = planned(10, 100_000_000);
        state.set_count(Some(20));
        assert_eq!(state.run(), Some(20));
        assert!(state.is_running());
        assert_eq!(state.label(), "Refreshing...");
        assert!(state.card_open());
        assert!(!state.open(), "a second click while running is ignored");
        state.close();
        assert!(state.is_running(), "Escape does not stop a run");
        state.progress(8, 12_000);
        assert_eq!(
            state,
            NoteRefresh::Running {
                count: 20,
                done: 8,
                tokens: 12_000
            }
        );
    }

    #[test]
    fn done_shows_one_line() {
        let mut state = planned(1, 100_000_000);
        state.run();
        state.finish(Ok((3_000, 2)));
        assert!(!state.card_open());
        assert_eq!(state.label(), "Update notes");
        assert_eq!(
            state.message(),
            Some(("Refreshed 3,000 notes, 2 failed".to_owned(), false))
        );
        assert!(state.open(), "a click after the end opens a new card");
    }

    #[test]
    fn failed_shows_the_error_on_one_line() {
        let mut state = planned(1, 100_000_000);
        state.run();
        state.finish(Err("no agent lists routes\n  in routing.toml".to_owned()));
        assert_eq!(
            state.message(),
            Some(("no agent lists routes in routing.toml".to_owned(), true))
        );
        let mut planning = NoteRefresh::Planning;
        planning.planned(GardenSelection::default(), Err("no vault yet".to_owned()));
        assert_eq!(planning.message(), Some(("no vault yet".to_owned(), true)));
    }

    #[test]
    fn nothing_to_refresh_has_no_run() {
        let state = planned(0, 300_000);
        assert!(state.nothing_to_refresh());
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run());
    }

    #[test]
    fn a_selection_change_plans_again_for_the_chosen_notes() {
        let stale_only = GardenSelection {
            empty: false,
            stale: true,
        };
        let mut state = planned(10, 100_000_000);
        assert_eq!(state.selection(), Some(GardenSelection::default()));
        assert!(
            !state.set_selection(GardenSelection::default()),
            "the same selection plans nothing"
        );
        assert!(state.set_selection(stale_only), "the caller plans again");
        assert_eq!(state, NoteRefresh::Planning);
        assert!(
            !state.set_selection(stale_only),
            "a click while planning is ignored"
        );
        assert!(!state.can_run(), "no run until the new plan is in");

        state.planned(stale_only, Ok(plan(3, 100_000_000)));
        assert_eq!(state.selection(), Some(stale_only));
        assert_eq!(
            state.count(),
            Some(24),
            "the count is the notes of the new plan"
        );
        assert!(state.can_run());

        let mut idle = NoteRefresh::Idle;
        assert!(
            !idle.set_selection(stale_only),
            "nothing is planned, nothing changes"
        );
    }

    #[test]
    fn cancel_closes_and_a_late_plan_is_dropped() {
        let mut state = planned(2, 300_000);
        state.close();
        assert_eq!(state, NoteRefresh::Idle);
        let mut closed = NoteRefresh::Planning;
        closed.close();
        closed.planned(GardenSelection::default(), Ok(plan(2, 300_000)));
        assert_eq!(closed, NoteRefresh::Idle);
    }

    #[test]
    fn progress_and_outcome_come_from_the_log() {
        let first = GardenRun {
            attempt: 1,
            tokens: 9_000,
            notes: vec!["a".into(), "b".into(), "c".into()],
            filed: vec!["a".into()],
            ..GardenRun::default()
        };
        let retry = GardenRun {
            attempt: 2,
            tokens: 4_000,
            notes: vec!["b".into(), "c".into()],
            filed: vec!["b".into()],
            ..GardenRun::default()
        };
        assert_eq!(refresh_progress(std::slice::from_ref(&first)), (3, 9_000));
        assert_eq!(
            refresh_progress(&[first.clone(), retry.clone()]),
            (3, 13_000)
        );
        assert_eq!(refresh_outcome(&[first, retry]), (2, 1));
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(300_000), "300,000");
    }
}
