use super::*;

/// The job records [`Jobs::snapshot`] last parsed, by jobs folder and id, so a long-lived reader
/// of a large room parses only the records whose files changed.
type ParsedRecords = HashMap<String, (FileStamp, Job)>;

static PARSED: LazyLock<Mutex<HashMap<PathBuf, ParsedRecords>>> = LazyLock::new(Mutex::default);

/// Modification time, size and inode. Records are replaced by rename, which changes the inode.
type FileStamp = (SystemTime, u64, u64);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::symlink_metadata(path)
        .ok()
        .filter(|meta| meta.is_file())?;
    #[cfg(unix)]
    let inode = std::os::unix::fs::MetadataExt::ino(&meta);
    #[cfg(not(unix))]
    let inode = 0;
    Some((meta.modified().ok()?, meta.len(), inode))
}

impl Jobs {
    /// Release snapshots from all rooms. Drop the records outside the lock.
    pub fn clear_record_cache() {
        let mut parsed = PARSED.lock().unwrap_or_else(PoisonError::into_inner);
        let records = std::mem::take(&mut *parsed);
        drop(parsed);
        drop(records);
    }

    pub fn new(room: &Room) -> Self {
        Self(room.path().join("jobs"), room.fence())
    }

    /// An unfenced handle on a jobs directory the caller has just resolved, for short reads
    /// that hold no path across a move, and for tests that have no room.
    pub(super) fn at(path: PathBuf) -> Self {
        Self(path, RoomFence::default())
    }

    pub(super) fn lock(&self) -> Result<UnlockOnDrop> {
        let lock = UnlockOnDrop(self.open_directory()?);
        lock.0.lock_file()?;
        // A managed rename needs this lock, so it waits; an external move does not. Check the
        // path again now that the lock is held, since records are written by path.
        self.check_fence()?;
        Ok(lock)
    }

    /// Runs `step` under the jobs lock, so that it cannot interleave with a change to a job
    /// record such as [`Jobs::close_merge`].
    pub(crate) fn locked<T>(&self, step: impl FnOnce() -> Result<T>) -> Result<T> {
        let _lock = self.lock()?;
        step()
    }

    /// Open (creating it if needed) the jobs directory. A fenced handle opens it relative to
    /// the verified room directory, so the lock it takes is always the fenced room's.
    pub(super) fn open_directory(&self) -> Result<File> {
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        if let (Some(room), Some(name)) = (self.0.parent(), self.0.file_name())
            && let Some(handle) = self.1.open(room)?
        {
            return crate::room::open_child_directory(&handle, name);
        }
        // The job logs hold raw provider output: the folder is private to the user.
        roomia_platform::fs::create_private_dir(&self.0)?;
        Ok(roomia_platform::fs::open_dir_lock(&self.0)?)
    }

    /// Refuse to write when the room path now names another directory or another room UUID
    /// than the one this handle was made for.
    fn check_fence(&self) -> Result<()> {
        match self.0.parent() {
            Some(room) => self.1.check(room),
            None => Ok(()),
        }
    }

    pub(crate) fn path(&self, id: &str, extension: &str) -> Result<PathBuf> {
        ensure!(
            !id.is_empty()
                && id.len() <= 100
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "invalid job id"
        );
        Ok(self.0.join(format!("{id}.{extension}")))
    }

    pub(super) fn read(&self, id: &str) -> Result<Job> {
        let path = self.path(id, "json")?;
        ensure!(
            fs::symlink_metadata(&path)?.is_file(),
            "job record must be a regular file"
        );
        let job: Job =
            serde_json::from_slice(&fs::read(&path).with_context(|| format!("reading job {id}"))?)?;
        ensure!(job.id == id, "job record does not match {id}");
        Ok(job)
    }

    pub(super) fn save(&self, job: &Job) -> Result<()> {
        self.check_fence()?;
        atomic_write_private(
            &self.path(&job.id, "json")?,
            &serde_json::to_vec_pretty(job)?,
        )?;
        self.sync_reservation(job);
        if let Some(room) = self.0.parent() {
            // Best effort: the status lines of other rooms read this registry.
            let _ = registry::record(room, &[job.registry_event()], Utc::now());
            // Best effort too: `sync_events` logs a finish this misses.
            if let Some(event) = job.event() {
                let _ = events::append_fenced(room, &self.1, [event]);
            }
        }
        Ok(())
    }

    // The caller holds the jobs lock and passes the ID it just reserved.
    pub(super) fn discard_start(&self, id: &str, mut error: anyhow::Error) -> anyhow::Error {
        self.release_memory(id);
        for extension in ["json", "run"] {
            if let Err(cleanup) = fs::remove_file(self.0.join(format!("{id}.{extension}")))
                && cleanup.kind() != io::ErrorKind::NotFound
            {
                error = error.context(format!("could not remove {id}.{extension}: {cleanup:#}"));
            }
        }
        // A handed-off runner's scoped liveness file is named `<id>.handoff-<pid>`.
        if let Ok(entries) = fs::read_dir(&self.0) {
            let prefix = format!("{id}.handoff-");
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
                    && let Err(cleanup) = fs::remove_file(entry.path())
                    && cleanup.kind() != io::ErrorKind::NotFound
                {
                    error = error.context(format!(
                        "could not remove {}: {cleanup:#}",
                        entry.path().display()
                    ));
                }
            }
        }
        if let Some(room) = self.0.parent() {
            let event = registry::Event {
                id,
                process: None,
                seated: None,
                finished: None,
            };
            let _ = registry::record(room, &[event], Utc::now());
        }
        error
    }

    pub(crate) fn register_pending(room: &Path, snapshot: &[JobSummary], now: DateTime<Utc>) {
        let mut pending = snapshot
            .iter()
            .filter(|job| {
                job.status.seated()
                    || job.status == Status::Queued
                    || (job.status == Status::Merging && job.phase.is_some())
                    || (job.status == Status::Review && job.chair.is_some() && job.phase.is_some())
            })
            .peekable();
        if pending.peek().is_none() {
            return;
        }
        let jobs = Self::at(room.join("jobs"));
        let Ok(lock) = roomia_platform::fs::open_dir_lock(&jobs.0) else {
            return;
        };
        if lock.try_lock_file().is_err() {
            return;
        }
        let _lock = UnlockOnDrop(lock);
        // A snapshot can outlive a job or an attempt. Re-read while saves are excluded.
        let current = pending
            .filter_map(|job| jobs.read(&job.id).ok())
            .collect::<Vec<_>>();
        let events = current
            .iter()
            .map(Job::registry_event)
            .filter(|event| event.process.is_some())
            .collect::<Vec<_>>();
        if !events.is_empty() {
            let _ = registry::record(room, &events, now);
        }
    }

    pub(crate) fn owns_chair(room: &Path, id: &str, agent: &str) -> bool {
        Self::at(room.join("jobs"))
            .read(id)
            .is_ok_and(|job| job.agent == agent && job.occupies_chair())
    }

    pub(super) fn ids(&self) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        let entries = match fs::read_dir(&self.0) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ids),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
            {
                ids.push(id.to_owned());
            }
        }
        Ok(ids)
    }

    pub(super) fn scanned(&self, id: &str) -> Option<Job> {
        match self.read(id) {
            Ok(job) => Some(job),
            Err(_) => {
                warn_corrupt(
                    &self.0.join(format!("{id}.json")),
                    None,
                    "invalid or unreadable job record",
                );
                None
            }
        }
    }

    pub(super) fn resolve_id(&self, prefix: &str) -> Result<String> {
        if self.path(prefix, "json")?.try_exists()? && self.scanned(prefix).is_some() {
            return Ok(prefix.into());
        }
        let mut matches = self
            .ids()?
            .into_iter()
            .filter(|id| id != prefix && id.starts_with(prefix) && self.scanned(id).is_some());
        let id = matches
            .next()
            .with_context(|| format!("no job matches {prefix}"))?;
        ensure!(matches.next().is_none(), "ambiguous job prefix {prefix}");
        Ok(id)
    }

    pub(super) fn records(&self) -> Result<Vec<Job>> {
        self.ids()
            .map(|ids| ids.iter().filter_map(|id| self.scanned(id)).collect())
    }

    /// [`Jobs::records`], reusing the parsed record of every file that did not change.
    pub(super) fn records_cached(&self) -> Result<Vec<Job>> {
        let ids = self.ids()?;
        let mut parsed = PARSED.lock().unwrap_or_else(PoisonError::into_inner);
        let cache = parsed.entry(self.0.clone()).or_default();
        let listed: HashSet<&String> = ids.iter().collect();
        cache.retain(|id, _| listed.contains(id));
        let mut jobs = Vec::with_capacity(ids.len());
        for id in &ids {
            // Taken before the read, so a later write is read next time.
            let stamp = file_stamp(&self.0.join(format!("{id}.json")));
            match cache.get(id) {
                Some((seen, job)) if Some(*seen) == stamp => jobs.push(job.clone()),
                _ => match (self.scanned(id), stamp) {
                    (Some(job), Some(stamp)) => {
                        cache.insert(id.clone(), (stamp, job.clone()));
                        jobs.push(job);
                    }
                    (job, _) => {
                        cache.remove(id);
                        jobs.extend(job);
                    }
                },
            }
        }
        Ok(jobs)
    }

    // Chair selections are resolved while holding the jobs lock. Callers that
    // subsequently wait keep the selected job ID across chair changes.
    pub(super) fn resolve(&self, selector: &str) -> Result<String> {
        if let Some(id) = selector.strip_prefix("id ") {
            return self.resolve_id(id);
        }
        let explicit = selector.strip_prefix("chair ");
        let number = explicit.unwrap_or(selector);
        let (digits, suffix) = match number.as_bytes().last() {
            Some(b'M' | b'm') => (&number[..number.len() - 1], Some('M')),
            Some(b'F' | b'f') => (&number[..number.len() - 1], Some('F')),
            Some(b'X' | b'x') => (&number[..number.len() - 1], Some('X')),
            _ => (number, None),
        };
        let Some(chair) = digits
            .parse::<usize>()
            .ok()
            .filter(|_| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
        else {
            ensure!(explicit.is_none(), "invalid chair reference {selector}");
            return self.resolve_id(selector);
        };
        let exact_id = explicit.is_none() && self.scanned_if_present(selector)?;
        ensure!(chair > 0 || exact_id, "chair numbers start at 1");
        let mut jobs = self.records()?;
        for job in &mut jobs {
            self.refresh(job)?;
        }
        let assignments = Self::assignments(&jobs);
        let current = assignments
            .current(chair)
            .and_then(|id| jobs.iter().find(|job| job.id == id));
        let selected = current.filter(|job| match suffix {
            Some('M') => job.holds_merge_chair(),
            Some('F') => !job.status.pending(),
            Some('X') => !job.status.pending() && job.status != Status::Done,
            _ => job.status.seated() || job.holds_merge_chair() || job.holds_conversation_chair(),
        });
        if let Some(job) = selected {
            let competing: Vec<_> = jobs
                .iter()
                .filter(|other| other.chair == Some(chair) && other.has_seat())
                .collect();
            if competing.len() > 1 {
                let choices = competing
                    .iter()
                    .map(|job| format!("{} (id {})", job.agent, job.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!("chair {chair} is ambiguous; choose {choices}");
            }
            ensure!(
                !exact_id || job.id == selector,
                "{selector} is ambiguous; use 'chair {number}' or 'id {selector}'"
            );
            return Ok(job.id.clone());
        }
        if exact_id {
            return Ok(selector.into());
        }
        if let Some(job) = current {
            let choice = job.status.marker(chair);
            bail!("{}; use {choice}", job.label());
        }
        let mut choices: Vec<_> = jobs
            .iter()
            .filter_map(|job| {
                let chair = job.chair?;
                (assignments.current(chair) == Some(&job.id)).then_some((chair, job.status))
            })
            .collect();
        choices.sort_unstable_by_key(|&(chair, _)| chair);
        let choices = choices
            .into_iter()
            .map(|(chair, status)| status.marker(chair))
            .collect::<Vec<_>>()
            .join(", ");
        if choices.is_empty() {
            bail!("chair {chair} is empty; use a job ID to look up history or queued calls");
        }
        bail!("chair {chair} is empty; available chairs: {choices}");
    }

    fn scanned_if_present(&self, id: &str) -> Result<bool> {
        Ok(self.path(id, "json")?.try_exists()? && self.scanned(id).is_some())
    }

    pub(super) fn reserve_id(&self, start: u32) -> Result<(String, File)> {
        for offset in 0..ID_SPACE {
            let id = short_id((start + offset) % ID_SPACE);
            if self.path(&id, "json")?.try_exists()? {
                continue;
            }
            match roomia_platform::fs::create_private(
                OpenOptions::new().append(true).create_new(true),
            )
            .open(self.path(&id, "log")?)
            {
                Ok(log) => return Ok((id, log)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        bail!("no available job IDs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_record_round_trips_declared_access() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let access = JobAccess::declare(
            room.workspace().as_path(),
            vec!["src/main.rs".into()],
            vec!["old.txt".into()],
            vec![],
        )?
        .unwrap();
        let mut job = Job::running("a0001".into(), "claude", &Config::default(), "t", u32::MAX);
        job.access = Some(access.clone());
        jobs.save(&job)?;
        assert_eq!(jobs.read("a0001")?.access, Some(access));
        let raw = fs::read_to_string(jobs.path("a0001", "json")?)?;
        assert!(raw.contains("\"access\""));
        let mut plain = Job::running("a0002".into(), "claude", &Config::default(), "t", u32::MAX);
        plain.access = None;
        jobs.save(&plain)?;
        assert_eq!(jobs.read("a0002")?.access, None);
        let raw = fs::read_to_string(jobs.path("a0002", "json")?)?;
        assert!(!raw.contains("\"access\""));
        Ok(())
    }

    #[test]
    fn log_file_finds_the_log_by_id_prefix_and_says_when_there_is_none() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        history_job(&jobs, "h0001", Some("work"), Some("s1"), 1)?;
        let path = jobs.path("h0001", "log")?;
        if path.exists() {
            fs::remove_file(&path)?;
        }
        assert!(jobs.log_file("h0001").is_err());
        fs::write(&path, "line\n")?;
        assert_eq!(jobs.log_file("h00")?, path);
        assert!(jobs.log_file("zzzzz").is_err());
        Ok(())
    }

    #[test]
    fn a_snapshot_reads_again_only_what_changed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().to_owned());
        let write = |id: &str, task: &str| {
            let record = json!({
                "id": id, "agent": "codex", "status": "done", "task": task,
                "started": "2026-12-01T10:00:00Z", "finished": "2026-12-01T10:05:00Z", "pid": 0,
            });
            atomic_write(
                &temp.path().join(format!("{id}.json")),
                record.to_string().as_bytes(),
            )
        };
        let tasks = || -> Result<Vec<String>> {
            let mut tasks: Vec<_> = jobs
                .records_cached()?
                .into_iter()
                .map(|job| job.task)
                .collect();
            tasks.sort();
            Ok(tasks)
        };
        write("j1", "one")?;
        write("j2", "two")?;
        assert_eq!(tasks()?, ["one", "two"]);
        // Same size, so only the time and inode tell the records apart.
        write("j1", "ten")?;
        assert_eq!(tasks()?, ["ten", "two"]);
        fs::remove_file(temp.path().join("j2.json"))?;
        assert_eq!(tasks()?, ["ten"]);
        Ok(())
    }

    #[test]
    fn parent_session_is_stored_shown_and_optional_in_old_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let jobs = Jobs::at(temp.path().join("jobs"));
        let config = Config::default();
        let mut job = Job::running("fixture".into(), "claude", &config, "task", u32::MAX);
        let value = serde_json::to_value(&job)?;
        assert!(value.get("parent_session").is_none());
        assert_eq!(jobs.view(&job, 0)?["parent_session"], Value::Null);

        job.parent_session = non_empty(Some("run-1".into()));
        let value = serde_json::to_value(&job)?;
        assert_eq!(value["parent_session"], "run-1");
        let back: Job = serde_json::from_value(value.clone())?;
        assert_eq!(back.parent_session.as_deref(), Some("run-1"));
        assert_eq!(jobs.view(&job, 0)?["parent_session"], "run-1");

        // A job file written before the field existed still loads.
        let mut old = value;
        old.as_object_mut().unwrap().remove("parent_session");
        let old: Job = serde_json::from_value(old)?;
        assert_eq!(old.parent_session, None);
        // An unset or empty variable leaves the job without a parent.
        assert_eq!(non_empty(None), None);
        assert_eq!(non_empty(Some(String::new())), None);
        Ok(())
    }

    #[test]
    fn scans_skip_corrupt_job_records_and_prefixes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        fs::create_dir_all(&jobs.0)?;
        let config = Config::default();
        let mut job = Job::running("abcde".into(), "codex", &config, "fixture", process::id());
        job.session = Some("session".into());
        jobs.save(&job)?;
        fs::write(jobs.path("abc", "json")?, "broken")?;
        fs::write(jobs.path("abcf", "json")?, "{garbage")?;
        assert_eq!(jobs.status(None)?["jobs"].as_array().unwrap().len(), 1);
        assert_eq!(statusline_jobs(room.path()).len(), 1);
        assert_eq!(
            jobs.latest_session("codex", None, config.account_dir("codex").as_deref(), &[])?
                .unwrap()
                .1,
            "session"
        );
        assert_eq!(
            jobs.session_job_with_costs("abc", None, &[])?.session,
            "session"
        );
        assert!(jobs.session_job_with_costs("abcf", None, &[]).is_err());
        Ok(())
    }

    #[test]
    fn reserves_short_ids_and_resolves_only_unique_prefixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs::at(dir.path().into());
        fs::write(jobs.path("00000", "json")?, "")?;
        let (id, _log) = jobs.reserve_id(0)?;
        assert_eq!(id, "00001");
        let (id, _log) = jobs.reserve_id(0)?;
        assert_eq!(id, "00002");

        let save = |id: &str| {
            jobs.save(&Job::running(
                id.into(),
                "codex",
                &Config::default(),
                "fixture",
                process::id(),
            ))
        };
        save("j7f3k")?;
        assert_eq!(jobs.resolve("j7f")?, "j7f3k");
        save("j7f4k")?;
        assert!(
            jobs.resolve("j7f")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(jobs.resolve("j7f3k")?, "j7f3k");
        assert!(jobs.resolve("missing").is_err());
        assert!(jobs.resolve("../job").is_err());
        Ok(())
    }
}
