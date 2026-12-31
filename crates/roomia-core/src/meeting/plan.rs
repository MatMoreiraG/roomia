//! Record proposals and answers in the meeting file. Neither operation dispatches work.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::{Actor, Meeting, Step};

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
    use crate::meeting::{Approval, Guest, Seat, Speaker, Status};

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
    fn exhausted_versions_cannot_reuse_an_answer_target() -> Result<()> {
        let mut meeting = Meeting::draft("m".into(), "Release", "Ship?", Utc::now());
        meeting.status = Status::Concluded;
        meeting.plan_version = u32::MAX;
        assert!(meeting.propose_plan("Ship", vec![]).is_err());
        assert!(meeting.plan().is_none());
        Ok(())
    }
}
