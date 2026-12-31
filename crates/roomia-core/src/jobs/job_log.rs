use super::*;

pub(super) fn push_text(text: &mut String, part: &str, limit: usize) {
    if limit == 0 || part.is_empty() {
        return;
    }
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(part);
    if let Some((index, _)) = text.char_indices().rev().nth(limit) {
        let start = index + text[index..].chars().next().unwrap().len_utf8();
        text.drain(..start);
    }
}

fn progress_event(line: &[u8]) -> Option<Value> {
    let event: Value = serde_json::from_slice(line).ok()?;
    (event["type"].is_string()
        || event["conversation_id"].is_string()
        || matches!(event["event"].as_str(), Some("step_update" | "result")))
    .then_some(event)
}

fn progress_text(event: &Value) -> (bool, impl Iterator<Item = &str>) {
    // Claude repeats the streamed answer in its result.
    let result = claude::result_text(event);
    let streamed = result.is_none().then(|| {
        codex::event_text(event)
            .or_else(|| opencode::event_text(event))
            .or_else(|| agy::event_text(event))
            .into_iter()
            .chain(claude::assistant_text(event))
    });
    (
        result.is_some(),
        result.into_iter().chain(streamed.into_iter().flatten()),
    )
}

pub(super) fn progress(path: &Path, completed_reply: Option<&Path>, limit: usize) -> Result<Value> {
    let mut text = String::new();
    let mut events = 0;
    let mut text_events = 0;
    match File::open(path) {
        Ok(file) => {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? != 0 {
                if let Some(event) = progress_event(&line) {
                    events += 1;
                    let (replaces, parts) = progress_text(&event);
                    if replaces {
                        text.clear();
                    }
                    let mut has_text = false;
                    for part in parts {
                        push_text(&mut text, part, limit);
                        has_text |= !part.is_empty();
                    }
                    text_events += usize::from(has_text);
                }
                line.clear();
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if limit > 0
        && text.is_empty()
        && let Some(path) = completed_reply
    {
        push_text(&mut text, &fs::read_to_string(path)?, limit);
    }
    Ok(json!({"text": text, "events": events, "text_events": text_events}))
}

/// The last nonempty line of provider progress in the trailing bytes of a job log.
pub(crate) fn progress_tail(path: &Path, max_bytes: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    let mut partial = false;
    if start > 0 {
        // A tail starting just after a newline already begins on a complete record.
        file.seek(SeekFrom::Start(start - 1)).ok()?;
        let mut previous = [0];
        file.read_exact(&mut previous).ok()?;
        partial = previous[0] != b'\n';
    }
    let mut reader = BufReader::new(file.take(len - start));
    let mut line = Vec::new();
    if partial {
        reader.read_until(b'\n', &mut line).ok()?;
        line.clear();
    }

    let mut last = None;
    while reader.read_until(b'\n', &mut line).ok()? != 0 {
        if let Some(event) = progress_event(&line) {
            let (_, parts) = progress_text(&event);
            if let Some(text) = parts
                .flat_map(str::lines)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .last()
            {
                last = Some(text.chars().take(200).collect());
            }
        }
        line.clear();
    }
    last
}

thread_local! {
    static GATE_JOBS: RefCell<Vec<(Jobs, String)>> = const { RefCell::new(Vec::new()) };
    static OUTPUT: RefCell<Option<JobOutput>> = const { RefCell::new(None) };
}

struct JobOutput {
    id: String,
    log: File,
    cancellable: bool,
    jobs: Option<Jobs>,
    cli: CliProgress,
    log_error: Option<io::Error>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CliProgress {
    pub spawned: bool,
    pub succeeded: bool,
    pub replied: bool,
    pub retry_safe: bool,
    /// The most memory the CLI's process tree used in a run that ended well.
    pub peak_mb: Option<u64>,
}

pub(crate) fn update_cli(update: impl FnOnce(&mut CliProgress)) {
    OUTPUT.with_borrow_mut(|output| {
        if let Some(output) = output {
            update(&mut output.cli);
        }
    });
}

pub(crate) fn cli_progress() -> CliProgress {
    OUTPUT.with_borrow(|output| {
        output
            .as_ref()
            .map_or_else(CliProgress::default, |output| output.cli)
    })
}

pub fn fallback_allowed() -> bool {
    cli_progress().retry_safe
}

pub(crate) fn take_log_error() -> Result<()> {
    OUTPUT.with_borrow_mut(|output| {
        match output.as_mut().and_then(|output| output.log_error.take()) {
            Some(error) => Err(error.into()),
            None => Ok(()),
        }
    })
}

pub(crate) fn observe_cli_output(line: &[u8]) {
    let has_text = match serde_json::from_slice::<Value>(line) {
        Ok(event) => claude::result_text(&event)
            .or_else(|| codex::event_text(&event))
            .or_else(|| opencode::event_text(&event))
            .or_else(|| agy::event_text(&event))
            .into_iter()
            .chain(claude::assistant_text(&event))
            .any(|text| !text.trim().is_empty()),
        Err(_) => line.iter().any(|byte| !byte.is_ascii_whitespace()),
    };
    if has_text {
        update_cli(|cli| cli.replied = true);
    }
}

pub(super) fn job_seed() -> u32 {
    RandomState::new().hash_one(Utc::now()) as u32 % ID_SPACE
}

#[cfg(test)]
pub(crate) fn with_test_output<T>(
    id: &str,
    log: File,
    cancellable: bool,
    run: impl FnOnce() -> T,
) -> T {
    with_output(None, id, log, cancellable, run)
}

#[cfg(test)]
#[cfg(unix)]
pub(crate) struct UmaskGuard {
    previous: nix::sys::stat::Mode,
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
#[cfg(unix)]
impl Drop for UmaskGuard {
    fn drop(&mut self) {
        nix::sys::stat::umask(self.previous);
    }
}

/// Sets the process umask to 0 under a lock and restores the previous mask on drop.
#[cfg(test)]
#[cfg(unix)]
pub(crate) fn test_umask_zero() -> UmaskGuard {
    static LOCK: Mutex<()> = Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let previous = nix::sys::stat::umask(nix::sys::stat::Mode::empty());
    UmaskGuard {
        previous,
        _lock: lock,
    }
}

pub(super) fn with_output<T>(
    jobs: Option<&Jobs>,
    id: &str,
    log: File,
    cancellable: bool,
    run: impl FnOnce() -> T,
) -> T {
    let previous = OUTPUT.replace(Some(JobOutput {
        id: id.into(),
        log,
        cancellable,
        jobs: jobs.cloned(),
        cli: CliProgress::default(),
        log_error: None,
    }));
    let result = run();
    OUTPUT.set(previous);
    result
}

fn current_job() -> Option<(Jobs, String)> {
    OUTPUT.with_borrow(|output| {
        let output = output.as_ref()?;
        Some((output.jobs.clone()?, output.id.clone()))
    })
}

impl Jobs {
    /// A merge retry can run outside the job runner, and a batch shares one gate.
    pub(crate) fn gate_records<'a>(&self, ids: impl Iterator<Item = &'a str>) -> impl Drop {
        struct Restore(Vec<(Jobs, String)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                GATE_JOBS.set(std::mem::take(&mut self.0));
            }
        }
        Restore(GATE_JOBS.replace(ids.map(|id| (self.clone(), id.to_owned())).collect()))
    }

    fn save_ceiling(&self, id: &str, kind: &str, message: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job
            .memory_ceiling
            .get(kind)
            .is_some_and(|previous| previous == message)
        {
            return Ok(());
        }
        job.memory_ceiling.insert(kind.into(), message.into());
        self.save(&job)
    }
}

pub(crate) fn record_ceiling(kind: &str, message: String) {
    let save = |jobs: &Jobs, id: &str| {
        if let Err(error) = jobs.save_ceiling(id, kind, &message) {
            eprintln!("roomia: {kind} {message}, could not save memory status: {error:#}");
        }
    };
    GATE_JOBS.with_borrow(|batch| {
        if kind == "gate" && !batch.is_empty() {
            for (jobs, id) in batch {
                save(jobs, id);
            }
        } else if let Some((jobs, id)) = current_job() {
            save(&jobs, &id);
        }
    });
}

pub(crate) fn agent_ceiling(cmd: &mut Command) -> Option<crate::admission::ceiling::Ceiling> {
    let (jobs, id) = current_job()?;
    let room = jobs.0.parent()?;
    let policy = RoomPolicy::load(room).unwrap_or_default().admission.policy;
    let cost = jobs.read(&id).map_or_else(
        |_| crate::admission::default_cost("agent"),
        |job| crate::admission_costs::agent_cost(room, &job.agent),
    );
    crate::admission::ceiling::Ceiling::prepare(cmd, "agent", &policy, &cost)
}

pub(crate) fn active() -> bool {
    OUTPUT.with_borrow(Option::is_some)
}

pub(crate) fn current_id() -> Option<String> {
    OUTPUT.with_borrow(|current| current.as_ref().map(|job| job.id.clone()))
}

pub(crate) fn cancellable() -> bool {
    OUTPUT.with_borrow(|current| current.as_ref().is_some_and(|job| job.cancellable))
}

pub(crate) fn output(bytes: &[u8]) {
    OUTPUT.with_borrow_mut(|output| {
        if let Some(output) = output
            && output.log_error.is_none()
            && let Err(error) = output.log.write_all(&redact_secrets(bytes))
        {
            output.log_error = Some(error);
        }
    });
}

/// Hides obvious credentials (Authorization headers, bearer tokens, `sk-` keys) before provider
/// output reaches a job log, and from the record text `roomia job log` shows beside it.
pub fn redact_secrets(bytes: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    use regex::bytes::Regex;
    static PATTERNS: LazyLock<[(Regex, &str); 3]> = LazyLock::new(|| {
        [
            (
                Regex::new(
                    r#"(?i)(authorization["']?\s*[:=]\s*["']?)(?:(?:bearer|basic|token)\s+)?[^\s"',;]+"#,
                )
                .expect("valid pattern"),
                "${1}[redacted]",
            ),
            (
                Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid pattern"),
                "Bearer [redacted]",
            ),
            (
                Regex::new(r"\bsk-[A-Za-z0-9_-]{16,}").expect("valid pattern"),
                "sk-[redacted]",
            ),
        ]
    });
    let mut text = std::borrow::Cow::Borrowed(bytes);
    for (pattern, replacement) in PATTERNS.iter() {
        let changed = match pattern.replace_all(&text, replacement.as_bytes()) {
            std::borrow::Cow::Owned(changed) => Some(changed),
            std::borrow::Cow::Borrowed(_) => None,
        };
        if let Some(changed) = changed {
            text = std::borrow::Cow::Owned(changed);
        }
    }
    text
}

pub fn check_cancelled() -> Result<()> {
    ensure!(!roomia_platform::process::stop_requested(), "job cancelled");
    #[cfg(test)]
    ensure!(!TEST_STOP.get(), "job cancelled");
    Ok(())
}

// A stop request for one test thread: the process flag would cancel its neighbours too.
#[cfg(test)]
thread_local! {
    pub(super) static TEST_STOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn cancelled_record(room: &Path, id: &str) -> bool {
    let Ok(bytes) = fs::read(room.join("jobs").join(format!("{id}.json"))) else {
        return false;
    };
    serde_json::from_slice::<Value>(&bytes)
        .is_ok_and(|job| job["status"] == "failed" && job["error"] == CANCELLED_ERROR)
}

/// Whether the leader closed, acknowledged or dismissed the job, see [`Job::closed`].
pub(crate) fn closed_record(room: &Path, id: &str) -> bool {
    let Ok(bytes) = fs::read(room.join("jobs").join(format!("{id}.json"))) else {
        return false;
    };
    serde_json::from_slice::<Job>(&bytes).is_ok_and(|job| job.closed())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_ceiling_is_saved_without_failing_the_job() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let room = Room::init(temp.path().join("room"))?;
        let jobs = Jobs::new(&room);
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "memory",
            |id| {
                record_ceiling("agent", "memory ceiling unavailable".into());
                Ok(id.to_owned())
            },
            |_| json!({"text": "done", "agent": "codex"}),
        )?;
        {
            let _records = jobs.gate_records(std::iter::once(id.as_str()));
            record_ceiling("gate", "memory ceiling unavailable".into());
        }
        let job = jobs.read(&id)?;
        assert_eq!(job.memory_ceiling["agent"], "memory ceiling unavailable");
        assert_eq!(job.memory_ceiling["gate"], "memory ceiling unavailable");
        assert_eq!(
            jobs.view(&job, 100)?["memory_ceiling"],
            json!(job.memory_ceiling)
        );
        Ok(())
    }

    #[test]
    fn job_logs_hide_credentials() {
        let text =
            b"Authorization: Bearer abcdef123456\nkey sk-abcdefghijklmnopqrstuv end\nplain line\n";
        let clean = redact_secrets(text);
        let clean = String::from_utf8_lossy(&clean);
        assert!(!clean.contains("abcdef123456"));
        assert!(!clean.contains("abcdefghijklmnopqrstuv"));
        assert!(clean.contains("plain line"));
        assert!(matches!(
            redact_secrets(b"nothing here"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn counts_events_and_limits_extracted_text_by_characters() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("job.log");
        fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n{}\n{}\n{}\nplain stderr\n",
                json!({"type":"assistant","message":{"content":[{"type":"text","text":"Claude"},{"type":"tool_use","id":"tool payload"}]}}),
                json!({"type":"result","result":"Claude result"}),
                json!({"conversation_id":"agy-id","response":"Agy"}),
                json!({"type":"text","part":{"text":"OpenCode"}}),
                json!({"type":"item.completed","item":{"type":"agent_message","text":"Codex"}}),
                json!({"type":"item.completed","item":{"type":"command_execution","aggregated_output":"command payload"}}),
            ),
        )?;
        let view = progress(&path, None, DEFAULT_PROGRESS_CHARS)?;
        assert_eq!(
            view,
            json!({"text":"Claude result\nAgy\nOpenCode\nCodex","events":6,"text_events":5})
        );
        assert_eq!(progress_tail(&path, u64::MAX).as_deref(), Some("Codex"));
        assert_eq!(progress_tail(&path, 0), None);
        let large = format!("discarded{}", "é".repeat(399));
        let mut log = OpenOptions::new().append(true).open(&path)?;
        writeln!(
            log,
            "{}",
            json!({"type":"text","part":{"text":format!("{large}✓")}})
        )?;
        let view = progress(&path, None, DEFAULT_PROGRESS_CHARS)?;
        assert_eq!(view["text"], format!("{}✓", "é".repeat(399)));
        assert_eq!(progress(&path, None, 2)?["text"], "é✓");
        assert_eq!(progress(&path, None, 0)?["text"], "");
        assert_eq!(view["events"], 7);
        let event = json!({"type":"text","part":{"text":format!("heading\n  {large}✓  \n \t")}});
        let entry = format!("{event}\n");
        log.write_all(entry.as_bytes())?;
        let bytes = entry.len() as u64;
        assert_eq!(
            progress_tail(&path, bytes),
            Some(format!("discarded{}", "é".repeat(191)))
        );
        assert_eq!(progress_tail(&path, bytes - 1), None);
        Ok(())
    }

    #[test]
    fn nested_agy_result_is_visible_in_progress() {
        let event = progress_event(
            br#"{"event":"result","result":{"conversation_id":"id","response":"reply"}}"#,
        )
        .unwrap();
        assert_eq!(progress_text(&event).1.collect::<Vec<_>>(), ["reply"]);
    }

    #[cfg(unix)]
    #[test]
    fn job_logs_and_provider_output_are_private_even_with_zero_umask() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let _umask = test_umask_zero();
        let temp = tempfile::tempdir()?;
        let _state = crate::state::test_state::StateHome::set(temp.path().join("state"));
        let room = Room::init(temp.path().join("room"))?;
        let jobs = Jobs::new(&room);
        assert!(!room.path().join("jobs").exists());

        // Production sync path: creates `jobs/`, `<id>.log`, `<id>.json`, `<id>.md`, and writes
        // raw provider stdout and stderr through `adapter::spawn` -> `jobs::output`.
        let id = jobs.run_sync(
            "codex",
            &Config::default(),
            "privacy check",
            |id| {
                let mut cmd = Command::new("/bin/sh");
                cmd.args([
                    "-c",
                    "printf 'provider stdout\\n'; printf 'provider stderr\\n' >&2",
                ]);
                let output = crate::adapter::spawn(cmd, Duration::from_secs(5), |_| Ok(()))?;
                assert!(output.status.success());
                Ok(id.to_owned())
            },
            |_| json!({"text": "provider reply", "agent": "codex"}),
        )?;

        assert_eq!(
            fs::metadata(room.path().join("jobs"))?.mode() & 0o777,
            0o700
        );
        let log_path = jobs.path(&id, "log")?;
        assert_eq!(fs::metadata(&log_path)?.mode() & 0o777, 0o600);
        let log_text = fs::read_to_string(&log_path)?;
        assert!(log_text.contains("provider stdout"), "{log_text}");
        assert!(log_text.contains("provider stderr"), "{log_text}");
        assert_eq!(fs::metadata(jobs.path(&id, "json")?)?.mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(jobs.path(&id, "md")?)?.mode() & 0o777, 0o600);

        // Unfenced path (`create_private_dir`) creates its folder with mode 0700 too.
        let unfenced_dir = temp.path().join("unfenced/jobs");
        let unfenced = Jobs::at(unfenced_dir.clone());
        drop(unfenced.lock()?);
        assert_eq!(fs::metadata(&unfenced_dir)?.mode() & 0o777, 0o700);

        // Existing 0644 job log is tightened to 0600 when opened for append via `Jobs::run`.
        let existing_id = "wide1";
        let existing_log = jobs.path(existing_id, "log")?;
        fs::write(&existing_log, "older output\n")?;
        fs::set_permissions(&existing_log, fs::Permissions::from_mode(0o644))?;
        assert_eq!(fs::metadata(&existing_log)?.mode() & 0o777, 0o644);
        let mut job = Job::running(
            existing_id.into(),
            "codex",
            &Config::default(),
            "append privacy check",
            process::id(),
        );
        job.chair = Some(1);
        job.plan = Some(json!({}));
        jobs.save(&job)?;

        jobs.run(existing_id, |_, _| {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "printf 'appended provider output\\n'"]);
            let output = crate::adapter::spawn(cmd, Duration::from_secs(5), |_| Ok(()))?;
            assert!(output.status.success());
            Ok(json!({"text": "done", "agent": "codex"}))
        })?;

        assert_eq!(fs::metadata(&existing_log)?.mode() & 0o777, 0o600);
        let appended = fs::read_to_string(&existing_log)?;
        assert!(appended.contains("older output\n"), "{appended}");
        assert!(
            appended.contains("appended provider output\n"),
            "{appended}"
        );
        assert_eq!(
            fs::metadata(jobs.path(existing_id, "run")?)?.mode() & 0o777,
            0o600
        );
        Ok(())
    }
}
