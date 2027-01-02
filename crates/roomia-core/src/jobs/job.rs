use super::*;

impl Job {
    pub(crate) fn outside_plan_reason(&self) -> Option<(&str, &str)> {
        Some((&self.id, self.outside_plan_reason.as_deref()?))
    }

    pub(super) fn is_garden_job(&self) -> bool {
        use crate::vault::garden::{BATCH_REASON_PREFIX, REVIEW_REASON_PREFIX};
        self.outside_plan_reason.as_deref().is_some_and(|reason| {
            reason.starts_with(BATCH_REASON_PREFIX) || reason.starts_with(REVIEW_REASON_PREFIX)
        })
    }

    /// The merge outcome says the work landed outside the queue (issue 123).
    pub(super) fn landed_outside(&self) -> Option<crate::landed_outside::OutsideLanding> {
        let mut landing = self
            .merge
            .as_ref()
            .and_then(crate::landed_outside::recorded)?;
        landing.settle_kind();
        Some(landing)
    }

    /// The leader fixed this job by hand and closed it as accepted (`merge ack --job`).
    pub(super) fn hand_fixed(&self) -> bool {
        self.merge.as_ref().is_some_and(|merge| {
            merge["state"] == MergeState::Accepted.as_str()
                && merge["reason"]
                    .as_str()
                    .is_some_and(|reason| reason.starts_with(crate::landed_outside::HAND_FIX_MARK))
        })
    }

    pub(super) fn merge_landed(&self) -> bool {
        self.merge.as_ref().is_some_and(|merge| {
            serde_json::from_value::<MergeState>(merge["state"].clone())
                .is_ok_and(MergeState::landed)
        })
    }

    /// The room commit that carried the job's work, as its merge outcome says. `None` when the
    /// outcome moved nothing, such as a job closed as accepted or one that changed nothing.
    pub(super) fn landing_commit(&self) -> Option<String> {
        landing_commit(self.merge.as_ref()?)
    }

    /// The leader settled this job, so a merge its dead process left in the queue must not land
    /// (#343): closed or acknowledged (done with an accepted or outside landing), or its result
    /// was dismissed. A chair freed by the user (`chair_freed`) settles nothing, and a retry
    /// makes the job pending again.
    pub(super) fn closed(&self) -> bool {
        (self.status == Status::Done && self.merge_landed())
            || (self.dismissed.is_some() && !self.status.pending())
    }

    pub(super) fn review_rejected(&self) -> bool {
        self.reviews
            .last()
            .and_then(|review| review.verdict.as_ref())
            .is_some_and(|verdict| verdict.action == ReviewAction::Rejected)
    }

    /// The job can no longer return to its session in its checkout (#232): it landed, it is
    /// done, the leader rejected it, it was cancelled with no session to resume, or its
    /// finished result was dismissed. Anything else (queued, running, merging, blocked, failed
    /// and waiting for a retry) may still go back to the same checkout.
    pub(super) fn session_ended(&self) -> bool {
        self.merge_landed()
            || (self.status == Status::Done && !self.holds_conversation_chair())
            || self.review_rejected()
            || (self.status == Status::Failed
                && self.error.as_deref() == Some(CANCELLED_ERROR)
                && self.session.is_none())
            || (self.dismissed.is_some() && !self.status.pending())
    }

    /// Whether the record ended (not queued, running, in review or merging) more than `days`
    /// days before `now`. Always false for `days == 0`.
    pub(super) fn ended_before_retention(&self, days: u32, now: DateTime<Utc>) -> bool {
        days > 0
            && !self.status.pending()
            && !self.holds_conversation_chair()
            && self
                .finished
                .is_some_and(|finished| now - finished > chrono::Duration::days(days.into()))
    }

    pub(super) fn running(id: String, agent: &str, config: &Config, task: &str, pid: u32) -> Self {
        let now = Utc::now();
        Self {
            id,
            chair: None,
            vacated_chairs: BTreeMap::new(),
            yielded_chair: None,
            wants_chair_since: None,
            uncapped: false,
            memory_ceiling: BTreeMap::new(),
            stopping: false,
            stale: false,
            agent: config.agent(agent).into(),
            account: Some(config.account_name(agent).to_owned()),
            config_dir: config.account_dir(agent),
            role: config.role.clone().map(crate::roles::canonical_owned),
            model: config.effective_model(agent),
            effort: config.effort,
            estimate: config.estimate,
            timeout_seconds: Some(config.timeout.as_secs_f64()),
            hard_timeout_seconds: Some(config.hard_timeout.as_secs_f64()),
            seen_at: None,
            background: Some(false),
            dismissed: None,
            chair_freed: None,
            task: task.into(),
            brief: Brief::default(),
            prompt_parts: None,
            started: now,
            finished: None,
            status: Status::Running,
            phase: None,
            waiting_on: None,
            pid,
            session: None,
            session_at: None,
            changes: None,
            workspace_warning: None,
            partial_work: false,
            limit_hit: false,
            violation: None,
            error: None,
            warnings: Vec::new(),
            birth: process_birth(pid),
            boot: current_boot(),
            handoff: false,
            plan: None,
            plan_id: None,
            plan_task: None,
            outside_plan_reason: None,
            outside_ack: None,
            model_reason: None,
            above_default_reasons: BTreeMap::new(),
            role_approval: None,
            parent_session: None,
            paths: Vec::new(),
            access: None,
            file_wait: None,
            isolated: false,
            vault: None,
            result: None,
            overrun: None,
            decision: None,
            quota_attempts: Vec::new(),
            continues: config.sessions.continuation != Continue::Latest(false),
            fresh_session: None,
            reviews: Vec::new(),
            marks: Default::default(),
            shown: None,
            merge: None,
            merge_started: None,
            merge_seconds: None,
            fix_rounds: None,
            repair: None,
            stages: StageTimes::called(now),
            provisional: None,
            merge_retried: false,
            merge_alone: false,
            meeting_guest: config.meeting_guest,
            stop: None,
            work: None,
            from_saved: None,
            chain: Vec::new(),
            parents: Vec::new(),
            parent_wait: None,
            expected_shell: Vec::new(),
            shell_free: None,
            role_downgraded: None,
            shell_undeclared: None,
            shell_deviations: None,
            shell_seen: false,
            fix_head: None,
            review_reason: None,
            auto_review: None,
            leader_asked: None,
            conversation: None,
            conversation_end: None,
            worker: used_worker(config),
            leader_call: None,
            reverts: None,
            reverts_only: Vec::new(),
            reverted_by: None,
        }
    }

    pub(super) fn queued(id: String, agent: &str, config: &Config, task: &str, pid: u32) -> Self {
        let mut job = Self::running(id, agent, config, task, pid);
        job.status = Status::Queued;
        job
    }

    pub(super) fn occupies_chair(&self) -> bool {
        self.status.seated()
            || self.holds_merge_chair()
            || self.holds_conversation_chair()
            || self.stopping
    }

    /// The job keeps its chair while its work is not yet accepted or refused: in review, while
    /// a merge conflict is resolved (the merge queue otherwise frees it, #318), and after it
    /// ended blocked or parked while
    /// its session can still be resumed and nobody dismissed it or freed the chair.
    pub(super) fn holds_merge_chair(&self) -> bool {
        self.holds_unlanded_chair() || self.holds_blocked_chair()
    }

    /// The chair of a job in review or merging that has not given it up.
    fn holds_unlanded_chair(&self) -> bool {
        // Older merging records could still name a chair that had already been released.
        matches!(self.status, Status::Review | Status::Merging)
            && self.chair.is_some()
            && self.phase.is_some()
    }

    /// Blocked covers both a blocked and a parked merge (`MergeState::Parked` is a merge
    /// state; the job's status is `Blocked`).
    fn holds_blocked_chair(&self) -> bool {
        self.status == Status::Blocked
            && self.chair.is_some()
            && self.session.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.session_ended()
    }

    pub(super) fn holds_conversation_chair(&self) -> bool {
        self.conversation.is_some()
            && self.chair.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.stopping
    }

    /// The job keeps its chair until the leader acts on it: it waits for leader review, it is
    /// blocked with a session to resume, or its conversation is open between two turns. Unlike
    /// the chair of a job that runs or resolves a conflict, this one never comes free by itself.
    pub(super) fn holds_chair_for_leader(&self) -> bool {
        !self.stopping
            && ((self.status == Status::Review && self.holds_unlanded_chair())
                || self.holds_blocked_chair()
                || (!self.status.pending() && self.holds_conversation_chair()))
    }

    /// A leader's foreground call waits for this job, so the leader can do nothing else (#359).
    pub(super) fn blocks_leader(&self) -> bool {
        // `boot` was saved with `leader_call` or after it.
        !from_earlier_boot(self.boot)
            && self
                .leader_call
                .is_some_and(|(pid, birth)| same_process(pid, birth))
    }

    /// `birth` as this boot reads it.
    pub(super) fn birth_here(&self) -> Option<u64> {
        birth_here(self.birth, self.boot)
    }

    /// Saves which process `pid` is: its start time and the boot that counts from.
    pub(super) fn stamp_process(&mut self) {
        self.birth = process_birth(self.pid);
        self.boot = current_boot();
    }

    /// A job that only waits to merge keeps no chair from queued jobs (#318). The number is
    /// remembered, so the job can go back to it.
    pub(super) fn yield_chair(&mut self) {
        self.wants_chair_since = None;
        if let Some(chair) = self.chair.take() {
            self.vacated_chairs.insert(chair, self.started);
            self.yielded_chair = Some((chair, Utc::now()));
        }
    }

    /// In review or the merge queue with no chair.
    fn merges_without_chair(&self) -> bool {
        matches!(self.status, Status::Review | Status::Merging) && self.chair.is_none()
    }

    /// A live process waits for a chair to run an agent for this job again. A dead one keeps no
    /// place.
    pub(super) fn awaits_chair(&self) -> bool {
        self.wants_chair_since.is_some()
            && self.merges_without_chair()
            && same_process(self.pid, self.birth_here())
    }

    /// Counts towards [`MAX_UNFINISHED`]: running, in a fix round, or in or on its way to the
    /// merge queue. A job that waits for the leader does not, so an unread review stops no work,
    /// and neither does one that waits for a job it started from.
    pub(super) fn unfinished(&self) -> bool {
        self.status.seated() || (self.status == Status::Merging && self.parent_wait.is_none())
    }

    /// An agent runs, or is about to, for this job, so its memory stays reserved: a seated job, or
    /// a merging one that took a chair for a helper. A job that keeps its chair for the leader
    /// runs nothing.
    pub(super) fn uses_memory(&self) -> bool {
        self.status.seated()
            || self.stopping
            || (self.status == Status::Merging
                && self.chair.is_some()
                && self.wants_chair_since.is_none())
    }

    /// Whether queued jobs on the declared files of this one wait for it (#227), when either of
    /// the two writes the room checkout (see `isolated`). A merging job's changes are not on the
    /// room branch yet, so its files stay declared although it holds no chair. One that waits
    /// for a parent holds none: the parent may have to run again on the same files, and a
    /// blocked one can stay so for long.
    pub(super) fn holds_files(&self) -> bool {
        self.occupies_chair() || (self.merges_without_chair() && self.parent_wait.is_none())
    }

    /// The job's work is sealed, not on the room branch and not settled by the leader, so a new
    /// job on the same files may start from it (#350): in leader review or on its way through the
    /// merge queue. A blocked or parked job may never land, so none starts from it. The
    /// checkout has the last word (see [`crate::workspace::pin_parents`]).
    pub(super) fn seals_pending_work(&self) -> bool {
        matches!(self.status, Status::Review | Status::Merging)
            && self.dismissed.is_none()
            && !self.stopping
            && !self.merge_landed()
            && !self.review_rejected()
    }

    /// The leader sent the job back and its revision is queued or running.
    pub(super) fn in_revision(&self) -> bool {
        (self.status.seated() || self.status == Status::Queued)
            && self
                .reviews
                .last()
                .and_then(|review| review.verdict.as_ref())
                .is_some_and(|verdict| verdict.action == ReviewAction::SentBack)
    }

    /// Whether a send-back ended without a new review request: it timed out, failed, was
    /// cancelled or interrupted, or stopped at a limit.
    pub(super) fn send_back_stopped(&self) -> bool {
        matches!(
            self.status,
            Status::Failed
                | Status::Timeout
                | Status::LimitHit
                | Status::Blocked
                | Status::StoppedAtLimit
        ) && self
            .reviews
            .last()
            .and_then(|review| review.verdict.as_ref())
            .is_some_and(|verdict| verdict.action == ReviewAction::SentBack)
    }

    /// The revision's process stopped early. The job blocks instead of failing, so
    /// `roomia merge retry` can bring its checkout back to leader review.
    pub(super) fn interrupt_revision(&mut self, now: DateTime<Utc>) {
        self.stop_queue_clock(now);
        self.status = Status::Blocked;
        self.error = Some(REVISION_INTERRUPTED_ERROR.into());
        self.mark_finished(now);
        self.stages.record_ended(now);
        self.plan = None;
        self.end_conversation();
    }

    /// Ends the conversation and gives up the chair, remembering that this run held it.
    pub(super) fn vacate_chair(&mut self) {
        self.end_conversation();
        if let Some(chair) = self.chair.take() {
            self.vacated_chairs.insert(chair, self.started);
        }
    }

    pub(super) fn end_conversation(&mut self) {
        self.conversation = None;
    }

    /// Ends the conversation and keeps its round trips and the reason for the vault note (#249).
    pub(super) fn end_conversation_because(&mut self, why: &str) {
        if let Some(conversation) = self.conversation {
            self.conversation_end = Some(format!(
                "{} of {} round trips, ended: {why}",
                conversation.round_trips, conversation.limit
            ));
        }
        self.conversation = None;
    }

    pub(crate) fn has_seat(&self) -> bool {
        self.chair.is_some()
            && (self.status.seated() || self.holds_merge_chair() || self.holds_conversation_chair())
    }

    pub(super) fn phase(&self) -> Option<&str> {
        active_phase(self.status, self.phase.as_deref())
    }

    pub(super) fn unread_at(&self, _now: DateTime<Utc>) -> bool {
        is_unread(
            self.background,
            self.status,
            self.finished,
            self.seen_at,
            self.dismissed,
        )
    }

    /// The provisional result while it is the newest thing to read: the agent stopped, and the
    /// job is still on its way to land or stop. Review and a finished job have their own result.
    pub(super) fn readable_provisional(&self) -> Option<&Provisional> {
        self.provisional
            .as_ref()
            .filter(|_| provisional_readable(self.status, self.stopping))
    }

    /// The event log entry for this job: its review request, its provisional result, or its
    /// end: an unread finish (the same rule as the unread list) or the leader's own cancel,
    /// which confirmed itself. `None` while it runs with nothing to read.
    pub(super) fn event(&self) -> Option<events::Event> {
        if let Some(provisional) = self.readable_provisional() {
            // A leader waiting on the call gets the landed result from it.
            if self.background == Some(false) {
                return None;
            }
            return Some(events::Event {
                seq: 0,
                at: provisional.at,
                kind: events::Kind::Provisional,
                // Once per run of the agent: a send-back adds a review record, a fix round
                // after failed queue tests does not.
                key: format!("provisional:{}@{}", self.id, self.reviews.len()),
                job: Some(self.id.clone()),
                finished: None,
                agent: Some(self.agent.clone()),
                chair: self.chair,
                status: Some(events::Kind::Provisional.name().into()),
                line: format!(
                    "{} provisional, not tested, not on the room branch: {} (read it with job_result)",
                    self.id,
                    events::first_line(&self.task, 80)
                ),
                text: None,
            });
        }
        if self.status == Status::Review {
            let review = self.reviews.last()?;
            return Some(events::Event {
                seq: 0,
                at: review.requested,
                kind: events::Kind::Review,
                key: format!("review:{}@{}", self.id, review.requested.to_rfc3339()),
                job: Some(self.id.clone()),
                finished: None,
                agent: Some(self.agent.clone()),
                chair: self.chair,
                status: Some(REVIEW_PHASE.into()),
                line: format!(
                    "{} ({}) is {REVIEW_PHASE}. {REVIEW_HINT}",
                    self.id, self.agent
                ),
                text: None,
            });
        }
        let finished = self.finished?;
        let cancelled = self.error.as_deref() == Some(CANCELLED_ERROR);
        let logged = self.unread_at(finished)
            || (cancelled && self.background != Some(false) && !self.status.pending());
        if !logged {
            return None;
        }
        let kind = match self.status {
            _ if self.handoff => events::Kind::Handoff,
            _ if cancelled => events::Kind::Cancelled,
            Status::Done => events::Kind::Finished,
            Status::Blocked => events::Kind::Blocked,
            Status::StoppedAtLimit => events::Kind::StoppedAtLimit,
            _ => events::Kind::Failed,
        };
        let mut line = format!(
            "{} {}: {}",
            self.id,
            self.label(),
            events::first_line(&self.task, 80)
        );
        let mut text = None;
        if kind == events::Kind::StoppedAtLimit {
            // C13: the short line for the channel batch, the full ask in `text`.
            let saved = self
                .work
                .as_ref()
                .and_then(|work| work.branch.as_deref())
                .map(|branch| format!("saved: {branch}"))
                .unwrap_or_else(|| {
                    if self
                        .stop
                        .as_ref()
                        .is_some_and(|stop| stop.kept_deliverables.is_some())
                    {
                        "deliverables kept".to_owned()
                    } else {
                        "nothing saved".to_owned()
                    }
                });
            line = format!("{}: stopped at limit ({saved})", self.id);
            text = stopped_message(self);
        } else if self.status != Status::Done
            && let Some(error) = &self.error
        {
            line.push_str(&format!(" ({})", events::first_line(error, 120)));
        }
        Some(events::Event {
            text,
            seq: 0,
            at: finished,
            kind,
            key: format!("job:{}@{}", self.id, finished.to_rfc3339()),
            job: Some(self.id.clone()),
            finished: Some(finished),
            agent: Some(self.agent.clone()),
            chair: self.chair,
            status: Some(self.status.label(None)),
            line,
        })
    }

    pub(super) fn registry_event(&self) -> registry::Event<'_> {
        // Keep reporting the runner while a cancelled adapter exits or the merge queue works.
        // Seat caps check `owns_chair`, so a job that gave up its chair is not counted there.
        let status = if self.stopping
            || self.holds_unlanded_chair()
            || (self.status == Status::Merging && self.phase.is_some())
        {
            Status::Running
        } else {
            self.status
        };
        registry::Event::new(
            &self.id,
            &self.agent,
            status,
            self.pid,
            self.birth,
            self.finished,
        )
        .in_boot(self.boot)
    }

    pub(super) fn label(&self) -> String {
        let label = self.status.label(self.chair);
        match &self.waiting_on {
            Some(holder) => format!("{label} for {holder}"),
            None => label,
        }
    }

    /// Call before a queued job ends without having started: its wait is not runtime (#349).
    pub(super) fn stop_queue_clock(&mut self, now: DateTime<Utc>) {
        if self.status == Status::Queued {
            self.started = now;
        }
    }

    pub(super) fn mark_finished(&mut self, now: DateTime<Utc>) {
        if self.waiting_on.take().is_some() {
            self.started = now;
        }
        self.finished = Some(now);
        self.phase = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_landed_merge_follows_merge_state_landed() {
        let mut job = Job::running("merge1".into(), "claude", &Config::default(), "", u32::MAX);
        for state in [
            MergeState::Accepted,
            MergeState::AcceptedUnverified,
            MergeState::Conflict,
            MergeState::TestsFailed,
            MergeState::Parked,
            MergeState::Cancelled,
            MergeState::NotImplemented,
            MergeState::Blocked,
        ] {
            job.merge = Some(json!({"state": state.as_str(), "from": "a", "to": "b"}));
            assert_eq!(job.merge_landed(), state.landed(), "{}", state.as_str());
        }
        job.merge = None;
        assert!(!job.merge_landed());
    }

    #[test]
    fn stage_timestamps_record_every_stage_once_and_expose_them_in_view() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let id = "st001";

        let mut job = Job::queued(
            id.into(),
            "codex",
            &Config::default(),
            "add timestamps",
            process::id(),
        );
        let called = job.stages.called.context("called")?;
        assert!(job.stages.agent_started.is_none());
        assert!(job.stages.ended.is_none());
        job.chair = Some(1);
        job.status = Status::Running;
        jobs.save(&job)?;

        jobs.start_workspace_run(id)?;
        let after_start = jobs.read(id)?;
        let agent_started = after_start.stages.agent_started.context("agent_started")?;
        assert_eq!(after_start.stages.called, Some(called));
        assert!(agent_started >= called);
        assert!(after_start.stages.agent_finished.is_none());

        jobs.save_reply(id, "done")?;
        let after_reply = jobs.read(id)?;
        let agent_finished = after_reply
            .stages
            .agent_finished
            .context("agent_finished")?;
        assert!(agent_finished >= agent_started);

        jobs.save_merge_result(id, json!({"text": "done", "agent": "codex"}))?;

        // Default room policy requires leader review, so `enter_merge` does not mark the merge
        // queue entered before review approval.
        jobs.enter_merge(id)?;
        assert!(jobs.read(id)?.stages.entered_merge_queue.is_none());

        let pending = pending_edit(&room, id, "edited\n")?;
        assert!(jobs.request_merge_review(id, &pending, None)?);
        let in_review = jobs.read(id)?;
        let waiting_for_review = in_review
            .stages
            .waiting_for_review
            .context("waiting_for_review")?;
        assert!(waiting_for_review >= agent_finished);
        assert!(in_review.stages.review_approved.is_none());
        assert!(in_review.stages.entered_merge_queue.is_none());
        assert!(in_review.stages.ended.is_none());

        let diff = jobs.review_diff(&room, id)?;
        let receipt = diff["receipt"].as_str().context("receipt")?;
        let _ = jobs.approve_review(&room, id, receipt, "looks good")?;
        let approved = jobs.read(id)?;
        let review_approved = approved.stages.review_approved.context("review_approved")?;
        let entered_merge_queue = approved
            .stages
            .entered_merge_queue
            .context("entered_merge_queue")?;
        assert!(review_approved >= waiting_for_review);
        assert!(entered_merge_queue >= review_approved);
        assert!(approved.stages.ended.is_none());

        jobs.finish_merge(id, true, None)?;
        let done = jobs.read(id)?;
        let ended = done.stages.ended.context("ended")?;
        assert!(ended >= entered_merge_queue);
        assert_eq!(done.stages.called, Some(called));
        assert_eq!(done.stages.agent_started, Some(agent_started));
        assert_eq!(done.stages.agent_finished, Some(agent_finished));
        assert_eq!(done.stages.waiting_for_review, Some(waiting_for_review));
        assert_eq!(done.stages.review_approved, Some(review_approved));
        assert_eq!(done.stages.entered_merge_queue, Some(entered_merge_queue));

        let view = jobs.view(&done, 100)?;
        assert_eq!(view["stages"]["called"], json!(called));
        assert_eq!(view["stages"]["agent_started"], json!(agent_started));
        assert_eq!(view["stages"]["agent_finished"], json!(agent_finished));
        assert_eq!(
            view["stages"]["waiting_for_review"],
            json!(waiting_for_review)
        );
        assert_eq!(view["stages"]["review_approved"], json!(review_approved));
        assert_eq!(
            view["stages"]["entered_merge_queue"],
            json!(entered_merge_queue)
        );
        assert_eq!(view["stages"]["ended"], json!(ended));
        Ok(())
    }

    #[test]
    fn stage_timestamps_record_the_seal_and_the_merge_gate_commands() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "st010";
        let pending = stopped_agent(&room, &jobs, id, true)?;
        let sealed = jobs.read(id)?.stages.commit_sealed.context("sealed")?;
        // A fix round seals again; the first time stays.
        jobs.record_provisional(id, "again", "base", &pending.head, "")?;
        assert_eq!(jobs.read(id)?.stages.commit_sealed, Some(sealed));

        // Not merging yet: a command is no merge gate command.
        let here = Path::new("");
        jobs.record_test_command_started(id, here, "cargo test", true)?;
        assert!(jobs.read(id)?.stages.test_commands.is_empty());

        jobs.enter_merge(id)?;
        jobs.record_test_command_started(id, here, "cargo test", false)?;
        assert!(jobs.read(id)?.stages.gate_memory_granted.is_none());
        jobs.record_test_command_finished(id, here, "cargo test")?;
        jobs.record_test_command_started(id, here, "cargo clippy", true)?;
        let granted = jobs.read(id)?.stages.gate_memory_granted;
        assert!(granted.is_some());
        jobs.record_test_command_started(id, here, "cargo test", true)?;
        jobs.record_test_command_finished(id, here, "cargo test")?;

        let job = jobs.read(id)?;
        assert_eq!(job.stages.gate_memory_granted, granted);
        let runs = &job.stages.test_commands;
        let commands: Vec<_> = runs.iter().map(|run| run.command.as_str()).collect();
        assert_eq!(commands, ["cargo test", "cargo clippy", "cargo test"]);
        assert!(runs[0].finished.is_some_and(|end| end >= runs[0].started));
        assert!(runs[1].finished.is_none());
        assert!(runs[2].finished.is_some());

        let view = jobs.view(&job, 100)?;
        assert_eq!(view["stages"]["commit_sealed"], json!(sealed));
        assert_eq!(view["stages"]["gate_memory_granted"], json!(granted));
        assert_eq!(view["stages"]["test_commands"], json!(runs));
        Ok(())
    }

    #[test]
    fn stage_timestamps_never_move_on_repeats_or_merge_timing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let base = Utc::now() - chrono::TimeDelta::seconds(600);
        let id = "st002";

        let mut job = Job::running(id.into(), "codex", &Config::default(), "t", process::id());
        job.chair = Some(1);
        job.started = base;
        job.stages = StageTimes {
            called: Some(base - chrono::TimeDelta::seconds(30)),
            agent_started: Some(base),
            agent_finished: Some(base + chrono::TimeDelta::seconds(10)),
            check_gate_finished: Some(base + chrono::TimeDelta::seconds(20)),
            waiting_for_review: Some(base + chrono::TimeDelta::seconds(30)),
            review_approved: Some(base + chrono::TimeDelta::seconds(90)),
            entered_merge_queue: Some(base + chrono::TimeDelta::seconds(91)),
            commit_sealed: Some(base + chrono::TimeDelta::seconds(25)),
            gate_memory_granted: Some(base + chrono::TimeDelta::seconds(92)),
            test_commands: Vec::new(),
            ended: None,
        };
        let original = job.stages.clone();
        jobs.save(&job)?;

        // Repeating earlier stage hooks leaves the fixed timestamps unchanged.
        jobs.start_workspace_run(id)?;
        jobs.save_reply(id, "second reply")?;
        jobs.record_call(id, Some("s1"), None, None, None)?;
        jobs.save_merge_result(id, json!({"text": "second reply", "agent": "codex"}))?;
        let after_repeats = jobs.read(id)?;
        assert_eq!(after_repeats.stages, original);

        // `finish_merge_timing_at` still shifts `started` and adds `merge_seconds`, without
        // moving `stages.called` or `stages.agent_started` or setting `stages.ended`.
        let mut merging = after_repeats;
        merging.started = base;
        merging.status = Status::Merging;
        merging.merge_started = Some(base + chrono::TimeDelta::seconds(10));
        let end = base + chrono::TimeDelta::seconds(410);
        finish_merge_timing_at(&mut merging, end);
        assert_eq!(
            (merging.finished.unwrap() - merging.started).num_seconds(),
            10
        );
        assert!((merging.merge_seconds.unwrap() - 400.0).abs() < 1.0);
        assert_eq!(merging.stages, original);

        // Once ended, a second finish does not move `ended`.
        let first_end = base + chrono::TimeDelta::seconds(500);
        merging.stages.record_ended(first_end);
        merging
            .stages
            .record_ended(end + chrono::TimeDelta::seconds(999));
        assert_eq!(merging.stages.ended, Some(first_end));
        Ok(())
    }

    #[test]
    fn stage_timestamps_leave_unvisited_stages_empty() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;

        // 1. Cancelled while queued: only `called` and `ended`.
        let queued = Job::queued(
            "st003".into(),
            "codex",
            &Config::default(),
            "q",
            process::id(),
        );
        jobs.save(&queued)?;
        jobs.cancel("st003")?;
        let cancelled = jobs.read("st003")?;
        assert!(cancelled.stages.called.is_some());
        assert!(cancelled.stages.ended.is_some());
        assert!(cancelled.stages.agent_started.is_none());
        assert!(cancelled.stages.agent_finished.is_none());
        assert!(cancelled.stages.waiting_for_review.is_none());
        assert!(cancelled.stages.review_approved.is_none());
        assert!(cancelled.stages.entered_merge_queue.is_none());
        let cancelled_view = jobs.view(&cancelled, 100)?;
        assert!(cancelled_view["stages"].get("agent_started").is_none());
        assert!(
            cancelled_view["stages"]
                .get("entered_merge_queue")
                .is_none()
        );

        // 2. Read-only job: no review or merge queue.
        seated(&jobs, "st004", 1)?;
        jobs.start_workspace_run("st004")?;
        jobs.save_reply("st004", "answer")?;
        jobs.finish("st004", Ok(json!({"text": "answer", "agent": "codex"})))?;
        let read_only = jobs.read("st004")?;
        assert!(read_only.stages.called.is_some());
        assert!(read_only.stages.agent_started.is_some());
        assert!(read_only.stages.agent_finished.is_some());
        assert!(read_only.stages.ended.is_some());
        assert!(read_only.stages.waiting_for_review.is_none());
        assert!(read_only.stages.review_approved.is_none());
        assert!(read_only.stages.entered_merge_queue.is_none());

        // 3. Rejected in leader review: never approved and never entered the merge queue.
        seated(&jobs, "st005", 1)?;
        jobs.start_workspace_run("st005")?;
        jobs.save_reply("st005", "draft")?;
        jobs.enter_merge("st005")?;
        let pending = pending_edit(&room, "st005", "rejected\n")?;
        assert!(jobs.request_merge_review("st005", &pending, None)?);
        jobs.reject_review(&room, "st005", "not wanted")?;
        let rejected = jobs.read("st005")?;
        assert!(rejected.stages.waiting_for_review.is_some());
        assert!(rejected.stages.ended.is_some());
        assert!(rejected.stages.review_approved.is_none());
        assert!(rejected.stages.entered_merge_queue.is_none());

        // 4. Leader-review room skipping review (no edits): `set_phase` while merging marks the
        // merge queue entered without review timestamps.
        seated(&jobs, "st006", 1)?;
        jobs.save_merge_result("st006", json!({"text": "ok", "agent": "codex"}))?;
        jobs.enter_merge("st006")?;
        assert!(jobs.read("st006")?.stages.entered_merge_queue.is_none());
        jobs.set_phase("st006", "merging")?;
        jobs.finish_merge("st006", true, None)?;
        let skipped_review = jobs.read("st006")?;
        assert!(skipped_review.stages.waiting_for_review.is_none());
        assert!(skipped_review.stages.review_approved.is_none());
        assert!(skipped_review.stages.entered_merge_queue.is_some());
        assert!(skipped_review.stages.ended.is_some());

        // 5. Refused before work (`LimitHit`): `agent_finished` stays empty while `ended` is set.
        seated(&jobs, "st007", 1)?;
        jobs.start_workspace_run("st007")?;
        let limit = anyhow::Error::new(crate::quota::LimitReached("quota cap reached".into()));
        jobs.finish("st007", Err(&limit))?;
        let limited = jobs.read("st007")?;
        assert_eq!(limited.status, Status::LimitHit);
        assert!(limited.stages.agent_finished.is_none());
        assert!(limited.stages.ended.is_some());

        // 6. Room with `merge.review = "none"`: `enter_merge` records `entered_merge_queue`.
        let no_review_temp = tempfile::tempdir()?;
        let no_review_room = Room::init(no_review_temp.path())?;
        fs::write(
            no_review_room.path().join("room.toml"),
            "[merge]\nreview = \"none\"\n",
        )?;
        let no_review_jobs = Jobs::new(&no_review_room);
        fs::create_dir_all(&no_review_jobs.0)?;
        seated(&no_review_jobs, "st008", 1)?;
        no_review_jobs.enter_merge("st008")?;
        no_review_jobs.finish_merge("st008", true, None)?;
        let direct = no_review_jobs.read("st008")?;
        assert!(direct.stages.entered_merge_queue.is_some());
        assert!(direct.stages.ended.is_some());
        assert!(direct.stages.waiting_for_review.is_none());
        assert!(direct.stages.review_approved.is_none());
        Ok(())
    }
}
