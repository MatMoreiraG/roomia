use super::*;

/// What the event log holds for the leader past its cursor, see [`Jobs::inbox`].
#[derive(Debug, Default)]
pub struct Inbox {
    /// The last `seq` delivered to the leader.
    pub cursor: u64,
    /// The highest `seq` after the cursor, or the cursor when there is none: delivering this
    /// inbox moves the cursor here.
    pub last_seq: u64,
    /// Events the leader still needs, oldest first.
    pub unread: Vec<events::Event>,
    /// Jobs with an event after the cursor whose result the leader already read.
    pub already_delivered: Vec<String>,
}

/// The last successful channel poll and the jobs that can change without a record write.
#[derive(Default)]
pub struct InboxPoll {
    stamp: Option<InboxStamp>,
    watched: Vec<Job>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct InboxStamp {
    jobs_modified: Option<SystemTime>,
    log_len: Option<u64>,
    cursor_modified: Option<SystemTime>,
}

impl Inbox {
    /// One footer line for a tool reply while events are unread: how many, the first few,
    /// the oldest age and the last `seq`.
    pub fn footer(&self, now: DateTime<Utc>) -> Option<String> {
        let oldest = self
            .unread
            .iter()
            .map(|event| event.finished.unwrap_or(event.at))
            .min()?;
        let count = self.unread.len();
        let mut shown: Vec<String> = self
            .unread
            .iter()
            .take(OWED_IDS)
            .map(|event| match (&event.job, &event.status) {
                (Some(id), Some(status)) => format!("{id} {status}"),
                _ => format!(
                    "{} {}",
                    event.kind.name(),
                    event.agent.as_deref().unwrap_or_default()
                ),
            })
            .collect();
        if count > shown.len() {
            shown.push("…".into());
        }
        let age = (now - oldest).num_minutes().max(0);
        let failed = self
            .unread
            .iter()
            .filter(|event| matches!(event.kind, events::Kind::Failed | events::Kind::Blocked))
            .count();
        let failed = if failed > 0 {
            format!(", {failed} failed")
        } else {
            String::new()
        };
        Some(format!(
            "{count} unread ({}), oldest {age}m{failed}, last seq {}. Call inbox.",
            shown.join(", "),
            self.last_seq
        ))
    }
}

pub(crate) struct JobSnapshot {
    pub visible: Vec<Job>,
    pub unread: Vec<Job>,
    pub chair_results: Vec<Job>,
    pub merges: crate::merge_queue::MergeRecords,
}

impl Jobs {
    /// Unread background results, including jobs whose chair was reused.
    pub fn owed(&self) -> Option<String> {
        let room = self.0.parent()?;
        owed_line(&statusline_jobs(room), Utc::now())
    }

    /// Log the end of every job that should have an event and has none yet: finishes a save
    /// missed (records from before the log, or written by an older binary) and handoffs and
    /// dead runners that only reconciling persists. With `wait` false it gives up at once when
    /// another process holds the jobs lock; the next call catches up.
    pub fn sync_events(&self, wait: bool) -> Result<()> {
        self.sync_event_jobs(wait).map(|_| ())
    }

    // None means the jobs lock was busy and reconciliation should be retried.
    fn sync_event_jobs(&self, wait: bool) -> Result<Option<Vec<Job>>> {
        let Some(room) = self.0.parent() else {
            return Ok(Some(Vec::new()));
        };
        if !self.0.is_dir() {
            return Ok(Some(Vec::new()));
        }
        let lock = roomia_platform::fs::open_dir_lock(&self.0)?;
        if wait {
            lock.lock_file()?;
        } else if lock.try_lock_file().is_err() {
            return Ok(None);
        }
        let _lock = UnlockOnDrop(lock);
        let jobs = self.refreshed()?;
        let mut found: Vec<_> = jobs.iter().filter_map(Job::event).collect();
        // Older finishes first, so `seq` follows finish order.
        found.sort_by(|a, b| a.finished.cmp(&b.finished).then_with(|| a.job.cmp(&b.job)));
        events::append_fenced(room, &self.1, found)?;
        Ok(Some(jobs))
    }

    /// The leader's inbox: the logged events after its cursor, split into those it still needs
    /// and job events whose result it already read (job_result, job_dismiss, or its
    /// own cancel). The unread rule is the one of the unread list.
    pub fn inbox(&self, wait: bool) -> Result<Inbox> {
        let jobs = self.sync_event_jobs(wait)?;
        self.read_inbox(jobs.as_deref())
    }

    /// Refresh an inbox for the channel when records, the log or the leader cursor change.
    pub fn poll_inbox(&self, poll: &mut InboxPoll) -> Result<Option<Inbox>> {
        let room = self.0.parent().context("missing room")?;
        let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
        let stamp = InboxStamp {
            jobs_modified: modified(&self.0),
            log_len: fs::metadata(events::log_path(room))
                .ok()
                .map(|meta| meta.len()),
            cursor_modified: modified(&events::cursor_path(room)),
        };
        let now = Utc::now();
        if poll.stamp == Some(stamp)
            && !poll
                .watched
                .iter_mut()
                .any(|job| project(job, &self.0, now))
        {
            return Ok(None);
        }
        // Sample before reading so a concurrent write is picked up on the next poll.
        poll.stamp = None;
        let Some(jobs) = self.sync_event_jobs(false)? else {
            return Err(io::Error::from(io::ErrorKind::WouldBlock).into());
        };
        let inbox = self.read_inbox(Some(&jobs))?;
        poll.watched = jobs
            .into_iter()
            .filter(|job| {
                job.status.pending()
                    || job.stopping
                    || (job.status == Status::Blocked && job.merge.is_some() && !job.merge_landed())
            })
            .collect();
        poll.stamp = Some(stamp);
        Ok(Some(inbox))
    }

    /// `jobs` are the records the caller just reconciled; `None` when the jobs lock was busy,
    /// which reads them here.
    fn read_inbox(&self, jobs: Option<&[Job]>) -> Result<Inbox> {
        let room = self.0.parent().context("missing room")?;
        let summaries = match jobs {
            Some(_) => Vec::new(),
            None => statusline_jobs(room),
        };
        let loaded: Option<HashMap<&str, &Job>> =
            jobs.map(|jobs| jobs.iter().map(|job| (job.id.as_str(), job)).collect());
        // The finish time of job `id` when its result is unread.
        let unread = |id: &str| -> Option<Option<DateTime<Utc>>> {
            let summary = |job: &JobSummary| job.unread_finish().then_some(job.finished);
            let Some(loaded) = &loaded else {
                return summaries.iter().find(|job| job.id == id).and_then(summary);
            };
            if let Some(job) = loaded.get(id) {
                return (listable(&job.id, &job.agent) && job.unread_at(Utc::now()))
                    .then_some(job.finished);
            }
            // A record only the looser `JobSummary` can parse still counts.
            let path = self.path(id, "json").ok()?;
            fs::symlink_metadata(&path)
                .ok()
                .filter(|meta| meta.is_file())?;
            statusline_job(room, &path).as_ref().and_then(summary)
        };
        let cursor = events::cursor(room);
        let mut inbox = Inbox {
            cursor,
            last_seq: cursor,
            ..Inbox::default()
        };
        for event in events::load(room) {
            if event.seq <= cursor {
                continue;
            }
            inbox.last_seq = inbox.last_seq.max(event.seq);
            // A review request or a provisional result the job has moved past is dropped.
            if matches!(event.kind, events::Kind::Review | events::Kind::Provisional) {
                if event
                    .job
                    .as_deref()
                    .and_then(|id| match &loaded {
                        Some(loaded) => loaded.get(id).and_then(|job| job.event()),
                        None => self.read(id).ok().and_then(|job| job.event()),
                    })
                    .is_some_and(|current| current.key == event.key)
                {
                    inbox.unread.push(event);
                }
                continue;
            }
            match &event.job {
                Some(id) if unread(id) != Some(event.finished) => {
                    if !inbox.already_delivered.contains(id) {
                        inbox.already_delivered.push(id.clone());
                    }
                }
                _ => inbox.unread.push(event),
            }
        }
        Ok(inbox)
    }

    /// Diff stat and merge check counts for a finished job, used by full-verbosity notices.
    pub fn notice_details(&self, id: &str) -> (Option<String>, Option<String>) {
        let Ok(job) = self.read(id) else {
            return (None, None);
        };
        let diff_stat = job
            .work
            .as_ref()
            .map(|work| work.diff_stat.trim())
            .filter(|stat| !stat.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                job.changes
                    .as_deref()
                    .map(str::trim)
                    .filter(|changes| !changes.is_empty())
                    .map(|changes| events::first_line(changes, 120))
            });
        let check_counts = job
            .merge
            .as_ref()
            .and_then(|value| {
                serde_json::from_value::<crate::merge_queue::MergeOutcome>(value.clone()).ok()
            })
            .and_then(|outcome| outcome.counts);
        (diff_stat, check_counts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_goes_to_the_leader_and_a_rejection_offers_next_steps() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        let id = "nx001";
        let pending = stopped_agent(&room, &jobs, id, true)?;
        jobs.save_merge_result(id, json!({"agent": "codex"}))?;
        jobs.enter_merge(id)?;
        assert!(jobs.request_merge_review(id, &pending, None)?);
        crate::leader_mail::read_text(room.path())?;
        let state = |jobs: &Jobs| -> Result<ReviewState> {
            let record = fs::read(jobs.path(id, "json")?)?;
            review_state(&record, jobs.read(id)?.status).context("state")
        };

        assert!(
            jobs.choose_next_step(&room, id, NextStep::Redo).is_err(),
            "nothing was rejected yet"
        );
        jobs.ask_leader_review(&room, id, "check the\nseed")?;
        let mail = crate::leader_mail::read_text(room.path())?;
        assert!(
            mail.contains("The user asks you to review job nx001"),
            "{mail}"
        );
        assert!(mail.contains("Their reason: check the seed"), "{mail}");
        assert!(state(&jobs)?.asked_leader);
        assert!(jobs.ask_leader_review(&room, id, "").is_err());

        let reply = jobs.reject_review_by(&room, Reviewer::User, id, "no tests")?;
        assert_eq!(reply["next_steps"].as_array().context("steps")?.len(), 5);
        assert_eq!(state(&jobs)?.rejected_by, Some(Reviewer::User));
        crate::leader_mail::read_text(room.path())?;

        jobs.choose_next_step(&room, id, NextStep::Later)?;
        assert!(!crate::leader_mail::has_unread(room.path()));
        jobs.choose_next_step(&room, id, NextStep::Redo)?;
        let mail = crate::leader_mail::read_text(room.path())?;
        assert!(mail.contains("call_agent codex with from_saved"), "{mail}");
        assert!(mail.contains("Notes: no tests"), "{mail}");
        assert_eq!(state(&jobs)?.next_step, Some(NextStep::Redo));
        assert!(jobs.choose_next_step(&room, id, NextStep::Effort).is_err());

        assert_eq!(reviewed::next_steps(id, "codex", Reviewer::Leader).len(), 4);
        Ok(())
    }

    #[test]
    fn a_job_the_leader_waits_on_logs_no_provisional_notice() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (room, _state) = review_room(&temp)?;
        let jobs = Jobs::new(&room);
        stopped_agent(&room, &jobs, "pv002", false)?;
        assert!(jobs.inbox(true)?.unread.is_empty());
        assert!(!crate::leader_mail::has_unread(room.path()));
        assert_eq!(
            jobs.peek_result_with_note("pv002", None)?["provisional"],
            true
        );
        Ok(())
    }
}
