use super::*;

impl Jobs {
    /// Resolve a wait's selectors once, before a chair can be reassigned.
    pub fn begin_wait<'a>(&self, selectors: impl IntoIterator<Item = &'a str>) -> Result<JobWait> {
        let _lock = self.lock()?;
        let mut ids = selectors
            .into_iter()
            .map(|selector| self.resolve(selector))
            .collect::<Result<Vec<_>>>()?;
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        let locks = if env::var_os("ROOMIA_ROLE").is_none() {
            ids.iter()
                .filter_map(|id| self.wait_lock(id).ok())
                .collect()
        } else {
            Vec::new()
        };
        Ok(JobWait { ids, _locks: locks })
    }

    fn wait_lock(&self, id: &str) -> Result<File> {
        let file = roomia_platform::fs::create_private(
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false),
        )
        .open(self.path(id, "wait")?)?;
        file.lock_file_shared()?;
        Ok(file)
    }

    pub fn actively_waited_on(&self, id: &str) -> bool {
        self.path(id, "wait")
            .ok()
            .filter(|path| path.is_file())
            .and_then(|path| File::open(path).ok())
            .is_some_and(|file| matches!(file.try_lock_file(), Err(TryLockError::WouldBlock)))
    }

    pub fn wait(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        let started = Instant::now();
        let wait = self.begin_wait([prefix])?;
        let mut jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| jobs.iter().any(|job| job.status.result_ready()),
        )?;
        let job = jobs.pop().context("missing job")?;
        ensure!(
            job.status.result_ready(),
            "timed out waiting for {} after {:.3}s (job is still pending)",
            job.label(),
            started.elapsed().as_secs_f64()
        );
        self.result(&format!("id {}", job.id))
    }

    /// Wait for one job's result or review request without marking its result read,
    /// so the leader still receives it through `job_result`. Returns a compact status.
    pub fn wait_finish(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        self.wait_compact(prefix, timeout, false)
    }

    /// Like [`Jobs::wait_finish`], but also returns once the provisional result can be read;
    /// the reply then has `provisional: true`.
    pub fn wait_provisional(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        self.wait_compact(prefix, timeout, true)
    }

    fn wait_compact(&self, prefix: &str, timeout: Option<Duration>, early: bool) -> Result<Value> {
        let ready = |job: &Job| {
            job.status.result_ready() || (early && job.readable_provisional().is_some())
        };
        let started = Instant::now();
        let wait = self.begin_wait([prefix])?;
        let mut jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| jobs.iter().any(ready),
        )?;
        let job = jobs.pop().context("missing job")?;
        ensure!(
            ready(&job),
            "timed out waiting for {} after {:.3}s (job is still pending)",
            job.label(),
            started.elapsed().as_secs_f64()
        );
        let label = job.label();
        let mut reply = json!({
            "id": job.id,
            "chair": job.chair,
            "label": label,
            "agent": job.agent,
            "status": job.status,
            "finished": job.finished,
            "seen_at": job.seen_at,
            "error": job.error,
        });
        if !job.status.result_ready() {
            reply["provisional"] = true.into();
        }
        Ok(reply)
    }

    /// Wait for several jobs: until the first one finishes, or with `all` until every one has.
    /// Returns the results of the finished jobs and the IDs still pending. A timeout is an error.
    pub fn wait_many(
        &self,
        selectors: &[&str],
        all: bool,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let started = Instant::now();
        let wait = self.begin_wait(selectors.iter().copied())?;
        let jobs = self.wait_jobs(
            &wait,
            timeout,
            Duration::from_millis(50),
            || false,
            |jobs| {
                let mut finished = jobs.iter().map(|job| job.status.result_ready());
                if all {
                    finished.all(|done| done)
                } else {
                    finished.any(|done| done)
                }
            },
        )?;
        let (pending, done): (Vec<_>, Vec<_>) =
            jobs.into_iter().partition(|job| !job.status.result_ready());
        ensure!(
            pending.is_empty() || (!all && !done.is_empty()),
            "timed out waiting for {} after {:.3}s (still pending)",
            pending
                .iter()
                .map(Job::label)
                .collect::<Vec<_>>()
                .join(", "),
            started.elapsed().as_secs_f64()
        );
        let finished = done
            .iter()
            .map(|job| Ok(json!({"id": job.id, "result": self.result(&format!("id {}", job.id))?})))
            .collect::<Result<Vec<_>>>()?;
        let pending: Vec<_> = pending.iter().map(|job| job.id.as_str()).collect();
        Ok(json!({"finished": finished, "pending": pending}))
    }

    /// Follow stable IDs until an unread finish is ready, none are pending, or time runs out.
    /// Each entry carries whether the leader already saw that job's result.
    pub fn wait_any(
        &self,
        selectors: &[String],
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<(String, Status, bool)>> {
        let wait = self.begin_wait(selectors.iter().map(String::as_str))?;
        self.wait_for_any(&wait, timeout, cancelled)
    }

    /// Wait with a registration the caller can keep through delivery of the results.
    pub fn wait_for_any(
        &self,
        wait: &JobWait,
        timeout: Duration,
        cancelled: impl Fn() -> bool,
    ) -> Result<Vec<(String, Status, bool)>> {
        Ok(self
            .wait_jobs(
                wait,
                Some(timeout),
                Duration::from_millis(250),
                cancelled,
                |jobs| {
                    jobs.iter().all(|job| job.status.result_ready())
                        || jobs.iter().any(|job| {
                            job.status == Status::Review
                                || (job.status.result_ready() && job.seen_at.is_none())
                        })
                },
            )?
            .into_iter()
            .map(|job| (job.id, job.status, job.seen_at.is_some()))
            .collect())
    }

    fn wait_jobs(
        &self,
        wait: &JobWait,
        timeout: Option<Duration>,
        interval: Duration,
        cancelled: impl Fn() -> bool,
        ready: impl Fn(&[Job]) -> bool,
    ) -> Result<Vec<Job>> {
        let started = Instant::now();
        loop {
            ensure!(!cancelled(), "wait cancelled");
            let jobs = {
                let _lock = self.lock()?;
                wait.ids
                    .iter()
                    .map(|id| {
                        let mut job = self.read(id)?;
                        self.refresh(&mut job)?;
                        Ok(job)
                    })
                    .collect::<Result<Vec<_>>>()?
            };
            let sleep = timeout.map_or(interval, |timeout| {
                interval.min(timeout.saturating_sub(started.elapsed()))
            });
            if sleep.is_zero() || ready(&jobs) {
                return Ok(jobs);
            }
            thread::sleep(sleep);
        }
    }

    pub fn result(&self, id: &str) -> Result<Value> {
        self.read_result(id, None, false, true)
    }

    /// Recheck delivery under the jobs lock in case a concurrent request read the result.
    /// Does not mark the job seen: the caller confirms with `mark_selected_seen` once the reply
    /// is written.
    pub fn wait_result(&self, id: &str) -> Result<Option<Value>> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.seen_at.is_some() {
            return Ok(None);
        }
        self.read_job_result(&mut job, None, false, false).map(Some)
    }

    /// Mark the job a selector names as seen, after the reply that carried its result was
    /// written to the leader.
    pub fn mark_selected_seen(&self, selector: &str) -> Result<()> {
        if std::env::var_os("ROOMIA_ROLE").is_some() {
            return Ok(());
        }
        let _lock = self.lock()?;
        let id = self.resolve(selector)?;
        let mut job = self.read(&id)?;
        if !job.status.pending() && job.seen_at.is_none() {
            job.seen_at = Some(Utc::now());
            self.save(&job)?;
        }
        Ok(())
    }

    /// Mark finished jobs read once a reply has delivered them to the leader.
    pub fn mark_seen(&self, ids: &[String]) -> Result<()> {
        self.mark_seen_for(ids, std::env::var_os("ROOMIA_ROLE").is_none())
    }

    pub(super) fn mark_seen_for(&self, ids: &[String], leader: bool) -> Result<()> {
        if !leader {
            return Ok(());
        }
        let _lock = self.lock()?;
        for id in ids {
            let mut job = self.read(id)?;
            if !job.status.pending() && job.seen_at.is_none() {
                job.seen_at = Some(Utc::now());
                self.save(&job)?;
            }
        }
        Ok(())
    }

    /// Mark finished jobs unread again, for a reply that was read but never delivered.
    pub fn unsee(&self, ids: &[String]) -> Result<()> {
        let _lock = self.lock()?;
        for id in ids {
            let mut job = self.read(id)?;
            if job.seen_at.take().is_some() {
                self.save(&job)?;
            }
        }
        Ok(())
    }

    /// Like `result`; a `note` from the leader is stored with the job's overrun, if it has one.
    pub fn result_with_note(&self, id: &str, note: Option<&str>) -> Result<Value> {
        self.read_result(id, note, true, true)
    }

    /// Like `result_with_note`, but leaves the job unread until `mark_selected_seen` confirms
    /// the reply was written. A job whose agent stopped but that has not landed gives its
    /// provisional result (`provisional: true`), which is never marked read.
    pub fn peek_result_with_note(&self, id: &str, note: Option<&str>) -> Result<Value> {
        self.read_result(id, note, true, false)
    }

    fn read_result(
        &self,
        id: &str,
        note: Option<&str>,
        report_failure: bool,
        mark: bool,
    ) -> Result<Value> {
        let _lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        // Only a peek gives it: `result` and `wait` promise the job's own result.
        if !mark && let Some(result) = self.provisional_result(&job)? {
            return Ok(result);
        }
        self.read_job_result(&mut job, note, report_failure, mark)
    }

    fn read_job_result(
        &self,
        job: &mut Job,
        note: Option<&str>,
        report_failure: bool,
        mark: bool,
    ) -> Result<Value> {
        let id = &job.id;
        let mut result = match job.status {
            Status::Done if job.handoff => Ok(json!({
                "agent": job.agent,
                "text": read_handoff_reply(&handoff_result(&self.0, id))?,
                "seconds": (job.finished.unwrap_or(job.started) - job.started).num_seconds(),
            })),
            Status::Done | Status::Blocked | Status::Review if job.result.is_some() => {
                let mut result = job.result.clone().context("missing job result")?;
                let path = self.path(id, "md")?;
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("could not read {}", path.display()))?;
                if let Some(tests) = test_counts(&text) {
                    result["tests"] = tests.into();
                }
                result["text"] = text.into();
                if matches!(job.status, Status::Blocked | Status::Review) {
                    result["status"] = json!(job.status);
                    result["error"] = json!(job.error);
                    if !job.warnings.is_empty() {
                        result["warnings"] = json!(job.warnings);
                    }
                }
                if job.status == Status::Review {
                    let review = job.reviews.last().context("missing review request")?;
                    result["merge"] = json!({"state": "waiting_for_review", "head": review.commit});
                    result["warning"] = format!("Waiting for leader review. {REVIEW_HINT}").into();
                    if let Some(reason) = &job.review_reason {
                        result["review_reason"] = reason.as_str().into();
                    }
                    if let Some(result) = result.as_object_mut() {
                        result.remove("worktree_merge_blocked");
                    }
                }
                Ok(result)
            }
            Status::Done => bail!("missing job result"),
            Status::Queued => bail!("job is queued"),
            Status::Running => bail!("{} is still running", job.label()),
            Status::Waiting => bail!("{}", job.label()),
            Status::Handoff => bail!("handoff is still running"),
            Status::Merging => bail!("{} is waiting in the merge queue", job.label()),
            _ if report_failure => {
                let partial = self.path(id, "md")?;
                let log = self.path(id, "log")?;
                let mut result = json!({
                    "agent": job.agent,
                    "status": job.status,
                    "error": job.error.as_deref().unwrap_or("failed"),
                    "changes": job.changes,
                    "partial_reply": partial.is_file().then_some(partial),
                    "log": log.is_file().then_some(log),
                });
                if !job.warnings.is_empty() {
                    result["warnings"] = json!(job.warnings);
                }
                if let Some(fresh) = job.fresh_session {
                    result["fresh_session"] = json!(fresh);
                }
                if let Some(warning) = &job.workspace_warning {
                    result["workspace_warning"] = warning.clone().into();
                }
                if job.limit_hit {
                    result["limit_hit"] = true.into();
                }
                if job.partial_work {
                    result["partial_work"] = true.into();
                }
                if let Some(salvage) = self.salvage_offer(job) {
                    result["salvage"] = salvage;
                }
                add_stop_facts(&mut result, job);
                Ok(result)
            }
            Status::StoppedAtLimit if job.stop.is_some() => Err(anyhow::anyhow!(
                "{}",
                stopped_message(job).unwrap_or_default()
            )),
            _ => Err(anyhow::anyhow!(
                "{}: {}{}",
                job.label(),
                job.error.as_deref().unwrap_or("failed"),
                job.overrun
                    .as_ref()
                    .map_or_else(String::new, |overrun| format!(
                        "\n{}",
                        overrun_line(overrun)
                    ))
            )),
        };
        let mut dirty = false;
        let leader = std::env::var_os("ROOMIA_ROLE").is_none();
        if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty())
            && let Some(overrun) = job.overrun.as_mut()
        {
            overrun["reason"]["note"] = note.chars().take(500).collect::<String>().into();
            dirty = true;
        }
        if mark && leader && job.seen_at.is_none() {
            job.seen_at = Some(Utc::now());
            dirty = true;
        }
        // The cost log is optional, including for failures that never started an adapter.
        if !job.handoff
            && let Some(comparison) = self.comparison(job, |_| true)
        {
            let line = comparison.summary();
            match &mut result {
                Ok(result) => result["cost_summary"] = line.into(),
                Err(error) => *error = anyhow::anyhow!("{error}\n{line}"),
            }
        }
        if dirty {
            self.save(job)?;
        }
        if let Ok(result) = &mut result {
            if let Some(deviations) = &job.shell_deviations {
                result["shell_deviations"] = json!(deviations);
            }
            if let Some(overrun) = &job.overrun {
                result["overrun"] = overrun.clone();
                result["overrun_note"] = overrun_line(overrun).into();
            }
            result["id"] = job.id.clone().into();
            result["chair"] = job.chair.into();
            result["label"] = job.label().into();
            if let Some(access) = &job.access {
                result["access"] = json!(access);
            }
            if let Some(reason) = &job.outside_plan_reason {
                result["reason"] = reason.as_str().into();
            }
            if let Some(worker) = job.worker.as_ref().and_then(WorkerCall::record) {
                result["worker"] = worker;
            }
            if result["account"].is_null() && !job.handoff {
                result["account"] = job.account.as_deref().unwrap_or(&job.agent).into();
            }
        }
        result
    }

    pub fn cancel(&self, id: &str) -> Result<Value> {
        self.cancel_for(id, std::env::var_os("ROOMIA_ROLE").is_none())
    }

    fn cancel_for(&self, id: &str, leader: bool) -> Result<Value> {
        let lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        if job.merge_landed() {
            bail!("{} already merged", job.label());
        }
        ensure!(
            job.status.pending() || job.holds_conversation_chair(),
            "{} is no longer running",
            job.label()
        );
        ensure!(
            job.status != Status::Review,
            "use job_review_reject or roomia merge reject"
        );
        if job.status == Status::Merging {
            self.ensure_not_landing(&id, "cancelled")?;
        }
        if job.status.seated() {
            ensure!(job.plan.is_some(), "only background jobs can be cancelled");
            interrupt(&job)?;
            job.stopping = true;
        }
        job.end_conversation_because("cancelled");
        let was_running = job.status == Status::Running;
        let now = Utc::now();
        job.stop_queue_clock(now);
        job.status = Status::Failed;
        self.restore_chair(&mut job);
        job.error = Some(CANCELLED_ERROR.into());
        job.mark_finished(now);
        job.stages.record_ended(now);
        job.plan = None;
        // The reply to the cancel is the leader's confirmation: nothing is left to read.
        if leader {
            job.seen_at = Some(Utc::now());
        }
        if was_running {
            self.note_overrun(&mut job);
        }
        self.save(&job)?;
        if !job.stopping {
            self.note_vault_completion(&mut job);
        }
        drop(lock);
        crate::workspace::build_cache::release_at(self.0.parent().unwrap_or(&self.0), &job.id);
        Ok(json!({
            "id": job.id,
            "chair": job.chair,
            "label": job.label(),
            "status": job.status,
            "error": job.error,
        }))
    }

    /// Refuses to cancel, close or dismiss a job the merge queue is landing. The Git command that
    /// moves the branch goes on when its process is killed, which frees the jobs lock. Call it
    /// under that lock: the queue marks a landing under it.
    pub(super) fn ensure_not_landing(&self, id: &str, ended: &str) -> Result<()> {
        let room = Room::open(self.0.parent().context("missing room")?)?;
        ensure!(
            !merge_queue::is_landing(&room, id)?,
            "the merge queue is landing job {id}, or landed it and has not recorded that yet; \
             it cannot be {ended}. Check it again shortly, or run `roomia merge retry {id}`"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelling_a_job_confirms_itself() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("canc1".into(), "codex", &Config::default(), "t", u32::MAX);
        job.status = Status::Queued;
        job.background = Some(true);
        jobs.save(&job)?;
        // A live runner holds the job's lock, or the refresh would call the job stale.
        let runner = fs::File::create(jobs.0.join("canc1.run"))?;
        runner.lock_file()?;
        jobs.cancel_for("canc1", true)?;
        let cancelled = jobs.read("canc1")?;
        assert_eq!(cancelled.status, Status::Failed);
        assert!(cancelled.seen_at.is_some());
        assert!(jobs.overview_with_unread()?.1.is_empty());
        Ok(())
    }

    /// A job that keeps `chair` until the leader acts: in review, or blocked with a session.
    fn held_for_leader(
        jobs: &Jobs,
        id: &str,
        agent: &str,
        chair: usize,
        status: Status,
    ) -> Result<()> {
        let mut job = Job::running(id.into(), agent, &Config::default(), "", process::id());
        job.chair = Some(chair);
        job.status = status;
        job.phase = (status == Status::Review).then(|| REVIEW_PHASE.into());
        job.session = Some("session".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)
    }

    #[test]
    fn a_wait_ends_when_only_the_leader_who_waits_could_free_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        // No memory limit: the last call here must be seated on a busy machine too.
        fs::write(
            room.path().join("room.toml"),
            "[room]\nchairs = 2\nmin_free_mem = \"0\"\n",
        )?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        held_for_leader(&jobs, "review1", "codex", 1, Status::Review)?;
        held_for_leader(&jobs, "blocked1", "opencode", 2, Status::Blocked)?;

        // The leader's foreground call names both jobs and ends as failed.
        let error = jobs
            .run_sync_with(
                "claude",
                &Config::default(),
                "",
                |_| -> Result<()> { panic!("the call got a chair") },
                |()| Value::Null,
                Submission {
                    leader_waits: true,
                    ..Submission::default()
                },
            )
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(
                "review1 (codex, waiting for leader review), blocked1 (opencode, blocked)"
            ),
            "{error}"
        );
        let call = jobs
            .records()?
            .into_iter()
            .find(|job| job.agent == "claude")
            .context("missing call")?;
        assert_eq!(call.status, Status::Failed);

        // Nobody waits for a background call, and the process that waited for the other died: the
        // leader can act, so both keep waiting (#349).
        for (id, leader_call) in [
            ("detached", None),
            ("orphan", Some((u32::MAX - 1, Some(1)))),
        ] {
            queue(&jobs, id, "claude", &Config::default())?;
            let mut job = jobs.read(id)?;
            job.leader_call = leader_call;
            jobs.save(&job)?;
            let mut sleeps = 0;
            let error = jobs
                .await_chair_with(id, |_| {
                    sleeps += 1;
                    TEST_STOP.set(sleeps == 3);
                })
                .unwrap_err();
            TEST_STOP.set(false);
            assert_eq!((sleeps, error.to_string().as_str()), (3, "job cancelled"));
            fs::remove_file(jobs.path(id, "json")?)?;
        }

        // A running job frees its chair by itself, so the foreground call waits for it.
        fs::remove_file(jobs.path("blocked1", "json")?)?;
        seated(&jobs, "busy", 2)?;
        queue(&jobs, "waits", "claude", &Config::default())?;
        let mut job = jobs.read("waits")?;
        job.leader_call = Some(this_process());
        jobs.save(&job)?;
        let mut sleeps = 0;
        jobs.await_chair_with("waits", |_| {
            sleeps += 1;
            if sleeps == 2 {
                jobs.finish("busy", Ok(json!({"text": "done"}))).unwrap();
            }
        })?;
        assert_eq!(sleeps, 2);
        assert_eq!(jobs.read("waits")?.chair, Some(2));
        Ok(())
    }

    #[test]
    fn a_wait_ends_when_the_leader_holds_up_every_chair_of_the_agent() -> Result<()> {
        fn never_sleeps(_: Duration) {
            panic!("the wait went on");
        }
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        // Both defaults depend on the machine, and two chairs must stay free to take here.
        fs::write(
            room.path().join("room.toml"),
            "[room]\nchairs = 4\nmin_free_mem = \"0\"\n",
        )?;
        fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        held_for_leader(&jobs, "review1", "codex", 1, Status::Review)?;
        held_for_leader(&jobs, "blocked1", "opencode", 2, Status::Blocked)?;
        let foreground = |id: &str, agent: &str, continues: bool| -> Result<()> {
            queue(&jobs, id, agent, &Config::default())?;
            let mut job = jobs.read(id)?;
            job.continues = continues;
            job.leader_call = Some(this_process());
            jobs.save(&job)
        };

        // Two chairs are free, but not for codex or a call that continues an opencode session.
        for (id, agent, continues, holder, other) in [
            ("capped", "codex", false, "review1", "blocked1"),
            ("resumes", "opencode", true, "blocked1", "review1"),
        ] {
            foreground(id, agent, continues)?;
            let error = jobs
                .await_chair_with(id, never_sleeps)
                .unwrap_err()
                .to_string();
            assert!(error.contains(holder) && !error.contains(other), "{error}");
            fs::remove_file(jobs.path(id, "json")?)?;
        }
        foreground("free", "claude", false)?;
        jobs.await_chair_with("free", never_sleeps)?;

        // A call that falls back to the capped agent goes back to the queue and stops there.
        let error = jobs
            .attempt("free", "codex", &Config::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("review1"), "{error}");
        Ok(())
    }

    #[test]
    fn a_merge_or_send_back_the_leader_waits_for_ends_its_wait_for_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "merger", 1)?;
        jobs.enter_merge("merger")?;
        let mut merger = jobs.read("merger")?;
        merger.leader_call = Some(this_process());
        jobs.save(&merger)?;
        held_for_leader(&jobs, "holder", "opencode", 1, Status::Review)?;

        let error = jobs
            .begin_fix("merger", Rounds::default())
            .unwrap_err()
            .to_string();
        assert!(error.contains("holder (opencode"), "{error}");
        let merger = jobs.read("merger")?;
        assert_eq!((merger.status, merger.chair), (Status::Merging, None));
        assert!(merger.wants_chair_since.is_none());

        // `roomia merge send-back` waits in the foreground; the review stays open.
        held_for_leader(&jobs, "sent", "codex", 1, Status::Review)?;
        let mut sent = jobs.read("sent")?;
        sent.chair = None;
        jobs.save(&sent)?;
        let error = jobs
            .run_review_revision("id sent", "Again", |_| panic!("the revision got a chair"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("holder (opencode"), "{error}");
        assert_eq!(jobs.read("sent")?.status, Status::Review);
        Ok(())
    }

    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn cancel_and_retry_keep_working_after_the_room_moves() -> Result<()> {
        use crate::room::RoomMoved;

        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let old = temp.path().join("old");
        let moved = temp.path().join("moved");
        let (before_room, _) = enrolled_room(&old)?;
        let before = Jobs::new(&before_room);
        let mut queued = Job::running("canc2".into(), "codex", &Config::default(), "t", u32::MAX);
        queued.status = Status::Queued;
        queued.background = Some(true);
        before.save(&queued)?;
        // The runner's lock belongs to its open file description, so it moves with the room.
        let runner = fs::File::create(before.0.join("canc2.run"))?;
        runner.lock_file()?;
        let mut failed = Job::running("retr1".into(), "codex", &Config::default(), "t", u32::MAX);
        failed.status = Status::Failed;
        failed.finished = Some(Utc::now());
        failed.error = Some("timed out after 600 s".into());
        failed.session = Some("session-retr1".into());
        before.save(&failed)?;

        fs::rename(&old, &moved)?;
        let room = Room::open(&moved)?;
        let jobs = Jobs::new(&room);
        jobs.cancel_for("canc2", true)?;
        let cancelled = jobs.read("canc2")?;
        assert_eq!(cancelled.status, Status::Failed);
        assert_eq!(cancelled.error.as_deref(), Some(CANCELLED_ERROR));
        let (id, brief) = jobs.continuation("retr1")?;
        assert_eq!(id, "retr1");
        assert!(brief.contains("timed out after 600 s"), "{brief}");

        // The runner's handle from before the move neither finishes the job at the old path
        // nor recreates the old directory to write there.
        let error = before.finish("canc2", Ok(json!({}))).unwrap_err();
        assert!(error.is::<RoomMoved>(), "{error:#}");
        assert!(!old.exists());
        assert_eq!(jobs.read("canc2")?.error.as_deref(), Some(CANCELLED_ERROR));
        drop(runner);
        Ok(())
    }
}
