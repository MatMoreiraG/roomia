//! Cancels one turn that still waits. The running turn has a process to stop, so it is cancelled
//! with its job (`Jobs::cancel_turn`).

use std::path::Path;

use anyhow::{Result, ensure};

use super::{DeliveryState, Thread, ThreadId, TurnId};

impl Thread {
    /// Cancels `turn` in the queue and leaves every other turn as it is. One already cancelled
    /// keeps its reason; one that was sent is an error.
    ///
    /// The turn a job runs now reads queued until its runner claims it, so the caller holds the
    /// jobs lock and leaves that one out.
    pub(crate) fn cancel_queued(room: &Path, id: &ThreadId, turn: TurnId, why: &str) -> Result<()> {
        let mut found = false;
        Self::update(room, id, |thread| {
            found = true;
            let turn = thread.turn_mut(turn)?;
            if turn.state == DeliveryState::Cancelled {
                return Ok(false);
            }
            ensure!(
                turn.state == DeliveryState::Queued,
                "turn {} of thread {id} is no longer queued",
                turn.id.0
            );
            turn.state = DeliveryState::Cancelled;
            turn.error = Some(why.to_owned());
            Ok(true)
        })?;
        ensure!(found, "thread {id} is gone");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use chrono::Utc;

    use super::*;
    use crate::thread::{Author, NewTurn, OperationId};

    fn send(room: &Path, id: &ThreadId, text: &str, state: DeliveryState) -> Result<TurnId> {
        let new = NewTurn {
            operation: OperationId::new(text)?,
            author: Author::Person,
            text: text.into(),
            state,
            strict: false,
            job: None,
        };
        Ok(Thread::append(room, id, new, Utc::now())?.turn().id)
    }

    #[test]
    fn cancelling_a_queued_turn_leaves_the_others() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let id = ThreadId::new("1wzcb")?;
        let reply = send(room, &id, "reply", DeliveryState::Completed)?;
        send(room, &id, "one", DeliveryState::Queued)?;
        let two = send(room, &id, "two", DeliveryState::Queued)?;
        send(room, &id, "three", DeliveryState::Queued)?;

        Thread::cancel_queued(room, &id, two, "cancelled")?;
        Thread::cancel_queued(room, &id, two, "again")?;
        assert!(Thread::cancel_queued(room, &id, reply, "cancelled").is_err());
        assert!(Thread::cancel_queued(room, &id, TurnId(9), "cancelled").is_err());

        let thread = Thread::load(room, &id)?.context("no thread")?;
        let waiting: Vec<_> = thread.queued().map(|turn| turn.text.as_str()).collect();
        assert_eq!(waiting, ["one", "three"]);
        assert_eq!(thread.turns[0].state, DeliveryState::Completed);
        assert_eq!(thread.turns[2].state, DeliveryState::Cancelled);
        assert_eq!(thread.turns[2].error.as_deref(), Some("cancelled"));
        Ok(())
    }

    #[test]
    fn a_missing_thread_is_not_created() -> Result<()> {
        let room = tempfile::tempdir()?;
        let id = ThreadId::new("1wzcb")?;
        assert!(Thread::cancel_queued(room.path(), &id, TurnId(1), "cancelled").is_err());
        assert!(!room.path().join("threads").exists());
        Ok(())
    }
}
