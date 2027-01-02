//! Raised hands: a guest asks to speak outside the order with a reason of at most two lines,
//! and holds one hand at a time. The leader answers several together once the guests have had
//! their turns; an admitted hand is one extra turn, and a deferred one stays up.
//!
//! The hands are read from the events of every round. Call the methods inside
//! [`Meeting::update`].

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};

use super::{
    Actor, Meeting, Speaker, Status,
    events::{EventKind, HandAction},
    rounds::Phase,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HandState {
    Raised,
    Deferred,
    /// The extra turn is not taken yet.
    Admitted,
}

/// A hand that is still up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hand {
    pub seat: u8,
    pub reason: String,
    pub state: HandState,
}

/// One answer in a batch for [`Meeting::decide_hands`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandDecision {
    pub seat: u8,
    /// Any action but [`HandAction::Raise`].
    pub action: HandAction,
    /// May be empty.
    pub note: String,
}

impl Meeting {
    /// The hands still up, in the order of their last change, so admitted guests speak in the
    /// order they were admitted.
    pub fn hands(&self) -> Vec<Hand> {
        let mut hands: Vec<Hand> = Vec::new();
        for event in &self.events {
            match &event.kind {
                EventKind::Hand {
                    seat,
                    action,
                    reason,
                } => {
                    let held = hands.iter().position(|hand| hand.seat == *seat);
                    let held = held.map(|index| hands.remove(index));
                    let state = match action {
                        HandAction::Raise => HandState::Raised,
                        HandAction::Admit => HandState::Admitted,
                        HandAction::Defer => HandState::Deferred,
                        HandAction::Decline | HandAction::Withdraw => continue,
                    };
                    let reason = match held {
                        _ if *action == HandAction::Raise => reason.clone(),
                        Some(hand) => hand.reason,
                        None => continue,
                    };
                    hands.push(Hand {
                        seat: *seat,
                        reason,
                        state,
                    });
                }
                EventKind::Speaker {
                    speaker: Speaker::Guest(seat),
                    ..
                }
                | EventKind::Skip { seat, .. }
                | EventKind::Pass { seat } => {
                    hands.retain(|hand| hand.seat != *seat || hand.state != HandState::Admitted)
                }
                _ => {}
            }
        }
        hands
    }

    /// Hands awaiting the leader's review at the end of this round. Deferral keeps a
    /// hand up for the next round, even if another guest takes an extra turn now.
    pub fn hands_for_review(&self) -> Vec<Hand> {
        if self.phase() != Some(Phase::Complete) {
            return Vec::new();
        }
        let mut hands = self.hands();
        for event in self
            .events
            .iter()
            .rev()
            .take_while(|event| event.round == self.round)
        {
            if let EventKind::Hand {
                seat,
                action: HandAction::Defer,
                ..
            } = event.kind
            {
                hands.retain(|hand| hand.seat != seat || hand.state != HandState::Deferred);
            }
        }
        hands
    }

    /// Record a guest's request for an extra turn and return the event sequence. A retry with
    /// the same `id` adds nothing.
    pub fn raise_hand(
        &mut self,
        id: &str,
        seat: u8,
        reason: &str,
        now: DateTime<Utc>,
    ) -> Result<u64> {
        let reason = reason.trim();
        let kind = EventKind::Hand {
            seat,
            action: HandAction::Raise,
            reason: reason.to_owned(),
        };
        self.record_once(id, kind, now, |meeting| {
            ensure!(
                meeting.setup.guests.iter().any(|guest| guest.seat == seat),
                "no guest {seat}"
            );
            ensure!(!reason.is_empty(), "a raised hand needs a reason");
            ensure!(
                reason.lines().count() <= 2,
                "the reason of a raised hand takes at most two lines"
            );
            ensure!(
                meeting.hands().iter().all(|hand| hand.seat != seat),
                "guest {seat} already has a hand up"
            );
            Ok(())
        })
    }

    /// A guest may lower their own hand without a leader decision.
    pub fn withdraw_hand(&mut self, id: &str, seat: u8, now: DateTime<Utc>) -> Result<u64> {
        let kind = EventKind::Hand {
            seat,
            action: HandAction::Withdraw,
            reason: String::new(),
        };
        self.record_once(id, kind, now, |meeting| {
            ensure!(
                meeting.hands().iter().any(|hand| hand.seat == seat),
                "guest {seat} has no hand up"
            );
            Ok(())
        })
    }

    /// The leader answers several hands at once; nothing is recorded unless all are valid.
    /// Admit, defer and decline wait for the end of the guests' turns. A guest lowers their hand
    /// at any time, even an admitted one. Each event gets the ID `{id}#{seat}`, and a retry of
    /// the same batch adds nothing.
    pub fn decide_hands(
        &mut self,
        actor: Actor,
        id: &str,
        decisions: &[HandDecision],
        now: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(actor == Actor::Leader, "only the leader decides on hands");
        ensure!(!id.trim().is_empty(), "missing meeting event ID");
        ensure!(!decisions.is_empty(), "no hand to decide on");
        let batch: Vec<(String, EventKind)> = decisions
            .iter()
            .map(|decision| {
                let kind = EventKind::Hand {
                    seat: decision.seat,
                    action: decision.action,
                    reason: decision.note.clone(),
                };
                (format!("{id}#{}", decision.seat), kind)
            })
            .collect();
        let prefix = format!("{id}#");
        let recorded: Vec<_> = self
            .events
            .iter()
            .filter(|event| {
                event
                    .id
                    .strip_prefix(&prefix)
                    .is_some_and(|seat| seat.parse::<u8>().is_ok())
            })
            .collect();
        if !recorded.is_empty() {
            let same = recorded.len() == batch.len()
                && recorded
                    .iter()
                    .zip(&batch)
                    .all(|(event, (id, kind))| event.id == *id && event.kind == *kind);
            ensure!(same, "conflicting meeting event ID {id:?}");
            return Ok(());
        }
        self.expect(&[Status::Running], "decide on hands")?;
        let hands = self.hands();
        let turns_done = self.turns_phase() == Some(Phase::Complete);
        for (index, decision) in decisions.iter().enumerate() {
            let seat = decision.seat;
            ensure!(
                decisions[..index].iter().all(|other| other.seat != seat),
                "two decisions for guest {seat}"
            );
            let hand = hands
                .iter()
                .find(|hand| hand.seat == seat)
                .with_context(|| format!("guest {seat} has no hand up"))?;
            match decision.action {
                HandAction::Raise => anyhow::bail!("raising a hand is not a decision"),
                HandAction::Withdraw => {}
                HandAction::Admit | HandAction::Defer | HandAction::Decline => {
                    ensure!(turns_done, "hands wait for the end of the guests' turns");
                    ensure!(
                        hand.state != HandState::Admitted,
                        "the hand of guest {seat} is already admitted"
                    );
                }
            }
        }
        for (id, kind) in batch {
            self.add_event(&id, kind, now)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Guest, NewTurn, Seat, Setup, TurnKind};

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000, 0).unwrap()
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

    /// A running meeting with guests 1 and 2, right after the leader opened round 1.
    fn opened() -> Result<Meeting> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        let guest = |number| Guest {
            seat: number,
            runs_on: seat("codex"),
            role: "Critic".into(),
            instructions: String::new(),
            can_edit: false,
        };
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now());
        meeting.set_leader(seat("claude"))?;
        meeting.set_setup(Setup {
            guests: vec![guest(1), guest(2)],
            ..Setup::default()
        })?;
        meeting.start(Actor::Person, now())?;
        say(&mut meeting, "l", Speaker::Leader)?;
        Ok(meeting)
    }

    fn decision(seat: u8, action: HandAction) -> HandDecision {
        HandDecision {
            seat,
            action,
            note: String::new(),
        }
    }

    fn states(meeting: &Meeting) -> Vec<(u8, HandState)> {
        meeting
            .hands()
            .iter()
            .map(|hand| (hand.seat, hand.state))
            .collect()
    }

    #[test]
    fn a_guest_holds_one_hand_with_a_reason_of_two_lines() -> Result<()> {
        let mut meeting = opened()?;
        assert!(meeting.raise_hand("a", 3, "Why", now()).is_err());
        assert!(meeting.raise_hand("a", 1, "  ", now()).is_err());
        assert!(meeting.raise_hand("a", 1, "1\n2\n3", now()).is_err());
        let sequence = meeting.raise_hand("a", 1, "1\n2\n", now())?;
        assert_eq!(meeting.raise_hand("a", 1, "1\n2", now())?, sequence);
        assert!(meeting.raise_hand("b", 1, "Again", now()).is_err());
        meeting.decide_hands(
            Actor::Leader,
            "w",
            &[decision(1, HandAction::Withdraw)],
            now(),
        )?;
        assert!(meeting.hands().is_empty());
        meeting.raise_hand("b", 1, "Again", now())?;
        Ok(())
    }

    #[test]
    fn review_waits_for_the_floor_and_deferral_lasts_until_the_next_round() -> Result<()> {
        let mut meeting = opened()?;
        meeting.raise_hand("a", 1, "Locks", now())?;
        meeting.raise_hand("b", 2, "Tests", now())?;
        assert!(meeting.hands_for_review().is_empty());
        say(&mut meeting, "g1", Speaker::Guest(1))?;
        say(&mut meeting, "g2", Speaker::Guest(2))?;
        assert_eq!(meeting.hands_for_review(), meeting.hands());
        assert!(meeting.open_round(Actor::Leader, 2, now()).is_err());
        meeting.decide_hands(
            Actor::Leader,
            "review",
            &[
                decision(1, HandAction::Admit),
                decision(2, HandAction::Defer),
            ],
            now(),
        )?;
        assert_eq!(meeting.phase(), Some(Phase::Guest(1)));
        meeting.withdraw_hand("withdraw", 1, now())?;
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        assert!(meeting.hands_for_review().is_empty());
        meeting.open_round(Actor::Leader, 2, now())?;
        say(&mut meeting, "l2", Speaker::Leader)?;
        say(&mut meeting, "g3", Speaker::Guest(1))?;
        say(&mut meeting, "g4", Speaker::Guest(2))?;
        assert_eq!(meeting.hands_for_review(), meeting.hands());
        meeting.withdraw_hand("lower", 2, now())?;
        assert!(meeting.hands_for_review().is_empty());
        Ok(())
    }

    #[test]
    fn a_batch_is_decided_after_the_turns_and_admits_extra_ones() -> Result<()> {
        use HandAction::{Admit, Decline, Defer};

        let mut meeting = opened()?;
        meeting.raise_hand("h1", 1, "Locks", now())?;
        meeting.raise_hand("h2", 2, "Tests", now())?;
        let batch = [decision(2, Admit), decision(1, Admit)];
        assert!(
            meeting
                .decide_hands(Actor::Leader, "d", &batch, now())
                .is_err()
        );
        say(&mut meeting, "a", Speaker::Guest(1))?;
        say(&mut meeting, "b", Speaker::Guest(2))?;
        assert!(
            meeting
                .decide_hands(Actor::Person, "d", &batch, now())
                .is_err()
        );
        let twice = [decision(1, Admit), decision(1, Decline)];
        assert!(
            meeting
                .decide_hands(Actor::Leader, "d", &twice, now())
                .is_err()
        );
        assert_eq!(
            states(&meeting),
            [(1, HandState::Raised), (2, HandState::Raised)]
        );

        meeting.decide_hands(Actor::Leader, "d", &batch, now())?;
        let events = meeting.events().len();
        meeting.decide_hands(Actor::Leader, "d", &batch, now())?;
        assert_eq!(meeting.events().len(), events);
        assert!(
            meeting
                .decide_hands(Actor::Leader, "d", &batch[..1], now())
                .is_err()
        );
        assert!(meeting.open_round(Actor::Leader, 2, now()).is_err());
        assert_eq!(meeting.phase(), Some(Phase::Guest(2)));
        assert!(say(&mut meeting, "c", Speaker::Guest(1)).is_err());
        say(&mut meeting, "c", Speaker::Guest(2))?;
        say(&mut meeting, "e", Speaker::Guest(1))?;
        assert_eq!(meeting.phase(), Some(Phase::Complete));
        assert!(meeting.hands().is_empty());

        meeting.raise_hand("h3", 1, "More", now())?;
        meeting.decide_hands(Actor::Leader, "f", &[decision(1, Defer)], now())?;
        meeting.open_round(Actor::Leader, 2, now())?;
        assert_eq!(states(&meeting), [(1, HandState::Deferred)]);
        assert_eq!(meeting.hands()[0].reason, "More");
        say(&mut meeting, "l2", Speaker::Leader)?;
        say(&mut meeting, "g", Speaker::Guest(1))?;
        say(&mut meeting, "i", Speaker::Guest(2))?;
        meeting.decide_hands(Actor::Leader, "j", &[decision(1, Decline)], now())?;
        assert!(meeting.hands().is_empty());
        assert!(say(&mut meeting, "k", Speaker::Guest(1)).is_err());
        Ok(())
    }
}
