//! Planning: the persisted record of a room's meetings, one JSON file each under
//! `<room>/meetings/`.
//!
//! The meeting runs no agent. [`edits::answer`] hands approved work to the merge runner.
//! The fields of [`Meeting`] are private so every change goes through a
//! checked method, applied and saved with [`Meeting::update`].
//!
//! ```text
//! draft ──propose──> proposed ──start──> running ──conclude──> concluded
//!   └───────────start────────────────────^    ^──resume (incomplete)──┘
//! draft, proposed, concluded ──archive──> archived
//! ```
//!
//! [`Actor`] is what the caller says it is: a surface that serves agents (CLI, MCP) must pass
//! [`Actor::Leader`] for them, never [`Actor::Person`].

pub mod checks;
pub mod conclude;
pub mod edits;
pub mod events;
pub mod hands;
pub mod minutes;
pub mod permissions;
pub mod plan;
pub mod priority;
pub mod proposal;
pub mod rounds;
pub mod slots;
mod store;
#[cfg(test)]
mod tests;
pub mod usage;
pub mod validate;

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{adapter::Effort, route::valid_agent_name};

pub use store::Listing;

/// The most guests a meeting seats besides the leader.
pub const MAX_GUESTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Draft,
    /// The leader filled the setup; the person has not started it.
    Proposed,
    Running,
    Concluded,
    Archived,
}

/// Who asks for a state change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    Person,
    Leader,
}

/// The account, model and effort a participant runs on; `None` leaves the account's default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Seat {
    pub account: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<Effort>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Guest {
    /// The number turns refer to; unique in the meeting.
    pub seat: u8,
    #[serde(flatten)]
    pub runs_on: Seat,
    /// The short role name shown on the card.
    pub role: String,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub can_edit: bool,
}

/// Limits on a meeting; `None` is unlimited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    #[serde(default)]
    pub rounds: Option<u32>,
    /// Minutes spent running; time spent concluded does not count.
    #[serde(default)]
    pub minutes: Option<u32>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Setup {
    /// "Let the leader choose": the leader fills the guests with [`Meeting::propose`].
    pub leader_chooses: bool,
    pub include_person: bool,
    pub guests: Vec<Guest>,
    pub limits: Limits,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Speaker {
    Person,
    Leader,
    /// A guest by [`Guest::seat`].
    Guest(u8),
    Roomia,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnKind {
    #[default]
    Message,
    CheckRequest,
    CommandResult,
    HandsReviewed,
    Decision,
}

/// The person's answer to a proposed plan or to a guest's edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approval {
    Pending,
    Approved,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// Counts from 1 in the order the turns were added.
    pub n: u32,
    pub round: u32,
    pub speaker: Speaker,
    #[serde(default)]
    pub kind: TurnKind,
    pub text: String,
    pub at: DateTime<Utc>,
    /// The job that produced the turn.
    #[serde(default)]
    pub job: Option<String>,
    /// Summary of the edits of this turn. A separate edit job is on its [`edits::EditRequest`].
    #[serde(default)]
    pub changes: Option<Approval>,
}

/// A turn to add with [`Meeting::add_turn`].
#[derive(Clone, Debug)]
pub struct NewTurn {
    pub speaker: Speaker,
    pub kind: TurnKind,
    pub text: String,
    pub job: Option<String>,
    /// The job edited files.
    pub edited: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Step {
    pub text: String,
    #[serde(default)]
    pub owner: Option<Speaker>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProposedPlan {
    /// Grows with every proposal, so an answer names the text it was given for.
    pub version: u32,
    pub decision: String,
    pub steps: Vec<Step>,
    /// Approval records acceptance only; it dispatches no job.
    pub approval: Approval,
    #[serde(default)]
    pub answered: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Meeting {
    id: String,
    created: DateTime<Utc>,
    updated: DateTime<Utc>,
    title: String,
    topic: String,
    leader: Option<Seat>,
    status: Status,
    setup: Setup,
    round: u32,
    /// Messages each guest may post in the meeting, as the leader set it; `None` is unlimited.
    #[serde(skip_serializing_if = "Option::is_none")]
    replies: Option<u32>,
    /// Concluded before the last round was over.
    incomplete: bool,
    running_since: Option<DateTime<Utc>>,
    ran_seconds: u64,
    slot: Option<String>,
    events: Vec<events::Event>,
    event_sequence: u64,
    turns: Vec<Turn>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    edits: Vec<edits::EditRequest>,
    minutes: String,
    plan: Option<ProposedPlan>,
    plan_version: u32,
    /// What could not be read from the file; see [`Meeting::damage`].
    #[serde(skip)]
    damage: Vec<String>,
}

impl Meeting {
    fn draft(id: String, title: &str, topic: &str, now: DateTime<Utc>) -> Self {
        Self {
            id,
            created: now,
            updated: now,
            title: title.trim().to_owned(),
            topic: topic.trim().to_owned(),
            leader: None,
            status: Status::Draft,
            setup: Setup::default(),
            round: 0,
            replies: None,
            incomplete: false,
            running_since: None,
            ran_seconds: 0,
            slot: None,
            events: Vec::new(),
            event_sequence: 0,
            turns: Vec::new(),
            edits: Vec::new(),
            minutes: String::new(),
            plan: None,
            plan_version: 0,
            damage: Vec::new(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn created(&self) -> DateTime<Utc> {
        self.created
    }

    pub fn updated(&self) -> DateTime<Utc> {
        self.updated
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub fn leader(&self) -> Option<&Seat> {
        self.leader.as_ref()
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn setup(&self) -> &Setup {
        &self.setup
    }

    /// The current round, 0 before the start.
    pub fn round(&self) -> u32 {
        self.round
    }

    pub fn incomplete(&self) -> bool {
        self.incomplete
    }

    pub fn turns(&self) -> &[Turn] {
        &self.turns
    }

    pub fn minutes(&self) -> &str {
        &self.minutes
    }

    pub fn plan(&self) -> Option<&ProposedPlan> {
        self.plan.as_ref()
    }

    /// Parts of the file that were unreadable and replaced or left out. The next update keeps a
    /// copy of the original file before writing.
    pub fn damage(&self) -> &[String] {
        &self.damage
    }

    /// The turns whose edits wait for the person.
    pub fn pending_changes(&self) -> impl Iterator<Item = &Turn> {
        self.turns
            .iter()
            .filter(|turn| turn.changes == Some(Approval::Pending))
    }

    /// Whether the time limit is spent: guests take no more turns and no round opens.
    pub fn time_is_up(&self, now: DateTime<Utc>) -> bool {
        self.setup
            .limits
            .minutes
            .is_some_and(|minutes| self.seconds_run(now) >= u64::from(minutes) * 60)
    }

    /// Seconds spent running, over every resume.
    pub fn seconds_run(&self, now: DateTime<Utc>) -> u64 {
        let current = self
            .running_since
            .map_or(0, |since| (now - since).num_seconds().max(0) as u64);
        self.ran_seconds.saturating_add(current)
    }

    fn expect(&self, allowed: &[Status], action: &str) -> Result<()> {
        ensure!(
            allowed.contains(&self.status),
            "cannot {action}: the meeting is {:?}",
            self.status
        );
        Ok(())
    }

    fn before_start(&self, action: &str) -> Result<()> {
        self.expect(&[Status::Draft, Status::Proposed], action)
    }

    pub fn set_subject(&mut self, title: &str, topic: &str) -> Result<()> {
        self.before_start("change the topic")?;
        self.title = title.trim().to_owned();
        self.topic = topic.trim().to_owned();
        Ok(())
    }

    pub fn set_leader(&mut self, leader: Seat) -> Result<()> {
        self.before_start("change the leader")?;
        check_seat(&leader)?;
        self.leader = Some(leader);
        Ok(())
    }

    /// Replace the setup. An unfinished one is accepted; [`Meeting::start`] requires guests.
    pub fn set_setup(&mut self, setup: Setup) -> Result<()> {
        self.before_start("change the setup")?;
        check_guests(&setup.guests)?;
        check_limits(setup.limits)?;
        self.setup = setup;
        Ok(())
    }

    /// Back to a draft, so the person can ask the leader for other guests.
    pub fn reopen(&mut self) -> Result<()> {
        self.before_start("reopen the draft")?;
        self.status = Status::Draft;
        Ok(())
    }

    /// The leader fills the guests and leaves the meeting for the person to check and start.
    pub fn propose(&mut self, guests: Vec<Guest>) -> Result<()> {
        self.before_start("propose a setup")?;
        ensure!(!guests.is_empty(), "propose at least one guest");
        check_guests(&guests)?;
        self.setup.guests = guests;
        self.status = Status::Proposed;
        Ok(())
    }

    /// Open round 1. Only the person starts a meeting.
    pub fn start(&mut self, actor: Actor, now: DateTime<Utc>) -> Result<()> {
        ensure!(actor == Actor::Person, "only the person starts a meeting");
        self.before_start("start")?;
        ensure!(!self.topic.is_empty(), "the meeting has no topic");
        ensure!(self.leader.is_some(), "the meeting has no leader");
        ensure!(!self.setup.guests.is_empty(), "the meeting has no guest");
        self.status = Status::Running;
        self.round = 1;
        self.running_since = Some(now);
        Ok(())
    }

    /// Checks the limits only; [`Meeting::open_round`] also checks that the round is over.
    fn next_round(&mut self, now: DateTime<Utc>) -> Result<()> {
        self.expect(&[Status::Running], "open a round")?;
        ensure!(!self.time_is_up(now), "the time limit is spent");
        if let Some(limit) = self.setup.limits.rounds {
            ensure!(self.round < limit, "the limit of {limit} rounds is reached");
        }
        self.round = self.round.saturating_add(1);
        Ok(())
    }

    /// Append a turn and return its number. A message from the person seats them.
    /// This does not check the speaker order; the leader and guests use [`Meeting::speak`].
    pub fn add_turn(&mut self, turn: NewTurn, now: DateTime<Utc>) -> Result<u32> {
        self.expect(&[Status::Running], "add a turn")?;
        ensure!(!turn.text.trim().is_empty(), "the turn has no text");
        let mut can_edit = false;
        if let Speaker::Guest(seat) = turn.speaker {
            let guest = self.setup.guests.iter().find(|guest| guest.seat == seat);
            can_edit = guest.with_context(|| format!("no guest {seat}"))?.can_edit;
            // A turn whose edits already exist is recorded even late, so they are not lost.
            ensure!(
                turn.edited || !self.time_is_up(now),
                "the time limit is spent"
            );
        }
        if turn.edited {
            ensure!(can_edit, "only a guest allowed to edit brings changes");
            ensure!(turn.job.is_some(), "changes need the job that made them");
        }
        let n = self
            .turns
            .iter()
            .map(|turn| turn.n)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        self.setup.include_person |= turn.speaker == Speaker::Person;
        self.turns.push(Turn {
            n,
            round: self.round,
            speaker: turn.speaker,
            kind: turn.kind,
            text: turn.text,
            at: now,
            job: turn.job,
            changes: turn.edited.then_some(Approval::Pending),
        });
        Ok(n)
    }

    /// Update the turn only through [`edits::answer`] or [`edits::recover`]. Even archived
    /// meetings can have outstanding reviews.
    fn answer_changes(&mut self, actor: Actor, turn: u32, approve: bool) -> Result<()> {
        ensure!(actor == Actor::Person, "only the person answers changes");
        let changes = self
            .turns
            .iter_mut()
            .find(|candidate| candidate.n == turn)
            .and_then(|turn| turn.changes.as_mut());
        match changes {
            Some(changes @ Approval::Pending) => *changes = answer(approve),
            Some(_) => bail!("the changes of turn {turn} are already answered"),
            None => bail!("turn {turn} has no changes"),
        }
        Ok(())
    }

    /// Newest usage first, including replies with requests alone. Older records
    /// may only have a job on the spoken turn. A resume starts fresh conversations.
    pub fn guest_jobs(&self) -> impl Iterator<Item = (u8, &str)> {
        let since = self.running_since;
        let usage = self
            .events
            .iter()
            .rev()
            .filter_map(move |event| match &event.kind {
                events::EventKind::Usage {
                    speaker: Speaker::Guest(seat),
                    job: Some(job),
                    ..
                } if since.is_none_or(|start| event.at >= start) => Some((*seat, job.as_str())),
                _ => None,
            });
        usage.chain(
            self.turns
                .iter()
                .rev()
                .filter_map(move |turn| match turn.speaker {
                    Speaker::Guest(seat) if since.is_none_or(|start| turn.at >= start) => {
                        Some((seat, turn.job.as_deref()?))
                    }
                    _ => None,
                }),
        )
    }

    /// End the discussion, by the leader or the person. This approves nothing.
    pub fn conclude(&mut self, incomplete: bool, now: DateTime<Utc>) -> Result<()> {
        self.expect(&[Status::Running], "conclude")?;
        self.ran_seconds = self.seconds_run(now);
        self.running_since = None;
        self.incomplete = incomplete;
        self.status = Status::Concluded;
        if self.minutes.is_empty() {
            self.minutes = self.generate_minutes();
        }
        Ok(())
    }

    /// Reopen an incomplete meeting with new limits. Its draft plan is dropped.
    pub fn resume(&mut self, actor: Actor, limits: Limits, now: DateTime<Utc>) -> Result<()> {
        ensure!(actor == Actor::Person, "only the person resumes a meeting");
        self.expect(&[Status::Concluded], "resume")?;
        ensure!(self.incomplete, "the meeting is complete");
        ensure!(
            self.plan
                .as_ref()
                .is_none_or(|plan| plan.approval != Approval::Approved),
            "the plan is already approved"
        );
        check_limits(limits)?;
        if self.has_generated_minutes() {
            self.minutes.clear();
        }
        self.setup.limits = limits;
        self.plan = None;
        self.incomplete = false;
        self.status = Status::Running;
        self.running_since = Some(now);
        Ok(())
    }

    fn has_generated_minutes(&self) -> bool {
        !self.minutes.is_empty() && self.minutes == self.generate_minutes()
    }

    pub fn set_minutes(&mut self, minutes: &str) -> Result<()> {
        self.expect(&[Status::Running, Status::Concluded], "write the minutes")?;
        self.minutes = minutes.to_owned();
        Ok(())
    }

    /// Put a new plan up for approval and return its version. An approved plan stays.
    pub fn propose_plan(&mut self, decision: &str, steps: Vec<Step>) -> Result<u32> {
        self.expect(&[Status::Running, Status::Concluded], "propose a plan")?;
        ensure!(
            self.plan
                .as_ref()
                .is_none_or(|plan| plan.approval != Approval::Approved),
            "the plan is already approved"
        );
        ensure!(!decision.trim().is_empty(), "the plan has no decision");
        self.check_steps(&steps)?;
        let generated = self.has_generated_minutes();
        self.plan_version = self
            .plan_version
            .checked_add(1)
            .context("plan version exhausted")?;
        self.plan = Some(ProposedPlan {
            version: self.plan_version,
            decision: decision.to_owned(),
            steps,
            approval: Approval::Pending,
            answered: None,
        });
        if generated {
            self.minutes = self.generate_minutes();
        }
        Ok(self.plan_version)
    }

    /// The person approves or rejects plan `version` of a complete, concluded meeting.
    pub fn answer_plan(
        &mut self,
        actor: Actor,
        version: u32,
        approve: bool,
        now: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(actor == Actor::Person, "only the person answers the plan");
        self.expect(&[Status::Concluded], "answer the plan")?;
        ensure!(!self.incomplete, "the last round ended early");
        let generated = self.has_generated_minutes();
        let plan = self.plan.as_mut().context("no plan was proposed")?;
        ensure!(plan.version == version, "the plan changed; read it again");
        ensure!(
            plan.approval == Approval::Pending,
            "the plan is already answered"
        );
        plan.approval = answer(approve);
        plan.answered = Some(now);
        if generated {
            self.minutes = self.generate_minutes();
        }
        Ok(())
    }

    pub fn archive(&mut self) -> Result<()> {
        self.expect(
            &[Status::Draft, Status::Proposed, Status::Concluded],
            "archive",
        )?;
        ensure!(!self.incomplete, "resume the incomplete meeting first");
        self.status = Status::Archived;
        Ok(())
    }
}

fn answer(approve: bool) -> Approval {
    if approve {
        Approval::Approved
    } else {
        Approval::Rejected
    }
}

fn check_seat(seat: &Seat) -> Result<()> {
    ensure!(
        valid_agent_name(&seat.account),
        "{:?} is not an account",
        seat.account
    );
    Ok(())
}

fn check_guests(guests: &[Guest]) -> Result<()> {
    ensure!(guests.len() <= MAX_GUESTS, "at most {MAX_GUESTS} guests");
    for (index, guest) in guests.iter().enumerate() {
        check_seat(&guest.runs_on)?;
        ensure!(!guest.role.trim().is_empty(), "a guest has no role");
        ensure!(
            guests[..index].iter().all(|other| other.seat != guest.seat),
            "two guests have seat {}",
            guest.seat
        );
    }
    Ok(())
}

fn check_limits(limits: Limits) -> Result<()> {
    ensure!(
        limits.rounds != Some(0) && limits.minutes != Some(0),
        "a limit must be at least 1"
    );
    Ok(())
}
