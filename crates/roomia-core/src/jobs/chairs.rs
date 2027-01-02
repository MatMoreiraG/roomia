use super::*;

impl Jobs {
    pub(super) fn assignments(jobs: &[Job]) -> ChairAssignments<'_> {
        let mut assignments = ChairAssignments::default();
        for job in jobs {
            assignments.record(
                &job.id,
                job.chair,
                job.holds_conversation_chair(),
                job.started,
                &job.vacated_chairs,
            );
        }
        assignments
    }

    /// The jobs whose runner waits for a chair to run an agent again, longest wait first.
    pub(super) fn chair_waiters(jobs: &[Job]) -> Vec<&Job> {
        let mut waiting: Vec<_> = jobs.iter().filter(|job| job.awaits_chair()).collect();
        waiting.sort_unstable_by(|left, right| {
            (left.wants_chair_since, &left.id).cmp(&(right.wants_chair_since, &right.id))
        });
        waiting
    }

    /// The jobs of `waiting`, in order, that only lack a chair, each added to `active` (the jobs
    /// per agent). One held back by its agent or by the files of a running job is left out, so it
    /// keeps no chair from the others. Sealed work of a merging job holds nobody back here: two
    /// merging jobs would wait for each other.
    pub(super) fn ready_waiters<'a>(
        &self,
        jobs: &'a [Job],
        waiting: Vec<&'a Job>,
        active: &mut HashMap<String, usize>,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
    ) -> Result<Vec<&'a Job>> {
        let mut working: Vec<(&JobAccess, bool)> = jobs
            .iter()
            .filter(|job| job.status == Status::Running || job.stopping)
            .filter_map(|job| Some((job.access.as_ref()?, job.isolated)))
            .collect();
        let mut ready = Vec::new();
        for job in waiting {
            let held = job.access.as_ref().is_some_and(|access| {
                working.iter().any(|(other, isolated)| {
                    !(job.isolated && *isolated) && access.conflicts(other).is_some()
                })
            });
            let active = active.entry(job.agent.clone()).or_default();
            if held || !self.agent_available_with(&job.agent, *active, false, settings, caps)? {
                continue;
            }
            *active += 1;
            if let Some(access) = &job.access {
                working.push((access, job.isolated));
            }
            ready.push(job);
        }
        Ok(ready)
    }

    /// Ends a wait for a chair that would never end (#359): the leader waits for `job` in the
    /// foreground, and every chair it could take is held by a job that waits for the leader. Any
    /// other wait goes on (#349): a job that runs frees its chair by itself, and a leader who does
    /// not wait can act. The caller holds the jobs lock.
    fn ensure_chair_can_free(&self, job: &Job) -> Result<()> {
        // Only the foreground send-back waits in review. A handed-off one is queued.
        if job.status != Status::Review && !job.blocks_leader() {
            return Ok(());
        }
        let room = self.0.parent().context("missing room")?;
        let mut held = self.records_cached()?;
        held.retain(|other| other.id != job.id);
        for other in &mut held {
            self.refresh(other)?;
        }
        held.retain(Job::holds_chair_for_leader);
        if held.len() < RoomPolicy::load(room)?.chairs {
            // The room has a chair, but the agent may not: its own cap, or a call that continues
            // a session and waits for every other job of the agent (`agent_available_with`).
            held.retain(|other| other.agent == job.agent);
            let capped = Settings::load(room)?
                .chairs(&job.agent)
                .is_some_and(|cap| held.len() >= cap);
            let continues = job.status == Status::Queued && job.continues && !held.is_empty();
            if !capped && !continues {
                return Ok(());
            }
        }
        held.sort_unstable_by(|left, right| (left.chair, &left.id).cmp(&(right.chair, &right.id)));
        let holders = held
            .iter()
            .map(|other| {
                let why = match other.status {
                    Status::Review => REVIEW_PHASE,
                    Status::Blocked => "blocked",
                    _ => "open conversation",
                };
                format!("{} ({}, {why})", other.id, other.agent)
            })
            .collect::<Vec<_>>()
            .join(", ");
        bail!(
            "no chair can come free for job {} while the leader waits for it: every chair it could \
             take is held by a job that waits for the leader: {holders}. Decide on one of them \
             first (approve, send back or reject a review, retry or dismiss a blocked job, end a \
             conversation), then try again",
            job.id
        )
    }

    /// Waits until the job holds a chair, however long that takes: queued time never counts
    /// against a job (#349). Stops with an error when the job was cancelled, the room closed or
    /// only the leader, who waits for this job, could free a chair (#359).
    pub(super) fn await_chair(&self, id: &str) -> Result<()> {
        self.await_chair_with(id, thread::sleep)
    }

    pub(super) fn await_chair_with(&self, id: &str, mut sleep: impl FnMut(Duration)) -> Result<()> {
        let mut interval = QUEUE_INTERVAL;
        loop {
            check_cancelled()?;
            {
                let room = self.0.parent().context("missing room")?;
                ensure!(
                    room.try_exists()? && self.0.try_exists()?,
                    "room closed while job {id} waited for a chair"
                );
                let _lock = self.lock()?;
                let mut job = self.read(id)?;
                if job.status == Status::Queued {
                    self.schedule(RoomPolicy::load(room)?.chairs, &Settings::load(room)?)?;
                    job = self.read(id)?;
                }
                match job.status {
                    Status::Running => return Ok(()),
                    Status::Queued => self.ensure_chair_can_free(&job)?,
                    _ => bail!("queued job cancelled"),
                }
            }
            sleep(interval);
            interval = (interval * 2).min(MAX_QUEUE_INTERVAL);
        }
    }

    /// Waits for a chair for a job that gave its own up and is about to run an agent again,
    /// then saves it with the changes `seated` makes. The job stays in `status` meanwhile, so a
    /// wait that fails loses nothing. The wait has no time limit (#349): it ends when the job
    /// leaves `status` (cancelled, dismissed), this process is told to stop or only the leader,
    /// who waits for this job, could free a chair (#359). The `wants_chair_since` of a waiter
    /// that died holds no chair back. With a chair free it also waits until its memory fits
    /// (#431), which running jobs give back by themselves.
    pub(super) fn take_chair<T>(
        &self,
        id: &str,
        status: Status,
        seated: impl FnOnce(&mut Job) -> Result<T>,
    ) -> Result<T> {
        let mut interval = QUEUE_INTERVAL;
        let mut seated = Some(seated);
        let mut waits = false;
        let mut attempt = || -> Result<Option<T>> {
            check_cancelled()?;
            let _lock = self.lock()?;
            let mut job = self.read(id)?;
            ensure!(job.status == status, "job {id} no longer waits for a chair");
            if !waits {
                // The place in line of an earlier wait, whose process died, is not this one's.
                job.wants_chair_since = None;
            }
            let free = self.free_chair_for(&job)?;
            if free.is_none() {
                self.ensure_chair_can_free(&job)?;
            }
            let fits = match free {
                Some(_) => self.memory_fits(
                    self.memory_gate()?.as_ref(),
                    &job,
                    process::id(),
                    self.others_run(id)?,
                ),
                None => false,
            };
            let Some(chair) = free.filter(|_| fits) else {
                // A job in review keeps the phase that says so.
                let phase = (status == Status::Merging).then(|| match free {
                    Some(_) => self.memory_phase(&job),
                    None => "waiting for a chair".to_owned(),
                });
                let changed = phase.is_some() && job.phase != phase;
                if changed {
                    job.phase = phase;
                }
                if !waits {
                    job.wants_chair_since = Some(Utc::now());
                    job.pid = process::id();
                    job.stamp_process();
                }
                if changed || !waits {
                    self.save(&job)?;
                }
                waits = true;
                return Ok(None);
            };
            job.chair = Some(chair);
            job.yielded_chair = None;
            job.wants_chair_since = None;
            let saved: Result<T> = (|| {
                let value = seated.take().context("job was already seated")?(&mut job)?;
                self.save(&job)?;
                Ok(value)
            })();
            if saved.is_err() {
                self.release_memory(id);
            }
            saved.map(Some)
        };
        let error = loop {
            match attempt() {
                Ok(Some(value)) => return Ok(value),
                Ok(None) => {}
                Err(error) => break error,
            }
            thread::sleep(interval);
            interval = (interval * 2).min(MAX_QUEUE_INTERVAL);
        };
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.wants_chair_since.take().is_some() {
            self.save(&job)?;
        }
        Err(error)
    }

    /// The chair `job` can run in now, if any, after the jobs that have waited longer for one.
    /// The caller holds the jobs lock.
    pub(super) fn free_chair_for(&self, job: &Job) -> Result<Option<usize>> {
        if job.chair.is_some() {
            return Ok(job.chair);
        }
        let room = self.0.parent().context("missing room")?;
        let settings = Settings::load(room)?;
        let caps = user_caps();
        let _chairs = if caps.is_empty() {
            None
        } else {
            Some(registry::lock_chairs()?)
        };
        let mut others = self.records()?;
        others.retain(|other| other.id != job.id);
        let mut occupied = HashSet::new();
        let mut active = HashMap::new();
        for other in &mut others {
            self.refresh(other)?;
            if other.occupies_chair() {
                occupied.extend(other.chair);
                *active.entry(other.agent.clone()).or_insert(0) += 1;
            }
        }
        // A job that does not wait yet goes behind all that do.
        let mut waiting = Self::chair_waiters(&others);
        waiting.retain(|other| {
            job.wants_chair_since.is_none()
                || (other.wants_chair_since, &other.id) < (job.wants_chair_since, &job.id)
        });
        waiting.push(job);
        let ready = self.ready_waiters(&others, waiting, &mut active, &settings, &caps)?;
        let free = (1..=RoomPolicy::load(room)?.chairs)
            .filter(|chair| !occupied.contains(chair))
            .count();
        if ready.last().is_none_or(|last| last.id != job.id) || free < ready.len() {
            return Ok(None);
        }
        let mut preferred = job.clone();
        preferred.chair = job.yielded_chair.map(|(chair, _)| chair);
        self.retry_chair(&preferred)
    }

    /// Seats a merging job before its conflict is resolved: the resolver borrows the chair.
    pub(crate) fn seat_resolver(&self, id: &str) -> Result<()> {
        self.seat_helper(id, "resolving merge conflict")
    }

    /// Seats a merging job for a call that works for it (the resolver, the automatic reviewer),
    /// showing `phase`.
    pub(crate) fn seat_helper(&self, id: &str, phase: &str) -> Result<()> {
        if !self.read(id).is_ok_and(|job| job.status == Status::Merging) {
            return Ok(());
        }
        self.take_chair(id, Status::Merging, |job| {
            job.phase = Some(phase.into());
            Ok(())
        })
    }

    /// Frees the chair again once the resolver or reviewer returned it.
    pub(crate) fn unseat_resolver(&self, id: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status == Status::Merging {
            job.yield_chair();
            self.save(&job)?;
        }
        Ok(())
    }

    /// Puts a job back on the chair it gave up, unless another job has used it since: a blocked
    /// job then keeps it for its retry (#251), and a finished one shows its result there. The
    /// caller holds the jobs lock.
    pub(super) fn restore_chair(&self, job: &mut Job) {
        let Some((chair, since)) = job.yielded_chair.take() else {
            return;
        };
        if job.chair.is_none() && self.chair_untaken(&job.id, chair, since).unwrap_or(false) {
            job.chair = Some(chair);
        }
    }

    fn chair_untaken(&self, id: &str, chair: usize, since: DateTime<Utc>) -> Result<bool> {
        let room = self.0.parent().context("missing room")?;
        if chair > RoomPolicy::load(room)?.chairs {
            return Ok(false);
        }
        let mut others = self.records()?;
        others.retain(|other| other.id != id);
        for other in &mut others {
            self.refresh(other)?;
            if other.chair == Some(chair) && (other.occupies_chair() || other.started >= since) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merging_job_frees_its_chair_and_waits_for_one_to_run_again() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default());
        let done = || Ok(json!({"text": "done"}));
        seated(&jobs, "merger", 1)?;
        jobs.enter_merge("merger")?;
        queue(&jobs, "next", "opencode", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("next")?.chair, Some(1));

        // Every chair is taken: the job waits, and a freed chair is not handed to a queued job.
        let waiter = Jobs::new(&room);
        thread::scope(|scope| -> Result<()> {
            let wait =
                scope.spawn(move || waiter.take_chair("merger", Status::Merging, |_| Ok(())));
            while jobs.read("merger")?.wants_chair_since.is_none() {
                assert!(!wait.is_finished(), "the wait ended without a chair");
                thread::sleep(Duration::from_millis(10));
            }
            queue(&jobs, "later", "opencode", &Config::default())?;
            jobs.finish("next", done())?;
            schedule()?;
            assert_eq!(jobs.read("later")?.status, Status::Queued);
            wait.join().expect("waiter panicked")
        })?;
        assert_eq!(jobs.read("merger")?.chair, Some(1));
        assert!(jobs.read("merger")?.wants_chair_since.is_none());

        // Given up again, the chair goes to the queue, and back to the job once it is free.
        jobs.unseat_resolver("merger")?;
        schedule()?;
        assert_eq!(jobs.read("later")?.chair, Some(1));
        jobs.finish("later", done())?;
        jobs.finish_merge("merger", true, None)?;
        let merger = jobs.read("merger")?;
        assert_eq!(merger.status, Status::Done);
        // `later` used the chair since, so it is not taken back from that result.
        assert_eq!(merger.chair, None);

        seated(&jobs, "alone", 1)?;
        jobs.enter_merge("alone")?;
        jobs.finish_merge("alone", true, None)?;
        assert_eq!(jobs.read("alone")?.chair, Some(1));
        Ok(())
    }

    /// #431: a free chair is not enough, and the wait names memory until another job ends.
    #[test]
    fn a_merging_job_waits_for_memory_before_it_takes_a_free_chair() -> Result<()> {
        use crate::{admission, state::test_state::StateHome};

        let temp = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let _home = StateHome::set(state.path().to_owned());
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "merger", 1)?;
        jobs.enter_merge("merger")?;
        // A job of another room holds more than the machine has.
        let gate = RoomPolicy::default().admission.job_gate();
        let cost = admission::Cost {
            peak_mb: 1 << 41,
            learned_runs: 0,
        };
        let gate = gate.context("admission is on by default")?;
        admission::reserve_job(&gate, "job-other", process::id(), &cost)?;

        let waiter = Jobs::new(&room);
        thread::scope(|scope| -> Result<()> {
            let wait = scope.spawn(|| {
                let _home = StateHome::set(state.path().to_owned());
                waiter.take_chair("merger", Status::Merging, |_| Ok(()))
            });
            let waits = format!(
                "waiting for memory: needs 1536 MB; largest reservation {} MB, job other (pid {})",
                cost.peak_mb,
                process::id()
            );
            while jobs.read("merger")?.phase() != Some(waits.as_str()) {
                assert!(!wait.is_finished(), "the job did not wait for memory");
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(jobs.read("merger")?.chair, None);
            admission::release_job("job-other");
            wait.join().expect("waiter panicked")
        })?;
        assert_eq!(jobs.read("merger")?.chair, Some(1));
        let entry = admission::job_entry(room.path(), "merger");
        assert!(admission::holds_job(&entry, process::id()));
        // Without an agent to run it gives the memory back.
        jobs.unseat_resolver("merger")?;
        assert!(!admission::holds_job(&entry, process::id()));
        Ok(())
    }

    /// A job out of the merge queue whose live process has waited `seconds` for a chair.
    fn waits_to_fix(jobs: &Jobs, id: &str, agent: &str, seconds: i64) -> Result<()> {
        let mut job = Job::running(id.into(), agent, &Config::default(), "", process::id());
        job.status = Status::Merging;
        job.phase = Some("waiting for a chair".into());
        job.wants_chair_since = Some(Utc::now() - chrono::TimeDelta::seconds(seconds));
        jobs.save(&job)
    }

    #[test]
    fn a_fix_round_passes_queued_calls_and_fix_rounds_keep_their_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 1\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default());
        let chair = |id: &str| jobs.free_chair_for(&jobs.read(id)?);
        waits_to_fix(&jobs, "second", "codex", 10)?;
        waits_to_fix(&jobs, "first", "opencode", 20)?;
        queue(&jobs, "new", "claude", &Config::default())?;

        // The chair is free, and only the fix round that waited longest may take it.
        schedule()?;
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        assert_eq!(chair("second")?, None);
        assert_eq!(chair("first")?, Some(1));

        // One that its agent's lock holds back lets the next one go.
        let agent_lock = File::create(room.path().join(".opencode.lock"))?;
        agent_lock.lock_file()?;
        assert_eq!(chair("first")?, None);
        assert_eq!(chair("second")?, Some(1));
        agent_lock.unlock_file()?;
        assert_eq!(chair("second")?, None);

        // A dead process loses its place.
        let mut dead = jobs.read("first")?;
        dead.pid = u32::MAX - 1;
        dead.birth = Some(1);
        jobs.save(&dead)?;
        schedule()?;
        assert_eq!(jobs.read("first")?.status, Status::Blocked);
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        jobs.begin_fix("second", Rounds::default())?;
        schedule()?;
        let second = jobs.read("second")?;
        assert_eq!((second.status, second.chair), (Status::Running, Some(1)));
        assert!(second.wants_chair_since.is_none());
        assert_eq!(jobs.read("new")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn a_fix_round_that_waits_for_files_keeps_no_chair_from_others() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 2\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default());
        seated(&jobs, "editor", 1)?;
        waits_to_fix(&jobs, "fix", "opencode", 20)?;
        for id in ["editor", "fix"] {
            let mut job = jobs.read(id)?;
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        queue(&jobs, "new", "claude", &Config::default())?;
        assert_eq!(jobs.free_chair_for(&jobs.read("fix")?)?, None);
        schedule()?;
        assert_eq!(jobs.read("new")?.chair, Some(2));

        // The files are free again: the next chair is the fix round's.
        jobs.finish("editor", Ok(json!({"text": "done"})))?;
        queue(&jobs, "later", "claude", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("later")?.status, Status::Queued);
        assert_eq!(jobs.free_chair_for(&jobs.read("fix")?)?, Some(1));
        Ok(())
    }

    #[test]
    fn a_new_call_waits_at_the_cap_of_unfinished_jobs_until_one_ends() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 2\n")?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let schedule =
            || jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default());
        for n in 1..MAX_UNFINISHED {
            let id = format!("merge{n}");
            seated(&jobs, &id, 1)?;
            jobs.enter_merge(&id)?;
        }
        // Jobs that wait for the leader or have ended do not count.
        for (id, status) in [
            ("review", Status::Review),
            ("blocked", Status::Blocked),
            ("done", Status::Done),
        ] {
            let mut job = Job::running(id.into(), "codex", &Config::default(), "", process::id());
            job.status = status;
            jobs.save(&job)?;
        }
        queue(&jobs, "eighth", "opencode", &Config::default())?;
        schedule()?;
        assert_eq!(jobs.read("eighth")?.chair, Some(1));

        // Chair 2 is free, but the room is at the cap, and both status views say so.
        queue(&jobs, "new", "opencode", &Config::default())?;
        schedule()?;
        let new = jobs.read("new")?;
        assert_eq!(new.status, Status::Queued);
        let reason = new.phase().context("the cap is not shown")?.to_owned();
        assert!(
            reason.contains(&format!("cap of {MAX_UNFINISHED} unfinished jobs")),
            "{reason}"
        );
        assert_eq!(jobs.status(Some("id new"))?["phase"], reason);
        let overview = jobs.overview()?;
        let shown = overview.iter().find(|job| job["id"] == "new");
        assert_eq!(shown.context("new is not listed")?["phase"], reason);

        // A send-back passes the cap.
        let mut sent_back = Job::queued(
            "sentback".into(),
            "opencode",
            &Config::default(),
            "",
            process::id(),
        );
        sent_back.uncapped = true;
        jobs.save(&sent_back)?;
        schedule()?;
        assert_eq!(jobs.read("sentback")?.chair, Some(2));
        jobs.finish("sentback", Ok(json!({"text": "done"})))?;

        // So does a fix round. The new call starts when that job has ended.
        jobs.begin_fix("merge1", Rounds::default())?;
        assert_eq!(jobs.read("merge1")?.chair, Some(2));
        schedule()?;
        assert_eq!(jobs.read("new")?.phase(), Some(reason.as_str()));
        jobs.finish("merge1", Ok(json!({"text": "done"})))?;
        schedule()?;
        let new = jobs.read("new")?;
        assert_eq!((new.status, new.chair), (Status::Running, Some(2)));
        assert_eq!(new.phase(), None);
        Ok(())
    }

    #[test]
    fn merge_phase_text_stays_visible_without_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "working", 1)?;
        queue(&jobs, "next", "opencode", &Config::default())?;

        jobs.set_phase("working", "fixing round 2 (1200 tokens spent)")?;
        let overview = jobs.overview()?;
        assert_eq!(overview[0]["label"], "chair 1");
        assert_eq!(overview[0]["phase"], "fixing round 2 (1200 tokens spent)");

        jobs.enter_merge("working")?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        let working = jobs.read("working")?;
        assert!(!working.has_seat());
        assert_eq!(working.chair, None);
        assert_eq!(working.phase(), Some("queued"));
        assert_eq!(jobs.read("next")?.chair, Some(1));
        for phase in ["queued behind abcde", "testing crates/core", "merging"] {
            jobs.set_phase("working", phase)?;
            let view = jobs.status(Some("id working"))?;
            assert_eq!(view["label"], "merging");
            assert_eq!(view["phase"], phase);
            assert!(view["chair"].is_null(), "{view}");
        }

        jobs.finish_merge("working", false, Some("conflict in a.rs".into()))?;
        let blocked = jobs.status(Some("working"))?;
        assert_eq!(blocked["blocked_reason"], "conflict in a.rs");
        assert!(blocked.get("phase").is_none());
        jobs.schedule(1, &Settings::default())?;
        let next = jobs.read("next")?;
        assert_eq!(next.status, Status::Running);
        assert_eq!(next.chair, Some(1));
        Ok(())
    }

    #[test]
    fn a_blocked_job_keeps_its_chair_until_accepted_or_refused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        blocked(&jobs, "held", 1)?;
        let held = jobs.read("held")?;
        assert!(held.holds_merge_chair() && held.occupies_chair() && held.has_seat());
        assert_eq!(
            jobs.free_chairs()?,
            RoomPolicy::load(room.path())?.chairs - 1
        );
        // A queued job is not handed the held chair.
        queue(&jobs, "next", "opencode", &Config::default())?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.status, Status::Queued);
        assert_eq!(jobs.read("held")?.chair, Some(1));
        // With a second chair the queued job takes the free one, not chair 1.
        jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.chair, Some(2));
        // The retry's gate run holds it as well.
        let mut retry = jobs.read("held")?;
        retry.status = Status::Merging;
        retry.phase = Some("testing crates/core".into());
        assert!(retry.holds_merge_chair());
        // Accepted or failed work frees it.
        for status in [Status::Done, Status::Failed] {
            let mut job = jobs.read("held")?;
            job.status = status;
            assert!(
                !job.holds_merge_chair() && !job.occupies_chair(),
                "{status:?}"
            );
        }
        // So does work the leader refused.
        let mut refused = jobs.read("held")?;
        refused.reviews.push(ReviewRequest {
            base: "base".into(),
            commit: "commit".into(),
            requested: Utc::now(),
            receipt: None,
            verdict: Some(ReviewVerdict {
                action: ReviewAction::Rejected,
                reason: "no".into(),
                at: Utc::now(),
                log_offset: None,
            }),
            dropped: None,
            followup: Default::default(),
        });
        assert!(!refused.holds_merge_chair());
        Ok(())
    }

    #[test]
    fn a_dismissed_or_sessionless_blocked_job_frees_its_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        blocked(&jobs, "held", 1)?;
        jobs.dismiss_as("held", Dismissal::Chair)?;
        assert!(!jobs.read("held")?.holds_merge_chair());
        blocked(&jobs, "held", 1)?;
        jobs.dismiss_as("held", Dismissal::Result)?;
        assert!(!jobs.read("held")?.holds_merge_chair());
        blocked(&jobs, "held", 1)?;
        let mut dead = jobs.read("held")?;
        dead.session = None;
        jobs.save(&dead)?;
        assert!(!jobs.read("held")?.occupies_chair());
        queue(&jobs, "next", "opencode", &Config::default())?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("next")?.chair, Some(1));
        Ok(())
    }

    #[test]
    fn a_retry_gets_its_own_chair_back_or_any_free_one() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        // The default depends on the machine's memory, and a CI runner can get only one.
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 3\n")?;
        let capacity = RoomPolicy::load(room.path())?.chairs;
        blocked(&jobs, "held", 2)?;
        assert_eq!(jobs.retry_chair(&jobs.read("held")?)?, Some(2));
        // An older record that lost its chair to a job seated there since takes a free one.
        let mut lost = jobs.read("held")?;
        lost.started = Utc::now() - chrono::TimeDelta::seconds(60);
        seated(&jobs, "taker", 2)?;
        assert_eq!(jobs.retry_chair(&lost)?, Some(1));
        // With every chair busy the retry waits as a gate run with no chair, not an error.
        for chair in 1..=capacity {
            if chair != 2 {
                seated(&jobs, &format!("busy{chair}"), chair)?;
            }
        }
        assert_eq!(jobs.retry_chair(&lost)?, None);
        Ok(())
    }
}
