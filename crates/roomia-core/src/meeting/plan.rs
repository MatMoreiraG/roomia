//! Record proposals and answers in the meeting file. Neither operation dispatches work.

use std::path::Path;

use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};

use super::{Actor, Meeting, Speaker, Step};

impl Meeting {
    /// Every step says something, and its owner, if it has one, can take it on.
    pub(super) fn check_steps(&self, steps: &[Step]) -> Result<()> {
        for (index, step) in steps.iter().enumerate() {
            let number = index + 1;
            ensure!(!step.text.trim().is_empty(), "step {number} has no text");
            match step.owner {
                None | Some(Speaker::Person | Speaker::Leader) => {}
                Some(Speaker::Guest(seat)) => ensure!(
                    self.setup.guests.iter().any(|guest| guest.seat == seat),
                    "step {number} belongs to guest {seat}, who is not in the meeting"
                ),
                Some(Speaker::Roomia) => bail!("step {number}: roomia owns no step"),
            }
        }
        Ok(())
    }
}

/// Save a pending draft and return the version the person must review.
pub fn save(
    room: &Path,
    id: &str,
    decision: &str,
    steps: Vec<Step>,
    now: DateTime<Utc>,
) -> Result<(Meeting, u32)> {
    Meeting::update(room, id, now, |m| m.propose_plan(decision, steps))
}

/// Record the person's answer only if the reviewed version is still pending.
pub fn answer(
    room: &Path,
    id: &str,
    actor: Actor,
    version: u32,
    approve: bool,
    now: DateTime<Utc>,
) -> Result<Meeting> {
    let (meeting, ()) = Meeting::update(room, id, now, |m| {
        m.answer_plan(actor, version, approve, now)
    })?;
    Ok(meeting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Approval, Guest, Seat, Status};

    #[test]
    fn only_the_person_can_accept_the_saved_revision() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let draft = Meeting::create(room, "Release", "Ship?", now)?;
        let id = draft.id();
        let seat = |name: &str| Seat {
            account: name.into(),
            model: None,
            effort: None,
        };
        Meeting::update(room, id, now, |m| {
            m.set_leader(seat("claude"))?;
            m.propose(vec![Guest {
                seat: 1,
                runs_on: seat("codex"),
                role: "Reviewer".into(),
                instructions: String::new(),
                can_edit: false,
            }])?;
            m.start(Actor::Person, now)?;
            m.conclude(false, now)
        })?;
        let (_, first) = save(room, id, "Ship", vec![], now)?;
        answer(room, id, Actor::Person, first, false, now)?;
        let step = Step {
            text: "Review".into(),
            owner: Some(Speaker::Guest(1)),
        };
        let (pending, next) = save(room, id, "Preview", vec![step.clone()], now)?;
        assert!(next > first);
        assert_eq!(pending.plan().unwrap().approval, Approval::Pending);
        assert!(answer(room, id, Actor::Leader, next, true, now).is_err());
        assert!(answer(room, id, Actor::Person, first, true, now).is_err());
        assert_eq!(Meeting::load(room, id)?, pending);
        answer(room, id, Actor::Person, next, true, now)?;
        let saved = Meeting::load(room, id)?;
        let plan = saved.plan().unwrap();
        assert_eq!(plan.approval, Approval::Approved);
        assert_eq!(plan.answered, Some(now));
        assert_eq!(plan.steps, [step]);
        assert_eq!(saved.minutes(), saved.generate_minutes());
        assert_eq!(saved.status(), Status::Concluded);
        assert!(!room.join("jobs").exists());
        assert!(save(room, id, "Replace", vec![], now).is_err());
        Ok(())
    }

    #[test]
    fn a_step_needs_text_and_an_owner_from_the_meeting() -> Result<()> {
        let mut meeting = Meeting::draft("m".into(), "Release", "Ship?", Utc::now());
        meeting.status = Status::Concluded;
        meeting.setup.guests = vec![Guest {
            seat: 1,
            runs_on: Seat {
                account: "codex".into(),
                model: None,
                effort: None,
            },
            role: "Reviewer".into(),
            instructions: String::new(),
            can_edit: false,
        }];
        let step = |text: &str, owner| Step {
            text: text.into(),
            owner,
        };
        for wrong in [
            step("Review", Some(Speaker::Guest(2))),
            step("Review", Some(Speaker::Roomia)),
            step(" ", Some(Speaker::Leader)),
        ] {
            assert!(meeting.propose_plan("Ship", vec![wrong]).is_err());
        }
        assert!(meeting.plan().is_none());
        let steps = [
            Some(Speaker::Guest(1)),
            Some(Speaker::Leader),
            Some(Speaker::Person),
            None,
        ]
        .map(|owner| step("Review", owner))
        .to_vec();
        assert_eq!(meeting.propose_plan("Ship", steps)?, 1);
        Ok(())
    }

    #[test]
    fn exhausted_versions_cannot_reuse_an_answer_target() -> Result<()> {
        let mut meeting = Meeting::draft("m".into(), "Release", "Ship?", Utc::now());
        meeting.status = Status::Concluded;
        meeting.plan_version = u32::MAX;
        assert!(meeting.propose_plan("Ship", vec![]).is_err());
        assert!(meeting.plan().is_none());
        Ok(())
    }
}
