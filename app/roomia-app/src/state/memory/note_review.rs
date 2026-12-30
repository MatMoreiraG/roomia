use roomia_core::vault::garden::ReviewSelection;

use super::*;

/// The `--agent` value that leaves the reviewer to routing.
const AUTOMATIC_REVIEWER: &str = "auto";

/// What the review card's Run sends to `roomia vault review --apply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewRun {
    pub count: usize,
    pub agent: String,
    /// `None`: no model is named.
    pub model: Option<String>,
    /// The notes Run takes: `--category` when it is not all of them.
    pub selection: ReviewSelection,
}

/// The "Verify notes" action and its dialog: the review plan computed off the
/// UI thread (no agent), the count and reviewer the person picks, then `roomia vault review
/// --apply --count N --agent A [--model M]` run off the UI thread with its progress from
/// `vault-reviews.jsonl`, and the one line it leaves behind. Pure, so a test drives it without a
/// window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum NoteReview {
    #[default]
    Idle,
    Planning,
    /// The card shows `plan`, the chosen `count`, and the reviewer: an index into
    /// `plan.agents` and a model (`None`: no model is named), or `automatic`: routing picks
    /// the agent. `plan` is `full` cut to the notes `selection` takes.
    Planned {
        full: Box<ReviewPlan>,
        plan: ReviewPlan,
        selection: ReviewSelection,
        count: usize,
        reviewer: Option<usize>,
        model: Option<String>,
        automatic: bool,
    },
    /// The reviewer runs for `count` notes; `done` notes and `tokens` so far.
    Running {
        count: usize,
        done: usize,
        tokens: u64,
    },
    Done {
        reviewed: usize,
        failed: usize,
    },
    Failed(String),
}

impl NoteReview {
    /// The card's quick counts, as the refresh card's; `None` is "All".
    pub const CHOICES: [Option<usize>; 3] = NoteRefresh::CHOICES;

    /// Marks a click on the button: opens the card and asks for a plan. `false` while the card
    /// is open (planning, planned or running).
    pub fn open(&mut self) -> bool {
        if self.card_open() {
            return false;
        }
        *self = Self::Planning;
        true
    }

    /// The plan computed for the open card: the count that fits today's budget and the
    /// strongest reviewer with quota left. Ignored when the card was closed meanwhile.
    pub fn planned(&mut self, result: Result<ReviewPlan, String>) {
        if !matches!(self, Self::Planning) {
            return;
        }
        *self = match result {
            Ok(full) => {
                let selection = ReviewSelection::default();
                let plan = full.selected(selection);
                let count = plan.fitting_count();
                let reviewer = cheap_reviewer(&plan.agents);
                let model = reviewer.and_then(|index| plan.agents[index].model.clone());
                Self::Planned {
                    full: Box::new(full),
                    plan,
                    selection,
                    count,
                    reviewer,
                    model,
                    automatic: false,
                }
            }
            Err(error) => Self::Failed(error),
        };
    }

    /// Picks which pending notes Run reviews, as `--category` does in the CLI. The plan is cut to
    /// them with the same order and estimates; a count that was "All" follows the notes, any
    /// other count is capped at them. Nothing is read again. Ignored unless planned.
    pub fn set_selection(&mut self, selection: ReviewSelection) {
        if let Self::Planned {
            full,
            plan,
            selection: chosen,
            count,
            ..
        } = self
        {
            let was_all = *count == plan.notes();
            *plan = full.selected(selection);
            *count = if was_all {
                plan.notes()
            } else {
                (*count).min(plan.notes())
            };
            *chosen = selection;
        }
    }

    /// The notes Run takes, as [`Self::set_selection`] picked them.
    pub fn selection(&self) -> Option<ReviewSelection> {
        match self {
            Self::Planned { selection, .. } => Some(*selection),
            _ => None,
        }
    }

    /// Picks how many pending notes to review, capped at the pending notes; `None` is all.
    pub fn set_count(&mut self, wanted: Option<usize>) {
        if let Self::Planned { plan, count, .. } = self {
            let notes = plan.notes();
            *count = wanted.unwrap_or(notes).min(notes);
        }
    }

    /// Moves the count by `step` notes, within 0 and the pending notes.
    pub fn step_count(&mut self, step: isize) {
        if let Self::Planned { count, .. } = self {
            let wanted = count.saturating_add_signed(step);
            self.set_count(Some(wanted));
        }
    }

    /// Picks the reviewer at `index` of the plan's agents, with no model named.
    pub fn set_reviewer(&mut self, index: usize) {
        if let Self::Planned {
            plan,
            reviewer,
            model,
            automatic,
            ..
        } = self
            && let Some(agent) = plan.agents.get(index)
        {
            *automatic = false;
            *reviewer = Some(index);
            *model = agent.model.clone();
        }
    }

    /// Leaves the reviewer to routing (`--agent auto`), with no model named.
    pub fn set_automatic(&mut self) {
        if let Self::Planned {
            plan,
            reviewer,
            model,
            automatic,
            ..
        } = self
            && !plan.agents.is_empty()
        {
            *automatic = true;
            *reviewer = None;
            *model = None;
        }
    }

    pub fn is_automatic(&self) -> bool {
        matches!(
            self,
            Self::Planned {
                automatic: true,
                ..
            }
        )
    }

    /// Picks the reviewer's model; `None` names none.
    pub fn set_model(&mut self, wanted: Option<String>) {
        if let Self::Planned { model, .. } = self {
            *model = wanted;
        }
    }

    pub fn count(&self) -> Option<usize> {
        match self {
            Self::Planned { count, .. } => Some(*count),
            _ => None,
        }
    }

    pub fn plan(&self) -> Option<&ReviewPlan> {
        match self {
            Self::Planned { plan, .. } => Some(plan),
            _ => None,
        }
    }

    /// The chosen reviewer and model.
    pub fn reviewer(&self) -> Option<(&ReviewAgent, Option<&str>)> {
        match self {
            Self::Planned {
                plan,
                reviewer: Some(index),
                model,
                ..
            } => Some((plan.agents.get(*index)?, model.as_deref())),
            _ => None,
        }
    }

    /// The estimate for the chosen count, recomputed from the stored plan (no file is read).
    pub fn summary(&self) -> Option<ReviewSummary> {
        match self {
            Self::Planned { plan, count, .. } => Some(review_summary(plan, *count)),
            _ => None,
        }
    }

    /// No note waits for a review: the card says so and has no Run.
    pub fn nothing_to_review(&self) -> bool {
        self.plan().is_some_and(|plan| plan.notes() == 0)
    }

    /// Run is enabled: some notes chosen, within today's budget, a reviewer picked.
    pub fn can_run(&self) -> bool {
        self.summary()
            .is_some_and(|summary| summary.notes > 0 && !summary.over_budget)
            && (self.is_automatic() || self.reviewer().is_some())
    }

    /// Marks a click on Run. Returns what to send, or `None` when Run is disabled.
    pub fn run(&mut self) -> Option<ReviewRun> {
        if !self.can_run() {
            return None;
        }
        let count = self.summary()?.notes;
        let selection = self.selection()?;
        let (agent, model) = match self.reviewer() {
            Some((agent, model)) => (agent.agent.clone(), model.map(str::to_owned)),
            None => (AUTOMATIC_REVIEWER.to_owned(), None),
        };
        let run = ReviewRun {
            count,
            agent,
            model,
            selection,
        };
        *self = Self::Running {
            count,
            done: 0,
            tokens: 0,
        };
        Some(run)
    }

    /// The notes reviewed and tokens spent so far, read from `vault-reviews.jsonl`.
    pub fn progress(&mut self, notes_done: usize, tokens_spent: u64) {
        if let Self::Running { done, tokens, .. } = self {
            *done = notes_done;
            *tokens = tokens_spent;
        }
    }

    /// The run ended: notes reviewed and failed, or the error.
    pub fn finish(&mut self, result: Result<(usize, usize), String>) {
        if !self.is_running() {
            return;
        }
        *self = match result {
            Ok((reviewed, failed)) => Self::Done { reviewed, failed },
            Err(error) => Self::Failed(error),
        };
    }

    /// Cancel, Escape or a click outside: closes the card without running. A run goes on.
    pub fn close(&mut self) {
        if matches!(self, Self::Planning | Self::Planned { .. }) {
            *self = Self::Idle;
        }
    }

    /// Forgets the card and the last result (on a change of room); a running review stays.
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
            Self::Planning | Self::Planned { .. } | Self::Running { .. }
        )
    }

    pub fn label(&self) -> &'static str {
        if self.is_running() {
            words::reviewing()
        } else {
            words::review_notes()
        }
    }

    /// The result text and whether it is an error.
    pub fn message(&self) -> Option<(String, bool)> {
        match self {
            Self::Done { reviewed, failed } => Some((
                words::reviewed_notes(&thousands(*reviewed as u64), &thousands(*failed as u64)),
                false,
            )),
            Self::Failed(error) => {
                Some((error.split_whitespace().collect::<Vec<_>>().join(" "), true))
            }
            _ => None,
        }
    }
}

/// Progress of a review run from the `vault-reviews.jsonl` lines it appended: notes reviewed
/// and tokens spent.
pub fn review_progress(reviews: &[ReviewRecord]) -> (usize, u64) {
    (
        reviews.len(),
        reviews.iter().map(|review| review.tokens).sum(),
    )
}

#[cfg(test)]
mod note_review_tests {
    use super::{NoteReview, ReviewRun, review_progress};
    use roomia_core::vault::{
        garden::{PendingReview, ReviewAgent, ReviewPlan, ReviewSelection, ReviewState},
        metrics::ReviewRecord,
    };

    fn agent(name: &str, model: Option<&str>, quota_left: bool) -> ReviewAgent {
        ReviewAgent {
            agent: name.into(),
            models: vec!["opus".into(), "sonnet".into()],
            model: model.map(str::to_owned),
            heavy: true,
            weight: 1,
            quota_left,
            leader: false,
        }
    }

    /// `notes` pending notes of 1,000 tokens each, `left` tokens left today.
    fn plan(notes: usize, left: u64) -> ReviewPlan {
        ReviewPlan {
            pending: (0..notes)
                .map(|index| PendingReview {
                    note: format!("files/{index}.md"),
                    state: ReviewState::Never,
                    author: "opencode".into(),
                    tokens: 1_000,
                })
                .collect(),
            current: 4,
            never: notes,
            changed: 0,
            spent: 1_000,
            limit: 1_000 + left,
            agents: vec![
                agent("spent", None, false),
                agent("claude2", Some("opus"), true),
            ],
        }
    }

    fn planned(notes: usize, left: u64) -> NoteReview {
        let mut state = NoteReview::default();
        assert!(state.open());
        state.planned(Ok(plan(notes, left)));
        state
    }

    #[test]
    fn idle_shows_the_label_and_no_card() {
        let state = NoteReview::default();
        assert_eq!(state.label(), "Verify notes");
        assert!(!state.card_open());
        assert_eq!(state.message(), None);
        assert_eq!(state.summary(), None);
    }

    #[test]
    fn planned_starts_at_the_budget_and_the_strongest_reviewer_with_quota() {
        let state = planned(50, 20_500);
        assert_eq!(state.count(), Some(20));
        let (reviewer, model) = state.reviewer().expect("a reviewer");
        assert_eq!(reviewer.agent, "claude2", "the first one has no quota left");
        assert_eq!(model, Some("opus"));
        assert!(state.can_run());
        let all = planned(50, 100_000_000);
        assert_eq!(all.count(), Some(50), "never above the pending notes");
    }

    #[test]
    fn the_default_reviewer_is_never_the_leaders_account() {
        let mut only = plan(5, 100_000);
        only.agents = vec![agent("mine", None, true)];
        only.agents[0].leader = true;
        let mut state = NoteReview::default();
        assert!(state.open());
        state.planned(Ok(only));
        assert!(state.reviewer().is_none(), "the person must choose");
        assert!(!state.can_run());
        state.set_reviewer(0);
        assert!(state.can_run(), "a choice runs");
    }

    #[test]
    fn the_estimate_follows_the_count_and_the_reviewer() {
        let mut state = planned(1_200, 100_000_000);
        state.set_count(Some(100));
        let hundred = state.summary().unwrap();
        assert_eq!(
            (hundred.notes, hundred.batches, hundred.tokens),
            (100, 100, 100_000)
        );
        state.set_count(Some(1_000));
        assert!(state.summary().unwrap().budget_left < hundred.budget_left);
        state.step_count(-1_001);
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run());
        state.set_count(None);
        assert_eq!(state.count(), Some(1_200));
        state.set_reviewer(0);
        assert_eq!(state.reviewer().unwrap().0.agent, "spent");
        assert_eq!(state.reviewer().unwrap().1, None);
        state.set_model(Some("sonnet".into()));
        assert_eq!(state.reviewer().unwrap().1, Some("sonnet"));
        state.set_reviewer(9);
        assert_eq!(
            state.reviewer().unwrap().0.agent,
            "spent",
            "an unknown index is ignored"
        );
    }

    #[test]
    fn over_budget_or_no_reviewer_disables_run() {
        let mut state = planned(10, 3_000);
        state.set_count(Some(4));
        assert!(state.summary().unwrap().over_budget);
        assert_eq!(state.run(), None);
        let mut none = NoteReview::Planning;
        none.planned(Ok(ReviewPlan {
            agents: Vec::new(),
            ..plan(3, 100_000)
        }));
        assert!(!none.can_run());
        assert!(planned(0, 100_000).nothing_to_review());
    }

    #[test]
    fn run_sends_count_agent_and_model_then_shows_progress_and_one_line() {
        let mut state = planned(30, 100_000_000);
        state.set_count(Some(12));
        assert_eq!(
            state.run(),
            Some(ReviewRun {
                count: 12,
                agent: "claude2".into(),
                model: Some("opus".into()),
                selection: ReviewSelection::default(),
            })
        );
        assert_eq!(state.label(), "Reviewing...");
        assert!(!state.open(), "a click while running is ignored");
        state.close();
        assert!(state.is_running(), "Escape does not stop a run");
        let record = |tokens| ReviewRecord {
            note: "files/a.md".into(),
            author: "opencode".into(),
            model: String::new(),
            score: 8.0,
            sentence: String::new(),
            at: None,
            tokens,
        };
        let (done, tokens) = review_progress(&[record(900), record(1_100)]);
        state.progress(done, tokens);
        assert_eq!(
            state,
            NoteReview::Running {
                count: 12,
                done: 2,
                tokens: 2_000
            }
        );
        state.finish(Ok((11, 1)));
        assert_eq!(
            state.message(),
            Some(("Reviewed 11 notes, 1 failed".to_owned(), false))
        );
        assert!(state.open(), "a click after the end opens a new card");
    }

    #[test]
    fn the_chosen_categories_cut_the_plan_the_count_and_the_run() {
        // Four pending notes, the last two changed since their review.
        let mut mixed = plan(4, 100_000_000);
        for note in &mut mixed.pending[2..] {
            note.state = ReviewState::Changed;
        }
        mixed.never = 2;
        mixed.changed = 2;
        let mut state = NoteReview::default();
        assert!(state.open());
        state.planned(Ok(mixed));
        assert_eq!(state.selection(), Some(ReviewSelection::default()));
        assert_eq!(state.count(), Some(4));

        let never_only = ReviewSelection {
            never: true,
            changed: false,
        };
        state.set_selection(never_only);
        let plan = state.plan().expect("planned");
        assert_eq!((plan.notes(), plan.never, plan.changed), (2, 2, 0));
        assert_eq!(state.count(), Some(2), "All follows the notes");
        assert_eq!(state.summary().unwrap().tokens, 2_000);
        state.set_count(Some(1));
        state.set_selection(ReviewSelection::default());
        assert_eq!(state.count(), Some(1), "a count below All stays");
        assert_eq!(state.plan().unwrap().notes(), 4);

        state.set_selection(ReviewSelection {
            never: false,
            changed: false,
        });
        assert_eq!(state.count(), Some(0));
        assert!(!state.can_run(), "no category, nothing to review");
        assert_eq!(state.run(), None);

        state.set_selection(ReviewSelection {
            never: false,
            changed: true,
        });
        state.set_count(None);
        let run = state.run().expect("a run");
        assert_eq!((run.count, run.selection.changed), (2, true));
        assert!(!run.selection.never);
    }

    #[test]
    fn automatic_leaves_the_reviewer_to_routing() {
        let mut state = planned(3, 100_000);
        state.set_automatic();
        assert!(state.reviewer().is_none());
        assert!(state.can_run());
        let run = state.run().expect("a run");
        assert_eq!((run.agent.as_str(), run.model), ("auto", None));
    }

    #[test]
    fn cancel_closes_and_a_late_plan_is_dropped() {
        let mut state = planned(2, 300_000);
        state.close();
        assert_eq!(state, NoteReview::Idle);
        let mut closed = NoteReview::Planning;
        closed.close();
        closed.planned(Ok(plan(2, 300_000)));
        assert_eq!(closed, NoteReview::Idle);
        let mut failed = NoteReview::Planning;
        failed.planned(Err("no vault\n yet".into()));
        assert_eq!(failed.message(), Some(("no vault yet".to_owned(), true)));
    }
}
