//! Ordered observations and actions, saved with the meeting that produced them.

use std::collections::HashSet;

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Meeting, Speaker, Status};
use crate::adapter::Usage;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Caller-supplied operation ID, unique within this meeting.
    pub id: String,
    pub sequence: u64,
    pub at: DateTime<Utc>,
    pub round: u32,
    pub kind: EventKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandAction {
    Raise,
    Admit,
    Defer,
    Decline,
    Withdraw,
}

/// A guest asks to keep the floor after speaking; the leader answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishAction {
    Request,
    Allow,
    Decline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    Speaker {
        speaker: Speaker,
        text: String,
    },
    Priority {
        text: String,
    },
    Hand {
        seat: u8,
        action: HandAction,
        reason: String,
    },
    Finish {
        seat: u8,
        action: FinishAction,
    },
    /// Roomia passes over a guest that could not take the floor.
    Skip {
        seat: u8,
        reason: String,
    },
    /// The guest with the floor had nothing to add. It is not shown in the meeting and uses no
    /// reply.
    Pass {
        seat: u8,
    },
    CheckRequest {
        speaker: Speaker,
        command: String,
    },
    CheckResult {
        request_id: String,
        output: String,
        exit_code: Option<i32>,
    },
    Usage {
        speaker: Speaker,
        job: Option<String>,
        tokens: Option<Usage>,
    },
    Decision {
        speaker: Speaker,
        text: String,
    },
}

impl Meeting {
    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn event(&self, id: &str) -> Option<&Event> {
        self.events.iter().find(|event| event.id == id)
    }

    /// Use inside Meeting::update. A retry returns its original sequence even in a
    /// later round. Reusing an ID for a different action fails the whole update.
    pub fn add_event(&mut self, id: &str, kind: EventKind, now: DateTime<Utc>) -> Result<u64> {
        ensure!(!id.trim().is_empty(), "missing meeting event ID");
        if let Some(event) = self.event(id) {
            ensure!(event.kind == kind, "conflicting meeting event ID {id:?}");
            return Ok(event.sequence);
        }
        self.expect(&[Status::Running], "record an event")?;
        let sequence = self
            .event_sequence
            .checked_add(1)
            .context("meeting event sequence exhausted")?;
        self.events.push(Event {
            id: id.to_owned(),
            sequence,
            at: now,
            round: self.round,
            kind,
        });
        self.event_sequence = sequence;
        Ok(sequence)
    }

    pub(super) fn recover_events(&mut self, damage: &mut Vec<String>) {
        // Keep the high-water mark even if the last event became unreadable.
        let mut ids = HashSet::new();
        let mut last = 0;
        self.events.retain(|event| {
            self.event_sequence = self.event_sequence.max(event.sequence);
            if event.sequence <= last || event.id.trim().is_empty() || !ids.insert(event.id.clone())
            {
                damage.push(format!(
                    "events: invalid sequence or ID at {}",
                    event.sequence
                ));
                return false;
            }
            last = event.sequence;
            true
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::state::digest;
    use chrono::TimeDelta;

    #[test]
    fn retries_keep_the_original_event_and_conflicts_abort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let meeting = Meeting::create(room, "A", "Topic", now)?;
        let id = meeting.id();
        let kinds = [
            EventKind::Speaker {
                speaker: Speaker::Leader,
                text: "Discuss".into(),
            },
            EventKind::Priority {
                text: "Wait".into(),
            },
            EventKind::Hand {
                seat: 1,
                action: HandAction::Raise,
                reason: "Question".into(),
            },
            EventKind::CheckRequest {
                speaker: Speaker::Guest(1),
                command: "pwd".into(),
            },
            EventKind::CheckResult {
                request_id: "3".into(),
                output: "/tmp".into(),
                exit_code: Some(0),
            },
            EventKind::Usage {
                speaker: Speaker::Leader,
                job: None,
                tokens: None,
            },
            EventKind::Decision {
                speaker: Speaker::Leader,
                text: "Proceed".into(),
            },
        ];
        let (saved, ()) = Meeting::update(room, id, now, |m| {
            assert!(m.add_event("0", kinds[0].clone(), now).is_err());
            m.status = Status::Running;
            m.round = 1;
            assert!(m.add_event(" ", kinds[0].clone(), now).is_err());
            for (i, kind) in kinds.iter().enumerate() {
                assert_eq!(
                    m.add_event(&i.to_string(), kind.clone(), now)?,
                    i as u64 + 1
                );
            }
            Ok(())
        })?;
        let later = now + TimeDelta::seconds(10);
        let (retry, n) = Meeting::update(room, id, later, |m| {
            m.add_event("0", kinds[0].clone(), later)
        })?;
        assert_eq!(n, 1);
        assert_eq!(retry.events(), saved.events());
        assert!(
            Meeting::update(room, id, later, |m| m.add_event(
                "0",
                kinds[1].clone(),
                later
            ))
            .is_err()
        );
        assert_eq!(Meeting::load(room, id)?, retry);
        Ok(())
    }

    #[test]
    fn damaged_events_leave_gaps_and_a_backup() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let now = Utc::now();
        let meeting = Meeting::create(room, "A", "Topic", now)?;
        let id = meeting.id();
        let path = Meeting::path(room, id)?;
        let kind = EventKind::Priority {
            text: "Wait".into(),
        };
        let mut value = serde_json::to_value(&meeting)?;
        value["status"] = "running".into();
        value["event_sequence"] = 4.into();
        let event = Event {
            id: "a".into(),
            sequence: 1,
            at: now,
            round: 1,
            kind: kind.clone(),
        };
        value["events"] = serde_json::json!([
            event,
            null,
            Event {
                sequence: 3,
                ..event.clone()
            },
            {}
        ]);
        let bytes = serde_json::to_vec(&value)?;
        fs::write(&path, &bytes)?;
        let loaded = Meeting::load(room, id)?;
        assert_eq!(loaded.events(), &[event]);
        assert_eq!(loaded.damage().len(), 3);
        let (_, n) = Meeting::update(room, id, now, |m| m.add_event("b", kind, now))?;
        assert_eq!(n, 5);
        let copy = format!("{id}.damaged-{}.json", &digest(&bytes)[..12]);
        assert_eq!(fs::read(path.with_file_name(copy))?, bytes);
        assert!(Meeting::load(room, id)?.damage().is_empty());
        Ok(())
    }
}
