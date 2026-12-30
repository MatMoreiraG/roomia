//! What a meeting spent in tokens, added up from its [`EventKind::Usage`] events.
//!
//! Each event is the reading of one call; the leader's events are the spending attributed to
//! the meeting, not everything the leader's session used. This only reports: a meeting has no
//! ceiling of its own.

use super::{Meeting, Speaker, events::EventKind};
use crate::adapter::Usage;

/// The readings of one participant, or of the whole meeting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spending {
    /// The sum of the readings there are; `None` when there is none, which is not zero.
    pub known: Option<Usage>,
    /// Calls whose spending could not be read. While above zero, `known` is only a part.
    pub unavailable: usize,
}

impl Spending {
    /// The full spending, when every call has a reading.
    pub fn exact(&self) -> Option<Usage> {
        self.known.filter(|_| self.unavailable == 0)
    }

    fn read(&mut self, tokens: Option<Usage>) {
        match tokens {
            Some(tokens) => self.known.get_or_insert_default().add(tokens),
            None => self.unavailable += 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingUsage {
    /// The leader, then the guests in setup order, then anyone else with a reading.
    pub participants: Vec<(Speaker, Spending)>,
    pub total: Spending,
}

impl MeetingUsage {
    pub fn of(&self, speaker: Speaker) -> Option<&Spending> {
        self.participants
            .iter()
            .find(|(participant, _)| *participant == speaker)
            .map(|(_, spending)| spending)
    }

    fn entry(&mut self, speaker: Speaker) -> &mut Spending {
        let found = self
            .participants
            .iter()
            .position(|(participant, _)| *participant == speaker);
        let index = found.unwrap_or_else(|| {
            self.participants.push((speaker, Spending::default()));
            self.participants.len() - 1
        });
        &mut self.participants[index].1
    }
}

impl Meeting {
    /// A call known only from its turn, with no usage event, counts as unavailable.
    pub fn token_usage(&self) -> MeetingUsage {
        let mut usage = MeetingUsage {
            participants: Vec::new(),
            total: Spending::default(),
        };
        usage.entry(Speaker::Leader);
        for guest in &self.setup.guests {
            usage.entry(Speaker::Guest(guest.seat));
        }

        let mut jobs = Vec::new();
        for event in &self.events {
            if let EventKind::Usage {
                speaker,
                job,
                tokens,
            } = &event.kind
            {
                usage.entry(*speaker).read(*tokens);
                usage.total.read(*tokens);
                jobs.extend(job.as_deref());
            }
        }

        for turn in &self.turns {
            if let (Speaker::Leader | Speaker::Guest(_), Some(job)) =
                (turn.speaker, turn.job.as_deref())
                && !jobs.contains(&job)
            {
                jobs.push(job);
                usage.entry(turn.speaker).read(None);
                usage.total.read(None);
            }
        }
        // Turns without a job still show that a participant spoke, so it spent something.
        for turn in &self.turns {
            if matches!(turn.speaker, Speaker::Leader | Speaker::Guest(_))
                && *usage.entry(turn.speaker) == Spending::default()
            {
                usage.entry(turn.speaker).read(None);
                usage.total.read(None);
            }
        }
        usage
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use chrono::Utc;

    use super::*;
    use crate::meeting::{Guest, NewTurn, Seat, Status, TurnKind};

    fn meeting() -> Meeting {
        let mut meeting = Meeting::draft("m".into(), "A", "Topic", Utc::now());
        meeting.setup.guests = [1, 2]
            .map(|seat| Guest {
                seat,
                runs_on: Seat {
                    account: "codex".into(),
                    model: None,
                    effort: None,
                },
                role: "Critic".into(),
                instructions: String::new(),
                can_edit: false,
            })
            .into();
        meeting.status = Status::Running;
        meeting.round = 1;
        meeting
    }

    fn read(
        meeting: &mut Meeting,
        id: &str,
        speaker: Speaker,
        job: Option<&str>,
        input: Option<u64>,
    ) -> Result<()> {
        let kind = EventKind::Usage {
            speaker,
            job: job.map(Into::into),
            tokens: input.map(tokens),
        };
        meeting.add_event(id, kind, Utc::now())?;
        Ok(())
    }

    fn turn(meeting: &mut Meeting, speaker: Speaker, job: Option<&str>) -> Result<()> {
        let turn = NewTurn {
            speaker,
            kind: TurnKind::Message,
            text: "Text".into(),
            job: job.map(Into::into),
            edited: false,
        };
        meeting.add_turn(turn, Utc::now())?;
        Ok(())
    }

    fn tokens(input_tokens: u64) -> Usage {
        Usage {
            input_tokens,
            cached_tokens: input_tokens / 2,
            output_tokens: 1,
        }
    }

    #[test]
    fn readings_add_up_per_participant_and_in_total_once() -> Result<()> {
        let mut meeting = meeting();
        read(&mut meeting, "a", Speaker::Guest(1), Some("j1"), Some(10))?;
        read(&mut meeting, "b", Speaker::Guest(1), Some("j2"), Some(20))?;
        read(&mut meeting, "c", Speaker::Leader, None, Some(4))?;
        // A retried event is recorded once.
        read(&mut meeting, "c", Speaker::Leader, None, Some(4))?;
        turn(&mut meeting, Speaker::Guest(1), Some("j1"))?;

        let usage = meeting.token_usage();
        let guest = Usage {
            input_tokens: 30,
            cached_tokens: 15,
            output_tokens: 2,
        };
        assert_eq!(
            usage.of(Speaker::Guest(1)).and_then(Spending::exact),
            Some(guest)
        );
        assert_eq!(
            usage.of(Speaker::Leader).and_then(Spending::exact),
            Some(tokens(4))
        );
        assert_eq!(usage.of(Speaker::Guest(2)), Some(&Spending::default()));
        assert_eq!(
            usage.total.exact(),
            Some(Usage {
                input_tokens: 34,
                cached_tokens: 17,
                output_tokens: 3,
            })
        );
        Ok(())
    }

    #[test]
    fn missing_readings_are_never_counted_as_zero() -> Result<()> {
        let mut meeting = meeting();
        assert_eq!(meeting.token_usage().total, Spending::default());
        read(&mut meeting, "a", Speaker::Guest(1), Some("j1"), Some(10))?;
        read(&mut meeting, "b", Speaker::Guest(1), Some("j2"), None)?;
        // A job with a turn and no event, and a turn with neither.
        turn(&mut meeting, Speaker::Guest(2), Some("j3"))?;
        turn(&mut meeting, Speaker::Leader, None)?;
        turn(&mut meeting, Speaker::Person, None)?;

        let usage = meeting.token_usage();
        let partial = Spending {
            known: Some(tokens(10)),
            unavailable: 1,
        };
        let unread = Spending {
            known: None,
            unavailable: 1,
        };
        assert_eq!(usage.of(Speaker::Guest(1)), Some(&partial));
        assert_eq!(usage.of(Speaker::Guest(2)), Some(&unread));
        assert_eq!(usage.of(Speaker::Leader), Some(&unread));
        assert_eq!(usage.of(Speaker::Person), None);
        assert_eq!(usage.total.known, Some(tokens(10)));
        assert_eq!(usage.total.unavailable, 3);
        assert_eq!(usage.total.exact(), None);
        Ok(())
    }
}
