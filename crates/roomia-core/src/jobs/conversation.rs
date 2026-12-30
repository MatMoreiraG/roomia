use super::*;
use crate::thread::ThreadId;

#[derive(Serialize, Deserialize)]
pub(crate) struct ConversationPlan {
    pub thread: ThreadId,
    pub target_session: String,
    pub message: String,
    /// The quota check the runner makes, as in the plan of a fresh call: strict also refuses a
    /// window that reads 100%.
    #[serde(default)]
    strict: bool,
    state: TurnState,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum TurnState {
    Pending,
    Claimed,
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
        let conversation = match Self::check_conversation_turn(&job) {
            Ok(conversation) => conversation,
            Err(error) if Self::stops_at_limit(&job) => {
                job.end_conversation_because("stopped at its limit");
                self.save(&job)?;
                self.note_vault_completion(&mut job);
                anyhow::bail!("{error}; the conversation is over and its chair is free");
            }
            Err(error) => return Err(error),
        };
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
            state: TurnState::Pending,
        };
        job.plan = Some(json!({"conversation_turn": plan}));
        job.phase = None;
        job.background = Some(true);
        job.seen_at = None;
        job.error = None;
        Ok(job)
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
        plan.state = TurnState::Claimed;
        job.plan = Some(json!({"conversation_turn": plan}));
        self.save(&job)?;
        Ok(plan)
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
