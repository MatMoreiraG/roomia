//! Save the end of a discussion and its minutes in one meeting update.
//! A concluded record appears in Rooms::recent and no longer occupies a slot.
//! Final archival is separate so the person can resume or answer a plan first.

use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};

use super::{Actor, Limits, Meeting};

/// End at the current floor position, preserving any minutes written by hand.
pub fn finish(room: &Path, id: &str, actor: Actor, now: DateTime<Utc>) -> Result<Meeting> {
    let (meeting, _) = Meeting::update(room, id, now, |m| m.conclude_rounds(actor, now))?;
    Ok(meeting)
}

/// Reclaim a free slot and discard only the generated snapshot of the unfinished round.
pub fn resume(
    room: &Path,
    id: &str,
    actor: Actor,
    limits: Limits,
    now: DateTime<Utc>,
) -> Result<Meeting> {
    let (meeting, ()) = Meeting::update(room, id, now, |m| m.resume(actor, limits, now))?;
    Ok(meeting)
}

/// Seal a record without losing the option to resume a cut-short discussion.
pub fn archive(room: &Path, id: &str, now: DateTime<Utc>) -> Result<Meeting> {
    let (meeting, ()) = Meeting::update(room, id, now, Meeting::archive)?;
    Ok(meeting)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{
        Guest, NewTurn, Seat, Speaker, Status, TurnKind, rounds::Phase, slots::Rooms,
    };

    #[test]
    fn a_cut_short_round_releases_its_slot_then_finishes_in_place() -> Result<()> {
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
        let turn = |speaker| NewTurn {
            speaker,
            kind: TurnKind::Message,
            text: "Ship".into(),
            job: None,
            edited: false,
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
            m.speak("open", turn(Speaker::Leader), now)
        })?;
        let paused = finish(room, id, Actor::Leader, now)?;
        assert!(paused.incomplete());
        let rooms = Rooms::load(room)?;
        assert!(rooms.slots.iter().all(|slot| slot.active.is_none()));
        assert_eq!(rooms.recent, [paused]);
        assert!(archive(room, id, now).is_err());
        assert!(resume(room, id, Actor::Leader, Limits::default(), now).is_err());
        let running = resume(room, id, Actor::Person, Limits::default(), now)?;
        assert_eq!(running.phase(), Some(Phase::Guest(1)));
        Meeting::update(room, id, now, |m| {
            m.speak("review", turn(Speaker::Guest(1)), now)
        })?;
        let done = finish(room, id, Actor::Leader, now)?;
        assert!(!done.incomplete());
        assert_eq!(done.minutes(), done.generate_minutes());
        let archived = archive(room, id, now)?;
        assert_eq!(archived.status(), Status::Archived);
        assert_eq!(archived.turns().len(), 2);
        assert_eq!(Rooms::load(room)?.recent, [archived]);
        Ok(())
    }
}
