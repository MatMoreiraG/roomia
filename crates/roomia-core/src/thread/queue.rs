//! The turns of a thread that wait for its chair. The queue is the thread itself: a turn saved
//! [`DeliveryState::Queued`] waits, oldest first, so it needs no job record, process or chair
//! until it starts, and it outlives the process that sent it.
//!
//! When a turn may start is decided under the jobs lock (`jobs/conversation.rs`), which keeps
//! two turns of one thread from running at once.

use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::{DeliveryState, Thread, ThreadId, Turn, TurnId};

impl Thread {
    /// The turns still to be sent, in the order they run.
    pub(crate) fn queued(&self) -> impl Iterator<Item = &Turn> {
        self.turns
            .iter()
            .filter(|turn| turn.state == DeliveryState::Queued)
    }

    /// Takes `turn` out of the queue because it is about to be sent. An error when it does not
    /// wait any more, so no turn is sent twice.
    pub(crate) fn begin(room: &Path, id: &ThreadId, turn: TurnId) -> Result<()> {
        let began = Self::update(room, id, |thread| {
            let turn = thread.turn_mut(turn)?;
            ensure!(
                turn.state == DeliveryState::Queued,
                "turn {} of thread {id} is no longer queued",
                turn.id.0
            );
            turn.state = DeliveryState::Submitting;
            Ok(true)
        })?;
        ensure!(began, "thread {id} is gone");
        Ok(())
    }

    /// Records how `turn` ended. One that already ended keeps its state.
    pub(crate) fn settle(
        room: &Path,
        id: &ThreadId,
        turn: TurnId,
        state: DeliveryState,
        error: Option<String>,
    ) -> Result<()> {
        Self::update(room, id, |thread| {
            let turn = thread.turn_mut(turn)?;
            let open = matches!(
                turn.state,
                DeliveryState::Queued | DeliveryState::Submitting | DeliveryState::Acknowledged
            );
            if open {
                turn.state = state;
                turn.error = error;
            }
            Ok(open)
        })?;
        Ok(())
    }

    /// Cancels every turn that still waits, because the conversation takes no more.
    pub(crate) fn close_queue(room: &Path, id: &ThreadId, why: &str) -> Result<()> {
        Self::update(room, id, |thread| {
            let mut closed = false;
            for turn in &mut thread.turns {
                if turn.state == DeliveryState::Queued {
                    turn.state = DeliveryState::Cancelled;
                    turn.error = Some(why.to_owned());
                    closed = true;
                }
            }
            Ok(closed)
        })?;
        Ok(())
    }

    pub(super) fn turn_mut(&mut self, turn: TurnId) -> Result<&mut Turn> {
        let id = &self.id;
        self.turns
            .iter_mut()
            .find(|saved| saved.id == turn)
            .with_context(|| format!("thread {id} has no turn {}", turn.0))
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;
    use crate::thread::{Author, NewTurn, OperationId};

    fn send(room: &Path, id: &ThreadId, text: &str) -> Result<TurnId> {
        let new = NewTurn {
            operation: OperationId::new(text)?,
            author: Author::Person,
            text: text.into(),
            state: DeliveryState::Queued,
            strict: false,
            job: None,
        };
        Ok(Thread::append(room, id, new, Utc::now())?.turn().id)
    }

    fn waiting(room: &Path, id: &ThreadId) -> Result<Vec<String>> {
        let thread = Thread::load(room, id)?.context("no thread")?;
        Ok(thread.queued().map(|turn| turn.text.clone()).collect())
    }

    #[test]
    fn turns_leave_the_queue_once_and_in_order() -> Result<()> {
        let room = tempfile::tempdir()?;
        let room = room.path();
        let id = ThreadId::new("1wzcb")?;
        let first = send(room, &id, "one")?;
        let second = send(room, &id, "two")?;
        assert_eq!(waiting(room, &id)?, ["one", "two"]);

        Thread::begin(room, &id, first)?;
        assert_eq!(waiting(room, &id)?, ["two"]);
        assert!(Thread::begin(room, &id, first).is_err());
        Thread::settle(room, &id, first, DeliveryState::Completed, None)?;
        assert!(Thread::begin(room, &id, first).is_err());

        // An ended turn keeps its state whatever comes later.
        let late = Some("late".to_owned());
        Thread::settle(room, &id, first, DeliveryState::Failed, late)?;
        Thread::close_queue(room, &id, "dismissed")?;
        let turns = Thread::load(room, &id)?.context("no thread")?.turns;
        assert_eq!(turns[0].state, DeliveryState::Completed);
        assert_eq!(turns[0].error, None);
        assert_eq!(turns[1].id, second);
        assert_eq!(turns[1].state, DeliveryState::Cancelled);
        assert_eq!(turns[1].error.as_deref(), Some("dismissed"));
        Ok(())
    }

    #[test]
    fn a_missing_thread_has_no_queue_and_is_not_created() -> Result<()> {
        let room = tempfile::tempdir()?;
        let id = ThreadId::new("1wzcb")?;
        Thread::close_queue(room.path(), &id, "dismissed")?;
        assert!(Thread::begin(room.path(), &id, TurnId(1)).is_err());
        assert!(!room.path().join("threads").exists());
        Ok(())
    }
}
