//! What one job's chair chat derives from the job's record, its thread and the caller's
//! session preflight: whether the reply composer shows, the badge a send carries while it
//! waits in the thread's queue, and whether the recorded session can be resumed or a failed
//! turn sent again. Pure functions over plain facts; every rule mirrors a check
//! `Jobs::send_conversation_turn`, `Jobs::continuation` or `Config::resume_eligibility`
//! makes, and nothing here offers a capability core does not.

#![allow(dead_code)]

use std::path::Path;

use roomia_core::{
    jobs::{Conversation, Status},
    route::ConversationOnLimit,
    thread::DeliveryState,
};

use super::chat_drafts::{ChatDrafts, DraftKey};

mod words {
    use roomia_i18n::t;

    /// The composer badge while a sent reply waits in the job thread's queue.
    pub fn queued() -> &'static str {
        t("chair_reply.queued", "Queued")
    }
}

/// The job-side facts [`reply`] reads, gathered by the caller from the job record, its
/// thread and core's session preflight. Each field mirrors a check the send path makes; the
/// module invents none.
#[derive(Clone, Debug)]
pub struct Facts {
    /// `job.status`.
    pub status: Status,
    /// `job.session.is_some()`: the job records a session a reply can resume.
    pub session: bool,
    /// `job.conversation`: the open multi-turn conversation, if any.
    pub conversation: Option<Conversation>,
    /// `job.chair.is_some()`.
    pub chair: bool,
    /// `job.stopping`.
    pub stopping: bool,
    /// `job.dismissed.is_some()`.
    pub dismissed: bool,
    /// `job.chair_freed.is_some()`.
    pub chair_freed: bool,
    /// `Jobs::ensure_read_only(job)`: no merge, kept changes, work, reviews or declared
    /// writes.
    pub read_only: bool,
    /// A turn of the job's thread is claimed and running (`running_turn(job)`).
    pub turn_running: bool,
    /// `waiting_turns(thread, job)`: the queued turns behind the running one, the count the
    /// round-trip limit check adds to `round_trips`.
    pub queued_turns: usize,
    /// The state of the thread's newest unfinished turn, for [`ChairReply::retry`].
    pub last_unfinished: Option<DeliveryState>,
    /// `Config::resume_eligibility` for the recorded session when the caller ran it: `Ok(())`
    /// resumes, `Err` carries why not; `None` when not checked. Only the continue-call path
    /// requires it — a conversation turn is rechecked when its runner claims it.
    pub resume_check: Option<Result<(), ResumeBlock>>,
}

/// Where the chair chat of one job keeps its draft and sends its reply, with the facts of that
/// job. `job_read::reply_target` reads it from the job's record.
#[derive(Clone, Debug)]
pub struct Target {
    /// The job a reply is delivered to: a conversation turn or a `continue` call names it.
    pub job_id: String,
    /// The oldest job of the exact session of [`Self::job_id`] (same agent, account,
    /// configuration directory and session id), which names that session; the job itself
    /// while it records no session.
    pub session_root: String,
    pub facts: Facts,
}

impl Target {
    /// The draft slot of this job's exact session in `room`: every job of the session shares
    /// it and no other session does. What was typed or sent before the job recorded its
    /// session moves to it.
    pub fn draft_key(&self, drafts: &mut ChatDrafts, room: &Path) -> DraftKey {
        let key = DraftKey::new(room, &self.session_root);
        drafts.adopt(&DraftKey::new(room, &self.job_id), &key);
        key
    }
}

/// Why core's session preflight (`Config::resume_eligibility`) refuses the recorded session.
/// Mirrors `ResumeRefusal`, which the app cannot name; callers map it with that type's
/// `session_gone`, `other_account`, `other_worker_login`, `other_role`,
/// `unsupported_adapter` and `context_limit` accessors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResumeBlock {
    SessionGone,
    OtherAccount,
    OtherWorkerLogin,
    OtherRole,
    UnsupportedAdapter,
    ContextOverLimit,
}

/// What the chair chat derives for one job.
#[derive(Clone, Debug, PartialEq)]
pub struct ChairReply {
    /// Show the reply composer.
    pub composer: bool,
    /// The badge a send carries while it waits in the thread's queue; `None` when sends
    /// start a turn now or the composer is hidden.
    pub queued_label: Option<&'static str>,
    /// Turns waiting in the thread's queue.
    pub queued_turns: usize,
    /// The job's recorded session can be resumed: it exists and the preflight, when run,
    /// did not refuse it.
    pub resume: bool,
    /// The newest unfinished turn failed or is ambiguous and the job still takes replies,
    /// so it can be sent again (as `PendingSendStatus::can_retry` allows).
    pub retry: bool,
}

/// Derives the reply state of the job `facts` describes.
pub fn reply(facts: &Facts) -> ChairReply {
    let turn = accepts_turn(facts);
    let cont = continues_session(facts);
    // A turn starts now only for an idle finished conversation job with nothing waiting
    // ahead of it (`prepare_next_turn`); every other accepted send waits in the queue.
    let starts_now =
        turn && facts.status == Status::Done && !facts.turn_running && facts.queued_turns == 0;
    let queued = turn && !starts_now;
    ChairReply {
        composer: turn || cont,
        queued_label: queued.then(words::queued),
        queued_turns: facts.queued_turns,
        resume: facts.session && !matches!(facts.resume_check, Some(Err(_))),
        retry: (turn || cont)
            && matches!(
                facts.last_unfinished,
                Some(DeliveryState::Failed | DeliveryState::Ambiguous)
            ),
    }
}

/// Whether `send_conversation_turn` would accept a turn, mirroring `enqueue_turn`'s
/// `check_busy_conversation`/`open_turn` and its round-trip limit ensure. The session check
/// also covers what `start_round` and the turn's claim require before a queued turn can run.
fn accepts_turn(facts: &Facts) -> bool {
    let Some(conversation) = facts.conversation else {
        return false;
    };
    if !facts.session || !facts.read_only || facts.stopping || facts.dismissed || facts.chair_freed
    {
        return false;
    }
    let round_trips = conversation.round_trips as usize;
    let under_limit = round_trips + facts.queued_turns < conversation.limit as usize
        // `on_limit = ask` at the limit still takes a turn: the caller approves and
        // `raise_conversation_limit` grows the limit first. `on_limit = cancel` ends the
        // conversation instead, so no further turn is accepted.
        || (facts.status == Status::Done
            && round_trips >= conversation.limit as usize
            && conversation.on_limit == ConversationOnLimit::Ask);
    under_limit
        && match facts.status {
            // `check_open_conversation`: a finished read-only job holding its chair.
            Status::Done => facts.chair,
            // `check_busy_conversation`: seated or queued; review and merging are pending
            // but take no turn.
            Status::Running | Status::Waiting | Status::Queued => true,
            _ => false,
        }
}

/// Whether a reply can continue the job's recorded session as a new call, mirroring
/// `Jobs::continuation` and the `call_agent continue` path: any finished job with a session
/// the preflight accepts (`job_continue` covers the died-mid-work statuses, `call_agent
/// continue` the rest, even a cancelled one). A pending job's replies are conversation
/// turns instead.
fn continues_session(facts: &Facts) -> bool {
    facts.session && !facts.status.pending() && facts.resume_check == Some(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conversation(round_trips: u32, limit: u32, on_limit: ConversationOnLimit) -> Conversation {
        Conversation {
            round_trips,
            limit,
            on_limit,
        }
    }

    /// An idle finished read-only conversation job holding its chair: the record a reply
    /// composer shows for and `send_conversation_turn` accepts.
    fn done_conversation() -> Facts {
        Facts {
            status: Status::Done,
            session: true,
            conversation: Some(conversation(1, 8, ConversationOnLimit::Cancel)),
            chair: true,
            stopping: false,
            dismissed: false,
            chair_freed: false,
            read_only: true,
            turn_running: false,
            queued_turns: 0,
            last_unfinished: None,
            resume_check: None,
        }
    }

    #[test]
    fn an_idle_conversation_job_shows_the_composer_without_a_queue_badge() {
        let reply = reply(&done_conversation());
        assert!(reply.composer);
        assert_eq!(reply.queued_label, None);
        assert!(reply.resume);
        assert!(!reply.retry);
    }

    #[test]
    fn a_running_conversation_job_queues_the_send() {
        let mut facts = done_conversation();
        facts.status = Status::Running;
        let reply = reply(&facts);
        assert!(reply.composer);
        assert_eq!(reply.queued_label, Some("Queued"));
        assert!(!reply.retry);
    }

    #[test]
    fn queued_turns_ahead_of_a_finished_job_queue_the_send() {
        let mut facts = done_conversation();
        facts.queued_turns = 2;
        let reply = reply(&facts);
        assert!(reply.composer);
        assert_eq!(reply.queued_label, Some("Queued"));
        assert_eq!(reply.queued_turns, 2);
    }

    #[test]
    fn a_turn_running_on_a_finished_record_still_queues() {
        let mut facts = done_conversation();
        facts.turn_running = true;
        assert_eq!(reply(&facts).queued_label, Some("Queued"));
    }

    #[test]
    fn review_and_merging_take_no_turn() {
        for status in [Status::Review, Status::Merging, Status::Handoff] {
            let mut facts = done_conversation();
            facts.status = status;
            assert!(!reply(&facts).composer, "{status:?}");
        }
    }

    #[test]
    fn a_conversation_at_its_cancel_limit_ends_instead_of_replying() {
        let mut facts = done_conversation();
        facts.conversation = Some(conversation(8, 8, ConversationOnLimit::Cancel));
        let reply = reply(&facts);
        // No turn is accepted; without a passed session preflight no continue call shows
        // the composer either.
        assert!(!reply.composer);
        assert!(reply.resume);
    }

    #[test]
    fn ask_at_the_limit_still_takes_a_turn_after_approval() {
        let mut facts = done_conversation();
        facts.conversation = Some(conversation(8, 8, ConversationOnLimit::Ask));
        assert!(reply(&facts).composer);
    }

    #[test]
    fn waiting_turns_count_toward_the_limit() {
        let mut facts = done_conversation();
        facts.conversation = Some(conversation(7, 8, ConversationOnLimit::Cancel));
        facts.queued_turns = 1;
        assert!(!reply(&facts).composer);
    }

    #[test]
    fn a_busy_job_at_its_limit_gets_no_ask_exception() {
        let mut facts = done_conversation();
        facts.status = Status::Running;
        facts.conversation = Some(conversation(8, 8, ConversationOnLimit::Ask));
        assert!(!reply(&facts).composer);
    }

    #[test]
    fn no_chair_no_session_or_not_read_only_hides_the_composer() {
        for change in [
            |facts: &mut Facts| facts.chair = false,
            |facts: &mut Facts| facts.session = false,
            |facts: &mut Facts| facts.read_only = false,
            |facts: &mut Facts| facts.dismissed = true,
            |facts: &mut Facts| facts.chair_freed = true,
            |facts: &mut Facts| facts.stopping = true,
            |facts: &mut Facts| facts.conversation = None,
        ] {
            let mut facts = done_conversation();
            change(&mut facts);
            assert!(!reply(&facts).composer);
        }
    }

    #[test]
    fn a_failed_turn_can_be_sent_again_while_the_job_takes_replies() {
        let mut facts = done_conversation();
        facts.last_unfinished = Some(DeliveryState::Failed);
        assert!(reply(&facts).retry);
        facts.last_unfinished = Some(DeliveryState::Ambiguous);
        assert!(reply(&facts).retry);
        facts.last_unfinished = Some(DeliveryState::Completed);
        assert!(!reply(&facts).retry);
        facts.last_unfinished = None;
        assert!(!reply(&facts).retry);
    }

    #[test]
    fn a_failed_job_resumes_its_session_only_when_the_preflight_accepts() {
        let mut facts = done_conversation();
        facts.status = Status::Failed;
        facts.conversation = None;
        // No preflight run: the continue path cannot be confirmed.
        assert!(!reply(&facts).composer);
        assert!(reply(&facts).resume);
        facts.resume_check = Some(Ok(()));
        let shown = reply(&facts);
        assert!(shown.composer);
        assert!(shown.resume);
        assert_eq!(shown.queued_label, None);
        facts.resume_check = Some(Err(ResumeBlock::OtherAccount));
        let refused = reply(&facts);
        assert!(!refused.composer);
        assert!(!refused.resume);
    }

    #[test]
    fn pending_jobs_take_no_continue_call() {
        for status in [
            Status::Queued,
            Status::Running,
            Status::Waiting,
            Status::Review,
            Status::Merging,
            Status::Handoff,
        ] {
            let mut facts = done_conversation();
            facts.status = status;
            facts.conversation = None;
            facts.resume_check = Some(Ok(()));
            assert!(!reply(&facts).composer, "{status:?}");
        }
    }

    #[test]
    fn any_finished_job_with_an_accepted_session_shows_the_composer() {
        for status in [
            Status::Done,
            Status::Failed,
            Status::Timeout,
            Status::LimitHit,
            Status::Blocked,
            Status::StoppedAtLimit,
        ] {
            let mut facts = done_conversation();
            facts.status = status;
            facts.conversation = None;
            facts.resume_check = Some(Ok(()));
            assert!(reply(&facts).composer, "{status:?}");
        }
    }
}
