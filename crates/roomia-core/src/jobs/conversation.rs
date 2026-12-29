use super::*;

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

    /// The conversation a follow-up turn on `selector` would hold back at its round-trip limit
    /// (#249), or `None` when the turn may run. Any other refusal is an error here, before an
    /// approval is asked for the turn.
    pub fn conversation_limit_reached(
        &self,
        selector: &str,
    ) -> Result<Option<LimitedConversation>> {
        let _lock = self.lock()?;
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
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
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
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
        let id = self
            .resolve_id(selector)
            .or_else(|_| self.resolve(selector))?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        let conversation = Self::check_conversation_turn(&job)?;
        Ok(json!({
            "id": job.id,
            "agent": job.agent,
            "status": job.status,
            "conversation": conversation,
            "dry_run": true,
        }))
    }

    /// A follow-up turn of an open conversation (#249): re-run the agent on the same job record
    /// with the job's session, the way [`Jobs::run_review_revision`] does, and keep the chair.
    /// `round_trips` grows by one; a turn that does not finish `done` ends the conversation in
    /// `finish_run`. A turn past the limit with `on_limit = cancel` is refused and ends the
    /// conversation, freeing its chair; with `ask` the caller raises the limit first.
    pub(crate) fn run_conversation_turn(
        &self,
        selector: &str,
        run: impl FnOnce(&str) -> Result<Value>,
    ) -> Result<Value> {
        let (id, log) = {
            let _lock = self.lock()?;
            let id = self
                .resolve_id(selector)
                .or_else(|_| self.resolve(selector))?;
            let mut job = self.read(&id)?;
            self.refresh(&mut job)?;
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
            job.plan = None;
            job.phase = None;
            job.pid = process::id();
            job.stamp_process();
            job.seen_at = None;
            job.error = None;
            self.save(&job)?;
            // The first turn's log exists in practice; create it for records that predate it.
            let log = roomia_platform::fs::open_private_append(&self.path(&job.id, "log")?, true)?;
            (job.id, log)
        };
        let result = with_output(&id, log, false, || run(&id));
        self.finish(&id, result.as_ref().map(Value::clone))?;
        result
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

    fn conversation_reply() -> Value {
        json!({"text": "next reply", "agent": "claude", "session_id": "session-1"})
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

        jobs.run_conversation_turn("cv0001", |_| Ok(conversation_reply()))?;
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

            let error = jobs
                .run_conversation_turn(id, |_| Ok(conversation_reply()))
                .unwrap_err();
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

        let error = jobs
            .run_conversation_turn("cv0007", |_| Ok(conversation_reply()))
            .unwrap_err();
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
        jobs.run_conversation_turn("cv0006", |_| Ok(conversation_reply()))
            .expect_err("the turn is refused until the limit is raised");
        assert_eq!(jobs.raise_conversation_limit("cv0006", 1)?, 2);
        assert_eq!(jobs.read("cv0006")?.conversation.map(|c| c.limit), Some(2));

        // The raised limit lets one more turn run; the next one is at the limit again.
        assert!(jobs.conversation_limit_reached("cv0006")?.is_none());
        jobs.run_conversation_turn("cv0006", |_| Ok(conversation_reply()))?;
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

        let error = jobs
            .run_conversation_turn("cv0005", |_| anyhow::bail!("the agent errored"))
            .unwrap_err();
        assert!(error.to_string().contains("the agent errored"), "{error:#}");
        let job = jobs.read("cv0005")?;
        assert_eq!(job.status, Status::Failed);
        assert!(job.conversation.is_none());
        assert!(!job.holds_conversation_chair());
        Ok(())
    }
}
