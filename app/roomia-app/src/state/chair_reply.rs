//! What one job's chair chat derives from the job's record, its thread and the caller's
//! session preflight: whether the reply composer shows, the badge a send carries while it
//! waits in the thread's queue, and whether the recorded session can be resumed or a failed
//! turn sent again. Pure functions over plain facts; every rule mirrors a check
//! `Jobs::send_conversation_turn`, `Jobs::continuation` or `Config::resume_eligibility`
//! makes, and nothing here offers a capability core does not.
//!
//! [`Replies`] keeps what was typed and sent, and [`deliver`] sends one turn: a blocking call for
//! a background thread, with the turn saved in the job's thread as its receipt.

#![allow(dead_code)]

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use roomia_core::{
    adapter::capture,
    jobs::{Conversation, Jobs, Status},
    registry::RoomPaths,
    room::Room,
    route::{ConversationOnLimit, Settings},
    thread::{DeliveryState, Thread, ThreadId},
};

use super::chat_drafts::{ChatDrafts, DraftKey, PendingSend, PendingSendStatus, SendId};

/// Longest wait for `roomia jobs reply`, which only saves the turn and starts its runner.
const DELIVER_TIMEOUT: Duration = Duration::from_secs(60);

mod words {
    use roomia_i18n::t;

    /// The composer badge while a sent reply waits in the job thread's queue.
    pub fn queued() -> &'static str {
        t("chair_reply.queued", "Queued")
    }

    pub fn saved_not_started(error: &str) -> String {
        t(
            "chair_reply.saved_not_started",
            "Your message is saved in the queue, but it could not start: {error}",
        )
        .replace("{error}", error)
    }

    pub fn unreadable_thread() -> String {
        t(
            "chair_reply.unreadable_thread",
            "The saved messages of this job cannot be read in full",
        )
        .to_owned()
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
    /// The round-trip limit a send has to raise first, for a conversation held at its limit
    /// with `on_limit = ask`. The composer says so before the person sends.
    pub raises_limit: Option<u32>,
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
        raises_limit: facts
            .conversation
            .filter(|conversation| turn && conversation.round_trips >= conversation.limit)
            .map(|conversation| conversation.limit),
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

/// One turn on its way to a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    pub job_id: String,
    /// Names this intent to send. Core saves one turn per operation, so trying again with the
    /// same one never sends the message twice.
    pub operation: String,
    pub text: String,
    /// The person was told that sending raises the round-trip limit.
    pub raise_limit: bool,
}

/// How a send ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// The turn is in the job's thread. `problem` tells why it could not start yet.
    Saved { problem: Option<String> },
    /// The turn is not in the thread, and the process that would have saved it is gone.
    NotSaved(String),
    /// The thread could not be read, so the turn may be saved.
    Unknown(String),
}

/// What was typed in the chair chats and sent from them, for as long as the app runs.
#[derive(Default)]
pub struct Replies {
    pub drafts: ChatDrafts,
    /// Why the last send of a job went wrong, by room and job.
    problems: HashMap<(PathBuf, String), Problem>,
}

struct Problem {
    text: String,
    /// The turn is saved and only waits to start, so the problem ends when it does.
    saved: bool,
}

impl Replies {
    /// Records `text` as being sent to `job_id`. `None` for a blank message.
    pub fn start(
        &mut self,
        key: &DraftKey,
        job_id: &str,
        text: &str,
        raise_limit: bool,
        now_micros: i64,
    ) -> Option<(SendId, Outgoing)> {
        let send = self.drafts.enqueue(key, text)?;
        // The time keeps the id apart from those of earlier runs of the app.
        let operation = format!("app:{job_id}:{now_micros}:{}", send.id.get());
        self.drafts.set_operation_id(key, send.id, &operation);
        self.problems.remove(&(key.room.clone(), job_id.to_owned()));
        let out = Outgoing {
            job_id: job_id.to_owned(),
            operation,
            text: send.text,
            raise_limit,
        };
        Some((send.id, out))
    }

    /// The send to `job_id` whose outcome is not known. Jobs of one session share the drafts,
    /// and an operation is only safe to repeat on the job it was first sent to.
    pub fn unconfirmed(&self, key: &DraftKey, job_id: &str) -> Option<&PendingSend> {
        let prefix = format!("app:{job_id}:");
        self.drafts.pending(key).iter().find(|send| {
            matches!(send.status, PendingSendStatus::Ambiguous { .. })
                && send
                    .operation_id
                    .as_deref()
                    .is_some_and(|operation| operation.starts_with(&prefix))
        })
    }

    /// Sends the unconfirmed turn of `job_id` again under its own operation. `None` when there
    /// is none, or it is already on its way.
    pub fn retry(
        &mut self,
        key: &DraftKey,
        job_id: &str,
        raise_limit: bool,
    ) -> Option<(SendId, Outgoing)> {
        let id = self.unconfirmed(key, job_id)?.id;
        let send = self.drafts.retry(key, id)?;
        let out = Outgoing {
            job_id: job_id.to_owned(),
            operation: send.operation_id.clone()?,
            text: send.text.clone(),
            raise_limit,
        };
        Some((id, out))
    }

    /// Records how a send ended. A message that was not saved goes back to the composer; one
    /// that may be saved does not, since sending it from there would be a second turn. Returns
    /// whether the turn is saved.
    pub fn settle(&mut self, key: &DraftKey, id: SendId, job_id: &str, delivery: Delivery) -> bool {
        let slot = (key.room.clone(), job_id.to_owned());
        match delivery {
            Delivery::Saved { problem } => {
                self.drafts.acknowledge(key, id);
                if let Some(problem) = problem {
                    let text = words::saved_not_started(&problem);
                    self.problems.insert(slot, Problem { text, saved: true });
                }
                true
            }
            Delivery::NotSaved(reason) => {
                self.drafts.mark_failed(key, id, &reason);
                self.drafts.restore_to_composer(key, id);
                let problem = Problem {
                    text: reason,
                    saved: false,
                };
                self.problems.insert(slot, problem);
                false
            }
            Delivery::Unknown(reason) => {
                self.drafts.mark_ambiguous(key, id, reason);
                false
            }
        }
    }

    /// Why the last send to `job_id` went wrong.
    pub fn problem(&self, room: &Path, job_id: &str) -> Option<&str> {
        self.problems
            .get(&(room.to_owned(), job_id.to_owned()))
            .map(|problem| problem.text.as_str())
    }

    /// Forgets that a saved turn could not start once no turn of `target` waits for that.
    pub fn note_progress(&mut self, room: &Path, target: &Target) {
        if target.facts.turn_running || target.facts.queued_turns == 0 {
            let slot = (room.to_owned(), target.job_id.clone());
            if self
                .problems
                .get(&slot)
                .is_some_and(|problem| problem.saved)
            {
                self.problems.remove(&slot);
            }
        }
    }
}

/// Blocking: sends `out` with `roomia jobs reply`. The turn runs in a process of `binary`, never
/// of the app itself.
pub fn deliver(binary: Result<PathBuf, String>, room: &Path, out: &Outgoing) -> Delivery {
    deliver_with(room, out, || {
        let binary = binary?;
        let binary = std::path::absolute(binary).map_err(|error| error.to_string())?;
        capture(reply_command(&binary, room, out), DELIVER_TIMEOUT)
            .and_then(|output| output.ensure_success("roomia"))
            .map_err(|error| format!("{error:#}"))
    })
}

fn reply_command(binary: &Path, room: &Path, out: &Outgoing) -> Command {
    let mut command = Command::new(binary);
    command
        .arg("--room")
        .arg(room)
        .args(["jobs", "reply", "--author", "person", "--operation"])
        // After `--` a message that starts with a dash is still a message.
        .args([&out.operation, "--", &out.job_id, &out.text]);
    command
}

/// Success is a receipt. After a failure the thread tells whether the turn was saved before it.
fn deliver_with(
    room: &Path,
    out: &Outgoing,
    send: impl FnOnce() -> Result<(), String>,
) -> Delivery {
    // A turn saved by an earlier try already has its place under the limit.
    if out.raise_limit
        && saved(room, out) == Ok(false)
        && let Err(error) = raise_limit(room, &out.job_id)
    {
        return Delivery::NotSaved(error);
    }
    let Err(error) = send() else {
        return Delivery::Saved { problem: None };
    };
    match saved(room, out) {
        Ok(true) => Delivery::Saved {
            problem: Some(error),
        },
        Ok(false) => Delivery::NotSaved(error),
        Err(_) => Delivery::Unknown(error),
    }
}

fn open(room: &Path) -> Result<Room, String> {
    super::read::open_room(room, &RoomPaths::read())
}

/// Whether the thread of the job holds the turn of `out`.
fn saved(room: &Path, out: &Outgoing) -> Result<bool, String> {
    let room = open(room)?;
    let thread = ThreadId::new(out.job_id.as_str())
        .and_then(|id| Thread::load(room.path(), &id))
        .map_err(|error| format!("{error:#}"))?;
    let Some(thread) = thread else {
        return Ok(false);
    };
    if thread
        .turns
        .iter()
        .any(|turn| turn.operation.as_str() == out.operation)
    {
        return Ok(true);
    }
    if thread.unreadable() > 0 {
        return Err(words::unreadable_thread());
    }
    Ok(false)
}

/// Gives a conversation held at its limit with `on_limit = ask` as many round trips as an
/// approved card does. Nothing changes when it is not at its limit.
fn raise_limit(room: &Path, job_id: &str) -> Result<(), String> {
    let raise = || -> anyhow::Result<()> {
        let room = open(room).map_err(anyhow::Error::msg)?;
        let jobs = Jobs::new(&room);
        if let Some(limited) = jobs.conversation_limit_reached(job_id)?
            && limited.conversation.on_limit == ConversationOnLimit::Ask
        {
            let by = Settings::load(room.path())?.conversation_round_trips(&limited.agent);
            jobs.raise_conversation_limit(job_id, by)?;
        }
        Ok(())
    };
    raise().map_err(|error| format!("{error:#}"))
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
        assert_eq!(reply(&facts).raises_limit, Some(8));
        // Below its limit, or taking no turn, nothing is raised.
        assert_eq!(reply(&done_conversation()).raises_limit, None);
        facts.chair = false;
        assert_eq!(reply(&facts).raises_limit, None);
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

    /// A room with the finished conversation job `j1`, at `round_trips` of 8.
    fn conversation_room(root: &Path, round_trips: u32) -> PathBuf {
        let project = roomia_platform::fs::canonicalize(root)
            .unwrap()
            .join("project");
        let room = project.join(".roomia");
        std::fs::create_dir_all(room.join("jobs")).unwrap();
        std::fs::write(room.join("sessions.json"), "{}").unwrap();
        std::fs::write(
            room.join("room.toml"),
            format!("workspace = {project:?}\n[room]\nchairs = 1\n"),
        )
        .unwrap();
        std::fs::write(
            room.join("jobs/j1.json"),
            format!(
                r#"{{"id":"j1","status":"done","agent":"codex","account":"work","task":"Task",
                   "started":"2026-12-01T10:01:00Z","finished":"2026-12-01T10:01:30Z","pid":0,
                   "session":"s1","chair":1,"conversation":{{"round_trips":{round_trips},
                   "limit":8,"on_limit":"ask"}}}}"#
            ),
        )
        .unwrap();
        room
    }

    /// Reruns one test of this binary with a private home and state: raising a limit saves the
    /// job, which also writes to the user's registry of rooms.
    fn isolated(test: &str, dir: &Path) -> bool {
        if std::env::var_os("ROOMIA_APP_ISOLATED").is_some() {
            return false;
        }
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env("ROOMIA_APP_ISOLATED", "1")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("LOCALAPPDATA", home.join("local"))
            .env("APPDATA", home.join("roaming"))
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    /// Saves the turn as `roomia jobs reply` does.
    fn save(room: &Path, out: &Outgoing) {
        use roomia_core::thread::{Author, NewTurn, OperationId};
        let new = NewTurn {
            operation: OperationId::new(out.operation.as_str()).unwrap(),
            author: Author::Person,
            text: out.text.clone(),
            state: DeliveryState::Queued,
            strict: false,
            job: Some(out.job_id.clone()),
        };
        let id = ThreadId::new(out.job_id.as_str()).unwrap();
        Thread::append(room, &id, new, chrono::Utc::now()).unwrap();
    }

    fn turns(room: &Path) -> usize {
        Thread::load(room, &ThreadId::new("j1").unwrap())
            .unwrap()
            .map_or(0, |thread| thread.turns.len())
    }

    #[test]
    fn a_failure_after_the_turn_was_saved_does_not_offer_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let room = conversation_room(dir.path(), 1);
        let mut replies = Replies::default();
        let key = DraftKey::new(&room, "j1");
        let (id, out) = replies.start(&key, "j1", "go on", false, 7).unwrap();
        let delivery = deliver_with(&room, &out, || {
            save(&room, &out);
            Err("no runner".into())
        });
        assert_eq!(
            delivery,
            Delivery::Saved {
                problem: Some("no runner".into())
            }
        );
        assert!(replies.settle(&key, id, "j1", delivery));
        assert!(!replies.drafts.has_pending(&key) && !replies.drafts.has_draft(&key));
        let mut target = super::super::job_read::reply_target(&room, "j1").unwrap();
        replies.note_progress(&room, &target);
        assert!(replies.problem(&room, "j1").unwrap().contains("no runner"));
        target.facts.queued_turns = 0;
        replies.note_progress(&room, &target);
        assert_eq!(replies.problem(&room, "j1"), None);
        assert!(replies.retry(&key, "j1", false).is_none());
    }

    #[test]
    fn a_message_that_was_not_saved_returns_to_the_composer() {
        let dir = tempfile::tempdir().unwrap();
        let room = conversation_room(dir.path(), 1);
        let mut replies = Replies::default();
        let key = DraftKey::new(&room, "j1");
        assert!(replies.start(&key, "j1", "  ", false, 7).is_none());
        let (id, out) = replies.start(&key, "j1", "go on", false, 7).unwrap();
        let delivery = deliver_with(&room, &out, || Err("refused".into()));
        assert_eq!(delivery, Delivery::NotSaved("refused".into()));
        assert!(!replies.settle(&key, id, "j1", delivery));
        assert_eq!(replies.drafts.draft_text(&key), Some("go on"));
        assert_eq!(replies.problem(&room, "j1"), Some("refused"));
        // Sending it from the composer is a new intent, and clears the problem.
        let (_, again) = replies.start(&key, "j1", "go on", false, 8).unwrap();
        assert_ne!(again.operation, out.operation);
        assert_eq!(replies.problem(&room, "j1"), None);
    }

    #[test]
    fn an_unconfirmed_turn_is_sent_again_as_the_same_turn() {
        let dir = tempfile::tempdir().unwrap();
        let room = conversation_room(dir.path(), 1);
        let mut replies = Replies::default();
        let key = DraftKey::new(&room, "j1");
        let (id, out) = replies.start(&key, "j1", "go on", false, 7).unwrap();
        // On its way: there is nothing to send again.
        assert!(replies.retry(&key, "j1", false).is_none());

        let file = room.join("threads/j1/thread.json");
        let mut kept = String::new();
        let delivery = deliver_with(&room, &out, || {
            save(&room, &out);
            kept = std::fs::read_to_string(&file).unwrap();
            std::fs::write(&file, "{not json").unwrap();
            Err("timed out".into())
        });
        assert_eq!(delivery, Delivery::Unknown("timed out".into()));
        assert!(!replies.settle(&key, id, "j1", delivery));
        // The text stays out of the composer, where it would become a second turn.
        assert!(!replies.drafts.has_draft(&key));
        // Another job of the session has another thread, which does not know the operation.
        assert!(replies.retry(&key, "j2", false).is_none());

        std::fs::write(&file, kept).unwrap();
        let (again_id, again) = replies.retry(&key, "j1", false).unwrap();
        assert_eq!((again_id, &again), (id, &out));
        assert!(replies.retry(&key, "j1", false).is_none());
        let delivery = deliver_with(&room, &again, || {
            save(&room, &again);
            Ok(())
        });
        assert!(replies.settle(&key, id, "j1", delivery));
        assert_eq!(turns(&room), 1);
        assert!(replies.drafts.is_empty());
    }

    #[test]
    fn the_limit_is_raised_once_and_only_when_the_person_was_told() {
        let dir = tempfile::tempdir().unwrap();
        if isolated(
            "state::chair_reply::tests::the_limit_is_raised_once_and_only_when_the_person_was_told",
            dir.path(),
        ) {
            return;
        }
        let room = conversation_room(dir.path(), 8);
        let limit = || {
            super::super::job_read::reply_target(&room, "j1")
                .unwrap()
                .facts
                .conversation
                .unwrap()
                .limit
        };
        let out = |raise_limit| Outgoing {
            job_id: "j1".into(),
            operation: "app:j1:7:1".into(),
            text: "go on".into(),
            raise_limit,
        };
        deliver_with(&room, &out(false), || Err("at its limit".into()));
        assert_eq!(limit(), 8);
        deliver_with(&room, &out(true), || Err("no runner".into()));
        let raised = limit();
        assert!(raised > 8);
        deliver_with(&room, &out(true), || Ok(()));
        assert_eq!(limit(), raised);
    }

    #[test]
    fn the_reply_command_keeps_the_message_one_argument() {
        let out = Outgoing {
            job_id: "j1".into(),
            operation: "app:j1:7:1".into(),
            text: "--strict; $(rm x)\nline".into(),
            raise_limit: false,
        };
        let command = reply_command(Path::new("/opt/roomia"), Path::new("/work/my room"), &out);
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "--room",
                "/work/my room",
                "jobs",
                "reply",
                "--author",
                "person",
                "--operation",
                "app:j1:7:1",
                "--",
                "j1",
                "--strict; $(rm x)\nline",
            ]
        );
    }
}
