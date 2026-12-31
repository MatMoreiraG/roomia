//! The order of a round: the leader opens it, each guest speaks once in setup order, the guests
//! with an admitted hand speak again, then the leader opens the next round or concludes. The person speaks at any time, outside the order.
//!
//! The leader may set how many replies each guest has in the meeting. A guest without one left
//! gets no regular turn; an admitted hand or an allowed finish request still gives it the floor.
//! A guest may pass, which uses up the turn but no reply.
//!
//! The position is read from the events of the current round, so a reloaded or resumed meeting
//! continues where it stopped. Call the methods inside [`Meeting::update`].

use anyhow::{Result, bail, ensure};
use chrono::{DateTime, Utc};

use super::{
    Actor, Meeting, NewTurn, Speaker, Status, TurnKind,
    events::{EventKind, FinishAction},
    hands::HandState,
    priority::NextAction,
};

/// What the current round waits for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// The leader has not spoken in this round yet.
    Opening,
    /// The guest in this seat has the floor.
    Guest(u8),
    /// The guest in this seat spoke and asked to go on; the leader answers.
    FinishRequested(u8),
    /// Every guest had their turn, admitted hands included.
    Complete,
}

impl Meeting {
    /// What the round waits for; `None` unless the meeting is running.
    pub fn phase(&self) -> Option<Phase> {
        match self.turns_phase()? {
            Phase::Complete => Some(
                self.hands()
                    .iter()
                    .find(|hand| hand.state == HandState::Admitted)
                    .map_or(Phase::Complete, |hand| Phase::Guest(hand.seat)),
            ),
            phase => Some(phase),
        }
    }

    /// [`Meeting::phase`] without the extra turns of admitted hands.
    pub(super) fn turns_phase(&self) -> Option<Phase> {
        if self.status != Status::Running {
            return None;
        }
        let mut opened = false;
        let mut spoken = Vec::new();
        let mut finish = None;
        for event in self.events.iter().filter(|event| event.round == self.round) {
            match event.kind {
                EventKind::Speaker {
                    speaker: Speaker::Leader,
                    ..
                } => opened = true,
                EventKind::Speaker {
                    speaker: Speaker::Guest(seat),
                    ..
                }
                | EventKind::Skip { seat, .. }
                | EventKind::Pass { seat } => {
                    spoken.push(seat);
                    if finish == Some(Phase::Guest(seat)) {
                        finish = None;
                    }
                }
                EventKind::Finish { seat, action } => {
                    finish = match action {
                        FinishAction::Request => Some(Phase::FinishRequested(seat)),
                        FinishAction::Allow => Some(Phase::Guest(seat)),
                        FinishAction::Decline => None,
                    };
                }
                _ => {}
            }
        }
        if !opened {
            return Some(Phase::Opening);
        }
        let next = || {
            self.setup
                .guests
                .iter()
                .find(|guest| {
                    !spoken.contains(&guest.seat) && self.replies_left(guest.seat) != Some(0)
                })
                .map_or(Phase::Complete, |guest| Phase::Guest(guest.seat))
        };
        Some(finish.unwrap_or_else(next))
    }

    /// Messages each guest may post in the meeting; `None` is unlimited.
    pub fn replies(&self) -> Option<u32> {
        self.replies
    }

    /// Replies guest `seat` still has; `None` is unlimited. Passes and skipped turns use none.
    pub fn replies_left(&self, seat: u8) -> Option<u32> {
        let limit = self.replies?;
        let used = self
            .events
            .iter()
            .filter(|event| {
                matches!(
                    event.kind,
                    EventKind::Speaker { speaker: Speaker::Guest(by), .. } if by == seat
                )
            })
            .count();
        Some(limit.saturating_sub(u32::try_from(used).unwrap_or(u32::MAX)))
    }

    /// The leader sets how many replies each guest has, counting those already posted.
    pub fn set_replies(&mut self, actor: Actor, replies: u32) -> Result<()> {
        ensure!(actor == Actor::Leader, "only the leader sets the replies");
        self.expect(&[Status::Running], "set the replies")?;
        ensure!(replies > 0, "a guest needs at least 1 reply");
        self.replies = Some(replies);
        Ok(())
    }

    /// The next step of a running meeting; unanswered remarks from the person come first.
    pub fn next_step(&self) -> Option<NextAction<Phase>> {
        self.phase().map(|phase| self.prioritize_next_action(phase))
    }

    /// Record a message as a turn and an event, and return the event sequence. The leader speaks
    /// at any time, a guest only with the floor. A guest already speaking when the person sends a
    /// remark is still recorded. A retry with the same `id` adds nothing.
    pub fn speak(&mut self, id: &str, turn: NewTurn, now: DateTime<Utc>) -> Result<u64> {
        let kind = EventKind::Speaker {
            speaker: turn.speaker,
            text: turn.text.clone(),
        };
        self.record_once(id, kind, now, |meeting| {
            ensure!(
                turn.kind == TurnKind::Message,
                "only messages follow the speaker order"
            );
            match turn.speaker {
                Speaker::Leader => {}
                Speaker::Guest(seat) => {
                    let phase = meeting.phase();
                    ensure!(
                        phase == Some(Phase::Guest(seat)),
                        "guest {seat} does not have the floor: the round is at {phase:?}"
                    );
                }
                Speaker::Person => bail!("the person speaks through priority input"),
                Speaker::Roomia => bail!("roomia takes no turn in a round"),
            }
            meeting.add_turn(turn, now)?;
            Ok(())
        })
    }

    /// Pass over the guest with the floor, whose call failed or brought no reply. This uses up
    /// the turn, also the extra one of an admitted hand; the next round calls the guest again.
    pub fn skip_guest(
        &mut self,
        id: &str,
        seat: u8,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let reason = reason.trim();
        let kind = EventKind::Skip {
            seat,
            reason: reason.to_owned(),
        };
        self.record_once(id, kind, now, |meeting| {
            ensure!(!reason.is_empty(), "a skipped guest needs a reason");
            let phase = meeting.phase();
            ensure!(
                phase == Some(Phase::Guest(seat)),
                "guest {seat} does not have the floor: the round is at {phase:?}"
            );
            Ok(())
        })
    }

    /// The guest with the floor has nothing to add. This uses up the turn, as
    /// [`Meeting::skip_guest`] does, but it is not shown and uses no reply.
    pub fn pass_guest(&mut self, id: &str, seat: u8, now: DateTime<Utc>) -> Result<u64> {
        self.record_once(id, EventKind::Pass { seat }, now, |meeting| {
            let phase = meeting.phase();
            ensure!(
                phase == Some(Phase::Guest(seat)),
                "guest {seat} does not have the floor: the round is at {phase:?}"
            );
            Ok(())
        })
    }

    /// The guest who spoke last asks to go on. Call it in the same [`Meeting::update`] as their
    /// [`Meeting::speak`], or the next guest may already have been called.
    pub fn request_finish(&mut self, id: &str, seat: u8, now: DateTime<Utc>) -> Result<u64> {
        let kind = EventKind::Finish {
            seat,
            action: FinishAction::Request,
        };
        self.record_once(id, kind, now, |meeting| {
            let last = meeting
                .events
                .iter()
                .rev()
                .take_while(|event| event.round == meeting.round)
                .find_map(|event| match event.kind {
                    EventKind::Speaker {
                        speaker: Speaker::Guest(seat),
                        ..
                    } => Some(Some(seat)),
                    EventKind::Finish { .. } | EventKind::Skip { .. } | EventKind::Pass { .. } => {
                        Some(None)
                    }
                    _ => None,
                })
                .flatten();
            ensure!(
                last == Some(seat),
                "only the guest who just spoke asks to finish"
            );
            Ok(())
        })
    }

    /// A guest may ask to go on without sending any speech. Consume the current turn
    /// before asking, so a refusal passes the floor to the next guest.
    pub fn request_finish_without_message(
        &mut self,
        id: &str,
        seat: u8,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let kind = EventKind::Finish {
            seat,
            action: FinishAction::Request,
        };
        self.record_once(id, kind, now, |meeting| {
            meeting.skip_guest(&format!("{id}.skip"), seat, "Guest asked to go on.", now)?;
            Ok(())
        })
    }

    /// The leader lets the guest go on, or passes the floor to the next one.
    pub fn answer_finish(
        &mut self,
        actor: Actor,
        id: &str,
        seat: u8,
        allow: bool,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        ensure!(
            actor == Actor::Leader,
            "only the leader answers a finish request"
        );
        let action = if allow {
            FinishAction::Allow
        } else {
            FinishAction::Decline
        };
        self.record_once(id, EventKind::Finish { seat, action }, now, |meeting| {
            ensure!(
                meeting.phase() == Some(Phase::FinishRequested(seat)),
                "guest {seat} has no open finish request"
            );
            Ok(())
        })
    }

    /// The leader opens round `number` once the previous one is complete. Asking again for the
    /// round that is already open changes nothing.
    pub fn open_round(&mut self, actor: Actor, number: u32, now: DateTime<Utc>) -> Result<()> {
        ensure!(actor == Actor::Leader, "only the leader opens a round");
        self.expect(&[Status::Running], "open a round")?;
        if number == self.round {
            return Ok(());
        }
        ensure!(
            self.round.checked_add(1) == Some(number),
            "round {number} does not follow round {}",
            self.round
        );
        ensure!(
            self.phase() == Some(Phase::Complete),
            "round {} is not complete",
            self.round
        );
        self.expect_priority_answered()?;
        ensure!(!self.has_pending_checks(), "a check still awaits a result");
        ensure!(
            self.hands_for_review().is_empty(),
            "hands still await review"
        );
        self.next_round(now)
    }

    /// End the meeting and return whether its last round was cut short. Concluding approves
    /// nothing: a plan still waits for [`Meeting::answer_plan`] by the person.
    pub fn conclude_rounds(&mut self, actor: Actor, now: DateTime<Utc>) -> Result<bool> {
        self.expect(&[Status::Running], "conclude")?;
        if actor == Actor::Leader {
            self.expect_priority_answered()?;
        }
        let incomplete = self.phase() != Some(Phase::Complete)
            || self.has_pending_priority()
            || self.has_pending_checks()
            || !self.hands_for_review().is_empty();
        self.conclude(incomplete, now)?;
        Ok(incomplete)
    }

    fn expect_priority_answered(&self) -> Result<()> {
        ensure!(
            !self.has_pending_priority(),
            "the leader has not answered the person yet"
        );
        Ok(())
    }

    /// Run `check` and record the event, unless `id` is already recorded.
    pub(super) fn record_once(
        &mut self,
        id: &str,
        kind: EventKind,
        now: DateTime<Utc>,
        check: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<u64> {
        if self.event(id).is_none() {
            self.expect(&[Status::Running], "continue the round")?;
            check(self)?;
        }
        self.add_event(id, kind, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Approval, Guest, Limits, Seat, Setup};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
    }

    fn seat(account: &str) -> Seat {
        Seat {
            account: account.into(),
            model: None,
            effort: None,
        }
    }

    /// Guests sit in the order 2, 1 to tell setup order from seat order.
    fn start(meeting: &mut Meeting, limits: Limits) -> Result<()> {
        let guest = |number| Guest {
            seat: number,
            runs_on: seat("codex"),
            role: "Critic".into(),
            instructions: String::new(),
            can_edit: false,
        };
        meeting.set_leader(seat("claude"))?;
        meeting.set_setup(Setup {
            guests: vec![guest(2), guest(1)],
            limits,
            ..Setup::default()
        })?;
        meeting.start(Actor::Person, now())
    }

    fn running(limits: Limits) -> Result<Meeting> {
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now());
        start(&mut meeting, limits)?;
        Ok(meeting)
    }

    fn say(meeting: &mut Meeting, id: &str, speaker: Speaker) -> Result<u64> {
        let turn = NewTurn {
            speaker,
            kind: TurnKind::Message,
            text: format!("Message {id}"),
            job: None,
            edited: false,
        };
        meeting.speak(id, turn, now())
    }

    fn full_round(meeting: &mut Meeting) -> Result<()> {
        let round = meeting.round();
        say(meeting, &format!("{round}-l"), Speaker::Leader)?;
        say(meeting, &format!("{round}-2"), Speaker::Guest(2))?;
        say(meeting, &format!("{round}-1"), Speaker::Guest(1))?;
        Ok(())
    }

    #[test]
    fn guests_speak_once_in_setup_order_after_the_leader() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        assert_eq!(meeting.phase(), Some(Phase::Opening));
        assert!(say(&mut meeting, "a", Speaker::Guest(2)).is_err());
        say(&mut meeting, "b", Speaker::Leader)?;
        assert!(say(&mut meeting, "c", Speaker::Guest(1)).is_err());
        let sequence = say(&mut meeting, "d", Speaker::Guest(2))?;
        // A retry adds neither a turn nor an event.
        assert_eq!(say(&mut meeting, "d", Speaker::Guest(2))?, sequence);
        assert_eq!((meeting.turns().len(), meeting.events().len()), (2, 2));
        assert!(say(&mut meeting, "e", Speaker::Guest(2)).is_err());
        say(&mut meeting, "f", Speaker::Leader)?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));
        say(&mut meeting, "g", Speaker::Guest(1))?;
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        assert!(say(&mut meeting, "h", Speaker::Guest(1)).is_err());
        assert!(say(&mut meeting, "i", Speaker::Person).is_err());
        Ok(())
    }

    #[test]
    fn a_finish_request_holds_the_floor_until_the_leader_answers() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        say(&mut meeting, "l", Speaker::Leader)?;
        assert!(meeting.request_finish("r", 2, now()).is_err());
        say(&mut meeting, "a", Speaker::Guest(2))?;
        assert!(meeting.request_finish("r", 1, now()).is_err());
        meeting.request_finish("r", 2, now())?;
        assert_eq!(meeting.phase(), Some(Phase::FinishRequested(2)));
        assert!(say(&mut meeting, "b", Speaker::Guest(2)).is_err());
        assert!(say(&mut meeting, "b", Speaker::Guest(1)).is_err());
        assert!(
            meeting
                .answer_finish(Actor::Person, "ok", 2, true, now())
                .is_err()
        );
        meeting.answer_finish(Actor::Leader, "ok", 2, true, now())?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(2)));
        say(&mut meeting, "c", Speaker::Guest(2))?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));

        say(&mut meeting, "d", Speaker::Guest(1))?;
        meeting.request_finish("r2", 1, now())?;
        assert!(meeting.open_round(Actor::Leader, 2, now()).is_err());
        meeting.answer_finish(Actor::Leader, "no", 1, false, now())?;
        assert!(meeting.request_finish("r3", 1, now()).is_err());
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        Ok(())
    }

    #[test]
    fn a_skipped_guest_loses_only_the_turn_it_had() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        assert!(meeting.skip_guest("s", 2, "No reply", now()).is_err());
        say(&mut meeting, "l", Speaker::Leader)?;
        assert!(meeting.skip_guest("s", 1, "No reply", now()).is_err());
        assert!(meeting.skip_guest("s", 2, " ", now()).is_err());
        let sequence = meeting.skip_guest("s", 2, "No reply", now())?;
        assert_eq!(meeting.skip_guest("s", 2, "No reply", now())?, sequence);
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));
        assert!(say(&mut meeting, "late", Speaker::Guest(2)).is_err());

        say(&mut meeting, "a", Speaker::Guest(1))?;
        meeting.request_finish("r", 1, now())?;
        meeting.answer_finish(Actor::Leader, "ok", 1, true, now())?;
        meeting.skip_guest("s1", 1, "No reply", now())?;
        assert!(meeting.request_finish("r1", 1, now()).is_err());
        assert_eq!(meeting.phase(), Some(Phase::Complete));

        meeting.open_round(Actor::Leader, 2, now())?;
        say(&mut meeting, "l2", Speaker::Leader)?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(2)));
        Ok(())
    }

    #[test]
    fn a_pass_uses_the_turn_but_no_reply_and_is_not_in_the_minutes() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        say(&mut meeting, "l", Speaker::Leader)?;
        assert!(meeting.set_replies(Actor::Person, 1).is_err());
        assert!(meeting.set_replies(Actor::Leader, 0).is_err());
        meeting.set_replies(Actor::Leader, 1)?;
        assert!(meeting.pass_guest("p", 1, now()).is_err());
        meeting.pass_guest("p", 2, now())?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));
        assert!(meeting.request_finish("r", 2, now()).is_err());
        assert_eq!(meeting.replies_left(2), Some(1));
        say(&mut meeting, "a", Speaker::Guest(1))?;
        assert_eq!(meeting.replies_left(1), Some(0));
        assert_eq!(meeting.turns().len(), 2);

        // Guest 1 has no reply left, so only guest 2 gets the next round.
        meeting.open_round(Actor::Leader, 2, now())?;
        say(&mut meeting, "l2", Speaker::Leader)?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(2)));
        say(&mut meeting, "b", Speaker::Guest(2))?;
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        assert!(!meeting.generate_minutes().contains("Pass"));

        meeting.set_replies(Actor::Leader, 2)?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));
        Ok(())
    }

    #[test]
    fn an_admitted_hand_gives_a_turn_beyond_the_replies() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        say(&mut meeting, "l", Speaker::Leader)?;
        meeting.set_replies(Actor::Leader, 1)?;
        say(&mut meeting, "a", Speaker::Guest(2))?;
        meeting.raise_hand("h", 2, "One more", now())?;
        say(&mut meeting, "b", Speaker::Guest(1))?;
        let admit = crate::meeting::hands::HandDecision {
            seat: 2,
            action: crate::meeting::events::HandAction::Admit,
            note: String::new(),
        };
        meeting.decide_hands(Actor::Leader, "d", &[admit], now())?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(2)));
        meeting.pass_guest("p", 2, now())?;
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        assert!(meeting.hands().is_empty());
        Ok(())
    }

    #[test]
    fn only_the_leader_opens_the_next_number_after_a_complete_round() -> Result<()> {
        let mut meeting = running(Limits {
            rounds: Some(2),
            minutes: None,
        })?;
        assert!(meeting.open_round(Actor::Leader, 2, now()).is_err());
        full_round(&mut meeting)?;
        assert!(meeting.open_round(Actor::Person, 2, now()).is_err());
        assert!(meeting.open_round(Actor::Leader, 3, now()).is_err());
        meeting.record_priority_input(Actor::Person, "p", "Wait", now())?;
        assert!(matches!(
            meeting.next_step(),
            Some(NextAction::Priority(remarks)) if remarks.len() == 1
        ));
        assert!(meeting.open_round(Actor::Leader, 2, now()).is_err());
        assert!(meeting.conclude_rounds(Actor::Leader, now()).is_err());
        say(&mut meeting, "answer", Speaker::Leader)?;
        meeting.open_round(Actor::Leader, 2, now())?;
        meeting.open_round(Actor::Leader, 2, now())?;
        assert_eq!(meeting.round(), 2);
        assert_eq!(
            meeting.next_step(),
            Some(NextAction::Planned(Phase::Opening))
        );
        full_round(&mut meeting)?;
        assert!(meeting.open_round(Actor::Leader, 3, now()).is_err());
        Ok(())
    }

    #[test]
    fn the_leader_concludes_and_the_plan_waits_for_the_person() -> Result<()> {
        let mut meeting = running(Limits::default())?;
        full_round(&mut meeting)?;
        let version = meeting.propose_plan("Ship a preview.", Vec::new())?;
        assert!(!meeting.conclude_rounds(Actor::Leader, now())?);
        assert_eq!(meeting.phase(), None);
        assert_eq!(meeting.plan().unwrap().approval, Approval::Pending);
        assert!(
            meeting
                .answer_plan(Actor::Leader, version, true, now())
                .is_err()
        );
        meeting.answer_plan(Actor::Person, version, true, now())?;
        assert_eq!(meeting.plan().unwrap().approval, Approval::Approved);
        Ok(())
    }

    #[test]
    fn a_round_cut_short_continues_after_a_resume() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = Meeting::create(room, "Atlas", "Lock order", now())?
            .id()
            .to_owned();
        Meeting::update(room, &id, now(), |m| {
            start(m, Limits::default())?;
            say(m, "l", Speaker::Leader)?;
            say(m, "a", Speaker::Guest(2))?;
            m.request_finish("r", 2, now())?;
            assert!(m.conclude_rounds(Actor::Leader, now())?);
            Ok(())
        })?;
        let (resumed, ()) = Meeting::update(room, &id, now(), |m| {
            assert!(m.incomplete());
            m.resume(Actor::Person, Limits::default(), now())
        })?;
        assert_eq!(resumed.phase(), Some(Phase::FinishRequested(2)));
        assert!(Meeting::load(room, &id)?.damage().is_empty());
        Ok(())
    }
}
