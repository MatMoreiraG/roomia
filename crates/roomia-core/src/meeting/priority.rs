//! Owner priority input: record remarks from the person immediately, seat them when needed,
//! and let pending remarks preempt the next scheduled meeting action.

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};

use super::{
    Actor, Meeting, Speaker, Status,
    checks::CheckRequest,
    events::{Event, EventKind},
};

/// A priority remark recorded by the meeting owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PriorityInput {
    pub id: String,
    pub sequence: u64,
    pub at: DateTime<Utc>,
    pub round: u32,
    pub text: String,
}

/// Receipt returned when owner priority input is recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriorityReceipt {
    /// Event sequence assigned to this input (original sequence on an idempotent retry).
    pub sequence: u64,
    /// True when recording this input joined the owner to the meeting.
    pub joined: bool,
    /// True when `id` matched an already-recorded priority event.
    pub duplicate: bool,
}

/// Either pending owner priority inputs that preempt the schedule, or the planned next action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NextAction<T> {
    Priority(Vec<PriorityInput>),
    Planned(T),
}

fn addresses_priority(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::Speaker {
            speaker: Speaker::Leader,
            ..
        } | EventKind::Decision {
            speaker: Speaker::Leader,
            ..
        }
    )
}

fn as_priority(event: &Event) -> Option<PriorityInput> {
    let EventKind::Priority { text } = &event.kind else {
        return None;
    };
    Some(PriorityInput {
        id: event.id.clone(),
        sequence: event.sequence,
        at: event.at,
        round: event.round,
        text: text.clone(),
    })
}

impl Meeting {
    /// Whether the person (meeting owner) is currently seated in the meeting.
    pub fn person_joined(&self) -> bool {
        self.setup.include_person
    }

    /// Seat the person in the meeting. Returns `true` when membership changed.
    pub fn join_person(&mut self, actor: Actor) -> Result<bool> {
        ensure!(actor == Actor::Person, "only the person joins a meeting");
        self.expect(
            &[Status::Draft, Status::Proposed, Status::Running],
            "join the meeting",
        )?;
        let changed = !self.setup.include_person;
        self.setup.include_person = true;
        Ok(changed)
    }

    /// Unseat the person from the meeting. Returns `true` when membership changed.
    pub fn leave_person(&mut self, actor: Actor) -> Result<bool> {
        ensure!(actor == Actor::Person, "only the person leaves a meeting");
        self.expect(
            &[Status::Draft, Status::Proposed, Status::Running],
            "leave the meeting",
        )?;
        let changed = self.setup.include_person;
        self.setup.include_person = false;
        Ok(changed)
    }

    /// Record an owner priority remark immediately as a meeting event, joining the owner
    /// when they are not yet seated. Idempotent on retries with the same `id` and text.
    pub fn record_priority_input(
        &mut self,
        actor: Actor,
        id: &str,
        text: &str,
        now: DateTime<Utc>,
    ) -> Result<PriorityReceipt> {
        ensure!(
            actor == Actor::Person,
            "only the person sends priority input"
        );
        let text = text.trim();
        ensure!(!text.is_empty(), "the priority input has no text");
        let duplicate = self.event(id).is_some();
        let sequence = self.add_event(
            id,
            EventKind::Priority {
                text: text.to_owned(),
            },
            now,
        )?;
        let joined = if duplicate {
            false
        } else {
            let was_out = !self.setup.include_person;
            self.setup.include_person = true;
            was_out
        };
        Ok(PriorityReceipt {
            sequence,
            joined,
            duplicate,
        })
    }

    /// Every priority remark recorded in this meeting, in sequence order.
    pub fn priority_inputs(&self) -> Vec<PriorityInput> {
        self.events.iter().filter_map(as_priority).collect()
    }

    fn events_after_last_leader_action(&self) -> &[Event] {
        match self.events.iter().rposition(addresses_priority) {
            Some(index) => &self.events[index + 1..],
            None => &self.events,
        }
    }

    /// Unaddressed owner priority remarks recorded after the last leader response,
    /// in sequence order.
    pub fn pending_priority_inputs(&self) -> Vec<PriorityInput> {
        self.events_after_last_leader_action()
            .iter()
            .filter_map(as_priority)
            .collect()
    }

    /// Whether any owner priority remark awaits leader attention.
    pub fn has_pending_priority(&self) -> bool {
        self.events_after_last_leader_action()
            .iter()
            .any(|event| matches!(event.kind, EventKind::Priority { .. }))
    }

    /// Checks wait behind the person's remarks, but ahead of all scheduled turns and
    /// decisions. A stopped meeting or an expired time limit needs no new command.
    pub fn next_check_to_route(&self, now: DateTime<Utc>) -> Option<CheckRequest> {
        if self.status != Status::Running || self.has_pending_priority() || self.time_is_up(now) {
            return None;
        }
        self.next_pending_check()
    }

    /// Give pending owner priority remarks precedence over `planned` while the meeting runs.
    pub fn prioritize_next_action<T>(&self, planned: T) -> NextAction<T> {
        if self.status == Status::Running {
            let pending = self.pending_priority_inputs();
            if !pending.is_empty() {
                return NextAction::Priority(pending);
            }
        }
        NextAction::Planned(planned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::{Guest, Limits, Seat, events::HandAction};
    use chrono::TimeDelta;

    fn start(meeting: &mut Meeting, now: DateTime<Utc>) -> Result<()> {
        let seat = |account: &str| Seat {
            account: account.into(),
            model: None,
            effort: None,
        };
        meeting.set_leader(seat("claude"))?;
        meeting.propose(vec![Guest {
            seat: 1,
            runs_on: seat("codex"),
            role: "Reviewer".into(),
            instructions: String::new(),
            can_edit: false,
        }])?;
        meeting.start(Actor::Person, now)
    }

    #[test]
    fn priority_input_records_event_joins_owner_and_is_idempotent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let meeting = Meeting::create(room, "Atlas", "Lock order", now)?;
        let id = meeting.id().to_owned();

        assert!(
            Meeting::update(room, &id, now, |m| {
                m.record_priority_input(Actor::Person, "p1", "Hold on", now)
            })
            .is_err()
        );
        assert!(!Meeting::load(room, &id)?.person_joined());

        Meeting::update(room, &id, now, |m| start(m, now))?;
        assert!(!Meeting::load(room, &id)?.person_joined());

        assert!(
            Meeting::update(room, &id, now, |m| {
                m.record_priority_input(Actor::Leader, "p1", "Hold on", now)
            })
            .is_err()
        );
        assert!(
            Meeting::update(room, &id, now, |m| {
                m.record_priority_input(Actor::Person, "p1", "   ", now)
            })
            .is_err()
        );
        assert!(!Meeting::load(room, &id)?.person_joined());

        let (saved, receipt) = Meeting::update(room, &id, now, |m| {
            m.record_priority_input(Actor::Person, "p1", "  Pause and check locks  ", now)
        })?;
        assert_eq!(
            receipt,
            PriorityReceipt {
                sequence: 1,
                joined: true,
                duplicate: false,
            }
        );
        assert!(saved.person_joined());
        assert_eq!(
            saved.event("p1").map(|e| &e.kind),
            Some(&EventKind::Priority {
                text: "Pause and check locks".into(),
            })
        );

        let later = now + TimeDelta::seconds(5);
        let (retry, retry_receipt) = Meeting::update(room, &id, later, |m| {
            m.record_priority_input(Actor::Person, "p1", "Pause and check locks", later)
        })?;
        assert_eq!(
            retry_receipt,
            PriorityReceipt {
                sequence: 1,
                joined: false,
                duplicate: true,
            }
        );
        assert_eq!(retry.events(), saved.events());

        assert!(
            Meeting::update(room, &id, later, |m| {
                m.record_priority_input(Actor::Person, "p1", "Different text", later)
            })
            .is_err()
        );

        let (second, second_receipt) = Meeting::update(room, &id, later, |m| {
            m.record_priority_input(Actor::Person, "p2", "Also check macOS", later)
        })?;
        assert_eq!(
            second_receipt,
            PriorityReceipt {
                sequence: 2,
                joined: false,
                duplicate: false,
            }
        );
        assert_eq!(second.priority_inputs().len(), 2);
        Ok(())
    }

    #[test]
    fn pending_priority_preempts_next_action_until_leader_responds() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let id = Meeting::create(room, "Atlas", "Lock order", now)?
            .id()
            .to_owned();
        let (meeting, ()) = Meeting::update(room, &id, now, |m| start(m, now))?;

        assert!(!meeting.has_pending_priority());
        assert_eq!(
            meeting.prioritize_next_action("guest-1"),
            NextAction::Planned("guest-1")
        );

        let (meeting, ()) = Meeting::update(room, &id, now, |m| {
            m.record_priority_input(Actor::Person, "p1", "Focus on security", now)?;
            // In-flight guest output, usage, hands and checks do not clear owner priority.
            m.add_event(
                "g1",
                EventKind::Speaker {
                    speaker: Speaker::Guest(1),
                    text: "Finished earlier thought".into(),
                },
                now,
            )?;
            m.add_event(
                "u1",
                EventKind::Usage {
                    speaker: Speaker::Guest(1),
                    job: Some("abcde".into()),
                    tokens: None,
                },
                now,
            )?;
            m.add_event(
                "h1",
                EventKind::Hand {
                    seat: 1,
                    action: HandAction::Raise,
                    reason: "Follow-up".into(),
                },
                now,
            )?;
            m.add_event(
                "c1",
                EventKind::CheckRequest {
                    speaker: Speaker::Guest(1),
                    command: "git status".into(),
                },
                now,
            )?;
            m.record_priority_input(Actor::Person, "p2", "Skip docs for now", now)?;
            Ok(())
        })?;

        assert!(meeting.has_pending_priority());
        let NextAction::Priority(pending) = meeting.prioritize_next_action("guest-1") else {
            panic!("expected priority inputs to preempt the planned action");
        };
        assert_eq!(
            pending
                .iter()
                .map(|p| (p.id.as_str(), p.sequence, p.text.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("p1", 1, "Focus on security"),
                ("p2", 6, "Skip docs for now"),
            ]
        );

        let (meeting, ()) = Meeting::update(room, &id, now, |m| {
            m.add_event(
                "d1",
                EventKind::Decision {
                    speaker: Speaker::Leader,
                    text: "Pivot to security audit".into(),
                },
                now,
            )?;
            Ok(())
        })?;
        assert!(!meeting.has_pending_priority());
        assert_eq!(
            meeting.prioritize_next_action("guest-1"),
            NextAction::Planned("guest-1")
        );

        let (meeting, ()) = Meeting::update(room, &id, now, |m| {
            m.record_priority_input(Actor::Person, "p3", "Check permissions too", now)?;
            Ok(())
        })?;
        assert_eq!(
            meeting
                .pending_priority_inputs()
                .iter()
                .map(|p| p.id.as_str())
                .collect::<Vec<_>>(),
            vec!["p3"]
        );
        assert_eq!(meeting.priority_inputs().len(), 3);

        let (meeting, ()) = Meeting::update(room, &id, now, |m| {
            m.add_event(
                "l1",
                EventKind::Speaker {
                    speaker: Speaker::Leader,
                    text: "Adding permissions to the audit".into(),
                },
                now,
            )?;
            Ok(())
        })?;
        assert!(!meeting.has_pending_priority());
        assert_eq!(
            meeting.prioritize_next_action("guest-1"),
            NextAction::Planned("guest-1")
        );
        Ok(())
    }

    #[test]
    fn pending_checks_wait_for_all_remarks_and_survive_a_stop() -> Result<()> {
        let now = Utc::now();
        let mut meeting = Meeting::draft("m".into(), "Atlas", "Lock order", now);
        start(&mut meeting, now)?;
        meeting.request_check("c", 1, "git status", now)?;
        assert_eq!(meeting.next_check_to_route(now).unwrap().id, "c");
        meeting.record_priority_input(Actor::Person, "p1", "Pause", now)?;
        meeting.record_priority_input(Actor::Person, "p2", "Check macOS", now)?;
        assert!(meeting.next_check_to_route(now).is_none());
        meeting.conclude_rounds(Actor::Person, now)?;
        assert!(meeting.incomplete());
        assert!(meeting.next_check_to_route(now).is_none());
        meeting.resume(Actor::Person, Limits::default(), now)?;
        assert!(meeting.next_check_to_route(now).is_none());
        meeting.add_event(
            "answer",
            EventKind::Decision {
                speaker: Speaker::Leader,
                text: "Both noted".into(),
            },
            now,
        )?;
        assert_eq!(meeting.next_check_to_route(now).unwrap().id, "c");
        Ok(())
    }

    #[test]
    fn join_leave_and_resume_preserve_priority_rules() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let id = Meeting::create(room, "Atlas", "Lock order", now)?
            .id()
            .to_owned();
        Meeting::update(room, &id, now, |m| start(m, now))?;

        let (meeting, ()) = Meeting::update(room, &id, now, |m| {
            assert!(m.join_person(Actor::Leader).is_err());
            assert!(m.leave_person(Actor::Leader).is_err());
            assert!(m.join_person(Actor::Person)?);
            assert!(!m.join_person(Actor::Person)?);
            assert!(m.leave_person(Actor::Person)?);
            assert!(!m.leave_person(Actor::Person)?);

            let first = m.record_priority_input(Actor::Person, "p1", "Pause", now)?;
            assert!(first.joined);
            assert!(m.person_joined());

            assert!(m.leave_person(Actor::Person)?);
            // A duplicate retry does not re-seat an owner who left afterwards.
            let retry = m.record_priority_input(Actor::Person, "p1", "Pause", now)?;
            assert!(retry.duplicate && !retry.joined);
            assert!(!m.person_joined());
            Ok(())
        })?;
        assert!(meeting.has_pending_priority());

        let (concluded, ()) = Meeting::update(room, &id, now, |m| {
            m.conclude(true, now)?;
            assert!(m.join_person(Actor::Person).is_err());
            assert!(m.leave_person(Actor::Person).is_err());
            Ok(())
        })?;
        assert_eq!(
            concluded.prioritize_next_action("done"),
            NextAction::Planned("done")
        );

        let (resumed, ()) = Meeting::update(room, &id, now, |m| {
            m.resume(Actor::Person, Limits::default(), now)
        })?;
        assert!(matches!(
            resumed.prioritize_next_action("guest-1"),
            NextAction::Priority(pending) if pending.len() == 1 && pending[0].id == "p1"
        ));
        Ok(())
    }
}
