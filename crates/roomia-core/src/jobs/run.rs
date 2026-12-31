use super::*;

/// The limit errors: a refusal or stop for quota, a cap or the hard token cap. Without a `stop`
/// record (refused before any work) the job ends `limit_hit`.
pub(crate) fn is_limit(error: &anyhow::Error) -> bool {
    provider_refusal(error).is_some()
        || error.is::<crate::quota::LimitReached>()
        || error.is::<crate::share_watch::ShareReached>()
        || error.is::<crate::roles::HardCapReached>()
}

pub(super) fn stop_lesson(error: &anyhow::Error) -> Option<&'static str> {
    if error.is::<crate::adapter::CallTimeout>() {
        Some("Agent stopped at the timeout.")
    } else if error.is::<crate::quota::LimitReached>()
        || error.is::<crate::share_watch::ShareReached>()
        || provider_refusal(error).is_some()
    {
        Some("Agent stopped for quota.")
    } else {
        None
    }
}

/// Totals of the `cargo test` summary lines quoted in a reply
/// (`test result: ok. 5 passed; 0 failed; 2 ignored; ...`), so "tests pass" never hides tests
/// that failed or were ignored or skipped (for example inside a sandbox).
pub(crate) fn test_counts(text: &str) -> Option<String> {
    let CargoTestCounts {
        runs,
        passed,
        failed,
        ignored,
    } = cargo_test_counts(text);
    (runs > 0).then(|| {
        format!(
            "{passed} passed, {failed} failed, {ignored} ignored or skipped \
             (from {runs} cargo test summary lines in the reply)"
        )
    })
}

#[derive(Default)]
pub(super) struct CargoTestCounts {
    runs: usize,
    passed: u64,
    pub(super) failed: u64,
    ignored: u64,
}

pub(super) fn cargo_test_counts(text: &str) -> CargoTestCounts {
    let mut totals = CargoTestCounts::default();
    for line in text.lines() {
        let Some((_, summary)) = line.split_once("test result: ") else {
            continue;
        };
        let mut counts = BTreeMap::new();
        for part in summary.split(';') {
            let mut words = part.split_whitespace().rev();
            if let (Some(label), Some(Ok(count))) = (words.next(), words.next().map(str::parse)) {
                counts.insert(label, count);
            }
        }
        if let (Some(p), Some(f)) = (counts.get("passed"), counts.get("failed")) {
            totals.runs += 1;
            totals.passed = totals.passed.saturating_add(*p);
            totals.failed = totals.failed.saturating_add(*f);
            totals.ignored = totals
                .ignored
                .saturating_add(counts.get("ignored").copied().unwrap_or_default());
        }
    }
    totals
}

/// One line saying whether an overrun counted as an estimating mistake or as an error.
pub(super) fn overrun_line(overrun: &Value) -> String {
    let seconds = |key: &str| overrun[key].as_f64().unwrap_or_default();
    let ran = format!(
        "ran {:.0}s against a {:.0}s limit ({:.1}x)",
        seconds("actual_s"),
        seconds("limit_s"),
        seconds("ratio")
    );
    if overrun["kind"] == "estimate" {
        format!(
            "Overrun, counted as an estimating mistake: {ran}; the next margin for this agent and role grows."
        )
    } else {
        format!("Overrun, counted as an error and not learned from: {ran}.")
    }
}

impl Jobs {
    /// Reconcile saved threads after restart, including jobs whose runner exited
    /// after saving its result but before handing off to the next turn.
    pub fn recover_threads(&self) -> Result<()> {
        let room = self.0.parent().context("missing room")?;
        if !room.join("threads").try_exists()? {
            return Ok(());
        }
        let mut resume = Vec::new();
        let lock = self.lock()?;
        for entry in fs::read_dir(room.join("threads"))? {
            let entry = entry?;
            // One damaged job or thread must not keep the others from being recovered.
            match self.recover_thread(room, &entry) {
                Ok(id) => resume.extend(id),
                Err(error) => eprintln!(
                    "roomia: could not recover thread {}: {error:#}",
                    entry.file_name().to_string_lossy()
                ),
            }
        }
        // continue_conversation rechecks the queue under the jobs lock.
        drop(lock);
        for id in resume {
            self.continue_conversation(&id);
        }
        Ok(())
    }

    /// Settles one thread of [`Jobs::recover_threads`], which holds the jobs lock. Returns the
    /// job whose conversation has turns waiting and no runner.
    fn recover_thread(&self, room: &Path, entry: &fs::DirEntry) -> Result<Option<String>> {
        use crate::thread::{DeliveryState, Thread, ThreadId};

        let Ok(id) = ThreadId::new(entry.file_name().to_string_lossy()) else {
            return Ok(None);
        };
        if !entry.file_type()?.is_dir() || !self.path(id.as_str(), "json")?.try_exists()? {
            return Ok(None);
        }
        let mut job = self.read(id.as_str())?;
        self.refresh(&mut job)?;
        if job.status.pending() || job.stopping {
            return Ok(None);
        }
        let error = job.error.as_deref();
        let (state, reason) = match error {
            _ if job.status == Status::Done => (DeliveryState::Completed, None),
            Some(CANCELLED_ERROR) => (DeliveryState::Cancelled, error),
            Some(reason) if reason.starts_with("stale job:") => (DeliveryState::Ambiguous, error),
            _ => (DeliveryState::Failed, error),
        };
        let open = job.status == Status::Done && job.conversation.is_some();
        let waiting = Thread::recover(room, &id, state, reason, open)?
            // A finishing runner may still own the handoff. Drop the probe
            // before the next runner needs the same file.
            && self.hold_runner_lock(&job.id).is_ok();
        Ok(waiting.then_some(job.id))
    }

    pub fn run(&self, id: &str, execute: impl FnOnce(&str, Value) -> Result<Value>) -> Result<()> {
        install_cancel_handler()?;
        let runner = self.hold_runner_lock(id)?;
        // A new runner can also pick up work stranded by earlier runners.
        // An unrelated damaged thread must not prevent this job from running.
        if let Err(error) = self.recover_threads() {
            eprintln!("roomia: could not recover threads: {error:#}");
        }
        let (task, plan) = {
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            if !(job.status.seated() || job.status == Status::Queued) && !job.stopping {
                return Ok(());
            }
            ensure!(
                job.pid == process::id() && job.birth == process_birth(job.pid),
                "job belongs to another process"
            );
            if job.stopping {
                // Cancellation won the race before this runner could start an adapter.
                job.stopping = false;
                job.end_conversation();
                return self.save(&job);
            }
            (job.task, job.plan.context("missing job plan")?)
        };
        let log = roomia_platform::fs::open_private_append(&self.path(id, "log")?, false)?;
        let run = with_output(Some(self), id, log, true, || {
            self.await_chair(id)?;
            execute(&task, plan)
        });
        let finished = self.finish(id, run.as_ref().map(Value::clone));
        // The runner of the next turn takes the same lock.
        drop(runner);
        self.continue_conversation(id);
        finished
    }

    pub fn run_sync<T>(
        &self,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
    ) -> Result<T> {
        self.run_sync_with(
            agent,
            config,
            task,
            execute,
            job_result,
            Submission::default(),
        )
    }

    pub fn run_sync_with<T>(
        &self,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
        submission: Submission,
    ) -> Result<T> {
        self.run_sync_in(None, agent, config, task, execute, job_result, submission)
    }

    /// Runs a call in the chair `holder` keeps, such as the resolver of its merge conflict: a
    /// call that works for a job with a chair must not wait for another one. The chair is handed
    /// back before the call is settled. A holder without a chair makes this an ordinary
    /// [`Jobs::run_sync`].
    pub(crate) fn run_in_chair_of<T>(
        &self,
        holder: &str,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
    ) -> Result<T> {
        self.run_sync_in(
            Some(holder),
            agent,
            config,
            task,
            execute,
            job_result,
            Submission::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_sync_in<T>(
        &self,
        holder: Option<&str>,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
        submission: Submission,
    ) -> Result<T> {
        let room = self.0.parent().context("missing room")?;
        let capacity = RoomPolicy::load(room)?.chairs;
        let settings = Settings::load(room)?;
        #[cfg(target_os = "linux")]
        let runner;
        let isolated = submission.access.is_some()
            && Room::open(room).is_ok_and(|room| {
                starts_isolated(&room, agent, config, submission.access.as_ref())
            });
        let (id, log, lent) = {
            let _lock = self.lock()?;
            self.check_unread(submission.max_unread)?;
            let link = submission
                .plan_task
                .as_ref()
                .map(|link| self.plan_link(room, link))
                .transpose()?;
            let (id, log) = self.reserve_id(job_seed())?;
            #[cfg(target_os = "linux")]
            {
                runner = self
                    .create_runner_lock(&id)
                    .and_then(|()| self.hold_runner_lock(&id))
                    .map_err(|error| self.discard_start(&id, error))?;
            }
            let mut job = Job::queued(id.clone(), agent, config, task, process::id());
            Self::apply_submission(&mut job, submission, link.as_ref());
            job.isolated = isolated;
            // The merge queue waits for a resolver, so the jobs behind it could never make room.
            job.uncapped = holder.is_some();
            let lent = match holder {
                Some(holder) => self
                    .lend_chair(holder, &mut job)
                    .map_err(|error| self.discard_start(&id, error))?,
                None => false,
            };
            if !lent {
                self.seat_submission(room, &job, capacity, &settings, link)
                    .map_err(|error| self.discard_start(&id, error))?;
            }
            (id, log, lent)
        };
        let run = with_output(Some(self), &id, log, false, || {
            self.await_chair(&id)?;
            execute(&id)
        });
        // A failed hand-back must not skip `finish`, or the job stays running with a live pid.
        let returned = holder.map(|holder| self.return_lent_chair(holder, &id, lent));
        let finish = self.finish(&id, run.as_ref().map(job_result));
        #[cfg(target_os = "linux")]
        drop(runner);
        self.continue_conversation(&id);
        let result = run?;
        finish?;
        returned.transpose()?;
        Ok(result)
    }

    /// Moves the chair of `holder` to `borrower` and saves both. Returns false, saving nothing,
    /// when `holder` has no chair. The caller holds the jobs lock.
    fn lend_chair(&self, holder: &str, borrower: &mut Job) -> Result<bool> {
        let mut lender = self.read(holder)?;
        // Who waits for the holder waits for this call too.
        borrower.leader_call = lender.leader_call;
        if !lender.has_seat() {
            return Ok(false);
        }
        borrower.chair = lender.chair.take();
        borrower.status = Status::Running;
        borrower.started = Utc::now();
        self.save(&lender)?;
        if let Err(error) = self.save(borrower) {
            // The borrower's record could not be saved after the chair left the lender: put the
            // chair back so it is not lost between the two records, then return the borrower's
            // error. A failed restore is attached to that error.
            lender.chair = borrower.chair.take();
            if let Err(restore) = self.save(&lender) {
                return Err(error.context(format!(
                    "could not return the chair to {holder}: {restore:#}"
                )));
            }
            return Err(error);
        }
        Ok(true)
    }

    /// Gives the chair `borrower` still has back to `holder`, in one step under the jobs lock so
    /// no queued job takes it in between.
    fn return_lent_chair(&self, holder: &str, borrower: &str, lent: bool) -> Result<()> {
        let _lock = self.lock()?;
        let mut borrower = self.read(borrower)?;
        let mut lender = self.read(holder)?;
        // A job in review gets back only the chair it lent, to a review the user asked for.
        let lender_keeps_seat = lender.status.seated()
            || lender.status == Status::Merging
            || (lent && lender.status == Status::Review)
            || (lender.conversation.is_some()
                && lender.dismissed.is_none()
                && lender.chair_freed.is_none()
                && !lender.stopping);
        if lender.chair.is_some() || !lender_keeps_seat {
            return Ok(());
        }
        borrower.end_conversation();
        lender.chair = borrower.chair.take();
        self.save(&borrower)?;
        self.save(&lender)
    }

    pub(super) fn finish(&self, id: &str, run: Result<Value, &anyhow::Error>) -> Result<()> {
        self.finish_run(id, run, false)
    }

    pub(super) fn finish_run(
        &self,
        id: &str,
        run: Result<Value, &anyhow::Error>,
        revision: bool,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        // A retry can start while the original runner is saving its final result.
        if !revision && (job.merge_retried || !job.reviews.is_empty()) {
            return Ok(());
        }
        // The leader can decide on the new review before the revision's process ends. The job
        // then belongs to the process of that decision.
        if revision && job.pid != process::id() {
            return Ok(());
        }
        if job.stopping {
            job.stopping = false;
            job.repair = None;
            job.end_conversation();
            self.save(&job)?;
            self.note_vault_completion(&mut job);
            return Ok(());
        }
        let was_merging = job.status == Status::Merging;
        if !(job.status.seated() || job.status == Status::Queued || was_merging) {
            // The adapter finishes the merge with the agent's reply already saved. Keep
            // the final call metadata supplied by the outer runner, including its job ID.
            if job.merge.is_some()
                && matches!(job.status, Status::Done | Status::Blocked)
                && let Ok(result) = run
            {
                let status = job.status;
                self.complete(&mut job, result)?;
                job.status = status;
                self.save(&job)?;
            }
            return Ok(());
        }
        let now = Utc::now();
        job.repair = None;
        if was_merging {
            finish_merge_timing_at(&mut job, now);
            self.restore_chair(&mut job);
        } else {
            job.stop_queue_clock(now);
            job.mark_finished(now);
        }
        let turn = running_turn(&job);
        job.plan = None;
        let stop = run.as_ref().err().and_then(|error| stop_lesson(error));
        let late_output = run
            .as_ref()
            .err()
            .filter(|_| job.violation.is_none() && job.stop.is_none())
            .filter(|error| {
                !error.is::<crate::adapter::CallTimeout>()
                    && !error.is::<crate::adapter::WorktreeSealFailed>()
                    // Nothing was sent, so a file the task names is from an earlier turn.
                    && !error.is::<crate::adapter::TurnRefused>()
                    && provider_refusal(error).is_none()
                    && !error.is::<crate::quota::LimitReached>()
            })
            .and_then(|error| Some((self.late_output(&job)?, *error)));
        let recorded = match (run, late_output) {
            (Ok(result), _) => self.complete(&mut job, result),
            // The agent wrote the file the brief asked for and then failed (an HTTP error after
            // the last write, say): the work is there, so report it done with the error noted.
            (Err(_), Some((file, error))) => {
                let note = format!(
                    "The agent wrote {} and then reported an error: {error:#}\nCheck the file before relying on it.",
                    file.display()
                );
                let text = match fs::read_to_string(self.path(id, "md")?) {
                    Ok(partial) if !partial.trim().is_empty() => format!("{note}\n\n{partial}"),
                    _ => note,
                };
                let result = json!({
                    "text": text, "agent": job.agent, "model": job.model, "effort": job.effort,
                    "late_error": format!("{error:#}"), "output_file": file,
                });
                self.complete(&mut job, result)
            }
            (Err(error), None) => {
                job.status = match error {
                    _ if job.violation.is_some() => Status::Failed,
                    // C13: roomia stopped the running job at a limit and saved its work.
                    _ if job.stop.is_some() => Status::StoppedAtLimit,
                    error if error.is::<crate::adapter::CallTimeout>() => Status::Timeout,
                    error if is_limit(error) => Status::LimitHit,
                    _ => Status::Failed,
                };
                job.limit_hit |= job.status == Status::LimitHit;
                job.partial_work = job.violation.is_none()
                    && (job.changes.is_some()
                        || has_retained_worktree(&job)
                        || job
                            .stop
                            .as_ref()
                            .is_some_and(|stop| stop.kept_deliverables.is_some()));
                if job.status == Status::StoppedAtLimit {
                    // The recovery steps stay with `roomia job ID --recover`, out of job text.
                    job.workspace_warning
                        .take_if(|warning| warning.starts_with(RETAINED_PREFIX));
                }
                job.error = Some(format!("{error:#}"));
                Ok(())
            }
        };
        if let Err(error) = &recorded {
            job.status = Status::Failed;
            job.error = Some(format!("could not save job result: {error:#}"));
        } else if was_merging {
            let merge_blocked = job
                .merge
                .as_ref()
                .is_some_and(|merge| merge["state"] == "blocked");
            if merge_blocked || (job.status == Status::Failed && job.violation.is_none()) {
                job.status = Status::Blocked;
                if job.error.is_none() {
                    job.error = Some(
                        job.merge
                            .as_ref()
                            .and_then(|merge| merge["reason"].as_str())
                            .unwrap_or("merge blocked")
                            .to_owned(),
                    );
                }
            }
        }
        // Only a turn that finishes `done` keeps its conversation chair (#249); any other
        // outcome ends the conversation and frees the chair.
        if job.status != Status::Done {
            job.end_conversation();
        }
        if !was_merging && job.stages.agent_started.is_some() && job.status != Status::LimitHit {
            job.stages.record_agent_finished(now);
        }
        job.stages.record_ended(now);
        self.note_overrun(&mut job);
        self.save(&job)?;
        self.settle_turns(&job, turn);
        self.note_completion_facts(&job, stop);
        self.note_vault_completion(&mut job);
        recorded
    }

    /// Records an `overrun` when the job ran past its limit (the margin that turned it orange) and
    /// learns from it. Only a finished (`done`) job feeds the factor: failures, timeouts and
    /// cancellations are errors, not estimating mistakes. Best effort and free of tokens.
    pub(super) fn note_overrun(&self, job: &mut Job) {
        let (Some(finished), Some(room)) = (job.finished, self.0.parent()) else {
            return;
        };
        let actual = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
        let history = History::new(&statusline_jobs(room), finished);
        let mut table = Estimates::load(room);
        let found = history.limit(
            &job.agent,
            job.role.as_deref(),
            job.model.as_deref(),
            job.effort.map(Effort::name),
            job.estimate,
            table.series(&job.agent, job.role.as_deref()),
        );
        // Without an estimate or history the status line falls back to 80% of the timeout.
        let (base, margin, factor) = match found {
            Some(found) => (found.base_s, found.margin_s, found.factor),
            None => {
                let margin = 0.8 * job.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT.as_secs_f64());
                (margin, margin, 1.0)
            }
        };
        let done = job.status == Status::Done;
        let overdue = actual > margin;
        if overdue {
            let events = progress(&self.path(&job.id, "log").unwrap_or_default(), None, 0)
                .ok()
                .and_then(|progress| progress["events"].as_u64());
            job.overrun = Some(json!({
                "limit_s": base, "margin_s": margin, "factor": factor, "actual_s": actual,
                "ratio": actual / base,
                "kind": if done { "estimate" } else { "error" },
                "reason": {
                    "role": job.role, "agent": job.agent, "model": job.model,
                    "prompt_chars": job.task.chars().count(),
                    "files_changed": job.changes.as_deref().is_some_and(|changes| !changes.trim().is_empty()),
                    "events": events,
                    "leader_estimate": job.estimate,
                },
            }));
        }
        // Only a clean finish teaches: a gate SIGKILL or a cancelled merge is not an estimate.
        let merge_state = job
            .merge
            .as_ref()
            .and_then(|merge| merge["state"].as_str())
            .unwrap_or("");
        let clean = done && dirty_done(job.error.as_deref().unwrap_or(""), merge_state).is_none();
        if let Some(found) = found.filter(|_| clean && base > 0.0) {
            let ratio = actual / base;
            table.record_for(
                &job.agent,
                job.role.as_deref(),
                &found,
                if overdue { ratio } else { ratio.min(1.0) },
            );
            let _ = table.save(room);
        }
    }

    pub(super) fn limit_info(&self, job: &Job) -> Option<Value> {
        let room = self.0.parent()?;
        let history = History::new(&statusline_jobs(room), Utc::now());
        let table = Estimates::load(room);
        let found = history.limit(
            &job.agent,
            job.role.as_deref(),
            job.model.as_deref(),
            job.effort.map(Effort::name),
            job.estimate,
            table.series(&job.agent, job.role.as_deref()),
        )?;
        Some(json!({
            "estimate_s": found.base_s, "margin_s": found.margin_s, "factor": found.factor,
            "basis": match (found.explicit, found.scale) {
                (true, Some(_)) => "leader estimate x agent factor",
                (true, None) => "leader estimate",
                (false, _) => "history",
            },
            "agent_factor": found.scale,
        }))
    }

    /// The output file the brief named, if the job left it non-empty and written since it
    /// started. A relative path is looked up in the workspace and then in the room folder.
    fn late_output(&self, job: &Job) -> Option<PathBuf> {
        let path = Path::new(brief_output_path(&job.task)?);
        let room = Room::open(self.0.parent()?).ok()?;
        [room.workspace(), room.path().to_path_buf()]
            .into_iter()
            .map(|base| base.join(path))
            .find(|file| {
                fs::metadata(file).is_ok_and(|meta| {
                    meta.is_file()
                        && meta.len() > 0
                        && meta
                            .modified()
                            .is_ok_and(|time| DateTime::<Utc>::from(time) >= job.started)
                })
            })
    }

    fn complete(&self, job: &mut Job, mut result: Value) -> Result<()> {
        if !job.warnings.is_empty() {
            result["warnings"] = json!(job.warnings);
        }
        if let Some(fresh) = job.fresh_session {
            result["fresh_session"] = json!(fresh);
        }
        let reply = result
            .as_object_mut()
            .and_then(|value| value.remove("text"));
        let reply = reply
            .as_ref()
            .and_then(Value::as_str)
            .context("missing job reply")?;
        atomic_write_private(&self.path(&job.id, "md")?, reply.as_bytes())?;
        if let Some(session) = result["session_id"].as_str() {
            job.session = Some(session.into());
        }
        if let Some(agent) = result["agent"].as_str() {
            job.agent = agent.into();
        }
        job.model = result["model"].as_str().map(str::to_owned);
        job.effort = serde_json::from_value(result["effort"].clone())?;
        job.result = Some(result);
        job.status = Status::Done;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finished_job(
        jobs: &Jobs,
        id: &str,
        role: Option<&str>,
        estimate: Option<f64>,
        seconds: i64,
        ok: bool,
    ) -> Result<Job> {
        let config = Config {
            role: role.map(str::to_owned),
            estimate,
            ..Config::default()
        };
        let mut job = Job::running(id.into(), "codex", &config, "do the thing", process::id());
        job.started = Utc::now() - chrono::TimeDelta::seconds(seconds);
        fs::create_dir_all(&jobs.0)?;
        jobs.save(&job)?;
        let run = if ok {
            Ok(json!({"text": "done"}))
        } else {
            Err(anyhow::anyhow!("boom"))
        };
        jobs.finish(id, run.as_ref().map(Value::clone))?;
        jobs.read(id)
    }

    #[test]
    fn recovery_settles_a_saved_result_once_and_never_replays_an_interrupted_send() -> Result<()> {
        use crate::thread::{
            Appended, Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId,
        };

        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let jobs = Jobs::at(room.join("jobs"));
        for (name, expected) in [
            ("done", DeliveryState::Completed),
            ("lost", DeliveryState::Ambiguous),
        ] {
            let id = ThreadId::new(name)?;
            let mut job = finished_job(&jobs, name, None, None, 1, true)?;
            if name == "lost" {
                job.status = Status::Failed;
                job.error = Some("stale job: runner exited without recording a result".into());
                jobs.save(&job)?;
            }
            let send = NewTurn {
                operation: OperationId::new("send")?,
                author: Author::Person,
                text: "question".into(),
                state: DeliveryState::Queued,
                strict: false,
                job: Some(name.into()),
            };
            let turn = Thread::append(room, &id, send.clone(), Utc::now())?;
            Thread::begin(room, &id, turn.turn().id)?;
            jobs.recover_threads()?;
            jobs.recover_threads()?;
            let retry = Thread::append(room, &id, send, Utc::now())?;
            assert!(matches!(retry, Appended::Duplicate(_)));
            assert_eq!(retry.turn().state, expected);
            assert_eq!(retry.turn().id, turn.turn().id);
        }
        Ok(())
    }

    #[test]
    fn recovery_skips_damaged_entries_and_settles_the_healthy_threads() -> Result<()> {
        use crate::thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId};

        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let jobs = Jobs::at(room.join("jobs"));
        let id = ThreadId::new("good")?;
        finished_job(&jobs, "good", None, None, 1, true)?;
        let turn = Thread::append(
            room,
            &id,
            NewTurn {
                operation: OperationId::new("send")?,
                author: Author::Person,
                text: "question".into(),
                state: DeliveryState::Queued,
                strict: false,
                job: Some("good".into()),
            },
            Utc::now(),
        )?;
        Thread::begin(room, &id, turn.turn().id)?;
        // A truncated job record, and a truncated thread of a sound job.
        finished_job(&jobs, "badthread", None, None, 1, true)?;
        fs::create_dir_all(room.join("threads/badthread"))?;
        fs::write(room.join("threads/badthread/thread.json"), "{")?;
        fs::create_dir_all(room.join("threads/badjob"))?;
        fs::write(room.join("jobs/badjob.json"), "{")?;

        jobs.recover_threads()?;

        let thread = Thread::load(room, &id)?.context("missing thread")?;
        assert_eq!(thread.turns[0].state, DeliveryState::Completed);
        Ok(())
    }

    #[test]
    fn done_after_orange_is_an_estimating_mistake_and_estimates_raise_the_next_margin() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let job = finished_job(&jobs, "slow1", None, Some(1.0), 120, true)?;
        let overrun = job.overrun.context("overrun")?;
        assert_eq!(overrun["kind"], "estimate");
        assert_eq!(overrun["limit_s"], 60.0);
        assert!((overrun["ratio"].as_f64().unwrap() - 2.0).abs() < 0.1);
        assert_eq!(overrun["reason"]["leader_estimate"], 1.0);
        assert_eq!(overrun["reason"]["prompt_chars"], 12);
        assert_eq!(overrun["reason"]["files_changed"], false);
        assert!(overrun_line(&overrun).contains("estimating mistake"));
        for n in 0..4 {
            // The learned factor already raised the margin to ~120s, so run past that.
            finished_job(&jobs, &format!("slow{n}x"), None, Some(1.0), 130, true)?;
        }
        let table = Estimates::load(room.path());
        let series = table.series("codex", None).context("series")?;
        // From the fourth job on, three clean jobs give codex a leader factor (~2.2): its
        // overruns are kept apart, against the scaled estimate.
        assert_eq!((series.explicit.len(), series.scaled.len()), (3, 2));
        assert!(series.median.is_empty());
        let next = crate::estimates::limit(Some(1.0), None, Some(series)).unwrap();
        assert!(next.factor > 1.9 && next.margin_s >= 120.0);
        let history = History::new(&statusline_jobs(room.path()), Utc::now());
        let scaled = history
            .limit("codex", None, None, None, Some(1.0), Some(series))
            .unwrap();
        let scale = scaled.scale.context("agent factor")?;
        assert!((2.0..2.3).contains(&scale), "{scale}");
        assert!((scaled.base_s - 60.0 * scale).abs() < 1e-9);
        let table = crate::estimates::table(room.path());
        assert!(table.contains("codex/-") && table.contains("leader estimate"));
        Ok(())
    }

    #[test]
    fn failed_after_orange_is_an_error_and_leaves_the_factor_alone() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let job = finished_job(&jobs, "dead1", None, Some(1.0), 300, false)?;
        assert_eq!(job.status, Status::Failed);
        let overrun = job.overrun.context("overrun")?;
        assert_eq!(overrun["kind"], "error");
        assert!(overrun_line(&overrun).contains("not learned from"));
        assert!(!room.path().join("estimates.json").exists());
        // A job inside its limit records no overrun.
        assert!(
            finished_job(&jobs, "fine1", None, Some(1.0), 10, true)?
                .overrun
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn failed_jobs_keep_warnings_separate_from_the_error() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let mut job = Job::running("warn1".into(), "codex", &Config::default(), "Task", 1);
        job.chair = Some(1);
        jobs.save(&job)?;
        let warning = "no model list available to verify \"model-x\"";
        jobs.append_warning("warn1", warning.to_owned())?;

        let error = anyhow::anyhow!("provider request failed");
        jobs.finish("warn1", Err(&error))?;

        let job = jobs.read("warn1")?;
        assert_eq!(job.error.as_deref(), Some("provider request failed"));
        assert_eq!(job.warnings, vec![warning.to_owned()]);
        let status = jobs.status(Some("warn1"))?;
        assert_eq!(status["error"], "provider request failed");
        assert_eq!(status["warnings"], json!([warning]));
        let result = jobs.result_with_note("warn1", None)?;
        assert_eq!(result["error"], "provider request failed");
        assert_eq!(result["warnings"], json!([warning]));
        Ok(())
    }

    #[test]
    fn a_late_error_after_the_output_file_was_written_is_done_with_a_note() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let task = "Review it and write to `docs/review.md`.";
        let output = room.workspace().join("docs/review.md");
        fs::create_dir_all(output.parent().context("parent")?)?;
        let start = |id: &str| -> Result<()> {
            let mut job = Job::running(id.into(), "copilot", &Config::default(), task, 1);
            job.started = Utc::now() - chrono::TimeDelta::seconds(5);
            jobs.save(&job)
        };
        let error = anyhow::anyhow!("Copilot reported an error: http_400");

        // Written before the job started: a leftover, so the job still failed.
        fs::write(&output, "old review")?;
        File::options()
            .write(true)
            .open(&output)?
            .set_modified(SystemTime::now() - Duration::from_secs(60))?;
        start("stale")?;
        jobs.finish("stale", Err(&error))?;
        assert_eq!(jobs.read("stale")?.status, Status::Failed);

        // Empty: still failed.
        fs::write(&output, "")?;
        start("empty")?;
        jobs.finish("empty", Err(&error))?;
        assert_eq!(jobs.read("empty")?.status, Status::Failed);

        fs::write(&output, "the review")?;
        start("late")?;
        jobs.save_reply("late", "Wrote the review.")?;
        jobs.finish("late", Err(&error))?;
        let job = jobs.read("late")?;
        assert_eq!(job.status, Status::Done);
        assert_eq!(job.error, None);
        let result = jobs.result("late")?;
        assert_eq!(result["late_error"], "Copilot reported an error: http_400");
        let text = result["text"].as_str().context("text")?;
        assert!(text.contains("docs/review.md and then reported an error: Copilot"));
        assert!(text.ends_with("Wrote the review."));

        // A timeout is not rescued, even with the file in place.
        start("slow")?;
        let timeout = anyhow::Error::new(crate::adapter::CallTimeout::Hard(Duration::from_secs(1)));
        jobs.finish("slow", Err(&timeout))?;
        assert_eq!(jobs.read("slow")?.status, Status::Timeout);
        Ok(())
    }

    #[test]
    fn learned_ratios_are_capped_and_estimates_blend_across_roles() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        finished_job(&jobs, "huge1", None, Some(1.0), 3000, true)?;
        let table = Estimates::load(room.path());
        assert_eq!(
            table.series("codex", None).unwrap().explicit,
            [crate::estimates::MAX_FACTOR]
        );
        for n in 0..3 {
            finished_job(&jobs, &format!("fast{n}"), Some("intern"), None, 10, true)?;
        }
        let late = finished_job(&jobs, "late1", Some("intern"), None, 30, true)?;
        assert_eq!(late.overrun.context("overrun")?["kind"], "estimate");
        // Without an estimate the base is the agent+model+effort blend, whatever the role: the
        // intern jobs set the senior's limit too, but its overruns stay in its own series.
        let senior = finished_job(&jobs, "operator1", Some("senior"), None, 30, true)?;
        assert_eq!(senior.overrun.context("overrun")?["kind"], "estimate");
        let table = Estimates::load(room.path());
        // fast0 had no history; fast1 (role median) and fast2 (blend) are ordinary finishes
        // (ratio 1) and the late one is ~3.
        let ratios = &table.series("codex", Some("intern")).unwrap().median;
        assert_eq!(ratios.len(), 3);
        assert!((ratios[2] - 3.0).abs() < 0.2);
        let senior = &table.series("codex", Some("senior")).unwrap().median;
        assert_eq!(senior.len(), 1);
        Ok(())
    }

    #[test]
    fn a_corrupt_estimates_file_is_ignored_and_replaced() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("estimates.json"), "{not json")?;
        assert!(Estimates::load(room.path()).series("codex", None).is_none());
        let jobs = Jobs::new(&room);
        finished_job(&jobs, "slow1", None, Some(1.0), 120, true)?;
        assert_eq!(
            Estimates::load(room.path())
                .series("codex", None)
                .unwrap()
                .explicit
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn merge_wait_is_not_runtime_overrun_or_estimate() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config {
            estimate: Some(1.0),
            ..Config::default()
        };
        let mut job = Job::running("slow".into(), "codex", &config, "", process::id());
        job.chair = Some(1);
        job.started = Utc::now() - chrono::TimeDelta::seconds(1000);
        jobs.save(&job)?;
        // The agent ran for 10 s, then the job sat in the merge queue for 990 s.
        job.status = Status::Merging;
        job.chair = None;
        job.merge_started = Some(job.started + chrono::TimeDelta::seconds(10));
        jobs.save(&job)?;
        let summary = statusline_jobs(room.path());
        assert_eq!(summary[0].elapsed(Utc::now()), 10);
        assert!(!crate::statusline::overdue(&summary[0], None, Utc::now()));
        jobs.finish("slow", Ok(json!({"text": "done"})))?;
        let done = jobs.read("slow")?;
        assert_eq!(done.status, Status::Done);
        assert!(done.overrun.is_none(), "{:?}", done.overrun);
        let runtime = (done.finished.unwrap() - done.started).num_seconds();
        assert_eq!(runtime, 10);
        assert!((done.merge_seconds.unwrap() - 990.0).abs() < 2.0);
        // The estimate sample is 10 s against a 1 s estimate, not 1000 s.
        let table = Estimates::load(room.path());
        let ratio = table.series("codex", None).unwrap().explicit[0];
        assert!(ratio < 20.0, "ratio {ratio}");
        Ok(())
    }

    #[test]
    fn a_result_states_passed_failed_and_ignored_tests_quoted_in_the_reply() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        for (id, reply) in [
            (
                "ran",
                "All tests pass.\n```\ntest result: ok. 197 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out; finished in 3.02s\n\
                 test result: FAILED. 48 passed; 8 failed; 3 ignored; 0 measured; 0 filtered out\n```\n",
            ),
            ("claimed", "All tests pass."),
        ] {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.status = Status::Done;
            job.finished = Some(Utc::now());
            job.result = Some(json!({"agent": "codex"}));
            jobs.save(&job)?;
            jobs.save_reply(id, reply)?;
        }
        assert_eq!(
            jobs.result("id ran")?["tests"],
            "245 passed, 8 failed, 4 ignored or skipped (from 2 cargo test summary lines in the reply)"
        );
        assert!(jobs.result("id claimed")?.get("tests").is_none());
        Ok(())
    }

    #[test]
    fn a_reported_session_is_saved_while_the_call_is_still_running() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        jobs.save(&Job::running(
            "abcde".into(),
            "codex",
            &config,
            "fixture",
            process::id(),
        ))?;
        let mut run = crate::adapter::SessionRun {
            save_to: Some((Jobs::new(&room), "abcde".into())),
            ..Default::default()
        };
        run.observe(
            &json!({"type":"thread.started","thread_id":""}),
            "thread_id",
        );
        assert_eq!(jobs.read("abcde")?.session, None);
        run.observe(
            &json!({"type":"thread.started","thread_id":"t-1"}),
            "thread_id",
        );
        let job = jobs.read("abcde")?;
        assert_eq!(job.status, Status::Running);
        assert_eq!(job.session.as_deref(), Some("t-1"));
        // Even when the call then times out, the job can be continued from that session.
        let timeout = anyhow::Error::from(crate::adapter::CallTimeout::Hard(
            std::time::Duration::from_secs(1),
        ));
        jobs.finish("abcde", Err(&timeout))?;
        let job = jobs.read("abcde")?;
        assert_eq!(job.status, Status::Timeout);
        assert_eq!(job.session.as_deref(), Some("t-1"));
        assert_eq!(
            jobs.session_job_with_costs("abcde", None, &[])?.session,
            "t-1"
        );
        Ok(())
    }

    #[test]
    fn lend_chair_returns_the_chair_when_the_borrower_cannot_be_saved() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        seated(&jobs, "holder", 2)?;
        // `save` rejects this id, so the lender is written but the borrower's write fails and
        // the chair has to go back to the lender.
        let mut borrower = Job::queued(
            "bad id".into(),
            "codex",
            &Config::default(),
            "",
            process::id(),
        );
        let error = jobs.lend_chair("holder", &mut borrower).unwrap_err();
        assert!(error.to_string().contains("invalid job id"), "{error:#}");
        assert!(borrower.chair.is_none());
        let lender = jobs.read("holder")?;
        assert_eq!(lender.chair, Some(2));
        assert_eq!(lender.status, Status::Running);
        Ok(())
    }
}
