use super::*;
use crate::{
    admission::{self, Cost, Decision, Gate, MEMORY_WAIT, Snapshot},
    admission_costs,
};

// Older jobs recorded the adapter in "agent" and the account only in their plan or cost row.
/// What the memory admission sees when seating queued jobs: `[room] min_free_mem` and the
/// memory available now (`None` where it cannot be read, which never blocks a seat).
#[derive(Debug, Default)]
pub(crate) struct Memory {
    pub(crate) min_free: Option<u64>,
    pub(crate) available: Option<u64>,
    /// `None` when `[admission] enabled = false` and where the readings do not exist.
    pub(super) gate: Option<JobGate>,
}

impl Memory {
    fn short(&self) -> bool {
        matches!((self.min_free, self.available), (Some(need), Some(free)) if free < need)
    }
}

/// The memory check of the test gates (`admission`), as agent jobs pass it before they take a
/// chair (#431).
#[derive(Debug)]
pub(super) struct JobGate {
    pub(super) gate: Gate,
    pub(super) snapshot: io::Result<Snapshot>,
    /// Reads the MB in use by the process tree of each pid that holds a reservation.
    pub(super) used: fn(&[u32]) -> BTreeMap<u32, u64>,
}

impl JobGate {
    pub(super) fn read(policy: &RoomPolicy) -> Option<Self> {
        let gate = policy.admission.job_gate()?;
        let snapshot = job_snapshot();
        let unsupported =
            matches!(&snapshot, Err(error) if error.kind() == io::ErrorKind::Unsupported);
        (!unsupported).then_some(Self {
            gate,
            snapshot,
            used: job_memory,
        })
    }
}

#[cfg(not(test))]
fn job_memory(pids: &[u32]) -> BTreeMap<u32, u64> {
    crate::platform::separate_trees_rss_mb(pids)
}

// Nor on what the test process uses.
#[cfg(test)]
fn job_memory(_: &[u32]) -> BTreeMap<u32, u64> {
    BTreeMap::new()
}

#[cfg(not(test))]
fn job_snapshot() -> io::Result<Snapshot> {
    Snapshot::read()
}

// Unit tests must not depend on the free memory of the machine; those of the wait inject it.
#[cfg(test)]
fn job_snapshot() -> io::Result<Snapshot> {
    Ok(Snapshot {
        mem_available_mb: 1 << 40,
        cpu_pressure_avg10: 0.0,
        mem_pressure_avg10: 0.0,
    })
}

/// A queued job that did not start keeps its turn on the files it declared (#227).
fn remember_ahead(ahead: &mut Vec<(String, JobAccess, bool)>, job: &Job) {
    if let Some(access) = &job.access {
        ahead.push((job.id.clone(), access.clone(), job.isolated));
    }
}

/// [`crate::adapter::stays_out_of_room_checkout`] for a new job that declared access. When it
/// cannot tell, the job waits as one that writes the room checkout.
pub(super) fn starts_isolated(
    room: &Room,
    agent: &str,
    config: &Config,
    access: Option<&JobAccess>,
) -> bool {
    access.is_some()
        && crate::adapter::stays_out_of_room_checkout(room, agent, config).unwrap_or(false)
}

impl Jobs {
    pub(super) fn agent_available_with(
        &self,
        agent: &str,
        active: usize,
        continues: bool,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
    ) -> Result<bool> {
        if settings.chairs(agent).is_some_and(|cap| active >= cap) {
            return Ok(false);
        }
        // The user-wide cap counts the jobs of this agent running in every room.
        if let Some(&cap) = caps.get(agent)
            && let Some(room) = self.0.parent()
            && active + registry::seated_elsewhere(room, agent) >= cap
        {
            return Ok(false);
        }
        if continues && active > 0 {
            // Any running job of the agent may hold the session this call would resume.
            return Ok(false);
        }
        ensure!(valid_agent_name(agent), "invalid job agent {agent}");
        // Fresh calls share the agent lock; a continuing call holds it alone while it picks
        // its session (see `adapter::run_call`).
        let path = self.0.with_file_name(format!(".{agent}.lock"));
        let lock = match File::open(path) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error.into()),
        };
        let locked = if continues {
            lock.try_lock_file()
        } else {
            lock.try_lock_file_shared()
        };
        match locked {
            Ok(()) => {
                lock.unlock_file()?;
                Ok(true)
            }
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn schedule(&self, capacity: usize, settings: &Settings) -> Result<()> {
        let room = self.0.parent();
        let policy = room.and_then(|room| RoomPolicy::load(room).ok());
        let min_free = policy.as_ref().and_then(|policy| policy.min_free_mem);
        let memory = Memory {
            min_free,
            available: min_free.and_then(|_| crate::platform::available_memory()),
            gate: policy.as_ref().and_then(JobGate::read),
        };
        self.schedule_with(capacity, settings, &user_caps(), memory)
    }

    /// The memory check of this room's jobs now, for a job that is seated outside the queue.
    pub(super) fn memory_gate(&self) -> Result<Option<JobGate>> {
        let room = self.0.parent().context("missing room")?;
        Ok(JobGate::read(&RoomPolicy::load(room)?))
    }

    fn job_cost(&self, job: &Job) -> Cost {
        self.0.parent().map_or_else(
            || admission::default_cost("agent"),
            |room| admission_costs::agent_cost(room, &job.agent),
        )
    }

    fn ledger_entry(&self, id: &str) -> Option<String> {
        Some(admission::job_entry(self.0.parent()?, id))
    }

    /// Whether the memory of `job` fits now. If so it is reserved in the name of process `pid`,
    /// and [`Jobs::save`] gives it back once the job runs no agent. When the ledger cannot be
    /// used the job waits only while `others_run` in this room, so an error never stops all work.
    pub(super) fn memory_fits(
        &self,
        gate: Option<&JobGate>,
        job: &Job,
        pid: u32,
        others_run: bool,
    ) -> bool {
        let (Some(check), Some(entry)) = (gate, self.ledger_entry(&job.id)) else {
            return true;
        };
        let JobGate {
            gate,
            snapshot,
            used,
        } = check;
        match admission::admit_job(gate, snapshot, used, &entry, pid, &self.job_cost(job)) {
            Ok(decision) => decision == Decision::Admit,
            Err(_) => !others_run,
        }
    }

    /// What a job shows while it waits for memory, with who reserved most of it. It names no
    /// reading that changes, so a wait does not rewrite the record on every ask.
    pub(super) fn memory_phase(&self, job: &Job) -> String {
        let holder = admission::largest_reservation()
            .map(|holder| format!("; {holder}"))
            .unwrap_or_default();
        format!(
            "{MEMORY_WAIT}: needs {} MB{holder}",
            self.job_cost(job).peak_mb
        )
    }

    /// Whether an agent runs for a job of this room other than `id`.
    pub(super) fn others_run(&self, id: &str) -> Result<bool> {
        Ok(self
            .records_cached()?
            .iter()
            .any(|job| job.id != id && job.status.seated()))
    }

    pub(super) fn release_memory(&self, id: &str) {
        if let Some(entry) = self.ledger_entry(id) {
            admission::release_job(&entry);
        }
    }

    /// Keeps the ledger in step with a saved record: a job that runs no agent gives its memory
    /// back, and one that runs without having asked (a borrowed chair, the next turn of a
    /// conversation, a new runner) has its memory counted. Best effort.
    pub(super) fn sync_reservation(&self, job: &Job) {
        if !job.uses_memory() {
            return self.release_memory(&job.id);
        }
        let Some(entry) = self.ledger_entry(&job.id) else {
            return;
        };
        if job.stopping || admission::holds_job(&entry, job.pid) {
            return;
        }
        let policy = self.0.parent().map(RoomPolicy::load);
        if let Some(gate) = policy
            .and_then(Result::ok)
            .and_then(|policy| policy.admission.job_gate())
        {
            let _ = admission::reserve_job(&gate, &entry, job.pid, &self.job_cost(job));
        }
    }

    /// Shows why a queued job does not start, or nothing.
    fn set_queue_phase(&self, job: &mut Job, phase: Option<String>) -> Result<()> {
        if job.phase != phase {
            job.phase = phase;
            self.save(job)?;
        }
        Ok(())
    }

    pub(super) fn schedule_with(
        &self,
        capacity: usize,
        settings: &Settings,
        caps: &BTreeMap<String, usize>,
        memory: Memory,
    ) -> Result<()> {
        // Held until the seats are saved, so another room cannot take the same last seat.
        let _chairs = if caps.is_empty() {
            None
        } else {
            Some(registry::lock_chairs()?)
        };
        let mut jobs = self.records_cached()?;
        let mut occupied = HashSet::new();
        let mut active_agents = HashMap::new();
        // The declared access of the jobs that hold their files (#227), each with `isolated`.
        let mut working: Vec<(String, JobAccess, bool)> = Vec::new();
        let mut unfinished = 0;
        for job in &mut jobs {
            self.refresh(job)?;
            unfinished += usize::from(job.unfinished());
            if job.occupies_chair() {
                occupied.extend(job.chair);
                *active_agents.entry(job.agent.clone()).or_insert(0) += 1;
            }
            if job.holds_files()
                && let Some(access) = &job.access
            {
                working.push((job.id.clone(), access.clone(), job.isolated));
            }
        }
        // Older runners with no assigned chair still count against the room limit.
        let running = active_agents.values().sum::<usize>();
        let seated = jobs.iter().filter(|job| job.status.seated()).count();
        // Jobs that wait to run an agent again come before the queue (#318, #350): the chair and
        // the agent of each one that could start are kept for it.
        let wanted = self
            .ready_waiters(
                &jobs,
                Self::chair_waiters(&jobs),
                &mut active_agents,
                settings,
                caps,
            )?
            .len();

        let mut queue: Vec<_> = jobs
            .iter_mut()
            .filter(|job| job.status == Status::Queued)
            .collect();
        queue.sort_unstable_by(|left, right| {
            (left.started, &left.id).cmp(&(right.started, &right.id))
        });
        let mut free = (1..=capacity).filter(|chair| !occupied.contains(chair));
        let mut chair = free.next();
        let mut remaining = capacity.saturating_sub(running + wanted);
        // Memory admission (comms C12): below `[room] min_free_mem` no further chair is taken,
        // but a room with nothing running still starts one job, so the queue never stalls on
        // memory something else holds.
        // With the admission check only jobs that run count: one that keeps its chair for the
        // leader uses no memory, and waiting for it could last for good.
        let mut busy = if memory.gate.is_some() {
            seated
        } else {
            running
        };
        // Once a job waits for memory the later ones do too, so small jobs cannot keep passing it.
        let mut short_of_memory = false;
        // An agent's later jobs never pass its standing one, so a waiting `continue` call
        // is not starved by fresh calls arriving after it.
        let mut held = HashSet::new();
        // Earlier queued jobs that did not start keep their turn on their own files.
        let mut ahead: Vec<(String, JobAccess, bool)> = Vec::new();
        for job in queue {
            // The file wait is display state: refresh it even when the job cannot start
            // this pass, so a stale "waiting on files" does not linger (#227).
            // Two jobs that stay out of the room checkout never wait for each other (#350).
            let isolated = job.isolated;
            let wait = job.access.as_ref().and_then(|access| {
                working
                    .iter()
                    .filter(|(_, _, other)| !(isolated && *other))
                    .find_map(|(id, other, _)| {
                        access.conflicts(other).map(|path| (id.clone(), path))
                    })
                    .or_else(|| {
                        ahead
                            .iter()
                            .filter(|(_, _, other)| !(isolated && *other))
                            .find_map(|(id, other, _)| {
                                access
                                    .conflicts_in_queue(other)
                                    .map(|path| (id.clone(), path))
                            })
                    })
            });
            if let Some((holder, path)) = &wait {
                let wait = FileWait {
                    job: holder.clone(),
                    paths: vec![path.clone()],
                };
                if job.file_wait.as_ref() != Some(&wait) {
                    job.file_wait = Some(wait);
                    self.save(job)?;
                }
            } else if job.file_wait.take().is_some() {
                self.save(job)?;
            }
            // So is the cap, which status shows as the job's phase, like the wait for memory.
            if unfinished >= MAX_UNFINISHED && !job.uncapped {
                let phase =
                    format!("at the cap of {MAX_UNFINISHED} unfinished jobs; starts when one ends");
                self.set_queue_phase(job, Some(phase))?;
                // It keeps no turn on its files: only jobs the cap never holds can start now.
                continue;
            }
            let Some(seat) = chair.filter(|_| remaining > 0) else {
                self.set_queue_phase(job, None)?;
                remember_ahead(&mut ahead, job);
                continue;
            };
            if held.contains(&job.agent) {
                self.set_queue_phase(job, None)?;
                remember_ahead(&mut ahead, job);
                continue;
            }
            let active = active_agents.entry(job.agent.clone()).or_default();
            if !self.agent_available_with(&job.agent, *active, job.continues, settings, caps)? {
                self.set_queue_phase(job, None)?;
                held.insert(job.agent.clone());
                remember_ahead(&mut ahead, job);
                continue;
            }
            if wait.is_some() {
                self.set_queue_phase(job, None)?;
                remember_ahead(&mut ahead, job);
                continue;
            }
            // Last, because a job whose memory fits has it reserved.
            short_of_memory = short_of_memory
                || (busy > 0 && memory.short())
                || !self.memory_fits(memory.gate.as_ref(), job, job.pid, busy > 0);
            if short_of_memory {
                let phase = memory.gate.is_some().then(|| self.memory_phase(job));
                self.set_queue_phase(job, phase)?;
                remember_ahead(&mut ahead, job);
                continue;
            }
            job.chair = Some(seat);
            job.started = Utc::now();
            job.status = Status::Running;
            job.phase = None;
            if let Err(error) = self.save(job) {
                self.release_memory(&job.id);
                return Err(error);
            }
            remember_ahead(&mut working, job);
            *active += 1;
            remaining -= 1;
            busy += 1;
            unfinished += 1;
            chair = free.next();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_waiting_for_an_agent_lock_leave_chairs_free() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let agent_lock = File::create(room.path().join(".codex.lock"))?;
        agent_lock.lock_file()?;
        let config = Config::default();
        let settings = Settings::default();
        jobs.save(&Job::queued(
            "first".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        jobs.save(&Job::queued(
            "second".into(),
            "claude",
            &config,
            "",
            process::id(),
        ))?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("first")?.status, Status::Queued);
        assert_eq!(jobs.read("second")?.chair, Some(1));
        agent_lock.unlock_file()?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("first")?.chair, Some(2));
        Ok(())
    }

    #[test]
    fn schedule_rereads_only_changed_records_and_keeps_chair_order() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        queue(&jobs, "aaa", "codex", &config)?;
        queue(&jobs, "bbb", "codex", &config)?;
        let path = jobs.path("aaa", "json")?;
        let before = jobs.records_cached()?;
        // Same length and mtime, new content in place: an unchanged stamp is not reread.
        let original = fs::read_to_string(&path)?;
        let modified = fs::metadata(&path)?.modified()?;
        let tampered = original.replacen("\"aaa\"", "\"zzz\"", 1);
        assert_eq!(tampered.len(), original.len());
        fs::write(&path, &tampered)?;
        let file = OpenOptions::new().write(true).open(&path)?;
        file.set_modified(modified)?;
        let cached = jobs.records_cached()?;
        assert_eq!(
            cached.iter().map(|job| &job.id).collect::<Vec<_>>(),
            before.iter().map(|job| &job.id).collect::<Vec<_>>()
        );
        assert!(cached.iter().any(|job| job.id == "aaa"));
        // A changed record is read again (here it no longer matches its name and is skipped).
        file.set_modified(modified + Duration::from_secs(5))?;
        let changed = jobs.records_cached()?;
        assert!(changed.iter().all(|job| job.id != "aaa"));
        fs::write(&path, &original)?;
        // Chair order follows start time then id, whatever the cache holds.
        let mut first = jobs.read("aaa")?;
        first.started = Utc::now() - chrono::TimeDelta::seconds(10);
        jobs.save(&first)?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        assert_eq!(jobs.read("bbb")?.status, Status::Queued);
        // A removed record leaves the result.
        fs::remove_file(jobs.path("bbb", "json")?)?;
        assert!(jobs.records_cached()?.iter().all(|job| job.id != "bbb"));
        Ok(())
    }

    #[test]
    fn schedule_holds_a_job_behind_an_earlier_one_on_the_same_file() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, (id, edit)) in [("aaa", "a.rs"), ("bbb", "a.rs"), ("ccc", "c.rs")]
            .into_iter()
            .enumerate()
        {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.access = Some(JobAccess {
                edit: vec![edit.into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        // Two chairs: bbb would fit, but aaa is ahead of it on a.rs; ccc passes both.
        jobs.schedule_with(2, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        let wait = held.file_wait.expect("bbb names what it waits for");
        assert_eq!(
            (wait.job.as_str(), wait.paths),
            ("aaa", vec!["a.rs".into()])
        );
        let passed = jobs.read("ccc")?;
        assert_eq!(passed.status, Status::Running);
        assert!(passed.file_wait.is_none());
        Ok(())
    }

    #[test]
    fn schedule_waits_on_files_only_when_a_job_writes_the_room_checkout() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, (id, isolated)) in [("aaa", true), ("bbb", true), ("ccc", false)]
            .into_iter()
            .enumerate()
        {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.isolated = isolated;
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        jobs.schedule_with(3, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        assert_eq!(jobs.read("bbb")?.status, Status::Running);
        let held = jobs.read("ccc")?;
        assert_eq!(held.status, Status::Queued);
        assert_eq!(
            held.file_wait.as_ref().map(|wait| wait.job.as_str()),
            Some("aaa")
        );
        Ok(())
    }

    #[test]
    fn schedule_clears_file_wait_when_the_job_only_waits_for_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let _lock = jobs.lock()?;
        let start = Utc::now() - chrono::TimeDelta::seconds(30);
        for (n, id) in ["aaa", "bbb"].into_iter().enumerate() {
            queue(&jobs, id, "codex", &config)?;
            let mut job = jobs.read(id)?;
            job.started = start + chrono::TimeDelta::seconds(n as i64);
            job.access = Some(JobAccess {
                edit: vec!["a.rs".into()],
                ..JobAccess::default()
            });
            jobs.save(&job)?;
        }
        // One chair: aaa runs and bbb waits on its file.
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        assert_eq!(
            held.file_wait.as_ref().map(|wait| wait.job.as_str()),
            Some("aaa")
        );
        // aaa finishes and another job takes the only chair: bbb still waits, but no
        // longer on files.
        let mut done = jobs.read("aaa")?;
        done.status = Status::Done;
        done.finished = Some(Utc::now());
        jobs.save(&done)?;
        seated(&jobs, "holder", 1)?;
        jobs.schedule_with(1, &Settings::default(), &BTreeMap::new(), Memory::default())?;
        let held = jobs.read("bbb")?;
        assert_eq!(held.status, Status::Queued);
        assert!(held.file_wait.is_none());
        Ok(())
    }

    #[test]
    fn queued_job_sleeps_with_backoff_before_taking_a_chair() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let mut config = Config::default();
        config.sessions.continuation = Continue::Latest(true);
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        {
            let _lock = jobs.lock()?;
            queue(&jobs, "waiting", "codex", &config)?;
        }
        let mut delays = [200, 400, 800, 1600, 2000, 2000].into_iter();
        jobs.await_chair_with("waiting", |delay| {
            assert_eq!(delay, Duration::from_millis(delays.next().unwrap()));
            jobs.open_directory().unwrap().try_lock_file().unwrap();
            if delays.len() == 0 {
                running.unlock_file().unwrap();
            }
        })?;
        assert_eq!(delays.len(), 0);
        assert_eq!(jobs.read("waiting")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn a_queued_job_that_is_cancelled_or_abandoned_records_no_runtime() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let hour_ago = Utc::now() - chrono::TimeDelta::hours(1);
        for id in ["cancelled", "abandoned"] {
            let mut job = Job::queued(id.into(), "codex", &Config::default(), "", process::id());
            job.started = hour_ago;
            if id == "abandoned" {
                // The process that waited for the chair died.
                job.pid = u32::MAX - 1;
                job.birth = Some(1);
            }
            jobs.save(&job)?;
        }
        assert_eq!(statusline_jobs(room.path()).len(), 2);
        for job in statusline_jobs(room.path()) {
            assert_eq!(job.elapsed(Utc::now()), 0, "{}", job.id);
        }

        jobs.cancel("id cancelled")?;
        jobs.status(Some("id abandoned"))?;
        for id in ["cancelled", "abandoned"] {
            let job = jobs.read(id)?;
            assert_eq!(job.status, Status::Failed, "{id}");
            assert_eq!(job.finished, Some(job.started), "{id}");
            assert!(job.overrun.is_none(), "{id}: {:?}", job.overrun);
        }
        Ok(())
    }

    #[test]
    fn queued_job_stops_waiting_when_cancelled_during_the_wait() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let mut config = Config::default();
        config.sessions.continuation = Continue::Latest(true);
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        {
            let _lock = jobs.lock()?;
            queue(&jobs, "waiting", "codex", &config)?;
        }
        let mut sleeps = 0;
        let error = jobs
            .await_chair_with("waiting", |_| {
                sleeps += 1;
                TEST_STOP.set(true);
            })
            .unwrap_err();
        TEST_STOP.set(false);
        assert_eq!(error.to_string(), "job cancelled");
        assert_eq!(sleeps, 1);
        Ok(())
    }

    #[test]
    fn fresh_jobs_of_one_agent_sit_together_up_to_its_cap() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let config = Config::default();
        for id in ["a1", "a2", "a3"] {
            queue(&jobs, id, "codex", &config)?;
        }
        // A fresh call holds the agent lock shared for its run; it does not stop the others.
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        jobs.schedule(4, &Settings::default())?;
        for (id, chair) in [("a1", 1), ("a2", 2), ("a3", 3)] {
            assert_eq!(jobs.read(id)?.chair, Some(chair));
        }

        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("routing.toml"), "[codex]\nchairs = 2\n")?;
        let settings = Settings::load(room.path())?;
        assert_eq!(settings.chairs("codex"), Some(2));
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        for id in ["b1", "b2", "b3"] {
            queue(&jobs, id, "codex", &config)?;
        }
        queue(&jobs, "b4", "claude", &config)?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("b1")?.chair, Some(1));
        assert_eq!(jobs.read("b2")?.chair, Some(2));
        assert_eq!(jobs.read("b3")?.status, Status::Queued);
        assert_eq!(jobs.read("b4")?.chair, Some(3));
        Ok(())
    }

    #[test]
    fn a_continuing_job_waits_for_the_agents_running_jobs() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let fresh = Config::default();
        let mut resume = Config::default();
        resume.sessions.continuation = Continue::Latest(true);
        let settings = Settings::default();

        // A fresh call still in its adapter (its job record already gone) holds the agent
        // lock shared: a continuing job must not resume a session that call may be writing.
        let running = File::create(room.path().join(".codex.lock"))?;
        running.lock_file_shared()?;
        queue(&jobs, "c1", "codex", &resume)?;
        queue(&jobs, "c2", "codex", &fresh)?;
        queue(&jobs, "c3", "claude", &fresh)?;
        jobs.schedule(4, &settings)?;
        assert!(jobs.read("c1")?.continues);
        assert_eq!(jobs.read("c1")?.status, Status::Queued);
        // The agent's later fresh job does not pass the standing one; other agents do.
        assert_eq!(jobs.read("c2")?.status, Status::Queued);
        assert_eq!(jobs.read("c3")?.chair, Some(1));
        running.unlock_file()?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("c1")?.chair, Some(2));
        // Fresh calls may run beside the continuing one once it has picked its session.
        assert_eq!(jobs.read("c2")?.chair, Some(3));

        // A seated job of the agent keeps a continuing job standing too.
        queue(&jobs, "c4", "codex", &resume)?;
        jobs.schedule(4, &settings)?;
        assert_eq!(jobs.read("c4")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn concurrent_jobs_of_one_agent_keep_their_sessions() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        drop(jobs.lock()?);
        for id in ["d1", "d2"] {
            jobs.save(&Job::running(
                id.into(),
                "codex",
                &config,
                "",
                process::id(),
            ))?;
        }
        thread::scope(|scope| {
            for (id, session) in [("d1", "s1"), ("d2", "s2")] {
                let (jobs, room) = (&jobs, &room);
                scope.spawn(move || {
                    for _ in 0..20 {
                        jobs.record_session(id, session).unwrap();
                        room.set_session("codex", session).unwrap();
                    }
                });
            }
        });
        assert_eq!(jobs.read("d1")?.session.as_deref(), Some("s1"));
        assert_eq!(jobs.read("d2")?.session.as_deref(), Some("s2"));
        let latest = room.read_session("codex")?;
        assert!(matches!(latest.as_deref(), Some("s1" | "s2")));
        // `continue: true` resumes the session recorded last.
        jobs.record_session("d1", "s3")?;
        let (_, newest) = jobs
            .latest_session(
                "codex",
                Some("codex"),
                config.account_dir("codex").as_deref(),
                &[],
            )?
            .unwrap();
        assert_eq!(newest, "s3");
        Ok(())
    }

    /// Comms C12: below `[room] min_free_mem` no second chair is taken; the first job of an idle
    /// room still starts, and the queue moves once memory is back.
    #[test]
    fn low_memory_holds_further_chairs_but_never_the_first() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let jobs = Jobs::new(&room);
        drop(jobs.lock()?);
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::new();
        let queue = |id: &str, agent: &str| {
            jobs.save(&Job::queued(id.into(), agent, &config, "", process::id()))
        };
        let short = Memory {
            min_free: Some(4 << 30),
            available: Some(1 << 30),
            ..Memory::default()
        };
        queue("first", "codex")?;
        queue("second", "claude")?;
        jobs.schedule_with(4, &settings, &caps, short)?;
        assert_eq!(jobs.read("first")?.status, Status::Running);
        assert_eq!(jobs.read("second")?.status, Status::Queued);
        // Unknown memory never blocks; neither does a room without the setting.
        let unknown = Memory {
            min_free: Some(4 << 30),
            ..Memory::default()
        };
        assert!(!unknown.short() && !Memory::default().short());
        let plenty = Memory {
            min_free: Some(4 << 30),
            available: Some(8 << 30),
            ..Memory::default()
        };
        jobs.schedule_with(4, &settings, &caps, plenty)?;
        assert_eq!(jobs.read("second")?.status, Status::Running);
        Ok(())
    }

    /// The default check with `mem_available_mb`, or unreadable memory for `None`.
    fn admission_memory(mem_available_mb: Option<u64>) -> Memory {
        let mut gate = JobGate::read(&RoomPolicy::default()).expect("admission is on by default");
        gate.snapshot = mem_available_mb
            .map(|mem_available_mb| Snapshot {
                mem_available_mb,
                cpu_pressure_avg10: 100.0,
                mem_pressure_avg10: 0.0,
            })
            .ok_or_else(|| io::ErrorKind::PermissionDenied.into());
        Memory {
            gate: Some(gate),
            ..Memory::default()
        }
    }

    /// #431: 3072 MB for the desktop and 1536 for each job.
    #[test]
    fn a_job_waits_for_memory_held_by_another_room_and_says_so() -> Result<()> {
        let (first_dir, second_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (first, second) = (
            Room::init(first_dir.path())?,
            Room::init(second_dir.path())?,
        );
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        drop((one.lock()?, two.lock()?));
        let config = Config::default();
        let schedule = |jobs: &Jobs, free: Option<u64>| {
            let memory = admission_memory(free);
            jobs.schedule_with(4, &Settings::default(), &BTreeMap::new(), memory)
        };
        // Nothing of roomia runs: the first job starts although nothing is free.
        queue(&one, "first", "codex", &config)?;
        schedule(&one, Some(0))?;
        assert_eq!(one.read("first")?.status, Status::Running);

        queue(&two, "second", "codex", &config)?;
        let waits = format!(
            "waiting for memory: needs 1536 MB; largest reservation 1536 MB, job first (pid {})",
            one.read("first")?.pid
        );
        for free in [Some(3072 + 2 * 1536 - 1), None] {
            schedule(&two, free)?;
            let second = two.read("second")?;
            assert_eq!((second.status, second.chair), (Status::Queued, None));
            assert_eq!(second.phase(), Some(waits.as_str()));
        }
        // A learned peak replaces the default.
        for _ in 0..3 {
            admission_costs::record_agent(second.path(), "codex", 1000)?;
        }
        schedule(&two, Some(3072 + 1536 + 1100))?;
        let second = two.read("second")?;
        assert_eq!((second.status, second.phase()), (Status::Running, None));

        // An ended job gives its memory back, so the next one is the first again.
        one.finish("first", Ok(json!({"text": "done"})))?;
        two.finish("second", Ok(json!({"text": "done"})))?;
        queue(&two, "third", "claude", &config)?;
        schedule(&two, Some(0))?;
        assert_eq!(two.read("third")?.status, Status::Running);
        Ok(())
    }

    /// #431: what the first job already uses is missing from the available memory.
    #[test]
    fn a_job_starts_when_the_running_one_already_uses_its_reservation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        drop(jobs.lock()?);
        let config = Config::default();
        let schedule = |used: fn(&[u32]) -> BTreeMap<u32, u64>| {
            let mut memory = admission_memory(Some(3072 + 1536 + 536));
            if let Some(gate) = &mut memory.gate {
                gate.used = used;
            }
            jobs.schedule_with(4, &Settings::default(), &BTreeMap::new(), memory)
        };
        queue(&jobs, "first", "codex", &config)?;
        schedule(|_| BTreeMap::new())?;
        assert_eq!(jobs.read("first")?.status, Status::Running);
        queue(&jobs, "second", "codex", &config)?;
        schedule(|pids| pids.iter().map(|pid| (*pid, 999)).collect())?;
        assert_eq!(jobs.read("second")?.status, Status::Queued);
        schedule(|pids| pids.iter().map(|pid| (*pid, 1000)).collect())?;
        assert_eq!(jobs.read("second")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn a_broken_ledger_lets_one_job_of_the_room_run_at_a_time() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        drop(jobs.lock()?);
        // A file where the ledger folder should be.
        let ledger = admission::machine_dir().context("no state folder")?;
        fs::create_dir_all(ledger.parent().context("no parent")?)?;
        let _ = fs::remove_dir_all(&ledger);
        fs::write(&ledger, "")?;
        let config = Config::default();
        // A blocked job keeps a chair but runs nothing.
        blocked(&jobs, "held", 1)?;
        queue(&jobs, "aaa", "codex", &config)?;
        queue(&jobs, "bbb", "codex", &config)?;
        let schedule = || {
            let memory = admission_memory(Some(1 << 20));
            jobs.schedule_with(4, &Settings::default(), &BTreeMap::new(), memory)
        };
        schedule()?;
        assert_eq!(jobs.read("aaa")?.status, Status::Running);
        assert_eq!(jobs.read("bbb")?.status, Status::Queued);
        jobs.finish("aaa", Ok(json!({"text": "done"})))?;
        schedule()?;
        assert_eq!(jobs.read("bbb")?.status, Status::Running);
        fs::remove_file(&ledger)?;
        Ok(())
    }

    #[test]
    fn min_free_mem_reads_sizes_with_units() -> Result<()> {
        assert_eq!(
            RoomPolicy::parse("[room]\nmin_free_mem = \"4G\"\n")?.min_free_mem,
            Some(4 << 30)
        );
        assert_eq!(crate::call_policy::parse_memory("512MiB")?, 512 << 20);
        assert_eq!(crate::call_policy::parse_memory("1.5g")?, 3 << 29);
        assert!(RoomPolicy::parse("[room]\nmin_free_mem = \"4\"\n").is_err());
        assert!(RoomPolicy::parse("[room]\nmin_free_mem = 4\n").is_err());
        // Unset: a quarter of the RAM (nothing where RAM is unreadable); "0" is no limit.
        assert_eq!(
            RoomPolicy::parse("")?.min_free_mem,
            crate::platform::total_memory().map(crate::call_policy::auto_min_free_mem)
        );
        assert_eq!(
            RoomPolicy::parse("[room]\nmin_free_mem = \"0\"\n")?.min_free_mem,
            Some(0)
        );
        Ok(())
    }

    #[test]
    fn a_global_chair_cap_keeps_the_second_rooms_job_standing_until_the_first_finishes()
    -> Result<()> {
        let (first_dir, second_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (first, second) = (
            Room::init(first_dir.path())?,
            Room::init(second_dir.path())?,
        );
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        drop((one.lock()?, two.lock()?));
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let queue = |jobs: &Jobs, id: &str| {
            jobs.save(&Job::queued(id.into(), "codex", &config, "", process::id()))
        };
        queue(&one, "first")?;
        one.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(one.read("first")?.status, Status::Running);
        queue(&two, "second")?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);
        // Without the section, or for another agent, the room is not held back.
        two.schedule_with(4, &settings, &BTreeMap::new(), Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        let mut job = two.read("second")?;
        job.status = Status::Queued;
        job.chair = None;
        two.save(&job)?;
        let mut done = one.read("first")?;
        done.status = Status::Done;
        done.finished = Some(Utc::now());
        one.save(&done)?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn a_fallback_must_take_the_global_lock_before_claiming_a_capped_agent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Room::init(dir.path().join("first"))?;
        let second = Room::init(dir.path().join("second"))?;
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        fs::create_dir_all(&one.0)?;
        fs::create_dir_all(&two.0)?;
        let config = Config::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let mut job = Job::running("first".into(), "opencode", &config, "", process::id());
        job.chair = Some(1);
        one.save(&job)?;

        // Make the lock impossible to acquire. A fallback must not publish a seat without it.
        let lock_path = crate::state::base_path()?.join("rooms/.chairs.lock");
        fs::create_dir(&lock_path)?;
        assert!(one.attempt_with("first", "codex", &config, &caps).is_err());
        assert_eq!(one.read("first")?.agent, "opencode");
        fs::remove_dir(lock_path)?;

        assert_eq!(one.attempt_with("first", "codex", &config, &caps)?, Some(1));
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &Settings::default(), &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);
        Ok(())
    }

    #[test]
    fn a_cancelled_call_holds_its_global_chair_until_the_runner_finishes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let first = Room::init(dir.path().join("first"))?;
        let second = Room::init(dir.path().join("second"))?;
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        fs::create_dir_all(&one.0)?;
        fs::create_dir_all(&two.0)?;
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        let mut job = Job::running("first".into(), "codex", &config, "", process::id());
        job.chair = Some(1);
        one.save(&job)?;

        // Cancellation has been saved, but the runner has yet to reap its adapter.
        job.status = Status::Failed;
        job.error = Some("cancelled".into());
        job.finished = Some(Utc::now());
        job.stopping = true;
        one.save(&job)?;
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Queued);

        one.finish("first", Err(&anyhow::anyhow!("job cancelled")))?;
        assert_eq!(one.read("first")?.status, Status::Failed);
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }

    #[test]
    fn a_dead_process_in_another_room_does_not_hold_a_global_chair() -> Result<()> {
        let (first_dir, second_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let (first, second) = (
            Room::init(first_dir.path())?,
            Room::init(second_dir.path())?,
        );
        let (one, two) = (Jobs::new(&first), Jobs::new(&second));
        drop((one.lock()?, two.lock()?));
        let config = Config::default();
        let settings = Settings::default();
        let caps = BTreeMap::from([("codex".to_owned(), 1)]);
        // The other room's runner died while the job still says running.
        one.save(&Job::running(
            "ghost".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        let dead = u32::MAX - 1;
        let mut ghost = one.read("ghost")?;
        ghost.pid = dead;
        ghost.birth = None;
        one.save(&ghost)?;
        two.save(&Job::queued(
            "second".into(),
            "codex",
            &config,
            "",
            process::id(),
        ))?;
        two.schedule_with(4, &settings, &caps, Memory::default())?;
        assert_eq!(two.read("second")?.status, Status::Running);
        Ok(())
    }
}
