use super::*;
use crate::thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId, Turn, TurnId};

#[derive(Serialize, Deserialize)]
pub(crate) struct ConversationPlan {
    pub thread: ThreadId,
    pub target_session: String,
    pub message: String,
    /// The quota check the runner makes, as in the plan of a fresh call: strict also refuses a
    /// window that reads 100%.
    #[serde(default)]
    strict: bool,
    /// The queued turn of the thread this one is; `None` for a turn that was never queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<TurnId>,
    state: TurnState,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum TurnState {
    Pending,
    Claimed,
}

/// The queued turn that `job` runs now. It reads queued in its thread until its runner claims it.
pub(super) fn running_turn(job: &Job) -> Option<TurnId> {
    let turn = job.plan.as_ref()?.get("conversation_turn")?.get("turn")?;
    TurnId::deserialize(turn).ok()
}

/// The turns of `thread` that wait behind what `job` runs now, in the order they run.
fn waiting_turns<'a>(thread: &'a Thread, job: &Job) -> impl Iterator<Item = &'a Turn> {
    let running = running_turn(job);
    thread.queued().filter(move |turn| Some(turn.id) != running)
}

/// The operation that saves the reply of round trip `round` in the thread.
fn reply_operation(round: u32) -> String {
    format!("roomia-reply-{round}")
}

impl Jobs {
    /// Opens a conversation chair hold on an existing finished read-only job record (#249).
    /// New calls open theirs through [`Submission::conversation`] instead; this stays for
    /// records finished before the flag existed and for tests.
    pub fn hold_conversation(
        &self,
        id: &str,
        limit: u32,
        on_limit: ConversationOnLimit,
    ) -> Result<()> {
        ensure!(
            (MIN_CONVERSATION_ROUND_TRIPS..=MAX_CONVERSATION_ROUND_TRIPS).contains(&limit),
            "conversation_round_trips must be an integer from {MIN_CONVERSATION_ROUND_TRIPS} to {MAX_CONVERSATION_ROUND_TRIPS}"
        );
        let _lock = self.lock()?;
        let id = self.resolve_id(id).or_else(|_| self.resolve(id))?;
        let mut job = self.read(&id)?;
        ensure!(
            job.status == Status::Done,
            "job {} is {:?}, expected done",
            job.id,
            job.status
        );
        ensure!(job.chair.is_some(), "job {} has no chair to hold", job.id);
        ensure!(
            job.dismissed.is_none() && job.chair_freed.is_none(),
            "job {} was already dismissed",
            job.id
        );
        ensure!(
            !job.stopping && !job.handoff,
            "job {} cannot hold a conversation",
            job.id
        );
        Self::ensure_read_only(&job)?;
        job.conversation = Some(Conversation {
            round_trips: 1,
            limit,
            on_limit,
        });
        self.save(&job)
    }

    /// The job must be a plain read-only record: no merge, kept changes or work, reviews or
    /// declared writes. Shared by [`Jobs::hold_conversation`] and the conversation turn checks
    /// (#249).
    fn ensure_read_only(job: &Job) -> Result<()> {
        let declared_writes = job.access.as_ref().is_some_and(|access| {
            !access.edit.is_empty() || !access.moved.is_empty() || !access.shared.is_empty()
        });
        ensure!(
            job.merge.is_none()
                && job.changes.is_none()
                && job.work.is_none()
                && job.reviews.is_empty()
                && !declared_writes,
            "job {} is not a read-only job",
            job.id
        );
        Ok(())
    }

    /// The turn checks a conversation turn meets (#249), on an already-read job, except the
    /// round-trip limit: a finished read-only job holding an open conversation, with a session
    /// to resume. Returns the conversation as recorded.
    fn check_open_conversation(job: &Job) -> Result<Conversation> {
        ensure!(
            job.status == Status::Done,
            "{} is {:?}: a conversation turn continues a finished turn",
            job.label(),
            job.status
        );
        let conversation = job
            .conversation
            .with_context(|| format!("{} holds no conversation", job.label()))?;
        ensure!(
            job.holds_conversation_chair(),
            "{} holds no open conversation",
            job.label()
        );
        Self::ensure_read_only(job)?;
        ensure!(
            job.session.is_some(),
            "{} has no session to resume",
            job.label()
        );
        Ok(conversation)
    }

    /// The turn checks a conversation turn meets (#249), on an already-read job: the open
    /// conversation of [`Self::check_open_conversation`] under its round-trip limit.
    fn check_conversation_turn(job: &Job) -> Result<Conversation> {
        let conversation = Self::check_open_conversation(job)?;
        ensure!(
            conversation.round_trips < conversation.limit,
            "{} reached its conversation limit of {} round trips",
            job.label(),
            conversation.limit
        );
        Ok(conversation)
    }

    /// A conversation at its limit with `on_limit = cancel` stops there (#249): a turn past the
    /// limit ends it. Only the limit refuses such a turn; the other checks pass.
    fn stops_at_limit(job: &Job) -> bool {
        Self::check_open_conversation(job).is_ok_and(|conversation| {
            conversation.round_trips >= conversation.limit
                && conversation.on_limit == ConversationOnLimit::Cancel
        })
    }

    /// The refreshed job `selector` names. The caller holds the jobs lock.
    fn read_selected(&self, selector: &str) -> Result<Job> {
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        Ok(job)
    }

    /// The conversation a follow-up turn on `selector` would hold back at its round-trip limit
    /// (#249), or `None` when the turn may run. Any other refusal is an error here, before an
    /// approval is asked for the turn.
    pub fn conversation_limit_reached(
        &self,
        selector: &str,
    ) -> Result<Option<LimitedConversation>> {
        let _lock = self.lock()?;
        let job = self.read_selected(selector)?;
        let conversation = Self::check_open_conversation(&job)?;
        if conversation.round_trips < conversation.limit {
            return Ok(None);
        }
        Ok(Some(LimitedConversation {
            agent: job.agent.clone(),
            account: job.account.clone().unwrap_or_else(|| job.agent.clone()),
            conversation,
        }))
    }

    /// Raises the round-trip limit of a conversation held at its limit by `by` (#249): one
    /// approved `on_limit = ask` card adds the agent's `conversation_round_trips` once. Returns
    /// the new limit.
    pub fn raise_conversation_limit(&self, selector: &str, by: u32) -> Result<u32> {
        let _lock = self.lock()?;
        let mut job = self.read_selected(selector)?;
        let conversation = Self::check_open_conversation(&job)?;
        ensure!(
            conversation.round_trips >= conversation.limit,
            "{} is not at its conversation limit",
            job.label()
        );
        let limit = conversation.limit.saturating_add(by);
        job.conversation = Some(Conversation {
            limit,
            ..conversation
        });
        self.save(&job)?;
        Ok(limit)
    }

    /// The checks a conversation turn meets, without running it (#249): the job and its
    /// conversation state, or the refusal. For `dry_run` callers.
    pub fn conversation_turn_check(&self, selector: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let job = self.read_selected(selector)?;
        let conversation = Self::check_conversation_turn(&job)?;
        Ok(json!({
            "id": job.id,
            "agent": job.agent,
            "status": job.status,
            "conversation": conversation,
            "dry_run": true,
        }))
    }

    /// Called under the jobs lock. Publish the new round and its runner together.
    pub(super) fn prepare_conversation_turn(
        &self,
        selector: &str,
        message: &str,
        strict: bool,
    ) -> Result<Job> {
        let mut job = self.read_selected(selector)?;
        let conversation = self.open_turn(&mut job)?;
        let thread = Thread::load(self.room_dir()?, &ThreadId::new(job.id.clone())?)?;
        ensure!(
            thread.is_none_or(|thread| thread.queued().next().is_none()),
            "{} has queued turns, which run first",
            job.label()
        );
        Self::start_round(&mut job, conversation, message, strict, None)?;
        Ok(job)
    }

    /// The conversation of an idle job that may take a turn now. A turn past the limit of one
    /// with `on_limit = cancel` ends it.
    fn open_turn(&self, job: &mut Job) -> Result<Conversation> {
        match Self::check_conversation_turn(job) {
            Err(error) if Self::stops_at_limit(job) => {
                job.end_conversation_because("stopped at its limit");
                self.save(job)?;
                self.settle_turns(job, None);
                self.note_vault_completion(job);
                bail!("{error}; the conversation is over and its chair is free");
            }
            checked => checked,
        }
    }

    /// Records the next round trip on `job`, for the caller to save with its runner.
    fn start_round(
        job: &mut Job,
        conversation: Conversation,
        message: &str,
        strict: bool,
        turn: Option<TurnId>,
    ) -> Result<()> {
        job.conversation = Some(Conversation {
            round_trips: conversation.round_trips + 1,
            ..conversation
        });
        job.status = Status::Running;
        job.finished = None;
        let plan = ConversationPlan {
            thread: ThreadId::new(job.id.clone())?,
            target_session: job
                .session
                .clone()
                .context("missing conversation session")?,
            message: message.into(),
            strict,
            turn,
            state: TurnState::Pending,
        };
        job.plan = Some(json!({"conversation_turn": plan}));
        job.phase = None;
        job.background = Some(true);
        job.seen_at = None;
        job.error = None;
        Ok(())
    }

    /// Sends a follow-up turn to the conversation on `selector` without waiting for the reply.
    /// The turn is saved in the job's thread. It starts now if the chair is idle and nothing
    /// waits before it; otherwise it waits its turn there, first come, first served, and uses no
    /// job, process or chair of its own meanwhile.
    ///
    /// `operation` names this intent to send: a retry with the same one adds no second turn.
    pub fn send_conversation_turn(
        &self,
        room: &Room,
        selector: &str,
        operation: OperationId,
        author: Author,
        message: &str,
        strict: bool,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let (mut job, turn) = self.enqueue_turn(
            selector,
            NewTurn {
                operation,
                author,
                text: message.into(),
                state: DeliveryState::Queued,
                strict,
                job: None,
            },
        )?;
        if let Some(next) = self.prepare_next_turn(&job.id)? {
            job = self
                .launch_turn(room, next)
                .context("the turn is saved and still queued")?;
        }
        let thread = Thread::load(self.room_dir()?, &ThreadId::new(job.id.clone())?)?
            .context("missing conversation thread")?;
        let state = thread
            .turns
            .iter()
            .find(|saved| saved.id == turn.id)
            .map_or(&turn.state, |saved| &saved.state);
        let ahead = waiting_turns(&thread, &job)
            .filter(|other| other.id < turn.id)
            .count();
        Ok(json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "turn": turn.id,
            "state": state,
            "started": running_turn(&job) == Some(turn.id),
            "ahead": ahead,
        }))
    }

    /// Cancels one turn of the conversation on `selector`. Earlier replies and results stay.
    ///
    /// A waiting turn is the only one that changes. The running turn is cancelled as
    /// [`Jobs::cancel`] cancels its job: the process stops and, as after every turn that does not
    /// finish, the conversation is over, so the turns behind it are cancelled too.
    pub fn cancel_turn(&self, selector: &str, turn: TurnId) -> Result<Value> {
        let lock = self.lock()?;
        let job = self.read_selected(selector)?;
        if job.status.pending() && running_turn(&job) == Some(turn) {
            // The cancel takes the lock itself and checks the turn again.
            drop(lock);
            let leader = std::env::var_os("ROOMIA_ROLE").is_none();
            let mut cancelled = self.cancel_for(&job.id, leader, Some(turn))?;
            cancelled["turn"] = json!(turn);
            return Ok(cancelled);
        }
        let thread = ThreadId::new(job.id.clone())?;
        Thread::cancel_queued(self.room_dir()?, &thread, turn, CANCELLED_ERROR)?;
        Ok(json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "status": job.status,
            "turn": turn,
        }))
    }

    /// Saves `new` at the end of the queue of the conversation on `selector`, or finds the turn
    /// its operation already saved. The caller holds the jobs lock.
    fn enqueue_turn(&self, selector: &str, mut new: NewTurn) -> Result<(Job, Turn)> {
        let mut job = self.read_selected(selector)?;
        let room = self.room_dir()?;
        let id = ThreadId::new(job.id.clone())?;
        let thread = Thread::load(room, &id)?;
        let sent = thread.as_ref().is_some_and(|thread| {
            thread
                .turns
                .iter()
                .any(|turn| turn.operation == new.operation)
        });
        if !sent {
            ensure!(!new.text.trim().is_empty(), "the message is empty");
            let conversation = if job.status.pending() {
                Self::check_busy_conversation(&job)?
            } else {
                self.open_turn(&mut job)?
            };
            // Every waiting turn will use a round trip, so none is accepted that cannot run.
            let waiting = thread.map_or(0, |thread| waiting_turns(&thread, &job).count());
            ensure!(
                conversation.round_trips as usize + waiting < conversation.limit as usize,
                "{} reaches its conversation limit of {} round trips with the turns it already \
                 has ({waiting} queued)",
                job.label(),
                conversation.limit
            );
        }
        new.job = Some(job.id.clone());
        let turn = Thread::append(room, &id, new, Utc::now())?.turn().clone();
        Ok((job, turn))
    }

    /// The conversation of a job whose opening call or turn is queued or running, if a turn can
    /// wait for it.
    fn check_busy_conversation(job: &Job) -> Result<Conversation> {
        let conversation = job
            .conversation
            .with_context(|| format!("{} holds no conversation", job.label()))?;
        ensure!(
            (job.status.seated() || job.status == Status::Queued)
                && !job.stopping
                && job.dismissed.is_none()
                && job.chair_freed.is_none(),
            "{} takes no conversation turn",
            job.label()
        );
        Self::ensure_read_only(job)?;
        Ok(conversation)
    }

    /// The job with its oldest waiting turn recorded as the next round trip, for the caller to
    /// save with its runner, or `None` when nothing waits or the chair is busy. The turn stays
    /// queued until that runner claims it, so a runner that cannot start loses nothing. The
    /// caller holds the jobs lock.
    fn prepare_next_turn(&self, id: &str) -> Result<Option<Job>> {
        let room = self.room_dir()?;
        let thread_id = ThreadId::new(id)?;
        let Some(thread) = Thread::load(room, &thread_id)? else {
            return Ok(None);
        };
        let Some(turn) = thread.queued().next() else {
            return Ok(None);
        };
        let mut job = self.read(id)?;
        self.refresh(&mut job)?;
        if job.status.pending() || job.stopping {
            return Ok(None);
        }
        let conversation = match Self::check_conversation_turn(&job) {
            Ok(conversation) => conversation,
            Err(error) => {
                Thread::close_queue(room, &thread_id, &format!("{error:#}"))?;
                return Ok(None);
            }
        };
        self.keep_reply(room, &thread_id, &job, conversation.round_trips)?;
        Self::start_round(
            &mut job,
            conversation,
            &turn.text,
            turn.strict,
            Some(turn.id),
        )?;
        Ok(Some(job))
    }

    /// Saves the reply of round trip `round` in the thread: the next one replaces it on the job,
    /// and nobody may have read it yet.
    fn keep_reply(&self, room: &Path, id: &ThreadId, job: &Job, round: u32) -> Result<()> {
        let text = match fs::read_to_string(self.path(&job.id, "md")?) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).context("could not read the last reply"),
        };
        let reply = NewTurn {
            operation: OperationId::new(reply_operation(round))?,
            author: Author::Agent,
            text,
            state: DeliveryState::Completed,
            strict: false,
            job: Some(job.id.clone()),
        };
        Thread::append(room, id, reply, Utc::now())?;
        Ok(())
    }

    /// The reply of round trip `round` once a queued turn went on after it, for who waits for
    /// that round trip. Until then the reply is the job's own result.
    pub(super) fn earlier_reply(&self, job: &Job, round: u32) -> Option<Value> {
        if job
            .conversation
            .is_some_and(|conversation| conversation.round_trips == round)
        {
            return None;
        }
        let id = ThreadId::new(job.id.clone()).ok()?;
        let thread = Thread::load(self.room_dir().ok()?, &id).ok()??;
        let operation = reply_operation(round);
        let reply = thread
            .turns
            .into_iter()
            .find(|turn| turn.author == Author::Agent && turn.operation.as_str() == operation)?;
        Some(json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "agent": job.agent,
            "account": job.account.as_deref().unwrap_or(&job.agent),
            "session_id": job.session,
            "text": reply.text,
        }))
    }

    /// Starts the oldest waiting turn of the conversation on `id`, after its last turn ended and
    /// its runner lock is free. A failure is only logged, since that turn's own result stands:
    /// the waiting turns stay queued and the next one sent starts them.
    pub(super) fn continue_conversation(&self, id: &str) {
        let next = || -> Result<()> {
            // A job id that is no valid thread id cannot have a thread.
            let Ok(thread_id) = ThreadId::new(id) else {
                return Ok(());
            };
            let room = self.room_dir()?;
            // Most jobs have no thread. Who sent a turn to the busy job saved it before the job
            // finished, so none is missed without the lock.
            let thread = Thread::load(room, &thread_id)?;
            if thread.is_none_or(|thread| thread.queued().next().is_none()) {
                return Ok(());
            }
            let _lock = self.lock()?;
            if let Some(job) = self.prepare_next_turn(id)? {
                self.launch_turn(&Room::open(room)?, job)?;
            }
            Ok(())
        };
        if let Err(error) = next() {
            eprintln!("roomia: could not start the next turn of job {id}: {error:#}");
        }
    }

    /// Records in the thread how the queued turn `job` ran ended, and cancels the ones behind it
    /// when the conversation is over. Call it once the job is saved, under the jobs lock.
    pub(super) fn settle_turns(&self, job: &Job, turn: Option<TurnId>) {
        let settle = || -> Result<()> {
            let Ok(id) = ThreadId::new(job.id.clone()) else {
                return Ok(());
            };
            let room = self.room_dir()?;
            if let Some(turn) = turn {
                let (state, error) = match &job.error {
                    _ if job.status == Status::Done => (DeliveryState::Completed, None),
                    Some(error) if error == CANCELLED_ERROR => {
                        (DeliveryState::Cancelled, Some(error.clone()))
                    }
                    error => (DeliveryState::Failed, error.clone()),
                };
                Thread::settle(room, &id, turn, state, error)?;
            }
            if job.conversation.is_none() {
                Thread::close_queue(room, &id, "the conversation ended before this turn started")?;
            }
            Ok(())
        };
        if let Err(error) = settle() {
            eprintln!(
                "roomia: could not update the thread of job {}: {error:#}",
                job.id
            );
        }
    }

    fn room_dir(&self) -> Result<&Path> {
        self.0.parent().context("missing room")
    }

    /// Claim before contacting the provider. A crash after this write leaves delivery
    /// uncertain, so even a runner with the same identity must never replay the turn.
    pub(crate) fn claim_conversation_turn(&self, id: &str) -> Result<ConversationPlan> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(
            job.status == Status::Running
                && job.holds_conversation_chair()
                && job.pid == process::id()
                && job.birth == process_birth(job.pid),
            "conversation runner is no longer active"
        );
        Self::ensure_read_only(&job)?;
        let mut plan: ConversationPlan = serde_json::from_value(
            job.plan
                .as_mut()
                .and_then(|plan| plan.get_mut("conversation_turn"))
                .context("missing conversation plan")?
                .take(),
        )?;
        ensure!(
            plan.state == TurnState::Pending,
            "conversation turn already claimed"
        );
        ensure!(
            plan.thread.as_str() == id && job.session.as_ref() == Some(&plan.target_session),
            "conversation target changed"
        );
        if let Some(turn) = plan.turn {
            Thread::begin(self.room_dir()?, &plan.thread, turn)?;
        }
        plan.state = TurnState::Claimed;
        job.plan = Some(json!({"conversation_turn": plan}));
        self.save(&job)?;
        Ok(plan)
    }

    /// A concluded meeting releases the conversation without marking the result read.
    pub(crate) fn end_guest_conversation(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        if !self.path(id, "json")?.try_exists()? {
            return Ok(());
        }
        let mut job = self.read(id)?;
        if job.meeting_guest && job.conversation.is_some() {
            job.end_conversation_because("meeting concluded");
            self.save(&job)?;
            self.settle_turns(&job, None);
        }
        Ok(())
    }

    /// Clear a finished job from unread results and hide its job line in leader dismiss mode.
    pub fn dismiss(&self, id: &str) -> Result<Value> {
        self.dismiss_as(id, Dismissal::Result)
    }

    /// Dismiss a finished job. [`Dismissal::Result`] is the leader's `job_dismiss`: the result
    /// counts as handled. [`Dismissal::Chair`] is the user's `roomia job dismiss` from the app's
    /// chair tile: the chair shows free, but an unread result stays unread for the leader.
    pub fn dismiss_as(&self, id: &str, what: Dismissal) -> Result<Value> {
        let lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        ensure!(!job.status.pending(), "{} is still running", job.label());
        // The queue reads a dismissed result as a closed job.
        if what == Dismissal::Result && job.status == Status::Blocked {
            self.ensure_not_landing(&id, "dismissed")?;
        }
        job.end_conversation_because("dismissed");
        match what {
            Dismissal::Result => {
                job.dismissed.get_or_insert_with(Utc::now);
                self.save(&job)?;
                if !job.stopping && job.vault.is_some() {
                    self.note_vault_completion(&mut job);
                }
            }
            Dismissal::Chair => {
                job.chair_freed.get_or_insert_with(Utc::now);
                self.save(&job)?;
            }
        }
        self.settle_turns(&job, None);
        drop(lock);
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(json!({"ok": true}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finished read-only job holding chair 1 and a session: the record a conversation opens
    /// on and its follow-up turns run against (#249).
    fn conversation_job(jobs: &Jobs, id: &str) -> Result<()> {
        let mut job = Job::running(id.into(), "claude", &Config::default(), "task", u32::MAX);
        job.status = Status::Done;
        job.chair = Some(1);
        job.session = Some("session-1".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)
    }

    fn save_turn(jobs: &Jobs, id: &str) -> Result<()> {
        let _lock = jobs.lock()?;
        let mut job = jobs.prepare_conversation_turn(id, "follow up", true)?;
        job.pid = process::id();
        job.stamp_process();
        jobs.save(&job)
    }

    fn run_turn(jobs: &Jobs, id: &str, reply: Result<Value>) -> Result<Value> {
        save_turn(jobs, id)?;
        jobs.claim_conversation_turn(id)?;
        jobs.finish(id, reply.as_ref().map(Value::clone))?;
        reply
    }

    fn conversation_reply() -> Value {
        json!({"text": "next reply", "agent": "claude", "session_id": "session-1"})
    }

    #[test]
    fn conclusion_releases_guest_turns_and_usage_only_jobs() -> Result<()> {
        use crate::meeting::{
            Actor, Guest, Meeting, NewTurn, Seat, Speaker, TurnKind, events::EventKind,
        };

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for id in ["spoken", "requests", "leader", "other"] {
            conversation_job(&jobs, id)?;
            let mut job = jobs.read(id)?;
            job.meeting_guest = id != "leader";
            jobs.save(&job)?;
            jobs.hold_conversation(id, 3, ConversationOnLimit::Cancel)?;
        }
        let now = Utc::now();
        let draft = Meeting::create(room.path(), "Atlas", "Ship?", now)?;
        let seat = Seat {
            account: "claude".into(),
            model: None,
            effort: None,
        };
        Meeting::update(room.path(), draft.id(), now, |m| {
            m.set_leader(seat.clone())?;
            m.propose(vec![Guest {
                seat: 1,
                runs_on: seat,
                role: "Reviewer".into(),
                instructions: "Review.".into(),
                can_edit: false,
            }])?;
            m.start(Actor::Person, now)?;
            m.add_turn(
                NewTurn {
                    speaker: Speaker::Guest(1),
                    kind: TurnKind::Message,
                    text: "Ship.".into(),
                    job: Some("spoken".into()),
                    edited: false,
                },
                now,
            )?;
            for (id, speaker) in [("requests", Speaker::Guest(1)), ("leader", Speaker::Leader)] {
                m.add_event(
                    id,
                    EventKind::Usage {
                        speaker,
                        job: Some(id.into()),
                        tokens: None,
                    },
                    now,
                )?;
            }
            Ok(())
        })?;
        assert!(jobs.read("spoken")?.holds_conversation_chair());
        Meeting::update(room.path(), draft.id(), now, |m| m.conclude(true, now))?;
        for id in ["spoken", "requests"] {
            let job = jobs.read(id)?;
            assert!(!job.holds_conversation_chair());
            assert!(job.conversation.is_none() && job.dismissed.is_none());
        }
        for id in ["leader", "other"] {
            assert!(jobs.read(id)?.holds_conversation_chair());
        }
        Ok(())
    }

    #[test]
    fn a_saved_turn_can_be_claimed_only_once_across_reopens() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0008";
        conversation_job(&jobs, id)?;
        jobs.hold_conversation(id, 3, ConversationOnLimit::Cancel)?;
        save_turn(&jobs, id)?;
        let plan = Jobs::new(&room).claim_conversation_turn(id)?;
        assert_eq!(plan.thread.as_str(), id);
        assert_eq!(plan.target_session, "session-1");
        assert_eq!(plan.message, "follow up");
        assert!(Jobs::new(&room).claim_conversation_turn(id).is_err());
        jobs.finish(id, Ok(conversation_reply()))?;
        assert!(jobs.read(id)?.plan.is_none());
        assert!(jobs.claim_conversation_turn(id).is_err());
        Ok(())
    }

    fn enqueue(jobs: &Jobs, id: &str, text: &str) -> Result<Turn> {
        let _lock = jobs.lock()?;
        let new = NewTurn {
            operation: OperationId::new(text)?,
            author: Author::Person,
            text: text.into(),
            state: DeliveryState::Queued,
            strict: true,
            job: None,
        };
        Ok(jobs.enqueue_turn(id, new)?.1)
    }

    /// Starts the next queued turn in this process. Returns its message, or `None` when no turn
    /// may start.
    fn start_queued(jobs: &Jobs, id: &str) -> Result<Option<String>> {
        {
            let _lock = jobs.lock()?;
            let Some(mut job) = jobs.prepare_next_turn(id)? else {
                return Ok(None);
            };
            job.pid = process::id();
            job.stamp_process();
            jobs.save(&job)?;
        }
        // The chair is busy before the turn is claimed, too.
        assert!(jobs.locked(|| jobs.prepare_next_turn(id))?.is_none());
        let plan = jobs.claim_conversation_turn(id)?;
        assert!(plan.strict);
        Ok(Some(plan.message))
    }

    fn turn_states(jobs: &Jobs, id: &str) -> Result<Vec<(String, DeliveryState)>> {
        let thread =
            Thread::load(jobs.room_dir()?, &ThreadId::new(id)?)?.context("missing thread")?;
        Ok(thread
            .turns
            .into_iter()
            .map(|turn| (turn.text, turn.state))
            .collect())
    }

    #[test]
    fn turns_sent_to_a_busy_chair_run_one_at_a_time_in_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0020";
        conversation_job(&jobs, id)?;
        jobs.hold_conversation(id, 4, ConversationOnLimit::Cancel)?;
        save_turn(&jobs, id)?;
        jobs.claim_conversation_turn(id)?;

        let first = enqueue(&jobs, id, "one")?;
        enqueue(&jobs, id, "two")?;
        // A retry is the same turn.
        assert_eq!(enqueue(&jobs, id, "one")?.id, first.id);
        // Waiting turns use no job and no round trip, and none starts beside the running one.
        assert_eq!(jobs.ids()?, [id]);
        assert_eq!(jobs.read(id)?.conversation.map(|c| c.round_trips), Some(2));
        assert_eq!(start_queued(&jobs, id)?, None);
        // Rounds 3 and 4 are taken, and the running turn goes on.
        let full = enqueue(&jobs, id, "three").unwrap_err().to_string();
        assert!(full.contains("limit of 4 round trips"), "{full}");
        assert_eq!(jobs.read(id)?.status, Status::Running);

        let reply =
            |text: &str| json!({"text": text, "agent": "claude", "session_id": "session-1"});
        jobs.finish(id, Ok(reply("reply 2")))?;
        // A turn that does not queue cannot pass the waiting ones.
        let passed = save_turn(&jobs, id).unwrap_err().to_string();
        assert!(passed.contains("queued turns"), "{passed}");

        assert_eq!(start_queued(&jobs, id)?.as_deref(), Some("one"));
        let job = jobs.read(id)?;
        assert_eq!(job.conversation.map(|c| c.round_trips), Some(3));
        assert_eq!(job.chair, Some(1));
        // Who waits for round trip 2 still gets its reply.
        let earlier = jobs.earlier_reply(&job, 2).context("missing reply")?;
        assert_eq!(earlier["text"], "reply 2");
        assert!(jobs.earlier_reply(&job, 3).is_none());

        jobs.finish(id, Ok(reply("reply 3")))?;
        assert_eq!(start_queued(&jobs, id)?.as_deref(), Some("two"));
        jobs.finish(id, Ok(reply("reply 4")))?;
        assert_eq!(start_queued(&jobs, id)?, None);
        let done = |text: &str| (text.to_owned(), DeliveryState::Completed);
        assert_eq!(
            turn_states(&jobs, id)?,
            [done("one"), done("two"), done("reply 2"), done("reply 3")]
        );
        assert_eq!(fs::read_to_string(jobs.path(id, "md")?)?, "reply 4");
        Ok(())
    }

    #[test]
    fn cancelling_a_turn_keeps_earlier_replies_and_the_other_turns() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0024";
        conversation_job(&jobs, id)?;
        fs::write(jobs.path(id, "md")?, "reply 1")?;
        jobs.hold_conversation(id, 6, ConversationOnLimit::Cancel)?;
        let one = enqueue(&jobs, id, "one")?.id;
        let two = enqueue(&jobs, id, "two")?.id;
        enqueue(&jobs, id, "three")?;
        assert_eq!(start_queued(&jobs, id)?.as_deref(), Some("one"));

        jobs.cancel_turn(id, two)?;
        assert_eq!(jobs.read(id)?.status, Status::Running);
        jobs.finish(id, Ok(conversation_reply()))?;
        assert!(jobs.cancel_turn(id, one).is_err());

        // A turn prepared for its runner still reads queued, and is the running one. No
        // process is signalled for a job that has no seat yet.
        let mut job = jobs
            .locked(|| jobs.prepare_next_turn(id))?
            .context("no turn to start")?;
        let three = running_turn(&job).context("not a queued turn")?;
        job.pid = process::id();
        job.stamp_process();
        job.status = Status::Queued;
        jobs.save(&job)?;
        let four = enqueue(&jobs, id, "four")?.id;
        assert!(jobs.cancel_for(id, true, Some(four)).is_err());
        jobs.cancel_turn(id, three)?;

        let job = jobs.read(id)?;
        assert_eq!(job.status, Status::Failed);
        assert!(job.conversation.is_none());
        let turn = |text: &str, state| (text.to_owned(), state);
        assert_eq!(
            turn_states(&jobs, id)?,
            [
                turn("one", DeliveryState::Completed),
                turn("two", DeliveryState::Cancelled),
                turn("three", DeliveryState::Cancelled),
                turn("reply 1", DeliveryState::Completed),
                turn("next reply", DeliveryState::Completed),
                turn("four", DeliveryState::Cancelled),
            ]
        );
        assert_eq!(fs::read_to_string(jobs.path(id, "md")?)?, "next reply");
        Ok(())
    }

    #[test]
    fn turns_wait_for_an_opening_call_that_has_no_chair_yet() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0021";
        let mut job = Job::queued(id.into(), "claude", &Config::default(), "t", process::id());
        jobs.save(&job)?;
        let error = enqueue(&jobs, id, "one").unwrap_err().to_string();
        assert!(error.contains("holds no conversation"), "{error}");

        job.conversation = Some(Conversation {
            round_trips: 1,
            limit: 3,
            on_limit: ConversationOnLimit::Cancel,
        });
        jobs.save(&job)?;
        enqueue(&jobs, id, "one")?;
        assert_eq!(start_queued(&jobs, id)?, None);
        let job = jobs.read(id)?;
        assert_eq!(job.status, Status::Queued);
        assert!(!job.occupies_chair());
        Ok(())
    }

    #[test]
    fn a_conversation_that_ends_cancels_its_waiting_turns() -> Result<()> {
        type End = fn(&Jobs, &str) -> Result<()>;
        let cases: [(&str, End, DeliveryState); 2] = [
            (
                "cv0022",
                |jobs, id| jobs.finish(id, Err(&anyhow::anyhow!("the agent errored"))),
                DeliveryState::Failed,
            ),
            (
                "cv0023",
                |jobs, id| {
                    jobs.finish(id, Ok(conversation_reply()))?;
                    jobs.dismiss(id).map(drop)
                },
                DeliveryState::Completed,
            ),
        ];
        for (id, end, ran) in cases {
            let temp = tempfile::tempdir()?;
            let room = Room::init(temp.path())?;
            let jobs = Jobs::new(&room);
            fs::create_dir_all(&jobs.0)?;
            conversation_job(&jobs, id)?;
            jobs.hold_conversation(id, 5, ConversationOnLimit::Cancel)?;
            enqueue(&jobs, id, "one")?;
            assert_eq!(start_queued(&jobs, id)?.as_deref(), Some("one"));
            enqueue(&jobs, id, "two")?;

            end(&jobs, id)?;
            assert_eq!(
                turn_states(&jobs, id)?,
                [
                    ("one".to_owned(), ran),
                    ("two".to_owned(), DeliveryState::Cancelled)
                ]
            );
            assert_eq!(start_queued(&jobs, id)?, None);
            assert!(enqueue(&jobs, id, "three").is_err());
        }
        Ok(())
    }

    /// Runs the recorded turn as the runner does, with `check` for its policy and quota checks
    /// and a fake adapter. Returns the job as saved and whether the adapter was called.
    fn run_recorded_turn(
        room: &Room,
        id: &str,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<(Job, bool)> {
        let jobs = Jobs::new(room);
        // `submit_conversation_turn` opens the log before the runner starts; the runner only
        // appends to it.
        roomia_platform::fs::open_private_append(&jobs.path(id, "log")?, true)?;
        let mut called = false;
        jobs.run(id, |_, _| {
            crate::adapter::run_conversation_turn_with(
                room,
                id,
                |_, _, message| {
                    assert_eq!(message, "follow up");
                    check()
                },
                |_, config, message| {
                    called = true;
                    assert_eq!(message, "follow up");
                    assert!(config.read_only);
                    assert_eq!(config.sessions.continuation, Continue::Job(id.into()));
                    crate::adapter::turn(Some("session-1"), Some("next reply"), Default::default())
                },
            )
        })?;
        Ok((jobs.read(id)?, called))
    }

    #[test]
    fn the_runner_sends_a_recorded_turn_once_its_checks_pass() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0010";
        conversation_job(&jobs, id)?;
        jobs.hold_conversation(id, 3, ConversationOnLimit::Cancel)?;
        save_turn(&jobs, id)?;

        let (job, called) = run_recorded_turn(&room, id, || Ok(()))?;
        assert!(called);
        assert_eq!(job.status, Status::Done);
        assert!(job.holds_conversation_chair());
        assert_eq!(job.conversation.map(|c| c.round_trips), Some(2));
        assert_eq!(fs::read_to_string(jobs.path(id, "md")?)?, "next reply");
        Ok(())
    }

    #[test]
    fn a_refused_turn_never_reaches_the_agent_and_is_recorded_on_the_job() -> Result<()> {
        type Arrange = fn(&Room, &Jobs, &str) -> Result<()>;
        type Check = fn() -> Result<()>;
        let cases: [(&str, Arrange, Check, Status, &str); 4] = [
            (
                "cv0011",
                |_, _, _| Ok(()),
                || Err(crate::quota::LimitReached("claude: quota cap reached".into()).into()),
                Status::LimitHit,
                "claude: quota cap reached",
            ),
            (
                // The file the task names is from the opening turn, not a late result.
                "cv0012",
                |room, jobs, id| {
                    let mut job = jobs.read(id)?;
                    job.task = "Review it and write to review.md".into();
                    jobs.save(&job)?;
                    Ok(fs::write(room.workspace().join("review.md"), "first turn")?)
                },
                || bail!("claude does not allow conversations"),
                Status::Failed,
                "claude does not allow conversations",
            ),
            (
                "cv0013",
                |_, jobs, id| {
                    let mut job = jobs.read(id)?;
                    job.session = Some("session-2".into());
                    jobs.save(&job)
                },
                || panic!("checked a turn whose session changed"),
                Status::Failed,
                "conversation target changed",
            ),
            (
                "cv0014",
                |room, _, id| {
                    room.log_cost(crate::room::CostEntry {
                        time: Utc::now(),
                        agent: "claude".into(),
                        account: None,
                        role: None,
                        model: None,
                        effort: None,
                        note: None,
                        input_tokens: 1,
                        cached_tokens: 0,
                        output_tokens: 1,
                        seconds: 1.0,
                        session: "session-1".into(),
                        job: Some(id.into()),
                        metrics: crate::adapter::CallMetrics {
                            context_end: Some(500_000),
                            ..Default::default()
                        },
                        session_totals: None,
                    })
                },
                || panic!("checked a turn whose session is over max_context"),
                Status::Failed,
                "(500000 tokens) exceeds max_context (120000)",
            ),
        ];
        for (id, arrange, check, status, expected) in cases {
            let temp = tempfile::tempdir()?;
            let room = Room::init(temp.path())?;
            let jobs = Jobs::new(&room);
            fs::create_dir_all(&jobs.0)?;
            conversation_job(&jobs, id)?;
            jobs.hold_conversation(id, 3, ConversationOnLimit::Cancel)?;
            save_turn(&jobs, id)?;
            arrange(&room, &jobs, id)?;

            let (job, called) = run_recorded_turn(&room, id, check)?;
            assert!(!called, "{id}");
            assert_eq!(job.status, status, "{id}: {:?}", job.error);
            let error = job.error.as_deref().unwrap_or_default();
            assert!(error.contains("conversation turn refused"), "{id}: {error}");
            assert!(error.contains(expected), "{id}: {error}");
            assert!(job.plan.is_none(), "{id}");
            assert!(job.conversation.is_none(), "{id}");
            assert!(job.session.is_some(), "{id}");
        }
        Ok(())
    }

    #[test]
    fn a_changed_session_or_cancelled_turn_cannot_be_claimed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "cv0009";
        conversation_job(&jobs, id)?;
        jobs.hold_conversation(id, 3, ConversationOnLimit::Cancel)?;
        save_turn(&jobs, id)?;
        let mut job = jobs.read(id)?;
        job.session = Some("session-2".into());
        jobs.save(&job)?;
        assert!(jobs.claim_conversation_turn(id).is_err());

        // Cancel before execution without signalling the test process.
        job.session = Some("session-1".into());
        job.status = Status::Queued;
        jobs.save(&job)?;
        jobs.cancel(id)?;
        assert!(jobs.read(id)?.plan.is_none());
        assert!(Jobs::new(&room).claim_conversation_turn(id).is_err());
        Ok(())
    }

    #[test]
    fn a_conversation_opens_and_a_second_turn_keeps_the_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0001")?;

        jobs.hold_conversation("cv0001", 3, ConversationOnLimit::Cancel)?;
        let job = jobs.read("cv0001")?;
        assert_eq!(
            job.conversation,
            Some(Conversation {
                round_trips: 1,
                limit: 3,
                on_limit: ConversationOnLimit::Cancel,
            })
        );
        assert!(job.holds_conversation_chair());
        assert!(job.occupies_chair());

        run_turn(&jobs, "cv0001", Ok(conversation_reply()))?;
        let job = jobs.read("cv0001")?;
        assert_eq!(job.status, Status::Done);
        assert_eq!(job.chair, Some(1));
        assert!(job.holds_conversation_chair());
        assert_eq!(job.conversation.map(|c| c.round_trips), Some(2));
        assert!(job.seen_at.is_none());
        assert_eq!(
            fs::read_to_string(jobs.path("cv0001", "md")?)?,
            "next reply"
        );
        Ok(())
    }

    #[test]
    fn a_conversation_turn_is_refused_when_it_may_not_run() -> Result<()> {
        type Arrange = fn(&Room, &Jobs, &str) -> Result<()>;
        type Check = fn(&Job);
        let cases: [(&str, Arrange, &str, Check); 3] = [
            (
                "cv0002",
                |_, _, _| Ok(()),
                "holds no conversation",
                |job| assert_eq!(job.status, Status::Done),
            ),
            (
                "cv0003",
                |room, jobs, id| {
                    // Declared writes make the record a write job, which cannot hold a
                    // conversation.
                    let access = JobAccess::declare(
                        room.workspace().as_path(),
                        vec!["src/main.rs".into()],
                        vec![],
                        vec![],
                    )?
                    .unwrap();
                    let mut job = jobs.read(id)?;
                    job.access = Some(access);
                    job.conversation = Some(Conversation {
                        round_trips: 1,
                        limit: 3,
                        on_limit: ConversationOnLimit::Cancel,
                    });
                    jobs.save(&job)?;

                    // `hold_conversation` refuses the write job outright; a turn on a record
                    // that somehow holds both is refused the same way.
                    let held = jobs
                        .hold_conversation(id, 3, ConversationOnLimit::Cancel)
                        .unwrap_err();
                    assert!(held.to_string().contains("not a read-only job"), "{held:#}");
                    Ok(())
                },
                "not a read-only job",
                |_| {},
            ),
            (
                "cv0004",
                // With `ask` the limit refuses the turn until the approval raises it (#249).
                |_, jobs, id| {
                    jobs.hold_conversation(id, 1, ConversationOnLimit::Ask)?;
                    Ok(())
                },
                "limit of 1 round trips",
                // The refused turn changed nothing: the conversation stays open at its limit.
                |job| {
                    assert_eq!(job.status, Status::Done);
                    assert_eq!(job.conversation.as_ref().map(|c| c.round_trips), Some(1));
                    assert!(job.holds_conversation_chair());
                },
            ),
        ];
        for (id, arrange, expected, check) in cases {
            let temp = tempfile::tempdir()?;
            let room = Room::init(temp.path())?;
            let jobs = Jobs::new(&room);
            fs::create_dir_all(&jobs.0)?;
            conversation_job(&jobs, id)?;
            arrange(&room, &jobs, id)?;

            let error = run_turn(&jobs, id, Ok(conversation_reply())).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains(expected), "{id}: {message}");
            check(&jobs.read(id)?);
        }
        Ok(())
    }

    #[test]
    fn a_turn_past_the_limit_with_cancel_ends_the_conversation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0007")?;
        jobs.hold_conversation("cv0007", 1, ConversationOnLimit::Cancel)?;

        let error = run_turn(&jobs, "cv0007", Ok(conversation_reply())).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("limit of 1 round trips"), "{message}");
        assert!(message.contains("conversation is over"), "{message}");
        // The conversation ended and its chair is free; the finished job keeps its result.
        let job = jobs.read("cv0007")?;
        assert_eq!(job.status, Status::Done);
        assert!(job.conversation.is_none());
        assert!(!job.occupies_chair());
        assert_eq!(
            job.conversation_end.as_deref(),
            Some("1 of 1 round trips, ended: stopped at its limit")
        );
        Ok(())
    }

    #[test]
    fn dismissing_a_conversation_keeps_its_round_trips_for_the_vault_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0005")?;
        jobs.hold_conversation("cv0005", 8, ConversationOnLimit::Cancel)?;
        jobs.dismiss("cv0005")?;
        let job = jobs.read("cv0005")?;
        assert!(job.conversation.is_none());
        assert_eq!(
            job.conversation_end.as_deref(),
            Some("1 of 8 round trips, ended: dismissed")
        );
        Ok(())
    }

    #[test]
    fn an_approved_limit_is_raised_once_by_the_original_amount() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0006")?;
        jobs.hold_conversation("cv0006", 1, ConversationOnLimit::Ask)?;

        // The opening turn is round trip 1 of 1, so the next turn is held back until approved.
        let limited = jobs
            .conversation_limit_reached("cv0006")?
            .expect("at the limit");
        assert_eq!(limited.agent, "claude");
        assert_eq!(limited.conversation.limit, 1);
        run_turn(&jobs, "cv0006", Ok(conversation_reply()))
            .expect_err("the turn is refused until the limit is raised");
        assert_eq!(jobs.raise_conversation_limit("cv0006", 1)?, 2);
        assert_eq!(jobs.read("cv0006")?.conversation.map(|c| c.limit), Some(2));

        // The raised limit lets one more turn run; the next one is at the limit again.
        assert!(jobs.conversation_limit_reached("cv0006")?.is_none());
        run_turn(&jobs, "cv0006", Ok(conversation_reply()))?;
        let job = jobs.read("cv0006")?;
        assert_eq!(
            job.conversation,
            Some(Conversation {
                round_trips: 2,
                limit: 2,
                on_limit: ConversationOnLimit::Ask,
            })
        );
        assert!(jobs.conversation_limit_reached("cv0006")?.is_some());
        Ok(())
    }

    #[test]
    fn a_failed_conversation_turn_ends_the_conversation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        conversation_job(&jobs, "cv0005")?;
        jobs.hold_conversation("cv0005", 3, ConversationOnLimit::Cancel)?;

        let error =
            run_turn(&jobs, "cv0005", Err(anyhow::anyhow!("the agent errored"))).unwrap_err();
        assert!(error.to_string().contains("the agent errored"), "{error:#}");
        let job = jobs.read("cv0005")?;
        assert_eq!(job.status, Status::Failed);
        assert!(job.conversation.is_none());
        assert!(!job.holds_conversation_chair());
        Ok(())
    }
}
