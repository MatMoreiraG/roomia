//! Repair the gap between saving a job result and settling its thread.

use std::{collections::HashSet, path::Path};

use anyhow::Result;

use super::{DeliveryState, Thread, ThreadId};

impl Thread {
    /// The caller holds the jobs lock and has verified that the job has stopped.
    /// A conversation reuses its job id, so only the outstanding submission can
    /// belong to the last result. Never put an uncertain submission back in line.
    pub(crate) fn recover(
        room: &Path,
        id: &ThreadId,
        outcome: DeliveryState,
        error: Option<&str>,
        open: bool,
    ) -> Result<bool> {
        let mut waiting = false;
        Self::update(room, id, |thread| {
            let mut changed = false;
            let mut seen = HashSet::new();
            for turn in &mut thread.turns {
                if turn.job.as_deref() != Some(id.as_str()) {
                    continue;
                }
                let duplicate = !seen.insert(&turn.operation);
                match turn.state {
                    DeliveryState::Submitting | DeliveryState::Acknowledged => {
                        turn.state = outcome.clone();
                        turn.error = error.map(str::to_owned);
                        changed = true;
                    }
                    DeliveryState::Queued if duplicate || !open => {
                        turn.state = DeliveryState::Cancelled;
                        turn.error = Some(
                            if duplicate {
                                "operation already saved"
                            } else {
                                "the conversation ended before this turn started"
                            }
                            .into(),
                        );
                        changed = true;
                    }
                    DeliveryState::Queued => waiting = true,
                    _ => {}
                }
            }
            Ok(changed)
        })?;
        Ok(waiting)
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use chrono::Utc;

    use super::*;
    use crate::thread::{Author, NewTurn, OperationId};

    #[test]
    fn recovery_keeps_distinct_operations_with_identical_text_in_order() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let id = ThreadId::new("chair")?;
        for operation in ["one", "two", "two", "three"] {
            Thread::append(
                room,
                &id,
                NewTurn {
                    operation: OperationId::new(operation)?,
                    author: Author::Person,
                    text: "again".into(),
                    state: if operation == "one" {
                        DeliveryState::Acknowledged
                    } else {
                        DeliveryState::Queued
                    },
                    strict: false,
                    job: Some(id.to_string()),
                },
                Utc::now(),
            )?;
        }
        for _ in 0..2 {
            assert!(Thread::recover(
                room,
                &id,
                DeliveryState::Completed,
                None,
                true
            )?);
        }
        let thread = Thread::load(room, &id)?.context("missing thread")?;
        assert_eq!(thread.turns[0].state, DeliveryState::Completed);
        let waiting: Vec<_> = thread
            .queued()
            .map(|turn| turn.operation.as_str())
            .collect();
        assert_eq!(waiting, ["two", "three"]);
        Ok(())
    }
}
