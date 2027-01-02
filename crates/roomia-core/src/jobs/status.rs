use super::*;

/// The C13 fields of a job view or result: `stop`, `work`, the ask in `message`, and where a
/// `from_saved` job started.
pub(super) fn add_stop_facts(view: &mut Value, job: &Job) {
    if let Some(stop) = &job.stop {
        view["stop"] = json!(stop);
    }
    if let Some(work) = &job.work {
        view["work"] = json!(work);
    }
    if let Some(message) = stopped_message(job) {
        view["message"] = message.into();
    }
    if let Some(parent) = &job.from_saved {
        view["from_saved"] = parent.clone().into();
        view["chain"] = json!(job.chain);
        view["depth"] = (job.chain.len() + 1).into();
    }
}

pub(super) fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.is_empty())
}

/// Seconds a job has run: a queued or waiting job shows zero and the merge queue wait does not
/// count.
pub fn elapsed(
    status: Status,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    merge_started: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> i64 {
    if matches!(status, Status::Queued | Status::Waiting) {
        return 0;
    }
    // Waiting in the merge queue does not count toward runtime.
    let end = match (status, merge_started) {
        (Status::Merging, Some(merging)) => merging,
        _ => finished.unwrap_or(now),
    };
    (end - started).num_seconds().max(0)
}

pub(super) fn project(job: &mut Job, jobs_dir: &Path, now: DateTime<Utc>) -> bool {
    let mut changed = false;
    if job.status == Status::Handoff
        && let Some(finished) = handoff_finished(&handoff_result(jobs_dir, &job.id), job.started)
    {
        job.status = Status::Done;
        job.finished = Some(finished);
        job.stages.record_ended(finished);
        job.stale = true;
        changed = true;
    }
    if job.status == Status::Handoff && now - job.started > HANDOFF_TTL {
        job.status = Status::Failed;
        job.error = Some(HANDOFF_EXPIRED_ERROR.into());
        job.mark_finished(now);
        job.stages.record_ended(now);
        job.stale = true;
        changed = true;
    }
    if (job.status.seated() || job.stopping || job.status == Status::Queued)
        && !runner_alive(jobs_dir, &job.id, job.pid, job.birth_here())
    {
        if job.stopping {
            job.stopping = false;
        } else if job.repair.is_some() {
            job.status = Status::Blocked;
            job.error = Some(MERGE_INTERRUPTED_ERROR.into());
            job.mark_finished(now);
            job.stages.record_ended(now);
            job.stale = true;
        } else if job.in_revision() {
            job.interrupt_revision(now);
            job.stale = true;
        } else {
            job.stop_queue_clock(now);
            job.status = Status::Failed;
            job.error = Some("stale job: runner exited without recording a result".into());
            job.mark_finished(now);
            job.stages.record_ended(now);
            job.plan = None;
            job.stale = true;
        }
        changed = true;
    }
    // The process that merges (the runner, or `roomia merge retry`, which takes over `pid`) died.
    // Without this the job stays `merging` until another merge happens to recover its queue
    // entry, and `wait`, plan dispatch and `merge retry` all stall on it.
    if job.status == Status::Merging && !runner_alive(jobs_dir, &job.id, job.pid, job.birth_here())
    {
        job.status = Status::Blocked;
        job.error = Some(MERGE_INTERRUPTED_ERROR.into());
        finish_merge_timing_at(job, now);
        job.stages.record_ended(now);
        job.plan = None;
        job.stale = true;
        changed = true;
    }
    changed |= project_landed_outside(job, jobs_dir, now);
    changed
}

impl Jobs {
    pub(super) fn refresh(&self, job: &mut Job) -> Result<()> {
        self.refresh_at(job, Utc::now())
    }

    fn refresh_at(&self, job: &mut Job, now: DateTime<Utc>) -> Result<()> {
        let outside_before = job.landed_outside().is_some();
        if project(job, &self.0, now) {
            self.save(job)?;
            self.note_vault_completion(job);
            job.stale = false;
            if !outside_before
                && let Some(landing) = job.landed_outside()
                && let Some(room) = self.0.parent()
            {
                crate::landed_outside::note_minutes(room, &job.id, &landing);
            }
        }
        Ok(())
    }

    pub fn status(&self, id: Option<&str>) -> Result<Value> {
        self.status_with(id, DEFAULT_PROGRESS_CHARS, None)
    }

    pub fn poll_status(
        &self,
        id: Option<&str>,
        progress_chars: usize,
        polls: &mut JobPolls,
    ) -> Result<Value> {
        self.status_with(id, progress_chars, Some(polls))
    }

    fn status_with(
        &self,
        id: Option<&str>,
        progress_chars: usize,
        mut polls: Option<&mut JobPolls>,
    ) -> Result<Value> {
        let lock = self.lock()?;
        let Some(id) = id else {
            let jobs = self.listed()?;
            drop(lock);
            let jobs = jobs
                .iter()
                .map(|job| self.poll_view(job, progress_chars, polls.as_deref_mut()))
                .collect::<Result<Vec<_>>>()?;
            return Ok(json!({"jobs": jobs}));
        };
        let mut job = self.read(&self.resolve(id)?)?;
        self.refresh(&mut job)?;
        drop(lock);
        self.poll_view(&job, progress_chars, polls)
    }

    pub(super) fn refreshed(&self) -> Result<Vec<Job>> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            self.refresh_at(job, Utc::now())?;
        }
        Ok(jobs)
    }

    /// Persist completed handoffs and stale runner states under the jobs lock.
    pub fn reconcile(&self) -> Result<()> {
        let _lock = self.lock()?;
        self.refreshed()?;
        Ok(())
    }

    /// Read jobs and parked merges without taking the jobs lock or saving.
    pub(crate) fn snapshot(&self, now: DateTime<Utc>) -> Result<JobSnapshot> {
        let mut jobs = self.records_cached()?;
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        // After the projection, so a parked job the branch already holds is not parked.
        let merges = Self::merges_from(&jobs);
        let (visible, unread, chair_results) = Self::snapshot_lists(jobs, now);
        Ok(JobSnapshot {
            visible,
            unread,
            chair_results,
            merges,
        })
    }

    /// The newest `limit` job records, projected like `snapshot` and sorted newest first (by
    /// start, then id). Records past the limit are dropped before projection, and `project` does
    /// not touch the start or id it sorts by.
    pub(crate) fn history_limited(&self, now: DateTime<Utc>, limit: usize) -> Result<Vec<Job>> {
        let mut jobs = self.records_cached()?;
        jobs.sort_unstable_by(|a, b| b.started.cmp(&a.started).then_with(|| a.id.cmp(&b.id)));
        jobs.truncate(limit);
        for job in &mut jobs {
            project(job, &self.0, now);
        }
        Ok(jobs)
    }

    /// One job record, projected like `snapshot`, without taking the jobs lock.
    pub(crate) fn projected(&self, id: &str, now: DateTime<Utc>) -> Result<Job> {
        let mut job = self.read(id)?;
        project(&mut job, &self.0, now);
        Ok(job)
    }

    pub(crate) fn refresh_snapshot(&self) -> Result<(Vec<Job>, Vec<Job>, Vec<Job>)> {
        let _lock = self.lock()?;
        // Live reconciliation stamps each finish as it is found, as the job overview does.
        // A shared timestamp would tie simultaneous stale jobs and change result order.
        Ok(Self::snapshot_lists(self.refreshed()?, Utc::now()))
    }

    fn snapshot_lists(jobs: Vec<Job>, now: DateTime<Utc>) -> (Vec<Job>, Vec<Job>, Vec<Job>) {
        // An unread job can outlive its chair assignment.
        let unread = Self::unread_jobs(&jobs, now).into_iter().cloned().collect();
        let chair_results = Self::chair_results(&jobs);
        (Self::visible(jobs), unread, chair_results)
    }

    /// The most recently finished job of each chair number, by finish time, from the chair the
    /// record names. A held conversation job wins its chair while open; dismissing clears the
    /// card so a later job can show a new one.
    fn chair_results(jobs: &[Job]) -> Vec<Job> {
        let mut latest: BTreeMap<usize, &Job> = BTreeMap::new();
        let key = |job: &Job| {
            (
                job.holds_conversation_chair(),
                job.finished.unwrap_or(job.started),
                job.id.clone(),
            )
        };
        for job in jobs.iter().filter(|job| !job.status.pending()) {
            let Some(chair) = job.chair else { continue };
            let entry = latest.entry(chair).or_insert(job);
            if key(job) > key(entry) {
                *entry = job;
            }
        }
        latest
            .into_values()
            .filter(|job| job.dismissed.is_none() && job.chair_freed.is_none())
            .cloned()
            .collect()
    }

    pub(crate) fn view_job(
        &self,
        room: &Room,
        job: Job,
        names: &Names,
        options: &Options,
    ) -> JobView {
        let progress = if job.status == Status::Running && options.progress_bytes > 0 {
            self.path(&job.id, "log")
                .ok()
                .and_then(|path| progress_tail(&path, options.progress_bytes as u64))
        } else {
            None
        };
        JobView {
            label: job.label(),
            phase: job.phase().map(str::to_owned),
            task: Self::task_summary(&job),
            message: stopped_message(&job),
            checkout: if job.chair.is_some() && job.status.seated() {
                crate::workspace::job_checkout(room, &job.id)
            } else {
                None
            },
            unread: job.unread_at(options.now),
            chair_freed: job.chair_freed.is_some(),
            landed_outside: job.landed_outside(),
            access: job.access,
            file_wait: job.file_wait,
            parents: job.parents,
            conversation: job.conversation,
            prompt_parts: job
                .prompt_parts
                .map(|parts| parts.into_iter().map(PromptPartView::from).collect()),
            shell_deviations: job.shell_deviations.clone().filter(|found| found.count > 0),
            quota_attempts: job
                .quota_attempts
                .iter()
                .map(|attempt| attempt.view(names))
                .collect(),
            error: job.error,
            warnings: job.warnings,
            full_task: job.task,
            id: job.id,
            chair: job.chair,
            agent: job.agent,
            account: job.account.map(|id| names.show(&id).to_owned()),
            model: job.model,
            model_reason: job.model_reason,
            effort: job.effort,
            role: job.role,
            status: job.status,
            waiting_on: job.waiting_on,
            started: job.started,
            finished: job.finished,
            merge_started: job.merge_started,
            estimate_minutes: job.estimate,
            handoff: job.handoff,
            stale: job.stale,
            progress,
        }
    }

    pub(super) fn listed(&self) -> Result<Vec<Job>> {
        Ok(Self::visible(self.refreshed()?))
    }

    pub(super) fn visible(mut jobs: Vec<Job>) -> Vec<Job> {
        let assignments = Self::assignments(&jobs);
        let hidden: HashSet<_> = jobs
            .iter()
            .filter(|job| {
                !assignments.shows(&job.id, job.chair, job.status, job.handoff)
                    || (job.dismissed.is_some() && !job.status.pending())
            })
            .map(|job| job.id.clone())
            .collect();
        jobs.retain(|job| !hidden.contains(&job.id));
        jobs.sort_unstable_by_key(|job| {
            (
                job.status.display_order(),
                (job.status == Status::Queued).then_some(job.started),
                std::cmp::Reverse(job.finished.unwrap_or(job.started)),
            )
        });
        let mut handoffs = 0;
        jobs.retain(|job| {
            if job.handoff && !job.status.pending() {
                handoffs += 1;
                handoffs <= RECENT_HANDOFFS
            } else {
                true
            }
        });
        jobs
    }

    /// Free chairs of the room: its capacity minus the jobs that occupy a chair, counted
    /// as [`Jobs::schedule_with`] counts them.
    pub fn free_chairs(&self) -> Result<usize> {
        let _lock = self.lock()?;
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let mut jobs = self.records()?;
        let mut busy = 0;
        for job in &mut jobs {
            self.refresh(job)?;
            busy += usize::from(job.occupies_chair());
        }
        Ok(capacity.saturating_sub(busy))
    }

    /// Labels of the jobs that hold a chair on `agent` now, other than the calling job.
    pub fn seated_for(&self, agent: &str) -> Result<Vec<String>> {
        let _lock = self.lock()?;
        let current = current_id();
        Ok(self
            .refreshed()?
            .iter()
            .filter(|job| job.agent == agent && job.status.seated())
            .filter(|job| current.as_deref() != Some(job.id.as_str()))
            .map(|job| format!("{} ({})", job.id, job.label()))
            .collect())
    }

    pub fn overview(&self) -> Result<Vec<Value>> {
        let _lock = self.lock()?;
        Ok(self.listed()?.iter().map(Self::overview_entry).collect())
    }

    fn overview_entry(job: &Job) -> Value {
        let mut entry = json!({
            "id": job.id, "chair": job.chair, "label": job.label(),
            "agent": job.agent, "status": job.status, "waiting_on": job.waiting_on,
            "task": Self::task_summary(job),
        });
        if let Some(phase) = job.phase() {
            entry["phase"] = phase.into();
        }
        // C13: the ask of a job stopped at a limit is listed in full.
        if let Some(message) = stopped_message(job) {
            entry["message"] = message.into();
        }
        if let Some(reason) = &job.outside_plan_reason {
            entry["reason"] = reason.as_str().into();
        }
        if let Some(conversation) = job.conversation {
            entry["conversation"] = json!(conversation);
        }
        if !job.parents.is_empty() {
            entry["parents"] = json!(job.parents);
        }
        if job.review_tags().auto_cleared {
            entry["auto_review"] = "cleared by a model, not reviewed by a person".into();
        } else if let Some(auto) = job.waiting_auto_review() {
            entry["auto_review"] = if auto.cleared {
                "automatic reviewer: no problem found".into()
            } else {
                format!("automatic reviewer escalated: {}", auto.reason).into()
            };
        }
        entry
    }

    fn task_summary(job: &Job) -> String {
        job.task
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(100)
            .collect()
    }

    pub(super) fn unread_jobs(jobs: &[Job], now: DateTime<Utc>) -> Vec<&Job> {
        let mut unread: Vec<_> = jobs.iter().filter(|job| job.unread_at(now)).collect();
        unread.sort_unstable_by_key(|job| (std::cmp::Reverse(job.finished), &job.id));
        unread
    }

    /// The unread lock a submission would meet, checked without starting anything (`dry_run`).
    pub fn check_unread_lock(&self, max_unread: Option<usize>) -> Result<()> {
        let _lock = self.lock()?;
        self.check_unread(max_unread)
    }

    /// Called with the jobs lock held, before reserving a job ID.
    pub(super) fn check_unread(&self, max_unread: Option<usize>) -> Result<()> {
        let Some(max_unread) = max_unread else {
            return Ok(());
        };
        let jobs = self.refreshed()?;
        let unread = Self::unread_jobs(&jobs, Utc::now());
        if unread.len() > max_unread {
            let first = unread[0];
            let ids = unread
                .iter()
                .map(|job| job.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Finished jobs are unread ({ids}). Read {} first with `job_result` (id: \"id {}\"): {} ({})",
                first.id,
                first.id,
                Self::task_summary(first),
                first.label(),
            );
        }
        Ok(())
    }

    pub fn overview_with_unread(&self) -> Result<(Vec<Value>, Vec<Value>)> {
        let _lock = self.lock()?;
        let jobs = self.refreshed()?;
        let unread = Self::unread_jobs(&jobs, Utc::now())
            .into_iter()
            .take(10)
            .map(Self::overview_entry)
            .collect();
        let active = Self::visible(jobs)
            .iter()
            .filter(|job| job.status.pending() || job.holds_conversation_chair())
            .map(Self::overview_entry)
            .collect();
        Ok((active, unread))
    }

    fn poll_view(
        &self,
        job: &Job,
        progress_chars: usize,
        polls: Option<&mut JobPolls>,
    ) -> Result<Value> {
        if let Some(polls) = polls {
            if job.status == Status::Running {
                let log = fs::metadata(self.path(&job.id, "log")?)
                    .ok()
                    .map(|log| (log.len(), log.modified().ok()));
                let current = PollSnapshot {
                    log,
                    agent: job.agent.clone(),
                    chair: job.chair,
                    progress_chars,
                };
                if polls.0.get(&job.id) == Some(&current) {
                    let seconds = (Utc::now() - job.started).num_seconds().max(0);
                    let elapsed = if seconds >= 60 {
                        format!("{}m", seconds / 60)
                    } else {
                        format!("{seconds}s")
                    };
                    let message = match job.chair {
                        Some(chair) => format!("chair {chair} running {elapsed}, no new output"),
                        None => format!("running {elapsed}, no new output"),
                    };
                    return Ok(
                        json!({"id": job.id, "chair": job.chair, "label": job.label(), "status": job.status, "message": message}),
                    );
                }
                let view = self.view(job, progress_chars)?;
                polls.0.insert(job.id.clone(), current);
                return Ok(view);
            }
            polls.0.remove(&job.id);
        }
        self.view(job, progress_chars)
    }

    pub(super) fn view(&self, job: &Job, progress_chars: usize) -> Result<Value> {
        let finished = job.finished.unwrap_or_else(Utc::now);
        let started = (job.status != Status::Waiting).then_some(job.started);
        let elapsed = if matches!(job.status, Status::Queued | Status::Waiting) {
            0.0
        } else if let (Status::Merging, Some(merging)) = (job.status, job.merge_started) {
            (merging - job.started).num_milliseconds().max(0) as f64 / 1000.0
        } else {
            (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0
        };
        let progress = if job.handoff {
            let mut text = String::new();
            if job.status == Status::Done {
                push_text(
                    &mut text,
                    &read_handoff_reply(&handoff_result(&self.0, &job.id))?,
                    progress_chars,
                );
            }
            json!({"text": text, "events": 0, "text_events": 0})
        } else {
            let path = self.path(&job.id, "log")?;
            let path_to_reply = self.path(&job.id, "md")?;
            let reply = path_to_reply.is_file().then_some(path_to_reply);
            progress(&path, reply.as_deref(), progress_chars)?
        };
        let mut view = json!({
            "id": job.id, "chair": job.chair, "label": job.label(), "agent": job.agent, "account": job.account, "model": job.model, "effort": job.effort, "task": job.task,
            "started": started, "finished": job.finished, "status": job.status, "pid": job.pid,
            "estimate": job.estimate, "timeout_seconds": job.timeout_seconds, "seen_at": job.seen_at,
            "hard_timeout_seconds": job.hard_timeout_seconds,
            "session": job.session, "error": job.error,
            "elapsed": elapsed, "waiting_on": job.waiting_on,
            "handoff_result": job.handoff.then(|| handoff_result(&self.0, &job.id)),
            "progress": progress, "changes": job.changes, "role": job.role, "violation": job.violation,
            "workspace_warning": job.workspace_warning, "limit_hit": job.limit_hit,
            "limit": (job.status == Status::Running).then(|| self.limit_info(job)).flatten(),
            "overrun": job.overrun, "decision": job.decision,
            "plan_id": job.plan_id, "plan_task": job.plan_task,
            "reason": job.outside_plan_reason,
            "outside_plan_reason": job.outside_plan_reason,
            "model_reason": job.model_reason,
            "above_default_reasons": job.above_default_reasons,
            "parent_session": job.parent_session,
            "merge": job.merge, "merge_seconds": job.merge_seconds,
            "stages": job.stages,
            "blocked_reason": (job.status == Status::Blocked).then(|| job.error.clone()),
        });
        if !job.memory_ceiling.is_empty() {
            view["memory_ceiling"] = json!(job.memory_ceiling);
        }
        if let Some(phase) = job.phase() {
            view["phase"] = phase.into();
        }
        if let Some(provisional) = job.readable_provisional() {
            view["provisional"] = json!({
                "at": provisional.at,
                "base": provisional.base,
                "commit": provisional.commit,
                "reply": self.path(&job.id, "provisional.md")?,
                "diff": self.path(&job.id, "provisional.diff")?,
                "note": PROVISIONAL_NOTE,
            });
        }
        if let Some(review) = job.reviews.last() {
            view["review"] = json!({"commit": review.commit, "verdict": review.verdict});
        }
        let tags = job.review_tags();
        if !tags.is_empty() {
            view["reviewed"] = json!(tags);
        }
        if let Some(auto) = &job.auto_review {
            view["auto_review"] = json!(auto);
        }
        if job.status == Status::Review
            && let Some(reason) = &job.review_reason
        {
            view["review_reason"] = reason.as_str().into();
        }
        if !job.warnings.is_empty() {
            view["warnings"] = json!(job.warnings);
        }
        if let Some(fresh) = job.fresh_session {
            view["fresh_session"] = json!(fresh);
        }
        if job.partial_work {
            view["partial_work"] = true.into();
        }
        if let Some(worker) = job.worker.as_ref().and_then(WorkerCall::record) {
            view["worker"] = worker;
        }
        if let Some(deviations) = &job.shell_deviations {
            view["shell_deviations"] = json!(deviations);
        }
        if let Some(conversation) = job.conversation {
            view["conversation"] = json!(conversation);
        }
        if !job.parents.is_empty() {
            view["parents"] = json!(job.parents);
        }
        if job.status == Status::Merging
            && let Some(reason) = &job.parent_wait
        {
            view["parent_wait"] = reason.as_str().into();
        }
        add_stop_facts(&mut view, job);
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_matches_reconciled_jobs_without_saving() -> Result<()> {
        let now = Utc::now();
        let config = Config::default();
        for (status, stopping, reply, expected, stale) in [
            (Status::Running, false, false, Status::Failed, true),
            (Status::Waiting, false, false, Status::Failed, true),
            (Status::Queued, false, false, Status::Failed, true),
            (Status::Failed, true, false, Status::Failed, false),
            (Status::Handoff, false, true, Status::Done, true),
            (Status::Handoff, false, false, Status::Handoff, false),
            // A merge whose process died is blocked, not left merging until another merge comes.
            (Status::Merging, false, false, Status::Blocked, true),
        ] {
            let temp = tempfile::tempdir()?;
            let jobs = Jobs::at(temp.path().join("jobs"));
            let JobSnapshot {
                visible, unread, ..
            } = jobs.snapshot(now)?;
            assert!(visible.is_empty() && unread.is_empty());
            assert!(!jobs.0.exists());

            let mut job = Job::running("fixture".into(), "claude", &config, "task", u32::MAX);
            job.status = status;
            job.stopping = stopping;
            job.handoff = status == Status::Handoff;
            job.chair = (status.seated() || stopping).then_some(1);
            job.background = Some(true);
            job.started = now - chrono::TimeDelta::minutes(1);
            job.finished = stopping.then_some(job.started);
            job.waiting_on = (status == Status::Waiting).then(|| "another-job".into());
            if reply {
                let result = handoff_result(&jobs.0, &job.id);
                fs::create_dir_all(result.parent().context("missing handoff directory")?)?;
                fs::write(result, "handoff reply")?;
            }
            let path = jobs.path(&job.id, "json")?;
            fs::create_dir(&jobs.0)?;
            let original = serde_json::to_vec(&job)?;
            fs::write(&path, &original)?;

            let JobSnapshot {
                mut visible,
                mut unread,
                ..
            } = jobs.snapshot(now)?;
            assert_eq!(fs::read(&path)?, original);
            for projected in visible.iter().chain(&unread) {
                assert_eq!(projected.status, expected);
                assert_eq!(projected.stale, stale);
                assert!(!projected.stopping);
                if stale && !reply {
                    assert_eq!(projected.finished, Some(now));
                    assert_eq!(projected.stages.ended, Some(now));
                    assert!(projected.waiting_on.is_none());
                    // Neither a lock wait nor a queue wait is runtime.
                    assert_eq!(
                        projected.started,
                        if matches!(status, Status::Waiting | Status::Queued) {
                            now
                        } else {
                            job.started
                        }
                    );
                }
            }

            let before_reconcile = Utc::now();
            jobs.reconcile()?;
            let persisted = jobs.read(&job.id)?;
            assert_eq!(persisted.status, expected);
            assert!(!persisted.stale);
            if stale && !reply {
                let finished = persisted.finished.context("missing stale finish time")?;
                assert!((before_reconcile..=Utc::now()).contains(&finished));
                assert_eq!(persisted.stages.ended, Some(finished));
                // Each path uses its own clock reading for the same transition.
                for projected in visible.iter_mut().chain(&mut unread) {
                    projected.finished = Some(finished);
                    projected.stages.ended = Some(finished);
                    if matches!(status, Status::Waiting | Status::Queued) {
                        projected.started = finished;
                    }
                }
            }
            // The projection-only flag is skipped by serialization.
            assert_eq!(
                serde_json::to_value(visible)?,
                serde_json::to_value(jobs.listed()?)?
            );
            let records = jobs.records()?;
            assert_eq!(
                serde_json::to_value(unread)?,
                serde_json::to_value(Jobs::unread_jobs(&records, Utc::now()))?
            );
        }
        Ok(())
    }

    #[test]
    fn refresh_snapshot_orders_stale_finishes_by_detection_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        let config = Config::default();
        fs::create_dir(&jobs.0)?;
        for (id, chair) in [("first", 1), ("second", 2)] {
            let mut job = Job::running(id.into(), "codex", &config, "task", u32::MAX);
            job.chair = Some(chair);
            job.background = Some(true);
            fs::write(jobs.path(id, "json")?, serde_json::to_vec(&job)?)?;
        }
        let (visible, unread, _) = jobs.refresh_snapshot()?;
        assert_eq!(visible.len(), 2);
        assert!(visible[0].finished > visible[1].finished);
        assert_eq!(visible[0].id, unread[0].id);
        assert_eq!(visible[1].id, unread[1].id);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_replies_are_per_job_and_change_with_new_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::at(dir.path().into());
        let mut job = Job::running(
            "test1".into(),
            "codex",
            &Config::default(),
            "Task",
            process::id(),
        );
        job.started -= chrono::TimeDelta::minutes(4);
        jobs.save(&job)?;
        let mut polls = JobPolls::default();
        assert_eq!(
            jobs.poll_status(Some("test"), 5, &mut polls)?["progress"]["text"],
            ""
        );
        assert_eq!(
            jobs.poll_status(Some("test1"), 5, &mut polls)?["message"],
            "running 4m, no new output"
        );
        fs::write(
            jobs.path("test1", "log")?,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"First update"}}"#,
        )?;
        assert_eq!(
            jobs.poll_status(Some("test1"), 5, &mut polls)?["progress"]["text"],
            "pdate"
        );
        assert_eq!(
            jobs.poll_status(None, 5, &mut polls)?["jobs"][0],
            json!({"id": "test1", "chair": null, "label": "running",
                "status": "running", "message": "running 4m, no new output"})
        );
        assert_eq!(
            jobs.poll_status(Some("test1"), 6, &mut polls)?["progress"]["text"],
            "update"
        );
        job.status = Status::Timeout;
        jobs.save(&job)?;
        assert_eq!(
            jobs.poll_status(Some("test1"), 6, &mut polls)?["status"],
            "timeout"
        );
        Ok(())
    }
}
