//! Pure per-room, per-session chat composer drafts and pending sends.
//!
//! Kept outside individual pane views so switching rooms, minimizing panes, or changing the
//! active chair/session never drops an unsent draft or an in-flight/failed message.
//! Contains no GPUI types.

#![allow(dead_code)]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use super::composer::ComposerState;

/// Identifies one chat composer slot: a room path and a session identifier (for example a leader
/// session id, a job/thread id, or a meeting id).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DraftKey {
    pub room: PathBuf,
    pub session: String,
}

impl DraftKey {
    pub fn new(room: impl Into<PathBuf>, session: impl Into<String>) -> Self {
        Self {
            room: room.into(),
            session: session.into(),
        }
    }

    pub fn room(&self) -> &Path {
        &self.room
    }

    pub fn session(&self) -> &str {
        &self.session
    }
}

/// Monotonic identifier for a pending send within [`ChatDrafts`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SendId(u64);

impl SendId {
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Delivery state of a message that has left the composer but is not yet acknowledged in the
/// chat timeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PendingSendStatus {
    /// Submitted and waiting for delivery acknowledgement.
    Sending,
    /// Accepted into a FIFO queue (for example, while a chair is busy).
    Queued,
    /// Delivery failed; can be retried, restored to the composer, or dismissed.
    Failed { reason: String },
    /// Delivery outcome is uncertain (for example, session readiness was unclear); must not be
    /// retried automatically without user confirmation.
    Ambiguous { reason: String },
}

impl PendingSendStatus {
    /// True while the send is still in flight or queued for execution.
    pub fn is_in_flight(&self) -> bool {
        matches!(self, Self::Sending | Self::Queued)
    }

    /// True when the user can explicitly retry this send.
    pub fn can_retry(&self) -> bool {
        matches!(self, Self::Failed { .. } | Self::Ambiguous { .. })
    }

    /// Human-readable failure or ambiguity reason, if any.
    pub fn error_reason(&self) -> Option<&str> {
        match self {
            Self::Failed { reason } | Self::Ambiguous { reason } => Some(reason.as_str()),
            Self::Sending | Self::Queued => None,
        }
    }
}

/// One message that has been submitted from a composer and is awaiting acknowledgement or
/// recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingSend {
    pub id: SendId,
    pub text: String,
    pub status: PendingSendStatus,
    /// Number of send attempts (starts at 1 when first enqueued).
    pub attempts: u32,
    /// Optional backend/thread operation id once a receipt is returned.
    pub operation_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SessionSlot {
    composer: ComposerState,
    pending: Vec<PendingSend>,
}

impl SessionSlot {
    fn is_empty(&self) -> bool {
        self.composer.is_empty() && self.pending.is_empty()
    }
}

/// Store of composer drafts and pending sends keyed by `(room, session)`, independent of which
/// panes are currently visible.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatDrafts {
    slots: HashMap<DraftKey, SessionSlot>,
    next_id: u64,
}

impl Default for ChatDrafts {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatDrafts {
    pub fn new() -> Self {
        Self {
            slots: HashMap::new(),
            next_id: 1,
        }
    }

    /// True when no room/session holds a non-empty draft or a pending send.
    pub fn is_empty(&self) -> bool {
        self.slots.values().all(SessionSlot::is_empty)
    }

    // ---- composer drafts ----

    /// Immutable access to the composer state for `key`, if a slot exists.
    pub fn composer(&self, key: &DraftKey) -> Option<&ComposerState> {
        self.slots.get(key).map(|slot| &slot.composer)
    }

    /// Mutable access to the composer state for `key`, creating a fresh slot if absent.
    pub fn composer_mut(&mut self, key: &DraftKey) -> &mut ComposerState {
        &mut self.slots.entry(key.clone()).or_default().composer
    }

    /// True when `key` has a non-empty composer draft.
    pub fn has_draft(&self, key: &DraftKey) -> bool {
        self.slots
            .get(key)
            .is_some_and(|slot| !slot.composer.is_empty())
    }

    /// Non-empty draft text for `key`, if any.
    pub fn draft_text(&self, key: &DraftKey) -> Option<&str> {
        self.slots
            .get(key)
            .map(|slot| slot.composer.text())
            .filter(|text| !text.is_empty())
    }

    /// Clears the composer draft for `key` without touching its pending sends, pruning the slot
    /// if nothing remains.
    pub fn clear_draft(&mut self, key: &DraftKey) {
        if let Some(slot) = self.slots.get_mut(key) {
            slot.composer.clear();
        }
        self.prune_key(key);
    }

    // ---- pending sends ----

    /// Submits `key`'s composer via [`ComposerState::submit`] and records the message as a
    /// [`PendingSendStatus::Sending`] pending send. Returns `None` if the composer cannot send.
    pub fn submit(&mut self, key: &DraftKey) -> Option<PendingSend> {
        let text = self.slots.get_mut(key)?.composer.submit()?;
        self.enqueue_with_status(key, text, PendingSendStatus::Sending)
    }

    /// Records an already-extracted message (for example from [`ComposerAction::Send`]) as a
    /// [`PendingSendStatus::Sending`] pending send. Blank/whitespace-only text returns `None`.
    pub fn enqueue(&mut self, key: &DraftKey, text: impl Into<String>) -> Option<PendingSend> {
        self.enqueue_with_status(key, text, PendingSendStatus::Sending)
    }

    /// Records a message as a pending send with an explicit initial [`PendingSendStatus`].
    /// Blank/whitespace-only text returns `None`.
    pub fn enqueue_with_status(
        &mut self,
        key: &DraftKey,
        text: impl Into<String>,
        status: PendingSendStatus,
    ) -> Option<PendingSend> {
        let text = text.into();
        if text.trim().is_empty() {
            return None;
        }
        let id = self.alloc_id();
        let pending = PendingSend {
            id,
            text,
            status,
            attempts: 1,
            operation_id: None,
        };
        self.slots
            .entry(key.clone())
            .or_default()
            .pending
            .push(pending.clone());
        Some(pending)
    }

    /// Pending sends for `key` in submission order.
    pub fn pending(&self, key: &DraftKey) -> &[PendingSend] {
        self.slots
            .get(key)
            .map_or(&[], |slot| slot.pending.as_slice())
    }

    /// Looks up a single pending send by `id`.
    pub fn pending_by_id(&self, key: &DraftKey, id: SendId) -> Option<&PendingSend> {
        self.pending(key).iter().find(|send| send.id == id)
    }

    /// True when `key` has any pending send (sending, queued, failed, or ambiguous).
    pub fn has_pending(&self, key: &DraftKey) -> bool {
        !self.pending(key).is_empty()
    }

    /// True when `key` has at least one in-flight (`Sending` or `Queued`) send.
    pub fn has_in_flight(&self, key: &DraftKey) -> bool {
        self.pending(key)
            .iter()
            .any(|send| send.status.is_in_flight())
    }

    /// Attaches a backend/thread `operation_id` to a pending send for later acknowledgement.
    pub fn set_operation_id(
        &mut self,
        key: &DraftKey,
        id: SendId,
        operation_id: impl Into<String>,
    ) -> bool {
        let Some(send) = self.pending_mut(key, id) else {
            return false;
        };
        send.operation_id = Some(operation_id.into());
        true
    }

    /// Marks a pending send as [`PendingSendStatus::Queued`].
    pub fn mark_queued(&mut self, key: &DraftKey, id: SendId) -> bool {
        let Some(send) = self.pending_mut(key, id) else {
            return false;
        };
        send.status = PendingSendStatus::Queued;
        true
    }

    /// Marks a pending send as [`PendingSendStatus::Sending`].
    pub fn mark_sending(&mut self, key: &DraftKey, id: SendId) -> bool {
        let Some(send) = self.pending_mut(key, id) else {
            return false;
        };
        send.status = PendingSendStatus::Sending;
        true
    }

    /// Marks a pending send as [`PendingSendStatus::Failed`] with `reason`.
    pub fn mark_failed(&mut self, key: &DraftKey, id: SendId, reason: impl Into<String>) -> bool {
        let Some(send) = self.pending_mut(key, id) else {
            return false;
        };
        send.status = PendingSendStatus::Failed {
            reason: reason.into(),
        };
        true
    }

    /// Marks a pending send as [`PendingSendStatus::Ambiguous`] with `reason`.
    pub fn mark_ambiguous(
        &mut self,
        key: &DraftKey,
        id: SendId,
        reason: impl Into<String>,
    ) -> bool {
        let Some(send) = self.pending_mut(key, id) else {
            return false;
        };
        send.status = PendingSendStatus::Ambiguous {
            reason: reason.into(),
        };
        true
    }

    /// Retries a `Failed` or `Ambiguous` pending send: transitions it to `Sending` and increments
    /// `attempts`. Returns `None` if the send is missing or already in flight.
    pub fn retry(&mut self, key: &DraftKey, id: SendId) -> Option<&PendingSend> {
        let send = self.pending_mut(key, id)?;
        if !send.status.can_retry() {
            return None;
        }
        send.status = PendingSendStatus::Sending;
        send.attempts = send.attempts.saturating_add(1);
        Some(send)
    }

    /// Removes a `Failed`, `Ambiguous`, or `Queued` pending send and places its text back into
    /// `key`'s composer. If the composer already holds a newer draft, the restored text is
    /// prepended with a newline so neither message is lost. Returns `false` if the send is
    /// missing or currently `Sending`.
    pub fn restore_to_composer(&mut self, key: &DraftKey, id: SendId) -> bool {
        let Some(key) = self.key_of(key, id) else {
            return false;
        };
        let Some(slot) = self.slots.get_mut(&key) else {
            return false;
        };
        let Some(index) = slot.pending.iter().position(|send| send.id == id) else {
            return false;
        };
        if matches!(slot.pending[index].status, PendingSendStatus::Sending) {
            return false;
        }
        let restored = slot.pending.remove(index);
        if slot.composer.is_empty() {
            slot.composer.set_text(restored.text);
        } else {
            let combined = format!("{}\n{}", restored.text, slot.composer.text());
            slot.composer.set_text(combined);
        }
        true
    }

    /// Removes a pending send once it has been acknowledged by the session/timeline.
    pub fn acknowledge(&mut self, key: &DraftKey, id: SendId) -> Option<PendingSend> {
        let key = self.key_of(key, id)?;
        let removed = self.remove_pending_matching(&key, |send| send.id == id);
        self.prune_key(&key);
        removed
    }

    /// Removes a pending send matching `operation_id` once acknowledged.
    pub fn acknowledge_by_operation_id(
        &mut self,
        key: &DraftKey,
        operation_id: &str,
    ) -> Option<PendingSend> {
        let removed = self.remove_pending_matching(key, |send| {
            send.operation_id.as_deref() == Some(operation_id)
        });
        self.prune_key(key);
        removed
    }

    /// Discards a pending send without restoring it to the composer.
    pub fn dismiss(&mut self, key: &DraftKey, id: SendId) -> Option<PendingSend> {
        let key = self.key_of(key, id)?;
        let removed = self.remove_pending_matching(&key, |send| send.id == id);
        self.prune_key(&key);
        removed
    }

    // ---- room-level queries & lifecycle ----

    /// True when any session in `room` has a non-empty draft or a pending send.
    pub fn has_unsent_for_room(&self, room: &Path) -> bool {
        self.slots
            .iter()
            .any(|(key, slot)| key.room == room && !slot.is_empty())
    }

    /// Session identifiers in `room` that currently hold a non-empty draft or pending send,
    /// sorted deterministically.
    pub fn sessions_for_room(&self, room: &Path) -> Vec<&str> {
        let mut sessions: Vec<&str> = self
            .slots
            .iter()
            .filter(|(key, slot)| key.room == room && !slot.is_empty())
            .map(|(key, _)| key.session.as_str())
            .collect();
        sessions.sort_unstable();
        sessions
    }

    /// Moves every draft and pending send from `from` to `to` (for example after a room rename).
    pub fn rename_room(&mut self, from: &Path, to: &Path) {
        if from == to {
            return;
        }
        let moving: Vec<DraftKey> = self
            .slots
            .keys()
            .filter(|key| key.room == from)
            .cloned()
            .collect();
        for old_key in moving {
            let new_key = DraftKey::new(to, old_key.session.clone());
            self.adopt(&old_key, &new_key);
        }
    }

    /// Moves the draft and pending sends of `from` to `to`, two names of the same chat (for
    /// example a job before and after it recorded its session). Where both hold a draft, the
    /// moved text follows the one of `to`. Pending sends stay in submission order.
    pub fn adopt(&mut self, from: &DraftKey, to: &DraftKey) {
        if from == to {
            return;
        }
        let Some(slot) = self.slots.remove(from) else {
            return;
        };
        if slot.is_empty() {
            return;
        }
        let Some(existing) = self.slots.get_mut(to) else {
            self.slots.insert(to.clone(), slot);
            return;
        };
        if existing.composer.is_empty() {
            if !slot.composer.is_empty() {
                existing.composer = slot.composer;
            }
        } else if !slot.composer.is_empty() {
            let combined = format!("{}\n{}", existing.composer.text(), slot.composer.text());
            existing.composer.set_text(combined);
        }
        existing.pending.extend(slot.pending);
        existing.pending.sort_by_key(|send| send.id);
    }

    /// Drops the draft and pending sends for one `(room, session)`. Returns whether a slot existed.
    pub fn remove_session(&mut self, key: &DraftKey) -> bool {
        self.slots.remove(key).is_some()
    }

    /// Drops every session slot belonging to `room`. Returns the number of removed slots.
    pub fn remove_room(&mut self, room: &Path) -> usize {
        let before = self.slots.len();
        self.slots.retain(|key, _| key.room != room);
        before - self.slots.len()
    }

    /// Removes all slots that have neither a draft nor any pending sends.
    pub fn prune_empty(&mut self) {
        self.slots.retain(|_, slot| !slot.is_empty());
    }

    // ---- internal helpers ----

    fn alloc_id(&mut self) -> SendId {
        let id = SendId(self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        id
    }

    fn pending_mut(&mut self, key: &DraftKey, id: SendId) -> Option<&mut PendingSend> {
        let key = self.key_of(key, id)?;
        self.slots
            .get_mut(&key)?
            .pending
            .iter_mut()
            .find(|send| send.id == id)
    }

    /// The slot of `key`'s room that holds send `id`: `key`, or where [`Self::adopt`] moved
    /// the send while its delivery was running. Ids are unique across the store.
    fn key_of(&self, key: &DraftKey, id: SendId) -> Option<DraftKey> {
        let holds = |slot: &SessionSlot| slot.pending.iter().any(|send| send.id == id);
        if self.slots.get(key).is_some_and(holds) {
            return Some(key.clone());
        }
        self.slots
            .iter()
            .find(|(other, slot)| other.room == key.room && holds(slot))
            .map(|(other, _)| other.clone())
    }

    fn remove_pending_matching(
        &mut self,
        key: &DraftKey,
        predicate: impl Fn(&PendingSend) -> bool,
    ) -> Option<PendingSend> {
        let slot = self.slots.get_mut(key)?;
        let index = slot.pending.iter().position(predicate)?;
        Some(slot.pending.remove(index))
    }

    fn prune_key(&mut self, key: &DraftKey) {
        if self.slots.get(key).is_some_and(SessionSlot::is_empty) {
            self.slots.remove(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(room: &str, session: &str) -> DraftKey {
        DraftKey::new(room, session)
    }

    #[test]
    fn drafts_are_isolated_per_room_and_session_independent_of_panes() {
        let mut drafts = ChatDrafts::new();
        assert!(drafts.is_empty());

        let room_a_leader = key("/rooms/a", "leader-1");
        let room_a_job = key("/rooms/a", "job-x");
        let room_b_leader = key("/rooms/b", "leader-1");

        // Edit in room A leader with an active selection.
        let c = drafts.composer_mut(&room_a_leader);
        c.set_text("hello\nworld");
        c.set_selected_range(0..5, false);

        // Switch to a chair session in the same room and to another room's leader.
        drafts
            .composer_mut(&room_a_job)
            .set_text("check the test output");
        drafts.composer_mut(&room_b_leader).set_text("other room");

        assert!(!drafts.is_empty());
        assert_eq!(drafts.draft_text(&room_a_leader), Some("hello\nworld"));
        assert_eq!(
            drafts
                .composer(&room_a_leader)
                .map(ComposerState::selected_text),
            Some("hello")
        );
        assert_eq!(
            drafts.draft_text(&room_a_job),
            Some("check the test output")
        );
        assert_eq!(drafts.draft_text(&room_b_leader), Some("other room"));

        // Clearing one session does not affect the others.
        drafts.clear_draft(&room_a_job);
        assert!(!drafts.has_draft(&room_a_job));
        assert_eq!(drafts.composer(&room_a_job), None);
        assert_eq!(drafts.draft_text(&room_a_leader), Some("hello\nworld"));
        assert_eq!(drafts.draft_text(&room_b_leader), Some("other room"));
    }

    #[test]
    fn submit_and_enqueue_preserve_fifo_order_and_unique_ids() {
        let mut drafts = ChatDrafts::new();
        let k = key("/rooms/a", "leader-1");

        // Blank or disabled composer cannot submit.
        drafts.composer_mut(&k).set_text("   ");
        assert_eq!(drafts.submit(&k), None);

        drafts.composer_mut(&k).set_text("first message");
        drafts
            .composer_mut(&k)
            .set_disabled(Some("Leader is stopped".to_owned()));
        assert_eq!(drafts.submit(&k), None);
        assert_eq!(drafts.draft_text(&k), Some("first message"));

        // Re-enable and submit: clears composer and creates pending send.
        drafts.composer_mut(&k).set_disabled(None);
        let first = drafts.submit(&k).expect("first submit");
        assert_eq!(first.text, "first message");
        assert_eq!(first.status, PendingSendStatus::Sending);
        assert_eq!(first.attempts, 1);
        assert!(!drafts.has_draft(&k));

        // Direct enqueue (as after ComposerAction::Send) rejects blank text and keeps FIFO order.
        assert_eq!(drafts.enqueue(&k, "  \n  "), None);
        let second = drafts
            .enqueue_with_status(&k, "second message", PendingSendStatus::Queued)
            .expect("second enqueue");
        assert!(second.id > first.id);

        let pending = drafts.pending(&k);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].id, first.id);
        assert_eq!(pending[1].id, second.id);
        assert_eq!(pending[1].status, PendingSendStatus::Queued);
        assert!(drafts.has_in_flight(&k));
    }

    #[test]
    fn pending_lifecycle_acknowledges_by_id_or_operation_id_and_prunes() {
        let mut drafts = ChatDrafts::new();
        let k = key("/rooms/a", "job-1");

        let one = drafts.enqueue(&k, "step 1").unwrap();
        let two = drafts.enqueue(&k, "step 2").unwrap();

        assert!(drafts.mark_queued(&k, two.id));
        assert!(drafts.set_operation_id(&k, two.id, "op-42"));
        assert_eq!(
            drafts
                .pending_by_id(&k, two.id)
                .and_then(|s| s.operation_id.as_deref()),
            Some("op-42")
        );

        let acked_one = drafts.acknowledge(&k, one.id).expect("ack one");
        assert_eq!(acked_one.text, "step 1");
        assert_eq!(drafts.pending(&k).len(), 1);

        assert!(drafts.mark_sending(&k, two.id));
        let acked_two = drafts
            .acknowledge_by_operation_id(&k, "op-42")
            .expect("ack two");
        assert_eq!(acked_two.id, two.id);

        assert!(!drafts.has_pending(&k));
        assert!(!drafts.has_in_flight(&k));
        assert!(drafts.is_empty());
        assert_eq!(drafts.composer(&k), None);
    }

    #[test]
    fn failed_and_ambiguous_sends_support_retry_restore_and_dismiss() {
        let mut drafts = ChatDrafts::new();
        let k = key("/rooms/a", "leader-1");

        let s1 = drafts.enqueue(&k, "first").unwrap();
        let s2 = drafts.enqueue(&k, "second").unwrap();

        // Cannot retry or restore while still Sending.
        assert!(drafts.retry(&k, s1.id).is_none());
        assert!(!drafts.restore_to_composer(&k, s1.id));

        // Fail s1 and mark s2 ambiguous.
        assert!(drafts.mark_failed(&k, s1.id, "transport closed"));
        assert!(drafts.mark_ambiguous(&k, s2.id, "terminal readiness uncertain"));
        assert!(!drafts.has_in_flight(&k));
        assert_eq!(
            drafts
                .pending_by_id(&k, s1.id)
                .and_then(|s| s.status.error_reason()),
            Some("transport closed")
        );
        assert_eq!(
            drafts
                .pending_by_id(&k, s2.id)
                .and_then(|s| s.status.error_reason()),
            Some("terminal readiness uncertain")
        );

        // Retry s1: returns to Sending with attempts = 2.
        let retried = drafts.retry(&k, s1.id).expect("retry failed send");
        assert_eq!(retried.status, PendingSendStatus::Sending);
        assert_eq!(retried.attempts, 2);
        assert!(drafts.has_in_flight(&k));

        // Restore s2 when composer already has a newer draft (and even when disabled).
        drafts.composer_mut(&k).set_text("newer draft");
        drafts
            .composer_mut(&k)
            .set_disabled(Some("Leader restarting".to_owned()));
        assert!(drafts.restore_to_composer(&k, s2.id));
        assert_eq!(drafts.draft_text(&k), Some("second\nnewer draft"));
        assert_eq!(drafts.pending_by_id(&k, s2.id), None);

        // Dismiss s1 leaves the restored draft intact.
        let dismissed = drafts.dismiss(&k, s1.id).expect("dismiss s1");
        assert_eq!(dismissed.id, s1.id);
        assert!(!drafts.has_pending(&k));
        assert_eq!(drafts.draft_text(&k), Some("second\nnewer draft"));
    }

    #[test]
    fn room_queries_rename_and_removal_preserve_or_clean_state() {
        let mut drafts = ChatDrafts::new();
        let a1 = key("/rooms/a", "session-b");
        let a2 = key("/rooms/a", "session-a");
        let b1 = key("/rooms/b", "leader");

        drafts.composer_mut(&a1).set_text("draft b");
        let p = drafts.enqueue(&a2, "pending a").unwrap();
        drafts.composer_mut(&b1).set_text("other");

        assert!(drafts.has_unsent_for_room(Path::new("/rooms/a")));
        assert!(!drafts.has_unsent_for_room(Path::new("/rooms/missing")));
        assert_eq!(
            drafts.sessions_for_room(Path::new("/rooms/a")),
            vec!["session-a", "session-b"]
        );

        // Rename /rooms/a -> /rooms/renamed keeps both draft and pending send.
        drafts.rename_room(Path::new("/rooms/a"), Path::new("/rooms/renamed"));
        assert!(!drafts.has_unsent_for_room(Path::new("/rooms/a")));
        assert_eq!(
            drafts.sessions_for_room(Path::new("/rooms/renamed")),
            vec!["session-a", "session-b"]
        );
        assert_eq!(
            drafts.draft_text(&key("/rooms/renamed", "session-b")),
            Some("draft b")
        );
        assert_eq!(
            drafts
                .pending_by_id(&key("/rooms/renamed", "session-a"), p.id)
                .map(|s| s.text.as_str()),
            Some("pending a")
        );

        // Remove one session, then remove the whole room.
        assert!(drafts.remove_session(&key("/rooms/renamed", "session-b")));
        assert!(!drafts.remove_session(&key("/rooms/renamed", "session-b")));
        assert_eq!(drafts.remove_room(Path::new("/rooms/renamed")), 1);
        assert!(!drafts.has_unsent_for_room(Path::new("/rooms/renamed")));

        // Other room is untouched.
        assert_eq!(drafts.draft_text(&b1), Some("other"));
    }

    #[test]
    fn adopting_a_session_key_keeps_both_drafts_and_follows_outstanding_sends() {
        let mut drafts = ChatDrafts::new();
        let session = key("/rooms/a", "root");
        let job = key("/rooms/a", "later");
        let other = key("/rooms/a", "other");

        drafts.composer_mut(&session).set_text("older");
        drafts.composer_mut(&job).set_text("newer");
        drafts.composer_mut(&other).set_text("other session");
        let first = drafts.enqueue(&job, "one").unwrap();
        let second = drafts.enqueue(&session, "two").unwrap();
        assert!(drafts.set_operation_id(&job, first.id, "op-1"));

        drafts.adopt(&job, &session);
        assert_eq!(drafts.composer(&job), None);
        assert_eq!(drafts.draft_text(&session), Some("older\nnewer"));
        assert_eq!(drafts.draft_text(&other), Some("other session"));
        let ids: Vec<SendId> = drafts.pending(&session).iter().map(|s| s.id).collect();
        assert_eq!(ids, [first.id, second.id]);

        // A delivery that still holds the old key reaches its send, in its own room only.
        assert!(!drafts.mark_queued(&key("/rooms/b", "later"), first.id));
        assert!(drafts.mark_ambiguous(&job, first.id, "no receipt"));
        let sent = drafts.pending_by_id(&session, first.id).unwrap();
        assert_eq!(sent.operation_id.as_deref(), Some("op-1"));
        assert!(sent.status.can_retry());
        assert!(drafts.acknowledge(&job, first.id).is_some());
        assert_eq!(drafts.pending(&session).len(), 1);
    }
}
