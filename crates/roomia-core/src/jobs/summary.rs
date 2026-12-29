use super::*;

#[derive(Default)]
pub struct JobPolls(pub(super) HashMap<String, PollSnapshot>);

#[derive(PartialEq, Eq)]
pub(super) struct PollSnapshot {
    pub(super) log: Option<(u64, Option<SystemTime>)>,
    pub(super) agent: String,
    pub(super) chair: Option<usize>,
    pub(super) progress_chars: usize,
}

#[derive(Clone, Deserialize)]
pub struct JobSummary {
    pub id: String,
    pub chair: Option<usize>,
    #[serde(default)]
    pub(crate) vacated_chairs: BTreeMap<usize, DateTime<Utc>>,
    pub agent: String,
    #[serde(default, deserialize_with = "crate::roles::deserialize_name")]
    pub role: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    pub status: Status,
    #[serde(default)]
    pub(crate) phase: Option<String>,
    #[serde(default)]
    pub waiting_on: Option<String>,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub(crate) background: Option<bool>,
    pub dismissed: Option<DateTime<Utc>>,
    pub estimate: Option<f64>,
    pub timeout_seconds: Option<f64>,
    pub(crate) pid: Option<u32>,
    pub(crate) birth: Option<u64>,
    #[serde(default)]
    pub(crate) boot: Option<u64>,
    #[serde(default)]
    pub(crate) handoff: bool,
    #[serde(default)]
    pub(crate) merge_started: Option<DateTime<Utc>>,
    /// Read loosely (any JSON) so an odd value never hides the job; only the estimator uses
    /// them, to tell clean finished jobs from dirty ones and to group by effort.
    #[serde(default)]
    pub(crate) effort: Option<Value>,
    #[serde(default)]
    pub(crate) error: Option<Value>,
    #[serde(default)]
    pub(crate) merge: Option<Value>,
    #[serde(default)]
    pub(crate) chair_freed: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) stopping: bool,
    #[serde(default)]
    pub conversation: Option<Conversation>,
    /// The agent stopped and its provisional result can be read, by the rule of
    /// `Job::readable_provisional`. Until `statusline_job` applies that rule, only whether the
    /// record has one.
    #[serde(default, deserialize_with = "deserialize_is_object")]
    pub provisional: bool,
    /// The job is done and its work reached the room branch, by the rule of
    /// `Job::landing_commit`. Set by `statusline_job`.
    #[serde(skip)]
    pub landed: bool,
}

/// Whether the value is an object. Any other JSON reads as false, so it never hides the job.
fn deserialize_is_object<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<bool, D::Error> {
    Value::deserialize(deserializer).map(|value| value.is_object())
}

/// The one rule for a landing, shared by [`Job`] and [`JobSummary`]: see
/// [`Job::landing_commit`].
pub(super) fn landing_commit(merge: &Value) -> Option<String> {
    if let Some(landing) = crate::landed_outside::recorded(merge) {
        return Some(landing.commit);
    }
    let to = merge["to"].as_str()?;
    (merge["from"].as_str() != Some(to)).then(|| to.to_owned())
}

/// The one rule for when a provisional result can be read, shared by [`Job`] and
/// [`JobSummary`]: see [`Job::readable_provisional`].
pub(super) fn provisional_readable(status: Status, stopping: bool) -> bool {
    matches!(status, Status::Running | Status::Waiting | Status::Merging) && !stopping
}

/// The one rule for an unread result, shared by [`Job`] and [`JobSummary`]: a finished
/// background job nobody has seen or dismissed. There is no age cutoff: a result stays unread
/// until it is seen, so the status line, the room view and the `max_unread` gate agree.
pub(super) fn is_unread(
    background: Option<bool>,
    status: Status,
    finished: Option<DateTime<Utc>>,
    seen_at: Option<DateTime<Utc>>,
    dismissed: Option<DateTime<Utc>>,
) -> bool {
    background != Some(false)
        && !status.pending()
        && finished.is_some()
        && seen_at.is_none()
        && dismissed.is_none()
}

pub(super) fn owed_line(jobs: &[JobSummary], now: DateTime<Utc>) -> Option<String> {
    let mut oldest = Vec::with_capacity(OWED_IDS + 1);
    let mut count = 0;
    let mut failed = 0;
    for job in jobs {
        let Some(finished) = job.finished else {
            continue;
        };
        if !job.unread_at(now) {
            continue;
        }
        let failure = matches!(
            job.status,
            Status::Failed | Status::Timeout | Status::LimitHit | Status::Blocked
        );
        count += 1;
        failed += usize::from(failure);
        oldest.push((finished, job.id.as_str()));
        oldest.sort_unstable();
        oldest.truncate(OWED_IDS);
    }
    let (time, _) = oldest.first()?;
    let age = (now - *time).num_minutes().max(0);
    let ids = oldest
        .iter()
        .map(|(_, id)| *id)
        .collect::<Vec<_>>()
        .join(",");
    let more = if count > oldest.len() { ",…" } else { "" };
    let failed = if failed > 0 {
        format!(", {failed} failed")
    } else {
        String::new()
    };
    Some(format!(
        "{count} unread ({ids}{more}), oldest {age}m{failed}"
    ))
}

pub(super) fn active_phase(status: Status, phase: Option<&str>) -> Option<&str> {
    phase.filter(|_| {
        matches!(
            status,
            Status::Queued | Status::Running | Status::Review | Status::Merging
        )
    })
}

impl JobSummary {
    /// `birth` as this boot reads it.
    fn birth_here(&self) -> Option<u64> {
        birth_here(self.birth, self.boot)
    }

    pub fn phase(&self) -> Option<&str> {
        active_phase(self.status, self.phase.as_deref())
    }

    pub fn unread_finish(&self) -> bool {
        self.unread_at(Utc::now())
    }

    fn unread_at(&self, _now: DateTime<Utc>) -> bool {
        is_unread(
            self.background,
            self.status,
            self.finished,
            self.seen_at,
            self.dismissed,
        )
    }

    pub fn elapsed(&self, now: DateTime<Utc>) -> i64 {
        elapsed(
            self.status,
            self.started,
            self.finished,
            self.merge_started,
            now,
        )
    }

    /// Status line order: running, then queued (oldest first), then the most recently finished.
    pub fn display_key(&self) -> (u8, Option<DateTime<Utc>>, std::cmp::Reverse<DateTime<Utc>>) {
        (
            self.status.display_order(),
            (self.status == Status::Queued).then_some(self.started),
            std::cmp::Reverse(self.finished.unwrap_or(self.started)),
        )
    }

    pub fn marker(&self) -> String {
        match (self.chair, self.status) {
            (_, Status::Queued) => "Q".into(),
            (Some(chair), status) => status.marker(chair),
            (None, status) => status.label(None),
        }
    }

    pub fn holds_conversation_chair(&self) -> bool {
        self.conversation.is_some()
            && self.chair.is_some()
            && self.dismissed.is_none()
            && self.chair_freed.is_none()
            && !self.stopping
    }
}

#[derive(Default)]
pub(super) struct ChairAssignments<'a>(HashMap<usize, (bool, DateTime<Utc>, &'a str, bool)>);

impl<'a> ChairAssignments<'a> {
    pub(super) fn record(
        &mut self,
        id: &'a str,
        chair: Option<usize>,
        holds_conversation: bool,
        started: DateTime<Utc>,
        vacated: &BTreeMap<usize, DateTime<Utc>>,
    ) {
        for (&chair, &started) in vacated {
            self.update(chair, (false, started, id, false));
        }
        if let Some(chair) = chair {
            self.update(chair, (holds_conversation, started, id, true));
        }
    }

    fn update(&mut self, chair: usize, assignment: (bool, DateTime<Utc>, &'a str, bool)) {
        let current = self.0.entry(chair).or_insert(assignment);
        *current = (*current).max(assignment);
    }

    pub(super) fn current(&self, chair: usize) -> Option<&'a str> {
        self.0
            .get(&chair)
            .and_then(|&(_, _, id, current)| current.then_some(id))
    }

    pub(super) fn shows(
        &self,
        id: &str,
        chair: Option<usize>,
        status: Status,
        handoff: bool,
    ) -> bool {
        // Keep older merging records visible even if their chair was already reused.
        if matches!(status, Status::Review | Status::Merging) {
            return true;
        }
        match chair {
            Some(chair) => self.current(chair) == Some(id),
            None => status.pending() || handoff,
        }
    }
}

pub fn retain_chair_markers(jobs: &mut Vec<JobSummary>) {
    let mut assignments = ChairAssignments::default();
    for job in jobs.iter() {
        assignments.record(
            &job.id,
            job.chair,
            job.holds_conversation_chair(),
            job.started,
            &job.vacated_chairs,
        );
    }
    let hidden: HashSet<_> = jobs
        .iter()
        .filter(|job| !assignments.shows(&job.id, job.chair, job.status, job.handoff))
        .map(|job| job.id.clone())
        .collect();
    jobs.retain(|job| !hidden.contains(&job.id));
}

/// Read the records without locking jobs or opening their logs.
pub fn statusline_jobs(room: &Path) -> Vec<JobSummary> {
    let mut jobs: Vec<JobSummary> = fs::read_dir(room.join("jobs"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.path().extension().is_some_and(|ext| ext == "json")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .filter_map(|entry| statusline_job(room, &entry.path()))
        .collect();
    jobs.sort_unstable_by_key(JobSummary::display_key);
    jobs
}

/// The provider session ids `room`'s jobs ran in, with those its agents continue from
/// (`sessions.json`). Takes no lock; a record that cannot be read is left out.
pub fn session_ids(room: &Path) -> BTreeSet<String> {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        session: Option<String>,
    }
    let mut ids: BTreeSet<String> = fs::read(room.join("sessions.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(&bytes).ok())
        .into_iter()
        .flat_map(BTreeMap::into_values)
        .collect();
    ids.extend(
        fs::read_dir(room.join("jobs"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| {
                let saved: Saved = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
                saved.session
            }),
    );
    ids
}

/// One record as [`statusline_jobs`] lists it.
pub(super) fn statusline_job(room: &Path, path: &Path) -> Option<JobSummary> {
    let read = || -> Result<JobSummary> {
        let job: JobSummary = serde_json::from_slice(&fs::read(path)?)?;
        ensure!(
            path.file_stem() == Some(OsStr::new(&job.id)),
            "job record does not match filename"
        );
        Ok(job)
    };
    let mut job = match read() {
        Ok(job) => job,
        Err(_) => {
            warn_corrupt(path, None, "invalid or unreadable job record");
            return None;
        }
    };
    job.role = job.role.filter(|role| crate::roles::valid_name(role));
    if !listable(&job.id, &job.agent) {
        return None;
    }
    if job.status == Status::Handoff {
        job.handoff = true;
        if let Some(finished) =
            handoff_finished(&handoff_path(room, &job.id, "result.md"), job.started)
        {
            job.finished = Some(finished);
            job.status = Status::Done;
        } else if Utc::now() - job.started > HANDOFF_TTL {
            job.finished = Some(Utc::now());
            job.status = Status::Failed;
        }
    } else if (job.status.seated() || job.status == Status::Queued)
        && job
            .pid
            .is_some_and(|pid| !runner_alive(&room.join("jobs"), &job.id, pid, job.birth_here()))
    {
        let now = Utc::now();
        if job.waiting_on.take().is_some() || job.status == Status::Queued {
            job.started = now;
        }
        job.finished = Some(now);
        job.status = Status::Failed;
    } else if job.status == Status::Merging
        && job
            .pid
            .is_some_and(|pid| !runner_alive(&room.join("jobs"), &job.id, pid, job.birth_here()))
    {
        // Same rule as `project`: the merging process died.
        let now = Utc::now();
        if let Some(merging) = job.merge_started.take() {
            job.started += (now - merging).max(chrono::Duration::zero());
        }
        job.finished = Some(now);
        job.status = Status::Blocked;
    }
    // After the status is settled: a job whose process died is not provisional any more.
    job.provisional &= provisional_readable(job.status, job.stopping);
    job.landed =
        job.status == Status::Done && job.merge.as_ref().and_then(landing_commit).is_some();
    Some(job)
}

/// Whether a record's id and agent name are valid enough to list it.
pub(super) fn listable(id: &str, agent: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && valid_agent_name(agent)
}

/// The runner process id of every live job of `room`: a job seated (running or waiting) or in
/// the merge queue, as its record names it. A runner whose process is gone is left out:
/// [`statusline_jobs`] already projects such a record to `Failed` or `Blocked`, so it never
/// reaches here.
pub fn running_runners(room: &Path) -> Vec<u32> {
    statusline_jobs(room)
        .into_iter()
        .filter(|job| job.status.seated() || job.status == Status::Merging)
        .filter_map(|job| job.pid)
        .collect()
}

/// The file a brief asks the agent to write, such as `docs/review.md` in
/// "write to docs/review.md". Only a word that looks like a path counts.
pub fn brief_output_path(task: &str) -> Option<&str> {
    // ASCII lowercase keeps byte offsets valid for slicing `task`.
    let lower = task.to_ascii_lowercase();
    [
        "write to ",
        "save to ",
        "output to ",
        "write it to ",
        "put it in ",
    ]
    .iter()
    .filter_map(|cue| lower.find(cue).map(|at| at + cue.len()))
    .filter_map(|at| {
        task[at..].split_whitespace().next().map(|word| {
            word.trim_start_matches(|c: char| "`'\"(".contains(c))
                .trim_end_matches(|c: char| "`'\".,;:)".contains(c))
        })
    })
    .find(|path| path.contains('/') || path.contains('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_chair_six_removes_its_marker_and_preserves_job_history() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        fs::write(room.path().join("room.toml"), "[room]\nchairs = 6\n")?;
        let capacity = RoomPolicy::load(room.path())?.chairs;
        let jobs = Jobs::new(&room);
        let _lock = jobs.lock()?;
        let config = Config::default();
        let mut done = Job::running("old06".into(), "claude", &config, "", process::id());
        done.chair = Some(6);
        done.started -= chrono::TimeDelta::minutes(1);
        done.finished = Some(Utc::now());
        done.status = Status::Done;
        done.background = Some(true);
        jobs.save(&done)?;
        assert_eq!(jobs.resolve("6F")?, "old06");
        // `job log` and `merge review` keep the chair's hint, not "no job matches".
        let hint = jobs.resolve_job_id("6").unwrap_err().to_string();
        assert!(hint.contains("use 6F"), "{hint}");

        for chair in 1..=5 {
            let name = format!("codex{chair}");
            let mut job = Job::running(name.clone(), &name, &config, "", process::id());
            job.chair = Some(chair);
            jobs.save(&job)?;
        }
        let next = Job::queued("new06".into(), "claude", &config, "", process::id());
        jobs.save(&next)?;
        jobs.schedule(capacity, &Settings::default())?;
        assert_eq!(jobs.resolve("6")?, "new06");
        assert!(
            jobs.resolve("6F")
                .unwrap_err()
                .to_string()
                .contains("use 6")
        );
        assert_eq!(jobs.resolve("old06")?, "old06");
        assert!(!jobs.listed()?.iter().any(|job| job.id == "old06"));

        let mut numeric = Job::running("00006".into(), "agy", &config, "", process::id());
        numeric.status = Status::Failed;
        jobs.save(&numeric)?;
        let ambiguous = jobs.resolve("00006").unwrap_err().to_string();
        assert!(ambiguous.contains("chair 00006") && ambiguous.contains("id 00006"));
        assert_eq!(jobs.resolve("chair 00006")?, "new06");
        assert_eq!(jobs.resolve("id 00006")?, "00006");
        drop(_lock);
        let (_, unread) = jobs.overview_with_unread()?;
        assert_eq!(unread.len(), 1);
        assert_eq!(unread[0]["id"], "old06");
        let mut seen = jobs.read("old06")?;
        seen.seen_at = Some(Utc::now());
        jobs.save(&seen)?;
        assert!(jobs.overview_with_unread()?.1.is_empty());
        jobs.unsee(&["old06".to_owned()])?;
        assert_eq!(jobs.overview_with_unread()?.1.len(), 1);
        jobs.mark_seen_for(&["old06".to_owned()], false)?;
        assert_eq!(jobs.overview_with_unread()?.1.len(), 1);
        jobs.mark_seen_for(&["old06".to_owned()], true)?;
        assert!(jobs.overview_with_unread()?.1.is_empty());
        Ok(())
    }

    #[test]
    fn owed_counts_each_unread_job_once_and_limits_the_ids() -> Result<()> {
        let now = Utc::now();
        let job = |id: &str, status: &str, minutes: i64, seen: bool, background: bool| {
            serde_json::from_value(json!({
                "id": id, "agent": "codex", "status": status, "started": now,
                "finished": now - chrono::TimeDelta::minutes(minutes),
                "seen_at": seen.then_some(now), "background": background,
            }))
        };
        let jobs = [
            job("old", "done", 10, false, true)?,
            job("failed", "failed", 9, false, true)?,
            job("third", "done", 8, false, true)?,
            job("newfail", "failed", 1, false, true)?,
            job("fresh", "done", 4, false, true)?,
            job("read", "failed", 15, true, true)?,
            job("sync", "failed", 15, false, false)?,
            job("pending", "queued", 15, false, true)?,
        ];
        assert_eq!(
            owed_line(&jobs, now).as_deref(),
            Some("5 unread (old,failed,third,…), oldest 10m, 2 failed")
        );
        assert_eq!(owed_line(&jobs[5..], now), None);
        Ok(())
    }

    /// Issue 108: a merging record that still names its chair (a retry by an older roomia) was
    /// hidden once a later job used and left that chair, so readers lost a job on its way to
    /// the branch.
    #[test]
    fn a_merging_job_stays_listed_when_its_old_chair_was_reused() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        seated(&jobs, "retry", 1)?;
        let mut retry = jobs.read("retry")?;
        retry.status = Status::Merging;
        retry.merge_started = Some(Utc::now());
        jobs.save(&retry)?;
        seated(&jobs, "later", 1)?;
        jobs.enter_merge("later")?;
        let mut later = jobs.read("later")?;
        later.status = Status::Done;
        later.merge_started = None;
        jobs.save(&later)?;
        let ids: Vec<String> = Jobs::visible(jobs.records()?)
            .into_iter()
            .map(|job| job.id)
            .collect();
        assert!(ids.contains(&"retry".to_owned()), "{ids:?}");
        Ok(())
    }

    #[test]
    fn a_stale_statusline_snapshot_cannot_restore_a_finished_sync_jobs_seat() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path().join("room"))?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        jobs.save(&Job::running(
            "sync".into(),
            "codex",
            &Config::default(),
            "",
            process::id(),
        ))?;
        let snapshot = statusline_jobs(room.path());
        assert_eq!(snapshot[0].status, Status::Running);

        jobs.finish("sync", Ok(json!({"text": "done"})))?;
        assert_eq!(jobs.read("sync")?.status, Status::Done);
        assert_eq!(registry::seated_elsewhere(dir.path(), "codex"), 0);
        registry::register_pending(room.path(), &snapshot, Utc::now());
        assert_eq!(registry::seated_elsewhere(dir.path(), "codex"), 0);
        let later = Utc::now() + chrono::TimeDelta::days(1);
        assert!(registry::other_rooms(dir.path(), later, |_| chrono::TimeDelta::zero()).is_empty());
        Ok(())
    }

    #[test]
    fn a_result_unseen_for_two_days_stays_unread_and_is_labelled_old() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        let config = Config::default();
        let now = Utc::now();
        let finished = |id: &str, ago: chrono::TimeDelta| {
            let mut job = Job::running(id.into(), "claude", &config, "task", u32::MAX);
            job.status = Status::Done;
            job.background = Some(true);
            job.started = now - ago - chrono::TimeDelta::minutes(1);
            job.finished = Some(now - ago);
            job
        };
        let old = finished("old01", chrono::TimeDelta::days(2));
        let fresh = finished("new01", chrono::TimeDelta::hours(1));
        assert!(old.unread_at(now));
        assert!(fresh.unread_at(now));
        let mut seen = finished("seen1", chrono::TimeDelta::days(2));
        seen.seen_at = Some(now);
        assert!(!seen.unread_at(now));

        let summaries = [&old, &fresh]
            .into_iter()
            .map(|job| -> Result<JobSummary> {
                Ok(serde_json::from_value(serde_json::to_value(job)?)?)
            })
            .collect::<Result<Vec<_>>>()?;
        assert!(summaries.iter().all(JobSummary::unread_finish));
        let line = owed_line(&summaries, now).context("missing owed line")?;
        assert!(line.starts_with("2 unread (old01,new01)"), "{line}");

        let records = [old.clone(), fresh.clone()];
        let unread = Jobs::unread_jobs(&records, now);
        assert_eq!(unread.len(), 2);

        fs::create_dir_all(&jobs.0)?;
        jobs.save(&old)?;
        jobs.save(&fresh)?;
        let views = crate::view::unread_jobs(
            &room,
            &crate::view::Options {
                now,
                mode: crate::view::Mode::ReadOnly,
                progress_bytes: 0,
            },
        )?;
        let entries: Vec<_> = views
            .iter()
            .map(|view| (view.id.as_str(), crate::view::json::unread_entry(view, now)))
            .collect();
        assert_eq!(entries.len(), 2);
        for (id, entry) in entries {
            match id {
                "old01" => assert_eq!(entry["old"], true),
                _ => assert!(entry.get("old").is_none(), "{entry}"),
            }
        }
        Ok(())
    }
}
